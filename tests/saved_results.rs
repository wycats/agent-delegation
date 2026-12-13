use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, process::Command};

#[test]
fn offline_result_preserves_identity_across_repeated_prompts_and_editor_reload() {
    let dir = tempfile::tempdir().unwrap();
    let receipt = dir.path().join("receipt.json");
    let digest = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
    let hash = digest("same question\n");
    let saved = json!({"session":"session","chat":"chat","attempt":{
        "turnId":"submitted","outcome":"complete","promptSha256":hash}});
    fs::write(&receipt, saved.to_string()).unwrap();
    let cli = || Command::new(env!("CARGO_BIN_EXE_agent-delegation"));
    let result = || {
        cli()
            .args(["ahp", "result"])
            .arg(&receipt)
            .output()
            .unwrap()
    };
    let mut turn = json!({"id":"other","state":"complete","message":{"text":"same question\n"}});
    let transcript = dir.path().join("receipt.json.chat.json");
    let snapshot = |turns: Value| {
        fs::write(
            &transcript,
            json!({"resource":"chat","turns":turns}).to_string(),
        )
        .unwrap()
    };
    snapshot(json!([turn]));
    assert!(!result().status.success());
    let other = turn.clone();
    turn["id"] = "submitted".into();
    snapshot(json!([turn, other]));
    let answer: Value = serde_json::from_slice(&result().stdout).unwrap();
    assert_eq!(answer["turn"], turn);
    // Offline result never reads connection metadata, even if repair is needed.
    let before_binding = result().stdout;
    fs::write(dir.path().join("receipt.json.connection.json"), "{broken").unwrap();
    assert_eq!(result().stdout, before_binding);
    // Forward provider metadata even when it exceeds the host's numeric range.
    let literal =
        turn.to_string()
            .replacen('{', "{\"providerValue\":123456789012345678901234567890,", 1);
    fs::write(
        &transcript,
        format!("{{\"resource\":\"chat\",\"turns\":[{literal}]}}"),
    )
    .unwrap();
    assert!(
        String::from_utf8(result().stdout)
            .unwrap()
            .contains(&literal)
    );
    snapshot(json!([turn, turn]));
    assert!(!result().status.success());
    fs::remove_file(transcript).unwrap();

    let archives = dir.path().join("results");
    fs::create_dir(&archives).unwrap();
    let archive = archives.join(format!("{}.json", digest("submitted")));
    turn["id"] = "stored".into();
    turn["state"] = "cancelled".into();
    turn["message"]["text"] = "same question".into();
    let mut record = json!({"session":"session","chat":"chat","turnId":"submitted","promptSha256":hash,"eventId":"stored","turn":turn});
    let write = |v: &Value| fs::write(&archive, v.to_string()).unwrap();
    write(&record);
    let registry = dir.path().join("targets.toml");
    fs::write(
        &registry,
        "[targets.test]\nbackend='ahp'\nassignment={config='unavailable',receipt='receipt.json'}\n",
    )
    .unwrap();
    let named = cli()
        .arg("--config")
        .arg(registry)
        .args(["--target", "test", "result"])
        .output()
        .unwrap();
    assert!(named.status.success());
    assert_eq!(result().stdout, named.stdout);
    let answer: Value = serde_json::from_slice(&named.stdout).unwrap();
    assert_eq!(answer["turnId"], "submitted");
    assert_eq!(answer["receiptOutcome"], "complete");
    assert_eq!(answer["turn"], turn);
    for key in ["eventId", "session", "chat", "turnId", "promptSha256"] {
        let mut wrong = record.clone();
        wrong[key] = "different".into();
        write(&wrong);
        assert!(!result().status.success(), "accepted different {key}");
    }
    record["turn"]["message"]["text"] = "another question".into();
    write(&record);
    assert!(!result().status.success());
    assert_eq!(fs::read_to_string(receipt).unwrap(), saved.to_string());
}
