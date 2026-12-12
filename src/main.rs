//! Attach to a chat on the local VS Code Agent Host.
//! Discovers credentials in memory through VS Code; never writes or prints them.
mod action;
mod assignment;
mod capabilities;
mod codex;
mod deployment;
mod doctor;
mod invocation;
mod lease;
use ahp::{Client, ClientConfig, Transport, TransportError, TransportMessage};
use ahp_types::state::PendingMessageKind;
use invocation::{
    ChatAction, ChatCommand, Editor, HelpTopic, Invocation, ProviderArgs, UsageError,
};
mod targets;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
#[cfg(unix)]
use tokio::net::UnixStream as LocalStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as LocalStream};
use tokio::{
    process::Command,
    time::{Duration, timeout},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const USAGE: &str = "agent-delegation ahp admission configure|pause|resume <control> <request.json>\nagent-delegation ahp admission enroll|checkpoint|switch|recover <control> <request.json>\nagent-delegation ahp admission status <control>\nagent-delegation ahp models|chats <session-uri>\nagent-delegation ahp status <session-uri> <chat-uri>\nagent-delegation ahp send|steer <session-uri> <chat-uri> <model-id> <prompt-file>\nagent-delegation ahp check|reconnect|inspect|watch <config> <receipt>\nagent-delegation ahp submit <config> <receipt> <prompt-file>\nagent-delegation ahp new-receipt <config> <prior-receipt> <new-receipt>\nagent-delegation ahp result <receipt>\nagent-delegation ahp migration capture <request.json> <snapshot.json>\nagent-delegation ahp migration plan <request.json> <plan-directory>\nagent-delegation ahp migration verify|apply|status|rollback <plan-directory>\nagent-delegation ahp migration reconnect <plan-directory> <expected-instance>";

fn matches_ack(value: &Value, chat: &str, id: &str, client_seq: i64) -> bool {
    value["action"]["id"] == id
        && value["action"]["type"] == "chat/pendingMessageSet"
        && value["channel"] == chat
        && value["origin"]["clientSeq"] == client_seq
}
fn session_host(hosts: &Value, session: &str) -> Result<u64, &'static str> {
    let matches: Vec<_> = hosts
        .as_array()
        .into_iter()
        .flatten()
        .filter(|host| {
            host["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|s| s["resource"] == session)
        })
        .filter_map(|host| host["host"]["pid"].as_u64())
        .collect();
    if matches.len() != 1 {
        return Err("session host missing or ambiguous");
    }
    Ok(matches[0])
}

fn editor_endpoint(endpoints: &Value, pid: u64) -> Result<&Value, &'static str> {
    let entries = endpoints["endpoints"]
        .as_array()
        .ok_or("missing endpoint inventory")?;
    let mut matches = entries
        .iter()
        .filter(|entry| entry["pid"] == pid && entry["type"] == "editor");
    let endpoint = matches.next().ok_or("editor endpoint missing")?;
    if matches.next().is_some() {
        return Err("ambiguous editor endpoint");
    }
    Ok(endpoint)
}
fn pending_action(
    id: &str,
    text: &str,
    kind: PendingMessageKind,
    model: &str,
) -> Result<ahp_types::actions::StateAction, &'static str> {
    serde_json::from_value(json!({
        "type": "chat/pendingMessageSet", "kind": kind, "id": id,
        "message": {"text": text, "origin": {"kind": "user"}, "model": {"id": model}}
    }))
    .map_err(|_| "invalid typed pending message")
}
fn code_agent(cli: &str, args: &[&str], profile: Option<&str>) -> Result<Command, &'static str> {
    // A compatible distribution can expose the same two discovery commands
    // under a different executable name. No session data goes through a shell.
    #[cfg(windows)]
    {
        let mut command = if cli.to_ascii_lowercase().ends_with(".exe") {
            Command::new(cli)
        } else {
            if cli.is_empty()
                || !cli
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("use a CLI name on PATH or a full .exe path for AGENT_DELEGATION_CODE");
            }
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/v:off", "/c", cli, "agent"]).args(args);
            if let Some(profile) = profile {
                if profile.contains(['"', '\r', '\n']) {
                    return Err("invalid Windows profile path");
                }
                cmd.env("AGENT_DELEGATION_PROFILE_ARG", profile)
                    .arg("--user-data-dir")
                    .raw_arg("\"%AGENT_DELEGATION_PROFILE_ARG%\"");
            }
            cmd.kill_on_drop(true);
            return Ok(cmd);
        };
        command.kill_on_drop(true).arg("agent").args(args);
        if let Some(profile) = profile {
            command.arg("--user-data-dir").arg(profile);
        }
        Ok(command)
    }
    #[cfg(unix)]
    {
        let mut command = Command::new(cli);
        command.kill_on_drop(true).arg("agent").args(args);
        if let Some(profile) = profile {
            command.arg("--user-data-dir").arg(profile);
        }
        Ok(command)
    }
}

#[cfg(windows)]
async fn local_stream(path: &str) -> Result<LocalStream, &'static str> {
    if !path.starts_with(r"\\.\pipe\vscode-agent-host-") {
        return Err("unexpected pipe namespace");
    }
    ClientOptions::new()
        .open(path)
        .map_err(|_| "local pipe connection failed")
}

#[cfg(unix)]
async fn local_stream(path: &str) -> Result<LocalStream, &'static str> {
    use std::os::unix::fs::FileTypeExt;
    if !std::path::Path::new(path).is_absolute() {
        return Err("expected absolute local socket path");
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| "cannot inspect local socket")?;
    if !metadata.file_type().is_socket() {
        return Err("expected a Unix socket");
    }
    let stream = LocalStream::connect(path)
        .await
        .map_err(|_| "local socket connection failed")?;
    let peer = stream
        .peer_cred()
        .map_err(|_| "cannot verify socket peer")?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if peer.uid() != unsafe { libc::geteuid() } {
        return Err("socket peer belongs to a different user");
    }
    Ok(stream)
}

const MAX_HOST_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
enum InventoryKind {
    Sessions,
    Endpoints,
}

fn parse_editor_inventory(bytes: &[u8], kind: InventoryKind) -> Result<Value, &'static str> {
    serde_json::from_slice(bytes).map_err(|error| {
        let empty = bytes.iter().all(u8::is_ascii_whitespace);
        let incomplete = error.classify() == serde_json::error::Category::Eof;
        match (kind, empty, incomplete) {
            (InventoryKind::Sessions, true, _) => "invalid editor session inventory: empty stdout",
            (InventoryKind::Endpoints, true, _) => {
                "invalid editor endpoint inventory: empty stdout"
            }
            (InventoryKind::Sessions, _, true) => {
                "invalid editor session inventory: incomplete JSON on stdout"
            }
            (InventoryKind::Endpoints, _, true) => {
                "invalid editor endpoint inventory: incomplete JSON on stdout"
            }
            (InventoryKind::Sessions, _, _) => {
                "invalid editor session inventory: malformed JSON on stdout"
            }
            (InventoryKind::Endpoints, _, _) => {
                "invalid editor endpoint inventory: malformed JSON on stdout"
            }
        }
    })
}

fn websocket_receive_error(error: tokio_tungstenite::tungstenite::Error) -> &'static str {
    use tokio_tungstenite::tungstenite::{Error, error::CapacityError};
    match error {
        Error::Capacity(CapacityError::MessageTooLong { .. }) => {
            "host message exceeds the 64 MiB receive limit"
        }
        Error::Capacity(_) => "host websocket capacity limit exceeded",
        Error::ConnectionClosed | Error::AlreadyClosed | Error::Io(_) => "host disconnected",
        Error::Protocol(_) => "host websocket protocol error",
        Error::Utf8(_) => "host sent invalid UTF-8",
        _ => "host websocket receive failed",
    }
}

async fn connect_endpoint(ep: &Value) -> Result<WebSocketStream<LocalStream>, &'static str> {
    if ep["endpoint"]["type"] != "socket" {
        return Err("expected a local socket endpoint");
    }
    let path = ep["endpoint"]["path"]
        .as_str()
        .ok_or("missing endpoint path")?;
    let token = ep["connectionToken"]
        .as_str()
        .ok_or("missing existing token")?;
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("unexpected token encoding");
    }
    let stream = local_stream(path).await?;
    // AHP sends whole chat snapshots in single frames. Keep the existing
    // bounded message budget, but do not apply tungstenite's smaller default
    // 16 MiB frame limit to otherwise valid snapshots within that budget.
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_HOST_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_HOST_MESSAGE_BYTES));
    let (ws, _) = tokio_tungstenite::client_async_with_config(
        format!("ws://localhost/?tkn={token}"),
        stream,
        Some(config),
    )
    .await
    .map_err(|_| "authenticated local handshake failed")?;
    Ok(ws)
}

struct LocalWs(WebSocketStream<LocalStream>);
impl Transport for LocalWs {
    async fn send(&mut self, m: TransportMessage) -> Result<(), TransportError> {
        let text = match m {
            TransportMessage::Text(s) => s,
            TransportMessage::Binary(b) => {
                String::from_utf8(b).map_err(|_| TransportError::Closed)?
            }
            TransportMessage::Parsed(p) => {
                serde_json::to_string(&p).map_err(|_| TransportError::Closed)?
            }
        };
        self.0
            .send(Message::Text(text.into()))
            .await
            .map_err(|_| TransportError::Closed)
    }
    async fn recv(&mut self) -> Result<Option<TransportMessage>, TransportError> {
        while let Some(m) = self.0.next().await {
            match m.map_err(|error| match websocket_receive_error(error) {
                "host disconnected" => TransportError::Closed,
                reason => TransportError::Protocol(reason.into()),
            })? {
                Message::Text(t) => return Ok(Some(TransportMessage::Text(t.to_string()))),
                Message::Binary(b) => return Ok(Some(TransportMessage::Binary(b.to_vec()))),
                Message::Close(_) => return Ok(None),
                _ => {}
            }
        }
        Ok(None)
    }
}
async fn snapshot(client: &Client, channel: &str) -> Result<Value, &'static str> {
    let response: Value = client
        .request("subscribe", json!({"channel":channel}))
        .await
        .map_err(|_| "channel subscription failed")?;
    let snapshot = &response["snapshot"];
    if snapshot["resource"] != channel || !snapshot["state"].is_object() {
        return Err("unexpected channel snapshot");
    }
    Ok(snapshot["state"].clone())
}
async fn run_chat(
    editor: Editor,
    session_uri: &str,
    command: ChatCommand,
    expected_instance: Option<&str>,
) -> Result<(), &'static str> {
    let Editor { code: cli, profile } = editor;
    let hosts = code_agent(&cli, &["ps", "--all", "--json"], profile.as_deref())?
        .output()
        .await
        .map_err(|_| "host discovery failed")?;
    if !hosts.status.success() {
        return Err("host discovery failed");
    }
    let host_pid = session_host(
        &parse_editor_inventory(&hosts.stdout, InventoryKind::Sessions)?,
        session_uri,
    )?;
    let output = code_agent(&cli, &["endpoints"], profile.as_deref())?
        .output()
        .await
        .map_err(|_| "endpoint discovery failed")?;
    if !output.status.success() {
        return Err("endpoint discovery failed");
    }
    let endpoints = parse_editor_inventory(&output.stdout, InventoryKind::Endpoints)?;
    let ep = editor_endpoint(&endpoints, host_pid)?;
    if expected_instance.is_some_and(|expected| ep["instanceId"] != expected) {
        return Err("saved editor instance differs; use the explicit reconnect path");
    }
    let ws = connect_endpoint(ep).await?;
    let client = Client::connect(LocalWs(ws), ClientConfig::default())
        .await
        .map_err(|_| "client initialization failed")?;
    let init: Value = client.request("initialize", json!({
            "channel":"ahp-root://", "clientId":format!("opus-channel-{}", uuid::Uuid::new_v4()),
            "protocolVersions":["1.0.0"], "initialSubscriptions":[]
        }))
        .await
        .map_err(|_| "protocol handshake failed")?;
    if init["protocolVersion"] != "1.0.0" {
        return Err("host did not negotiate AHP 1.0.0");
    }
    let session = snapshot(&client, session_uri).await?;
    let chat_catalog = || {
        session["chats"]
            .as_array()
            .ok_or("session chat catalog missing")
    };
    let (chat, action) = match command {
        ChatCommand::Models => {
            let provider = session["provider"]
                .as_str()
                .ok_or("missing session provider")?;
            let root = snapshot(&client, "ahp-root://").await?;
            let models = root["agents"]
                .as_array()
                .and_then(|agents| agents.iter().find(|agent| agent["provider"] == provider))
                .and_then(|agent| agent["models"].as_array())
                .ok_or("host did not advertise a model catalog for this session provider")?;
            for model in models {
                println!(
                    "{}",
                    json!({"provider": provider, "id": model["id"], "name": model["name"]})
                );
            }
            client.shutdown().await;
            return Ok(());
        }
        ChatCommand::Chats => {
            for chat in chat_catalog()? {
                println!(
                    "{}",
                    json!({"resource": chat["resource"], "title": chat["title"]})
                );
            }
            client.shutdown().await;
            return Ok(());
        }
        ChatCommand::OnChat { chat, action } => (chat, action),
    };
    let chat = chat.as_str();
    if !chat_catalog()?
        .iter()
        .any(|entry| entry["resource"] == chat)
    {
        return Err("selected chat does not belong to the session");
    }
    let state = snapshot(&client, chat).await?;
    match action {
        ChatAction::Status => {
            let active = &state["activeTurn"]["responseParts"];
            let active_text = active
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["kind"] == "markdown")
                .filter_map(|p| p["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let parts: Vec<_> = active
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .take(8)
                .map(|p| json!({"kind":p["kind"],"toolStatus":p["toolCall"]["status"]}))
                .collect();
            let last = state["turns"].as_array().and_then(|t| t.last());
            let last_text: Vec<_> = last
                .and_then(|t| t["responseParts"].as_array())
                .into_iter()
                .flatten()
                .filter(|p| p["kind"] == "markdown")
                .filter_map(|p| p["content"].as_str())
                .collect();
            println!(
                "{}",
                json!({
                    "protocolVersion": init["protocolVersion"],
                    "chat": chat,
                    "status": state["status"],
                    "activity": state["activity"],
                    "turns": state["turns"].as_array().map(Vec::len),
                    "activeTurnId": state["activeTurn"]["id"],
                    "lastModelId": state["activeTurn"]["message"]["model"]["id"].as_str()
                        .or_else(|| last.and_then(|turn| turn["message"]["model"]["id"].as_str())),
                    "activeParts": parts,
                    "activeText": active_text.chars().rev().take(2400).collect::<String>().chars().rev().collect::<String>(),
                    "lastCompletedText": last_text.join("\n").chars().take(4000).collect::<String>(),
                    "queuedMessages": state["queuedMessages"].as_array().map(Vec::len),
                    "steeringMessageId": state["steeringMessage"]["id"],
                    "queuedMessageIds": state["queuedMessages"].as_array().map(|messages| {
                        messages.iter().map(|message| &message["id"]).collect::<Vec<_>>()
                    }),
                })
            );
        }
        ChatAction::Message {
            kind,
            model,
            prompt: path,
        } => {
            let text = std::fs::read_to_string(path).map_err(|_| "cannot read prompt file")?;
            if text.trim().is_empty() || text.len() > 32000 {
                return Err("prompt must contain 1..32000 bytes");
            }
            let id = uuid::Uuid::new_v4().to_string();
            eprintln!("{}", json!({"intentMessageId":id,"chat":chat}));
            let action = pending_action(&id, &text, kind, &model)?;
            let mut subscription = client.attach_subscription(chat).await;
            let handle = client
                .dispatch(chat.into(), action)
                .await
                .map_err(|_| "dispatch failed; reconcile before retry")?;
            let echoed = timeout(Duration::from_secs(20), async {
                while let Some(event) = subscription.recv().await {
                    if let ahp::SubscriptionEvent::Action(env) = event {
                        let value =
                            serde_json::to_value(&env).map_err(|_| "invalid acknowledgment")?;
                        if matches_ack(&value, chat, &id, handle.client_seq) {
                            if !value["rejectionReason"].is_null() {
                                return Err("host rejected message");
                            }
                            return Ok(value);
                        }
                    }
                }
                Err("channel closed; reconcile before retry")
            })
            .await
            .map_err(|_| "acknowledgment timeout; reconcile before retry")??;
            println!(
                "{}",
                json!({"accepted":true,"messageId":id,"clientSeq":handle.client_seq,"serverSeq":echoed["serverSeq"],"hostKind":echoed["action"]["kind"],"chat":chat})
            );
        }
    }
    client.shutdown().await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(result) = deployment::entry(&args).await {
        match result {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
    }
    let call = match targets::invocation(args) {
        Ok(Some(call)) => call,
        Ok(None) => return,
        Err(UsageError::Arguments(error)) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
        Err(UsageError::Chat) => {
            eprintln!("{USAGE}");
            std::process::exit(1);
        }
        Err(UsageError::Assignment) => assignment_error(USAGE),
    };
    match call {
        Invocation::Capabilities => println!("{}", capabilities::describe()),
        Invocation::Admission { command, control } => {
            match action::coordinate(command, &control).await {
                Ok(value) => println!("{value}"),
                Err(error) => assignment_error(&error),
            }
        }
        Invocation::SavedChat {
            config,
            receipt,
            args,
        } => {
            if let Err(error) = assignment::run_saved_chat(&config, &receipt, &args).await {
                assignment_error(error);
            }
        }
        Invocation::Migration { command, plan } => {
            match assignment::migration::run(command, &plan).await {
                Ok(value) => println!("{value}"),
                Err(error) => assignment_error(error),
            }
        }
        Invocation::Action {
            command,
            store,
            request,
        } => match action::run(command, &store, &request).await {
            Ok(value) => println!("{value}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        },
        Invocation::Help(topic) => print_help(topic),
        Invocation::SavedResult { receipt } => match assignment::saved_result(&receipt) {
            Ok(result) => println!("{result}"),
            Err(error) => assignment_error(error),
        },
        Invocation::Claude(call) => {
            run_provider(include_bytes!("../providers/claude/runner.mjs"), call)
        }
        Invocation::Google(call) => {
            run_provider(include_bytes!("../providers/google/runner.mjs"), call)
        }
        Invocation::Codex(call) => match codex::run(&call.args, call.model.as_deref()) {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
        Invocation::Doctor {
            config,
            target,
            json,
        } => match doctor::run(config.as_deref(), target.as_deref(), json) {
            Ok(output) => println!("{output}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
        Invocation::Version => println!("agent-delegation {}", env!("CARGO_PKG_VERSION")),
        Invocation::Assignment {
            config,
            receipt,
            command,
        } => {
            if let Err(error) = assignment::run(&config, &receipt, command).await {
                assignment_error(error);
            }
        }
        Invocation::Chat {
            editor,
            session,
            command,
        } => {
            if let Err(error) = timeout(
                Duration::from_secs(45),
                run_chat(editor, &session, command, None),
            )
            .await
            .unwrap_or(Err("operation timed out; reconcile before retry"))
            {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
}

fn print_help(topic: HelpTopic) {
    match topic {
        HelpTopic::General => println!(
            "agent-delegation --version\nagent-delegation capabilities --json\nagent-delegation [--config PATH] doctor [--target NAME] [--json]\nagent-delegation [--config PATH] targets\nagent-delegation [--config PATH] --target NAME <command> [arguments]\nagent-delegation <ahp|claude|google|codex> <command> [arguments]\nagent-delegation action <prepare|start|launch|status|wait|recover|reconcile|result> <store> <request.json>\n\n{USAGE}\nagent-delegation claude --help\nagent-delegation google --help\nagent-delegation codex --help"
        ),
        HelpTopic::Ahp => println!("{USAGE}"),
        HelpTopic::NamedAhp { assignments } => {
            println!(
                "Named AHP commands: models, chats, status, send <prompt-file>, steer <prompt-file>"
            );
            if assignments {
                println!(
                    "Assignment commands: check, reconnect, new-receipt <new-receipt>, submit <prompt-file>, watch, inspect, result"
                );
            }
        }
    }
}

fn assignment_error(message: &str) -> ! {
    eprintln!("{}", json!({"outcome":"uncertain", "diagnostic":message}));
    std::process::exit(2);
}

fn run_provider(script: &[u8], call: ProviderArgs) -> ! {
    std::process::exit(
        run_node(script, &call.args, call.model.as_deref()).unwrap_or_else(|error| {
            eprintln!("Provider runner requires Node.js 22+ on PATH: {error}");
            1
        }),
    )
}

fn run_node(script: &[u8], args: &[String], model: Option<&str>) -> std::io::Result<i32> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut node = Command::new("node");
    node.env_remove("AGENT_DELEGATION_TARGET_MODEL");
    if let Some(id) = model {
        node.env("AGENT_DELEGATION_TARGET_MODEL", id);
    }
    let mut child = node
        .args(["--input-type=module", "-"])
        .args(args)
        .stdin(Stdio::piped())
        .spawn()?;
    let sent = child.stdin.take().expect("piped stdin").write_all(script);
    let status = child.wait()?;
    sent?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHAT: &str = "ahp-chat:/a";
    const SESSION: &str = "ahp-session:/s";

    #[test]
    fn inventory_failures_report_only_command_and_bounded_json_category() {
        assert!(parse_editor_inventory(b"[]", InventoryKind::Sessions).is_ok());
        assert!(parse_editor_inventory(b"{\"endpoints\":[]}", InventoryKind::Endpoints).is_ok());
        for (bytes, kind, expected) in [
            (
                &b" \n"[..],
                InventoryKind::Sessions,
                "invalid editor session inventory: empty stdout",
            ),
            (
                &b"[{\"token\":\"fixture-secret"[..],
                InventoryKind::Sessions,
                "invalid editor session inventory: incomplete JSON on stdout",
            ),
            (
                &b"private fixture-secret warning\n{}"[..],
                InventoryKind::Endpoints,
                "invalid editor endpoint inventory: malformed JSON on stdout",
            ),
        ] {
            let error = parse_editor_inventory(bytes, kind).unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.contains("fixture-secret"));
        }
    }

    #[test]
    fn endpoint_requires_one_editor_for_selected_pid() {
        let editor = json!({"pid":12, "type":"editor"});
        let endpoints = json!({"endpoints":[{"pid":5,"type":"editor"}, {"pid":12,"type":"standalone"}, editor]});
        assert_eq!(editor_endpoint(&endpoints, 12).unwrap(), &editor);
        assert!(editor_endpoint(&endpoints, 42).is_err());
        assert!(editor_endpoint(&json!({"endpoints":[editor, editor]}), 12).is_err());
    }
    #[test]
    fn host_echo_uses_nested_origin_sequence() {
        let mut value = json!({"channel":CHAT,"action":{"type":"chat/pendingMessageSet","id":"one"},"origin":{"clientSeq":7},"serverSeq":1});
        assert!(matches_ack(&value, CHAT, "one", 7));
        assert!(!matches_ack(&value, CHAT, "two", 7));
        assert!(!matches_ack(&value, CHAT, "one", 8));
        value["channel"] = json!("other");
        assert!(!matches_ack(&value, CHAT, "one", 7));
        value["channel"] = json!(CHAT);
        value["origin"] = Value::Null;
        value["clientSeq"] = json!(7);
        assert!(!matches_ack(&value, CHAT, "one", 7));
    }
    #[test]
    fn host_discovery_uses_the_exact_existing_session() {
        let data = json!([{"host":{"pid":12},"sessions":[{"resource":"other"}]},{"host":{"pid":34},"sessions":[{"resource":SESSION}]}]);
        assert_eq!(session_host(&data, SESSION), Ok(34));
        assert!(session_host(&json!([]), SESSION).is_err());
        assert!(session_host(&json!([{"host":{"pid":1},"sessions":[{"resource":SESSION}]},{"host":{"pid":2},"sessions":[{"resource":SESSION}]}]), SESSION).is_err());
    }
    #[test]
    fn pending_message_preserves_text_and_selected_model() {
        let text = " first  line\n\nsecond\tline\r\n";
        let value = serde_json::to_value(
            pending_action("test-id", text, PendingMessageKind::Queued, "test-model").unwrap(),
        )
        .unwrap();
        assert_eq!(value["message"]["text"], text);
        assert_eq!(value["message"]["model"]["id"], "test-model");
        assert_eq!(value["kind"], "queued");
        let steering = serde_json::to_value(
            pending_action("steer-id", text, PendingMessageKind::Steering, "test-model").unwrap(),
        )
        .unwrap();
        assert_eq!(steering["kind"], "steering");
    }
}
