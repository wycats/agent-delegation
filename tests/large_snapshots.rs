#![cfg(unix)]

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};
use tokio::{io::AsyncWriteExt, net::UnixListener, process::Command};
use tokio_tungstenite::tungstenite::Message;

async fn reconnect(oversized: bool) {
    let root = tempfile::Builder::new()
        .prefix("ahp-large-")
        .tempdir_in("/tmp")
        .unwrap();
    let directory = root.path().canonicalize().unwrap();
    let socket = directory.join("host.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let cli = directory.join("code");
    fs::write(&cli, "#!/bin/sh\ncase \"$2\" in\nps) /bin/cat \"$FIXTURE/hosts.json\" ;;\nendpoints) /bin/cat \"$FIXTURE/endpoints.json\" ;;\n*) exit 1 ;;\nesac\n").unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        directory.join("hosts.json"),
        json!([{"host":{"pid":123},"sessions":[{"resource":"ahp-session:/large"}]}]).to_string(),
    )
    .unwrap();
    fs::write(directory.join("endpoints.json"), json!({"endpoints":[{"pid":123,"type":"editor","instanceId":"new-editor","connectionToken":"fixture-private-token","endpoint":{"type":"socket","path":socket}}]}).to_string()).unwrap();
    let target = json!({"cli":cli,"profile":directory,"workspace":directory,"instanceId":"old-editor","provider":"fixture","model":{"id":"fixture-model"}});
    let config = directory.join("config.json");
    let receipt = directory.join("receipt.json");
    fs::write(&config, target.to_string()).unwrap();
    fs::write(&receipt,json!({"target":target,"session":"ahp-session:/large","chat":"ahp-chat:/large","clientId":"original-owner"}).to_string()).unwrap();
    let before = (fs::read(&config).unwrap(), fs::read(&receipt).unwrap());
    let workspace = url::Url::from_file_path(&directory).unwrap().to_string();
    let host = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(frame)) = ws.next().await {
            let Ok(text) = frame.to_text() else { continue };
            let request: Value = serde_json::from_str(text).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => {
                    assert_ne!(request["params"]["clientId"], "original-owner");
                    json!({"protocolVersion":"1.1.0","serverSeq":1})
                }
                "subscribe" => {
                    let channel = request["params"]["channel"].as_str().unwrap();
                    if channel == "ahp-chat:/large" && oversized {
                        // A 64 MiB + 1 frame is rejected from its header alone:
                        // no unbounded payload allocation is needed to test it.
                        let mut header = vec![0x81, 127];
                        header.extend_from_slice(&(64_u64 * 1024 * 1024 + 1).to_be_bytes());
                        ws.get_mut().write_all(&header).await.unwrap();
                        break;
                    }
                    let state = match channel {
                        "ahp-session:/large" => {
                            json!({"provider":"fixture","defaultChat":"ahp-chat:/large","workingDirectories":[workspace]})
                        }
                        "ahp-chat:/large" => {
                            json!({"status":1,"turns":[{"id":"saved-turn","state":"complete","message":{"text":"fixture-prompt","model":{"id":"fixture-model"}},"responseParts":[{"kind":"markdown","content":"x".repeat(17*1024*1024)}]}]})
                        }
                        "ahp-root://" => {
                            json!({"agents":[{"provider":"fixture","models":[{"id":"fixture-model"}]}]})
                        }
                        _ => panic!("unexpected channel"),
                    };
                    json!({"snapshot":{"resource":channel,"state":state}})
                }
                _ => panic!("read-only reconnect must not mutate or adopt"),
            };
            if ws
                .send(Message::text(
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string(),
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
        .args(["ahp", "reconnect"])
        .arg(&config)
        .arg(&receipt)
        .env("FIXTURE", &directory)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    host.await.unwrap();
    assert_eq!(
        (fs::read(&config).unwrap(), fs::read(&receipt).unwrap()),
        before
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    if oversized {
        assert!(!output.status.success());
        let error: Value = serde_json::from_str(stderr.trim()).unwrap();
        assert_eq!(
            error["diagnostic"],
            "host message exceeds the 64 MiB receive limit"
        );
        assert!(!stderr.contains("fixture-private-token"));
        assert!(!stderr.contains("fixture-prompt"));
        assert!(!directory.join("receipt.json.connection.json").exists());
    } else {
        assert!(output.status.success(), "{stderr}");
        let binding: Value = serde_json::from_slice(
            &fs::read(directory.join("receipt.json.connection.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(binding["instanceId"], "new-editor");
        assert_eq!(binding["chat"], "ahp-chat:/large");
    }
}

#[tokio::test]
async fn reconnect_accepts_single_frame_chat_snapshots_larger_than_16_mib() {
    reconnect(false).await;
}

#[tokio::test]
async fn oversized_snapshot_reports_the_receive_bound_without_payload_or_token() {
    reconnect(true).await;
}
