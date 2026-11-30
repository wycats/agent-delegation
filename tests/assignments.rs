#![cfg(unix)]

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixListener,
    process::Command,
    sync::oneshot,
    time::{Duration, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

const SESSION: &str = "ahp-session:/fixture";
const CHAT: &str = "ahp-chat:/fixture";
const MODEL: &str = "vscode-vercel/google/gemini-4-neon";
const PROMPT: &str = "  first line\n\nsecond line\n";

struct Fixture {
    _temp: TempDir,
    dir: PathBuf,
    listener: UnixListener,
    plugin_uri: String,
    named: bool,
    advertises_reasoning: bool,
    fault: Option<ObserverFault>,
}

#[derive(Clone, Copy)]
enum ObserverFault {
    Workspace,
    ChatWorkspace,
    Provider,
    Chat,
    Model,
    Reasoning,
    Context,
    ReportedModel,
}

fn write(path: impl AsRef<Path>, value: &Value) {
    fs::write(path, value.to_string()).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let socket = dir.join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let cli = dir.join("test editor");
        fs::write(
            &cli,
            r#"#!/bin/sh
test -z "${VSCODE_IPC_HOOK_CLI+x}" || exit 1
case "$*" in
  "agent ps --all --json --user-data-dir $FIXTURE") exec /bin/cat "$FIXTURE/hosts" ;;
  "agent endpoints --user-data-dir $FIXTURE") exec /bin/cat "$FIXTURE/endpoints" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        write(
            dir.join("hosts"),
            &json!([{"host":{"pid":12},"sessions":[{"resource":SESSION}]}]),
        );
        write(
            dir.join("endpoints"),
            &json!({"endpoints":[{"type":"editor","pid":12,"instanceId":"editor","connectionToken":"fixture-only","endpoint":{"type":"socket","path":socket}}]}),
        );
        let plugin = dir.join("plugin");
        fs::create_dir(&plugin).unwrap();
        fs::write(plugin.join("SKILL.md"), "skill").unwrap();
        let plugin_uri = Url::from_file_path(&plugin).unwrap().to_string();
        let target = json!({"cli":cli,"profile":dir,"instanceId":"editor","workspace":dir,"pluginRoot":plugin,"provider":"example","maxContextWindow":1_000_000,"model":{"id":MODEL,"thinkingLevel":"high"}});
        let mut config = target.clone();
        config["requiredSkills"] = json!(["review"]);
        config["pluginRevision"] = json!("fixture");
        config["waitMs"] = json!(10);
        write(dir.join("config"), &config);
        write(
            dir.join("receipt"),
            &json!({"clientId":"saved-client","session":SESSION,"chat":CHAT,"clientSeq":8,"serverSeq":9,"target":target,"privateExtras":"preserved"}),
        );
        fs::write(dir.join("prompt"), PROMPT).unwrap();
        Self {
            _temp: temp,
            dir,
            listener,
            plugin_uri,
            named: false,
            advertises_reasoning: true,
            fault: None,
        }
    }

    fn named() -> Self {
        let mut fixture = Self::new();
        let agy = fixture.dir.join("agy");
        fs::write(
            &agy,
            "#!/bin/sh\necho called >> \"$FIXTURE/agy-calls\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(agy, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(fixture.dir.join("targets.toml"), "[targets.work-neon]\nbackend = 'ahp'\nassignment = { config = 'config', receipt = 'receipt' }\n").unwrap();
        fixture.named = true;
        fixture
    }

    fn receipt(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.join("receipt")).unwrap()).unwrap()
    }

    fn command(&self, mode: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-delegation"));
        if self.named {
            cmd.arg("--config")
                .arg(self.dir.join("targets.toml"))
                .args(["--target", "work-neon", mode]);
        } else {
            cmd.args(["ahp", mode])
                .arg(self.dir.join("config"))
                .arg(self.dir.join("receipt"));
        }
        cmd.env("FIXTURE", &self.dir)
            .env("PATH", &self.dir)
            .env("VSCODE_IPC_HOOK_CLI", "wrong-editor")
            .kill_on_drop(true);
        if mode == "submit" {
            cmd.arg(self.dir.join("prompt"));
        }
        if mode == "new-receipt" {
            cmd.arg(self.dir.join("next-receipt"));
        }
        cmd
    }

    async fn host(
        &self,
        mode: &str,
        end: End,
        previous: Option<&str>,
        waiting: oneshot::Receiver<Value>,
    ) {
        let mut waiting = Some(waiting);
        let (socket, _) = self.listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let workspace = Url::from_file_path(&self.dir).unwrap();
        let mut registered = false;
        let mut registered_nonce = Value::Null;
        let mut started = previous.map(str::to_owned);
        let mut completed = matches!(end, End::AlreadyDone);
        let mut read_skill = false;
        let mut saw_submit = false;
        let (outcome, action_type) = match end {
            End::Cancelled => ("cancelled", "chat/turnCancelled"),
            End::Error => ("error", "chat/error"),
            _ => ("complete", "chat/turnComplete"),
        };
        while let Some(Ok(msg)) = ws.next().await {
            let Ok(body) = msg.to_text() else {
                continue;
            };
            let Ok(m) = serde_json::from_str::<Value>(body) else {
                continue;
            };
            let p = &m["params"];
            let response = match m["method"].as_str() {
                Some("reconnect") => {
                    assert!(
                        !matches!(mode, "check" | "reconnect" | "new-receipt"),
                        "fresh observers must not resume the saved client"
                    );
                    assert_eq!(p["clientId"], "saved-client");
                    assert_eq!(p["subscriptions"], json!([SESSION, CHAT]));
                    if let End::ReplayRejection(seq) = end {
                        let receipt = self.receipt();
                        let echo = rejected_start(&receipt["attempt"]["turnId"], &json!(seq));
                        ws.send(Message::text(json!({"jsonrpc":"2.0","id":m["id"],"result":{"type":"replay","actions":[echo],"missing":[]}}).to_string())).await.unwrap();
                        continue;
                    }
                    if mode == "inspect" {
                        let request = json!({"jsonrpc":"2.0","id":89,"method":"resourceRead","params":{"uri":format!("{}/SKILL.md", self.plugin_uri)}});
                        ws.send(Message::text(request.to_string())).await.unwrap();
                        let reply = ws.next().await.unwrap().unwrap();
                        let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
                        assert_eq!(reply["id"], 89);
                        assert_eq!(
                            reply["result"],
                            json!({"data": "c2tpbGw=", "encoding":"base64"})
                        );
                    }
                    ws.send(Message::text(json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32008,"message":"expired"}}).to_string())).await.unwrap();
                    continue;
                }
                Some("initialize") => {
                    assert_eq!(p["protocolVersions"], json!(["1.1.0"]));
                    assert_eq!(
                        p["clientId"] == "saved-client",
                        !matches!(mode, "check" | "reconnect" | "new-receipt")
                    );
                    json!({"protocolVersion":"1.1.0","serverSeq":9})
                }
                Some("subscribe") => {
                    let channel = p["channel"].as_str().unwrap();
                    let mut state = match channel {
                        "ahp-root://" => {
                            let id = if matches!(end, End::WrongModel) {
                                "a-different-model"
                            } else {
                                MODEL
                            };
                            let mut model =
                                json!({"id":id,"provider":"example","maxContextWindow":1_000_000});
                            if self.advertises_reasoning {
                                model["configSchema"] =
                                    json!({"properties":{"thinkingLevel":{"enum":["high"]}}});
                            }
                            json!({"agents":[{"provider":"example","models":[model]}]})
                        }
                        SESSION => {
                            let skills = if matches!(end, End::MissingSkill) {
                                json!([])
                            } else {
                                json!([{"type":"skill","name":"review"}])
                            };
                            json!({"provider":"example","chats":[{"resource":CHAT}],"workingDirectories":[workspace.as_str()],"customizations":
                                if registered {json!([{"id":self.plugin_uri,"uri":self.plugin_uri,"type":"plugin","clientId":"saved-client","nonce":registered_nonce,"load":{"kind":"loaded"},"children":skills}])}else{json!([])}})
                        }
                        CHAT => {
                            let active = if completed {
                                Value::Null
                            } else {
                                started
                                    .as_ref()
                                    .map(|id| json!({"id":id}))
                                    .unwrap_or_default()
                            };
                            let turns = if !completed || matches!(end, End::Mismatch) {
                                json!([])
                            } else if matches!(end, End::NoWrittenReply) {
                                json!([
                                    {"id":started,"state":outcome,"responseParts":[
                                        {"kind":"toolCall","content":"tool output"},
                                        {"kind":"reasoning","content":"reasoning"},
                                        {"kind":"markdown","content":" \n\t"}
                                    ]},
                                    {"id":"follow-up","state":"complete","responseParts":[{"kind":"markdown","content":"later verdict"}]}
                                ])
                            } else {
                                json!([{"id":started,"state":outcome,"responseParts":[{"kind":"markdown","content":"fixture answer"}]}])
                            };
                            json!({"status":1,"workingDirectories":[workspace.as_str()],"activeTurn":active,"turns":turns})
                        }
                        _ => panic!("unexpected channel"),
                    };
                    match (self.fault, channel) {
                        (Some(ObserverFault::Workspace), SESSION)
                        | (Some(ObserverFault::ChatWorkspace), CHAT) => {
                            state["workingDirectories"] =
                                json!([Url::from_file_path(self.dir.parent().unwrap())
                                    .unwrap()
                                    .as_str()]);
                        }
                        (Some(ObserverFault::Provider), SESSION) => {
                            state["provider"] = json!("different-provider")
                        }
                        (Some(ObserverFault::Chat), SESSION) => {
                            state["chats"] = json!([{"resource":"ahp-chat:/other"}])
                        }
                        (Some(ObserverFault::Model), "ahp-root://") => {
                            state["agents"][0]["models"][0]["id"] = json!("other-model")
                        }
                        (Some(ObserverFault::Reasoning), "ahp-root://") => {
                            state["agents"][0]["models"][0]["configSchema"]["properties"]["thinkingLevel"]
                                ["enum"] = json!(["low"])
                        }
                        (Some(ObserverFault::Context), "ahp-root://") => {
                            state["agents"][0]["models"][0]["maxContextWindow"] = json!(99)
                        }
                        (Some(ObserverFault::ReportedModel), CHAT) => {
                            state["activeTurn"] =
                                json!({"id":"existing","message":{"model":{"id":"other-model"}}})
                        }
                        _ => {}
                    }
                    json!({"snapshot":{"resource":channel,"state":state}})
                }
                Some("dispatchAction") => {
                    let action = &p["action"];
                    match action["type"].as_str().unwrap() {
                        "session/activeClientSet" => {
                            assert_eq!(p["channel"], SESSION);
                            assert_eq!(
                                action["activeClient"]["customizations"][0]["uri"],
                                self.plugin_uri
                            );
                            registered = true;
                            registered_nonce =
                                action["activeClient"]["customizations"][0]["nonce"].clone();
                            assert_eq!(registered_nonce, "fixture:saved-client:resource-base64-v1");
                            if mode == "watch" && previous.is_some() {
                                ws.send(Message::text(json!({"jsonrpc":"2.0","method":"resourceRead","id":88,"params":{"uri":format!("{}/SKILL.md",self.plugin_uri)}}).to_string())).await.unwrap();
                            }
                        }
                        "chat/turnStarted" => {
                            assert!(registered && mode == "submit" && !saw_submit);
                            assert_eq!(p["channel"], CHAT);
                            let model = if self.advertises_reasoning {
                                json!({"id":MODEL,"config":{"thinkingLevel":"high"}})
                            } else {
                                json!({"id":MODEL})
                            };
                            assert_eq!(action["message"]["model"], model);
                            assert_eq!(action["message"]["text"], PROMPT);
                            started = Some(action["turnId"].as_str().unwrap().into());
                            saw_submit = true;
                            assert_eq!(self.receipt()["attempt"]["turnId"], action["turnId"]);
                            assert_eq!(self.receipt()["attempt"]["outcome"], "uncertain");
                            assert_eq!(self.receipt()["clientSeq"], p["clientSeq"]);
                            assert_eq!(self.receipt()["attempt"]["clientSeq"], p["clientSeq"]);
                            if matches!(end, End::Disconnect) {
                                break;
                            }
                            if matches!(end, End::Reject | End::UnrelatedRejections) {
                                let echo = rejected_start(&action["turnId"], &p["clientSeq"]);
                                let echoes = if matches!(end, End::Reject) {
                                    vec![echo]
                                } else {
                                    unrelated_rejections(&echo)
                                };
                                for (seq, mut echo) in (20..).zip(echoes) {
                                    echo["serverSeq"] = json!(seq);
                                    ws.send(Message::text(
                                        json!({"jsonrpc":"2.0","method":"action","params":echo})
                                            .to_string(),
                                    ))
                                    .await
                                    .unwrap();
                                }
                                break;
                            }
                            assert_eq!(waiting.take().unwrap().await.unwrap(), action["turnId"]);
                            ws.send(Message::text(json!({"jsonrpc":"2.0","method":"resourceRead","id":88,"params":{"uri":format!("{}/SKILL.md",self.plugin_uri)}}).to_string())).await.unwrap();
                        }
                        _ => panic!("unexpected action"),
                    }
                    continue;
                }
                None if m["id"] == 88 => {
                    assert_eq!(m["result"], json!({"data":"c2tpbGw=","encoding":"base64"}));
                    read_skill = true;
                    for (seq, (channel, turn)) in (20..).zip([
                        ("ahp-chat:/unrelated", started.as_deref().unwrap()),
                        (CHAT, "unrelated-turn"),
                        (CHAT, started.as_deref().unwrap()),
                    ]) {
                        ws.send(Message::text(json!({"jsonrpc":"2.0","method":"action","params":{"channel":channel,"serverSeq":seq,"action":{"type":action_type,"turnId":turn}}}).to_string())).await.unwrap();
                    }
                    completed = true;
                    continue;
                }
                _ => panic!("unexpected fixture message"),
            };
            ws.send(Message::text(
                json!({"jsonrpc":"2.0","id":m["id"],"result":response}).to_string(),
            ))
            .await
            .unwrap();
            if matches!(end, End::MissingSkill)
                && registered
                && m["method"] == "subscribe"
                && p["channel"] == SESSION
            {
                // Host drops out after confirming that this client's plugin lacks the required skill.
                tokio::time::sleep(Duration::from_millis(30)).await;
                break;
            }
        }
        if matches!(end, End::Complete | End::Mismatch) {
            assert!(read_skill);
        }
        if matches!(end, End::AlreadyDone | End::WrongModel | End::Check) {
            assert!(!registered);
        }
    }

    async fn invoke(&self, mode: &str, end: End, previous: Option<&str>) -> (i32, Vec<Value>) {
        let mut child = self
            .command(mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let (tx, rx) = oneshot::channel();
        let collect = async {
            let mut waiting = Some(tx);
            let mut records = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                let record: Value = serde_json::from_str(&line).unwrap();
                if record["outcome"] == "waiting" {
                    waiting.take().unwrap().send(record["turnId"].clone()).ok();
                }
                records.push(record);
            }
            (child.wait().await.unwrap().code().unwrap(), records)
        };
        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(collect, self.host(mode, end, previous, rx))
        })
        .await
        .unwrap();
        result
    }
}

fn rejected_start(turn: &Value, seq: &Value) -> Value {
    json!({
        "channel":CHAT, "serverSeq":20, "rejectionReason":"fixture rejection",
        "action":{"type":"chat/turnStarted","turnId":turn},
        "origin":{"clientId":"saved-client","clientSeq":seq}
    })
}

fn unrelated_rejections(start: &Value) -> Vec<Value> {
    [
        ("/channel", json!(SESSION)),
        ("/action/turnId", json!("another turn")),
        ("/action/type", json!("chat/turnComplete")),
        ("/origin/clientId", json!("another client")),
        ("/origin/clientSeq", json!(99)),
        ("/origin", Value::Null),
        ("/rejectionReason", json!(false)),
    ]
    .into_iter()
    .map(|(path, value)| {
        let mut other = start.clone();
        *other.pointer_mut(path).unwrap() = value;
        other
    })
    .collect()
}

#[derive(Clone, Copy)]
enum End {
    Complete,
    NoWrittenReply,
    Disconnect,
    Mismatch,
    AlreadyDone,
    WrongModel,
    Check,
    MissingSkill,
    Cancelled,
    Error,
    Reject,
    ReplayRejection(u64),
    UnrelatedRejections,
}

#[tokio::test]
async fn named_neon_assignment_serves_skills_after_waiting_and_saves_the_result_without_agy() {
    let f = Fixture::named();
    let (code, records) = f.invoke("submit", End::Complete, None).await;
    assert_eq!(code, 0);
    assert!(records.iter().any(|r| r["outcome"] == "waiting"));
    let last = records.last().unwrap();
    assert_eq!(last["outcome"], "complete");
    assert_eq!(last["hasWrittenReply"], true);
    let state: Value =
        serde_json::from_slice(&fs::read(last["transcript"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(state["turns"][0]["id"], last["turnId"]);
    assert_eq!(
        state["turns"][0]["responseParts"][0]["content"],
        "fixture answer"
    );
    assert_eq!(f.receipt()["privateExtras"], "preserved");
    assert_eq!(
        fs::metadata(last["transcript"].as_str().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!f.dir.join("receipt.lock").exists());
    assert!(!f.dir.join("agy-calls").exists());
}

#[tokio::test]
async fn inspect_keeps_the_original_terminal_snapshot_and_outcome() {
    let f = Fixture::named();
    let (code, records) = f.invoke("submit", End::NoWrittenReply, None).await;
    assert_eq!(code, 0);
    let result = records.last().unwrap();
    assert_eq!(result["outcome"], "complete");
    assert_eq!(result["hasWrittenReply"], false);
    let original_path = result["transcript"].as_str().unwrap();
    let original = fs::read(original_path).unwrap();
    let attempt = f.receipt()["attempt"].clone();
    let turn = attempt["turnId"].as_str().unwrap();
    assert_eq!(result["turnId"], turn);
    for reported_id in [turn, "replacement-id"] {
        let (code, records) = f
            .invoke("inspect", End::AlreadyDone, Some(reported_id))
            .await;
        assert_eq!(code, 0);
        let inspection = records.last().unwrap();
        let path = inspection["transcript"].as_str().unwrap();
        assert_ne!(path, original_path);
        let current: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(current["turns"][0]["id"], reported_id);
        assert_eq!(
            current["turns"][0]["responseParts"][0]["content"],
            "fixture answer"
        );
        assert_eq!(fs::read(original_path).unwrap(), original);
        assert_eq!(inspection["attempt"], attempt);
        assert_eq!(f.receipt()["attempt"], attempt);
    }
}

#[tokio::test]
async fn inspect_reconciles_an_uncertain_outcome_but_keeps_a_settled_one() {
    let f = Fixture::new();
    assert_eq!(f.invoke("submit", End::Disconnect, None).await.0, 2);
    let turn = f.receipt()["attempt"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        f.invoke("inspect", End::AlreadyDone, Some(&turn)).await.0,
        0
    );
    assert_eq!(f.receipt()["attempt"]["outcome"], "complete");

    assert_eq!(f.invoke("submit", End::Cancelled, None).await.0, 0);
    let cancelled = f.receipt()["attempt"].clone();
    let turn = cancelled["turnId"].as_str().unwrap();
    let (code, records) = f.invoke("inspect", End::AlreadyDone, Some(turn)).await;
    assert_eq!(code, 0);
    assert_eq!(records.last().unwrap()["attempt"]["outcome"], "cancelled");
    assert_eq!(f.receipt()["attempt"], cancelled);
}

#[tokio::test]
async fn watch_recovers_the_recorded_turn_after_disconnect_without_another_submit() {
    let f = Fixture::new();
    assert_eq!(f.invoke("submit", End::Disconnect, None).await.0, 2);
    let receipt = f.receipt();
    let turn = receipt["attempt"]["turnId"].as_str().unwrap();
    assert_eq!(receipt["attempt"]["outcome"], "uncertain");
    let (code, records) = f.invoke("watch", End::Complete, Some(turn)).await;
    assert_eq!(code, 0);
    assert_eq!(records.last().unwrap()["turnId"], turn);
    assert_eq!(f.invoke("watch", End::AlreadyDone, Some(turn)).await.0, 0);
}

#[tokio::test]
async fn rejected_start_is_durable_and_allows_a_deliberate_new_submission() {
    let f = Fixture::named();
    let (code, records) = f.invoke("submit", End::Reject, None).await;
    let rejected = records.last().unwrap();
    assert_eq!(code, 0);
    assert_eq!(rejected["outcome"], "rejected");
    let attempt = &f.receipt()["attempt"];
    assert_eq!(attempt["outcome"], "rejected");
    assert_eq!(attempt["turnId"], rejected["turnId"]);
    assert!(!f.dir.join("receipt.chat.json").exists());

    let watch = timeout(Duration::from_secs(3), f.command("watch").output())
        .await
        .unwrap()
        .unwrap();
    assert!(watch.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&watch.stdout).unwrap(),
        *rejected
    );

    let (code, records) = f.invoke("submit", End::Complete, None).await;
    assert_eq!(code, 0);
    let next = records.last().unwrap();
    assert_eq!(next["outcome"], "complete");
    assert_ne!(next["turnId"], rejected["turnId"]);
    assert_eq!(f.receipt()["attempt"]["turnId"], next["turnId"]);
}

#[tokio::test]
async fn missing_or_unrelated_echoes_leave_the_attempt_uncertain_and_block_resubmission() {
    for end in [End::Disconnect, End::UnrelatedRejections] {
        let f = Fixture::new();
        assert_eq!(f.invoke("submit", end, None).await.0, 2);
        let attempt = f.receipt()["attempt"].clone();
        assert_eq!(attempt["outcome"], "uncertain");
        assert_eq!(f.invoke("watch", End::Check, None).await.0, 2);
        assert_eq!(f.invoke("submit", End::Check, None).await.0, 2);
        assert_eq!(f.receipt()["attempt"], attempt);
    }
}

#[tokio::test]
async fn reconnect_reconciles_a_replayed_rejection_only_with_the_recorded_start_sequence() {
    for legacy in [false, true] {
        let f = Fixture::new();
        assert_eq!(f.invoke("submit", End::Disconnect, None).await.0, 2);
        let mut receipt = f.receipt();
        let start_seq = receipt["attempt"]["clientSeq"].as_u64().unwrap();
        // A later plugin registration can advance the same client's sequence.
        receipt["clientSeq"] = json!(start_seq + 1);
        if legacy {
            receipt["attempt"]
                .as_object_mut()
                .unwrap()
                .remove("clientSeq");
        }
        write(f.dir.join("receipt"), &receipt);
        let (code, records) = f
            .invoke("watch", End::ReplayRejection(start_seq), None)
            .await;
        if legacy {
            assert_eq!(code, 2);
            assert_eq!(f.receipt()["attempt"]["outcome"], "uncertain");
        } else {
            assert_eq!(code, 0);
            let last = records.last().unwrap();
            assert_eq!(last["outcome"], "rejected");
            assert_eq!(last["turnId"], receipt["attempt"]["turnId"]);
            assert_eq!(f.receipt()["attempt"]["outcome"], "rejected");
        }
    }
}

#[tokio::test]
async fn terminal_notification_needs_a_matching_saved_turn() {
    let f = Fixture::new();
    assert_eq!(f.invoke("submit", End::Mismatch, None).await.0, 2);
    assert_eq!(f.receipt()["attempt"]["outcome"], "uncertain");
}

#[tokio::test]
async fn other_operators_lock_is_respected() {
    let f = Fixture::new();
    fs::write(f.dir.join("receipt.lock"), "existing").unwrap();
    let before = f.receipt();
    assert_eq!(
        f.command("submit").output().await.unwrap().status.code(),
        Some(2)
    );
    assert_eq!(f.receipt(), before);
    assert_eq!(
        fs::read_to_string(f.dir.join("receipt.lock")).unwrap(),
        "existing"
    );
}

#[tokio::test]
async fn missing_model_stops_before_plugin_registration_and_dispatch() {
    let f = Fixture::new();
    assert_eq!(f.invoke("submit", End::WrongModel, None).await.0, 2);
    assert!(f.receipt()["attempt"].is_null());
}

#[tokio::test]
async fn model_without_reasoning_support_accepts_only_an_unspecified_level() {
    let mut f = Fixture::new();
    f.advertises_reasoning = false;
    assert_eq!(f.invoke("submit", End::Check, None).await.0, 2);
    assert!(f.receipt()["attempt"].is_null());

    let mut receipt = f.receipt();
    let config_path = f.dir.join("config");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    for model in [&mut config["model"], &mut receipt["target"]["model"]] {
        model.as_object_mut().unwrap().remove("thinkingLevel");
    }
    write(config_path, &config);
    write(f.dir.join("receipt"), &receipt);
    assert_eq!(f.invoke("check", End::Check, None).await.0, 0);
    let (code, records) = f.invoke("submit", End::Complete, None).await;
    assert_eq!(code, 0);
    assert_eq!(records.last().unwrap()["outcome"], "complete");
}

#[tokio::test]
async fn check_uses_a_fresh_client_and_leaves_private_records_untouched() {
    let f = Fixture::new();
    let before = fs::read(f.dir.join("receipt")).unwrap();
    let (code, records) = f.invoke("check", End::Check, None).await;
    assert_eq!(code, 0);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["turnActive"], false);
    assert_eq!(fs::read(f.dir.join("receipt")).unwrap(), before);
    assert!(!f.dir.join("receipt.chat.json").exists());
    assert!(!f.dir.join("receipt.status.json").exists());
}

#[tokio::test]
async fn unavailable_skills_never_start_the_turn() {
    let f = Fixture::new();
    assert_eq!(f.invoke("submit", End::MissingSkill, None).await.0, 2);
    assert!(f.receipt()["attempt"].is_null());
}

#[tokio::test]
async fn unsuccessful_terminal_results_keep_the_hosts_outcome() {
    for (end, outcome) in [(End::Cancelled, "cancelled"), (End::Error, "error")] {
        let f = Fixture::new();
        let (code, records) = f.invoke("submit", end, None).await;
        assert_eq!(code, 0);
        assert_eq!(records.last().unwrap()["outcome"], outcome);
        assert_eq!(f.receipt()["attempt"]["outcome"], outcome);
    }
}

#[tokio::test]
async fn named_target_uses_one_receipt_from_preflight_through_recovery() {
    let f = Fixture::named();
    let receipt = f.receipt();
    assert_eq!(f.invoke("check", End::Check, None).await.0, 0);
    assert_eq!(f.receipt(), receipt);
    assert_eq!(f.invoke("submit", End::Disconnect, None).await.0, 2);
    let turn = f.receipt()["attempt"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (code, inspected) = f.invoke("inspect", End::Check, Some(&turn)).await;
    assert_eq!(code, 0);
    assert_eq!(inspected.last().unwrap()["activeTurnId"], turn);
    let (code, watched) = f.invoke("watch", End::Complete, Some(&turn)).await;
    assert_eq!(code, 0);
    assert_eq!(watched.last().unwrap()["turnId"], turn);
    assert_eq!(f.receipt()["attempt"]["outcome"], "complete");
    assert_eq!(f.receipt()["privateExtras"], "preserved");
}

impl Fixture {
    fn restart(&self, instance: &str) {
        let path = self.dir.join("endpoints");
        let mut endpoints: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        endpoints["endpoints"][0]["instanceId"] = json!(instance);
        write(path, &endpoints);
    }
    fn connection(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.join("receipt.connection.json")).unwrap())
            .unwrap()
    }
    fn seed_preserved_outputs(&self) {
        for file in [
            "receipt.status.json",
            "receipt.chat.json",
            "receipt.inspect.json",
        ] {
            fs::write(self.dir.join(file), format!("  private original {file}\n")).unwrap();
        }
        fs::create_dir(self.dir.join("results")).unwrap();
        fs::write(
            self.dir.join("results/exact-turn.json"),
            b" private original archived result\n",
        )
        .unwrap();
    }
    fn preserved_bytes(&self) -> Vec<Vec<u8>> {
        [
            "config",
            "receipt",
            "receipt.status.json",
            "receipt.chat.json",
            "receipt.inspect.json",
            "results/exact-turn.json",
        ]
        .into_iter()
        .map(|file| fs::read(self.dir.join(file)).unwrap())
        .collect()
    }
    async fn no_connection(&self, mode: &str) -> std::process::Output {
        timeout(Duration::from_secs(10), self.command(mode).output())
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn new_receipt_preserves_an_unresolved_predecessor_without_remote_mutation() {
    let f = Fixture::named();
    f.seed_preserved_outputs();
    let mut prior = f.receipt();
    prior["attempt"] =
        json!({"turnId":"missing-old-turn","outcome":"uncertain","promptSha256":"old-prompt"});
    write(f.dir.join("receipt"), &prior);
    let before = f.preserved_bytes();
    f.restart("restarted-editor");
    let (code, records) = f.invoke("new-receipt", End::Check, None).await;
    assert_eq!(code, 0);
    assert_eq!(records[0]["promptSent"], false);
    assert_eq!(records[0]["previousOutcomeChanged"], false);
    assert_eq!(f.preserved_bytes(), before);
    assert!(!f.dir.join("receipt.connection.json").exists());
    let next: Value =
        serde_json::from_slice(&fs::read(f.dir.join("next-receipt")).unwrap()).unwrap();
    assert_eq!(next["target"], prior["target"]);
    assert_eq!(next["session"], prior["session"]);
    assert_eq!(next["chat"], prior["chat"]);
    assert_ne!(next["clientId"], prior["clientId"]);
    assert!(next["attempt"].is_null());
    assert_eq!(next["previousAssignment"]["attempt"], prior["attempt"]);
    assert_eq!(
        next["previousAssignment"]["receipt"],
        json!(f.dir.join("receipt"))
    );
    assert_eq!(
        next["previousAssignment"]["receiptSha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    let binding: Value =
        serde_json::from_slice(&fs::read(f.dir.join("next-receipt.connection.json")).unwrap())
            .unwrap();
    assert_eq!(binding["instanceId"], "restarted-editor");
    assert_eq!(
        fs::metadata(f.dir.join("next-receipt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let next_before = fs::read(f.dir.join("next-receipt")).unwrap();
    assert_eq!(f.no_connection("new-receipt").await.status.code(), Some(2));
    assert_eq!(fs::read(f.dir.join("next-receipt")).unwrap(), next_before);
    assert_eq!(f.preserved_bytes(), before);
}

#[tokio::test]
async fn new_receipt_refuses_active_or_mismatched_chats_and_a_live_prior_operator() {
    for fault in [
        None,
        Some(ObserverFault::Provider),
        Some(ObserverFault::Model),
    ] {
        let mut f = Fixture::new();
        f.seed_preserved_outputs();
        f.fault = fault;
        let before = f.preserved_bytes();
        let active = fault.is_none().then_some("active-old-turn");
        assert_eq!(f.invoke("new-receipt", End::Check, active).await.0, 2);
        assert!(!f.dir.join("next-receipt").exists());
        assert!(!f.dir.join("next-receipt.connection.json").exists());
        assert_eq!(f.preserved_bytes(), before);
    }
    let f = Fixture::new();
    fs::write(f.dir.join("receipt.lock"), "existing operator").unwrap();
    assert_eq!(f.no_connection("new-receipt").await.status.code(), Some(2));
    assert!(!f.dir.join("next-receipt").exists());
    assert_eq!(
        fs::read_to_string(f.dir.join("receipt.lock")).unwrap(),
        "existing operator"
    );
}

// Namespace rejection must happen before even discovery. A successful fake
// inventory would otherwise allow an absent predecessor sidecar to be occupied.
async fn reject_new_receipt_without_discovery(f: &Fixture, prior: &Path, destination: &Path) {
    fs::write(
        f.dir.join("test editor"),
        "#!/bin/sh\nprintf called > \"$FIXTURE/discovery-called\"\nexit 1\n",
    )
    .unwrap();
    let output = timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
            .args(["ahp", "new-receipt"])
            .arg(f.dir.join("config"))
            .arg(prior)
            .arg(destination)
            .env("FIXTURE", &f.dir)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("new receipt and predecessor must have separate receipt and sidecar paths")
    );
    assert!(output.stdout.is_empty());
    assert!(!f.dir.join("discovery-called").exists());
}

#[tokio::test]
async fn new_receipt_reserves_absent_predecessor_sidecars_even_through_parent_aliases() {
    for suffix in [
        ".connection.json",
        ".status.json",
        ".chat.json",
        ".inspect.json",
        ".lock",
    ] {
        for aliased_parent in [false, true] {
            let f = Fixture::new();
            f.seed_preserved_outputs();
            let reserved = f.dir.join(format!("receipt{suffix}"));
            if reserved.exists() {
                fs::remove_file(&reserved).unwrap();
            }
            let paths: Vec<_> = [
                "config",
                "receipt",
                "receipt.connection.json",
                "receipt.status.json",
                "receipt.chat.json",
                "receipt.inspect.json",
                "receipt.lock",
                "results/exact-turn.json",
            ]
            .into_iter()
            .map(|name| f.dir.join(name))
            .collect();
            let before: Vec<_> = paths.iter().map(|path| fs::read(path).ok()).collect();
            let destination = if aliased_parent {
                let alias = f.dir.join("parent-alias");
                std::os::unix::fs::symlink(&f.dir, &alias).unwrap();
                alias.join(reserved.file_name().unwrap())
            } else {
                reserved.clone()
            };
            reject_new_receipt_without_discovery(&f, &f.dir.join("receipt"), &destination).await;
            assert!(!reserved.exists());
            assert!(!PathBuf::from(format!("{}.connection.json", reserved.display())).exists());
            assert!(!PathBuf::from(format!("{}.lock", reserved.display())).exists());
            assert_eq!(
                paths
                    .iter()
                    .map(|path| fs::read(path).ok())
                    .collect::<Vec<_>>(),
                before
            );
        }
    }
}

#[tokio::test]
async fn new_receipt_sidecars_cannot_overlap_the_predecessor_receipt() {
    for suffix in [
        ".connection.json",
        ".status.json",
        ".chat.json",
        ".inspect.json",
        ".lock",
    ] {
        let f = Fixture::new();
        f.seed_preserved_outputs();
        let before = f.preserved_bytes();
        let prior = f.dir.join(format!("next-receipt{suffix}"));
        let prior_bytes = fs::read(f.dir.join("receipt")).unwrap();
        fs::write(&prior, &prior_bytes).unwrap();
        let alias = f.dir.join("parent-alias");
        std::os::unix::fs::symlink(&f.dir, &alias).unwrap();
        reject_new_receipt_without_discovery(&f, &prior, &alias.join("next-receipt")).await;
        assert_eq!(fs::read(&prior).unwrap(), prior_bytes);
        assert_eq!(f.preserved_bytes(), before);
        assert!(!f.dir.join("next-receipt").exists());
        assert!(!PathBuf::from(format!("{}.lock", prior.display())).exists());
    }
}

#[tokio::test]
async fn explicit_reconnect_preserves_original_files_and_check_never_rebinds_silently() {
    let f = Fixture::named();
    f.seed_preserved_outputs();
    let original = f.preserved_bytes();
    f.restart("restarted-editor");
    let failed = f.no_connection("check").await;
    assert_eq!(failed.status.code(), Some(2));
    assert!(
        String::from_utf8(failed.stderr)
            .unwrap()
            .contains("use reconnect")
    );
    assert_eq!(f.preserved_bytes(), original);
    let (code, records) = f.invoke("reconnect", End::Check, None).await;
    assert_eq!(code, 0);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["savedInstanceId"], "editor");
    assert_eq!(records[0]["previousInstanceId"], "editor");
    assert_eq!(records[0]["currentInstanceId"], "restarted-editor");
    assert_eq!(
        records[0]["preserved"],
        json!({"config":true,"receipt":true,"status":true,"transcripts":true,"results":true})
    );
    assert_eq!(f.preserved_bytes(), original);
    let connection = f.connection();
    assert_eq!(connection["session"], SESSION);
    assert_eq!(connection["chat"], CHAT);
    assert_eq!(connection["provider"], "example");
    assert_eq!(connection["targetSha256"].as_str().unwrap().len(), 64);
    assert!(!connection.to_string().contains("fixture-only"));
    assert_eq!(
        fs::metadata(f.dir.join("receipt.connection.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(f.invoke("check", End::Check, None).await.0, 0);
    assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
    assert_eq!(f.preserved_bytes(), original);
    let previous = fs::read(f.dir.join("receipt.connection.json")).unwrap();
    f.restart("restarted-again");
    assert_eq!(f.no_connection("check").await.status.code(), Some(2));
    assert_eq!(
        fs::read(f.dir.join("receipt.connection.json")).unwrap(),
        previous
    );
    let (code, records) = f.invoke("reconnect", End::Check, None).await;
    assert_eq!(code, 0);
    assert_eq!(records[0]["previousInstanceId"], "restarted-editor");
    assert_eq!(records[0]["currentInstanceId"], "restarted-again");
    assert_eq!(f.invoke("check", End::Check, None).await.0, 0);
    assert_eq!(f.preserved_bytes(), original);
    assert!(!f.dir.join("receipt.lock").exists());
}

#[tokio::test]
async fn repaired_binding_is_used_by_submit_inspect_and_watch_without_changing_target() {
    let f = Fixture::new();
    let target = f.receipt()["target"].clone();
    let config = fs::read(f.dir.join("config")).unwrap();
    let original_receipt = fs::read(f.dir.join("receipt")).unwrap();
    f.restart("new-owner-instance");
    assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
    assert_eq!(fs::read(f.dir.join("receipt")).unwrap(), original_receipt);
    let binding = fs::read(f.dir.join("receipt.connection.json")).unwrap();
    assert_eq!(f.invoke("submit", End::Disconnect, None).await.0, 2);
    assert_eq!(f.receipt()["target"], target);
    let receipt = f.receipt();
    let turn = receipt["attempt"]["turnId"].as_str().unwrap();
    assert_eq!(f.invoke("inspect", End::Check, Some(turn)).await.0, 0);
    assert_eq!(f.invoke("watch", End::Complete, Some(turn)).await.0, 0);
    assert_eq!(f.receipt()["target"], target);
    assert_eq!(fs::read(f.dir.join("config")).unwrap(), config);
    assert_eq!(
        fs::read(f.dir.join("receipt.connection.json")).unwrap(),
        binding
    );
}

#[tokio::test]
async fn failed_reconnect_verification_preserves_every_original_and_previous_binding() {
    for fault in [
        ObserverFault::Workspace,
        ObserverFault::ChatWorkspace,
        ObserverFault::Provider,
        ObserverFault::Chat,
        ObserverFault::Model,
        ObserverFault::Reasoning,
        ObserverFault::Context,
        ObserverFault::ReportedModel,
    ] {
        let mut f = Fixture::new();
        f.seed_preserved_outputs();
        let original = f.preserved_bytes();
        f.restart("first-restart");
        assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
        let sidecar = fs::read(f.dir.join("receipt.connection.json")).unwrap();
        f.restart("next-restart");
        f.fault = Some(fault);
        assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 2);
        assert_eq!(f.preserved_bytes(), original);
        assert_eq!(
            fs::read(f.dir.join("receipt.connection.json")).unwrap(),
            sidecar
        );
    }
}

#[tokio::test]
async fn sidecar_provider_binding_is_enforced_even_when_legacy_target_omits_provider() {
    let mut f = Fixture::new();
    for file in ["config", "receipt"] {
        let path = f.dir.join(file);
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let target = if file == "receipt" {
            &mut saved["target"]
        } else {
            &mut saved
        };
        target.as_object_mut().unwrap().remove("provider");
        write(path, &saved);
    }
    f.restart("new-instance");
    assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
    let sidecar = fs::read(f.dir.join("receipt.connection.json")).unwrap();
    f.fault = Some(ObserverFault::Provider);
    assert_eq!(f.invoke("check", End::Check, None).await.0, 2);
    assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 2);
    assert_eq!(
        fs::read(f.dir.join("receipt.connection.json")).unwrap(),
        sidecar
    );
}

#[tokio::test]
async fn reconnect_rejects_missing_or_ambiguous_discovery_and_respects_receipt_lock() {
    for case in 0..7 {
        let f = Fixture::new();
        f.seed_preserved_outputs();
        let original = f.preserved_bytes();
        let hosts = json!([{"host":{"pid":12},"sessions":[{"resource":SESSION}]}]);
        let endpoint: Value =
            serde_json::from_slice(&fs::read(f.dir.join("endpoints")).unwrap()).unwrap();
        match case {
            0 => write(f.dir.join("hosts"), &json!([])),
            1 => write(f.dir.join("hosts"), &json!([hosts[0], hosts[0]])),
            2 => write(f.dir.join("endpoints"), &json!({"endpoints":[]})),
            3 => write(
                f.dir.join("endpoints"),
                &json!({"endpoints":[endpoint["endpoints"][0],endpoint["endpoints"][0]]}),
            ),
            4 => f.restart(""),
            5 => fs::write(f.dir.join("receipt.lock"), b"existing owner").unwrap(),
            6 => write(
                f.dir.join("hosts"),
                &json!([{"host":{"pid":12},"sessions":[{"resource":"ahp-session:/different"}]}]),
            ),
            _ => unreachable!(),
        }
        assert_eq!(f.no_connection("reconnect").await.status.code(), Some(2));
        assert_eq!(f.preserved_bytes(), original);
        assert!(!f.dir.join("receipt.connection.json").exists());
        if case == 5 {
            assert_eq!(
                fs::read(f.dir.join("receipt.lock")).unwrap(),
                b"existing owner"
            );
        }
    }
}

#[tokio::test]
async fn malformed_or_mismatched_sidecars_are_not_used_or_repaired_implicitly() {
    for case in 0..9 {
        let f = Fixture::new();
        f.seed_preserved_outputs();
        f.restart("first-restart");
        assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
        let path = f.dir.join("receipt.connection.json");
        let mut binding = f.connection();
        match case {
            0 => binding["version"] = json!(2),
            1 => binding["instanceId"] = json!(""),
            2 => binding["provider"] = json!(""),
            3 => binding["targetSha256"] = json!("bad"),
            4 => binding["session"] = json!("ahp-session:/other"),
            5 => binding["chat"] = json!("ahp-chat:/other"),
            6 => binding["connectionToken"] = json!("must-not-be-supported"),
            7 => binding["verifiedAt"] = json!("not-a-date"),
            8 => {}
            _ => unreachable!(),
        }
        if case == 8 {
            fs::write(&path, b"{broken").unwrap();
        } else {
            write(&path, &binding);
        }
        let previous = fs::read(&path).unwrap();
        let original = f.preserved_bytes();
        for command in ["check", "reconnect", "inspect", "watch", "submit"] {
            assert_eq!(f.no_connection(command).await.status.code(), Some(2));
            assert_eq!(f.preserved_bytes(), original);
            assert_eq!(fs::read(&path).unwrap(), previous);
        }
    }
}

#[tokio::test]
async fn retained_binding_cannot_redirect_a_changed_receipt_scope() {
    for field in ["session", "chat", "target"] {
        let f = Fixture::new();
        f.restart("new-instance");
        assert_eq!(f.invoke("reconnect", End::Check, None).await.0, 0);
        let sidecar = fs::read(f.dir.join("receipt.connection.json")).unwrap();
        let mut receipt = f.receipt();
        if field == "target" {
            receipt["target"]["model"]["id"] = json!("changed-model");
            let path = f.dir.join("config");
            let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            config["model"]["id"] = json!("changed-model");
            write(path, &config);
        } else {
            receipt[field] = json!(format!("ahp-{field}:/changed"));
        }
        write(f.dir.join("receipt"), &receipt);
        let original = fs::read(f.dir.join("receipt")).unwrap();
        for command in ["check", "reconnect"] {
            assert_eq!(f.no_connection(command).await.status.code(), Some(2));
            assert_eq!(fs::read(f.dir.join("receipt")).unwrap(), original);
            assert_eq!(
                fs::read(f.dir.join("receipt.connection.json")).unwrap(),
                sidecar
            );
        }
    }
}
