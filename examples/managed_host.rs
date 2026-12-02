//! Controlled AHP peer for independently owned skill-serving assignments.
//! No editor/model access. Late reverse reads are gated by the test runner.
#[cfg(unix)]
mod fixture {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, fs, io::Write, path::PathBuf, sync::Arc};
    use tokio::{
        net::UnixListener,
        sync::Mutex,
        time::{Duration, interval, sleep},
    };
    use tokio_tungstenite::tungstenite::Message;

    struct Host {
        root: PathBuf,
        sessions: BTreeMap<String, Value>,
        seq: u64,
    }
    impl Host {
        fn log(&mut self, file: &str, event: Value) {
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join(file))
                .unwrap();
            writeln!(f, "{event}").unwrap();
            f.sync_all().unwrap();
        }
        fn record(&mut self, event: Value) {
            self.log("wire.jsonl", event);
            let temp = self.root.join("remote-state.next");
            fs::write(&temp, serde_json::to_vec(&self.sessions).unwrap()).unwrap();
            fs::rename(temp, self.root.join("remote-state.json")).unwrap();
            self.seq += 1;
        }
        fn checkpoint(&self, session: Option<&str>, chat: Option<&str>, stage: &str) -> Value {
            let root = self.root.parent().unwrap();
            let actions: Vec<Value> = [root.join("store"), root.join("store-second")]
                .into_iter()
                .filter(|store| store.is_dir())
                .flat_map(|store| fs::read_dir(store).unwrap().flatten())
                .filter(|e| e.path().is_dir())
                .flat_map(|entry| {
                    let record: Value = serde_json::from_slice(
                        &fs::read(entry.path().join("record.json")).unwrap(),
                    )
                    .unwrap();
                    record["actions"]
                        .as_object()
                        .unwrap()
                        .values()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .filter(|a| {
                    session.is_some_and(|s| a["session"] == s)
                        || chat.is_some_and(|c| a["progress"]["chat"] == c)
                })
                .collect();
            assert_eq!(
                actions.len(),
                1,
                "one durable intent must precede each remote mutation"
            );
            let a = &actions[0];
            assert_eq!(a["progress"]["stage"], stage);
            json!({"stage":stage,"session":a["session"],"turnId":a["turnId"],"clientId":a["clientId"],"clientSeq":a["clientSeq"]})
        }
        fn snapshot(&self, channel: &str) -> Option<Value> {
            if channel == "ahp-root://" {
                return Some(
                    json!({"agents":[{"provider":"copilotcli","models":[{"id":"fixture-fable","provider":"copilotcli","configSchema":{"properties":{"thinkingLevel":{"enum":["high"]}}}}]}]}),
                );
            }
            if let Some(s) = self.sessions.get(channel) {
                let children = if self.root.join("missing-required-skill").exists() {
                    json!([])
                } else {
                    json!([{"type":"skill","name":"late-rule"}])
                };
                let customizations = if s["pluginUri"].is_string() {
                    json!([{"type":"plugin","id":s["pluginUri"],"uri":s["pluginUri"],"clientId":s["owner"],"nonce":s["nonce"],"load":{"kind":if s["manifestLoaded"] == true {"loaded"} else {"loading"}},"children":children}])
                } else {
                    json!([])
                };
                let waiting = self
                    .root
                    .join(format!("approval-{}", s["tag"].as_str().unwrap()))
                    .exists();
                let input_needed = if waiting {
                    json!([{"id":"fixture-approval","kind":"toolConfirmation","chat":s["chat"],"turnId":s["turn"]["id"],"summary":"Read the review source"}])
                } else {
                    json!([])
                };
                return Some(
                    json!({"resource":channel,"provider":"copilotcli","config":{"values":s["configValues"]},"workingDirectories":s["workingDirectories"],"defaultChat":s["chat"],"chats":[{"resource":s["chat"]}],"activeClient":{"clientId":s["owner"]},"customizations":customizations,"inputNeeded":input_needed}),
                );
            }
            let s = self.sessions.values().find(|s| s["chat"] == channel)?;
            let mut turn = if self
                .root
                .join(format!("hide-{}", s["tag"].as_str().unwrap()))
                .exists()
            {
                Value::Null
            } else {
                s["turn"].clone()
            };
            // A failed inner provider can leave the outer host serving an old
            // active snapshot and resources. Do not expose a made-up provider
            // diagnostic on AHP: the caller cannot infer its health from this.
            let provider_failed = self
                .root
                .join(format!("provider-failed-{}", s["tag"].as_str().unwrap()))
                .exists();
            let settlement = self
                .root
                .join(format!("local-settlement-{}", s["tag"].as_str().unwrap()))
                .exists();
            let active = !turn.is_null()
                && !settlement
                && (provider_failed
                    || !(s["lateSkill"].is_string()
                        && self
                            .root
                            .join(format!("finish-{}", s["tag"].as_str().unwrap()))
                            .exists()));
            if active || settlement {
                let progress = self
                    .root
                    .join(format!("progress-{}", s["tag"].as_str().unwrap()));
                if let Ok(text) = fs::read_to_string(progress) {
                    turn["responseParts"] = json!([{"kind":"markdown","content":text}]);
                }
            }
            if !turn.is_null()
                && self
                    .root
                    .join(format!("bad-model-{}", s["tag"].as_str().unwrap()))
                    .exists()
            {
                turn["message"]["model"]["config"]["reasoningEffort"] = json!("low");
            }
            if !turn.is_null() && settlement {
                turn["state"] = json!("error");
                turn["responseParts"].as_array_mut().unwrap().push(json!({
                    "kind":"error",
                    "error":{
                        "message":"The original configuration update failed.",
                        "_meta":{"vscode.copilot.localSettlement":{
                            "version":1, "reason":"configuration-failure",
                            "abortAcknowledgement":"timed-out",
                            "remoteOutcome":"unconfirmed", "sessionReuse":"quarantined"
                        }}
                    }
                }));
            } else if !turn.is_null() && !active {
                turn["state"] = json!("complete");
                turn["responseParts"] = json!([{"kind":"markdown","content":format!("{} used the late skill: {}",s["tag"].as_str().unwrap(),s["lateSkill"].as_str().unwrap())}]);
            }
            Some(
                json!({"resource":channel,"status":if active{2}else{1},"activeTurn":if active{turn.clone()}else{Value::Null},"queuedMessages":[],"workingDirectories":s["workingDirectories"],"turns":if turn.is_null()||active{json!([])}else{json!([turn])}}),
            )
        }
    }
    pub async fn run() {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            hook(info);
            std::process::exit(101)
        }));
        let root = PathBuf::from(std::env::args().nth(1).expect("fixture directory"));
        fs::create_dir_all(&root).unwrap();
        let socket = root.join("ahp.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::write(root.join("endpoints.json"),json!({"endpoints":[{"pid":std::process::id(),"type":"editor","instanceId":"fixture","connectionToken":"fixture-only","endpoint":{"type":"socket","path":socket}}]}).to_string()).unwrap();
        let host = Arc::new(Mutex::new(Host {
            root: root.clone(),
            sessions: BTreeMap::new(),
            seq: 1,
        }));
        fs::write(root.join("ready"), "ready").unwrap();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let host = host.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut client = String::new();
                let mut pending: BTreeMap<String, (String, String)> = BTreeMap::new();
                let mut tick = interval(Duration::from_millis(50));
                loop {
                    let received = tokio::select! {
                        frame=ws.next()=>frame,
                        _=tick.tick()=>{
                            let mut h=host.lock().await;
                            let disconnect=h.sessions.values().find_map(|s| {
                                let tag=s["tag"].as_str().unwrap();
                                let marker=h.root.join(format!("disconnect-{tag}"));
                                (s["owner"]==client && marker.exists()).then_some(marker)
                            });
                            if let Some(marker)=disconnect {
                                fs::remove_file(marker).unwrap();
                                h.log("connections.jsonl",json!({"kind":"forcedDisconnect","clientId":client}));
                                drop(h);
                                let _=ws.close(None).await;
                                break;
                            }
                            let next=h.sessions.iter().find_map(|(id,s)|{
                                let tag=s["tag"].as_str().unwrap();
                                (s["owner"]==client && s["manifestLoaded"]==true && s["lateRequested"]!=true && !s["turn"].is_null() && h.root.join(format!("read-{tag}")).exists()).then(||(id.clone(),s["pluginUri"].as_str().unwrap().to_owned(),tag.to_owned()))
                            });
                            if let Some((id,uri,tag))=next {
                                let request_id=format!("late-{tag}");h.sessions.get_mut(&id).unwrap()["lateRequested"]=json!(true);
                                h.log("resources.jsonl",json!({"kind":"request","phase":"late","session":id,"clientId":client,"uri":format!("{uri}/skills/late-rule/SKILL.md")}));
                                drop(h);pending.insert(request_id.clone(),(id,"late".into()));
                                if ws.send(Message::text(json!({"jsonrpc":"2.0","id":request_id,"method":"resourceRead","params":{"uri":format!("{uri}/skills/late-rule/SKILL.md")}}).to_string())).await.is_err(){break}
                            }
                            continue;
                        }
                    };
                    let Some(Ok(frame)) = received else { break };
                    let request: Value = match frame {
                        Message::Text(text) => serde_json::from_str(&text).unwrap(),
                        Message::Binary(bytes) => serde_json::from_slice(&bytes).unwrap(),
                        Message::Ping(bytes) => {
                            if ws.send(Message::Pong(bytes)).await.is_err() {
                                break;
                            };
                            continue;
                        }
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    if request.get("method").is_none() {
                        let id = request["id"].as_str().expect("reverse response ID");
                        let (session, phase) = pending.remove(id).expect("known reverse request");
                        assert!(
                            request.get("error").is_none(),
                            "skill service must answer scoped resource reads"
                        );
                        let data = request["result"]["data"].as_str().unwrap();
                        // Match the real protocol: omitted encoding means UTF-8,
                        // never infer base64 from the payload's appearance.
                        let encoding = request["result"]["encoding"].as_str().unwrap_or("utf-8");
                        let body = match encoding {
                            "base64" => String::from_utf8(STANDARD.decode(data).unwrap()).unwrap(),
                            "utf-8" => data.to_owned(),
                            other => panic!("unsupported resource encoding: {other}"),
                        };
                        let mut h = host.lock().await;
                        if phase == "manifest" {
                            let manifest: Value = serde_json::from_str(&body).unwrap();
                            assert_eq!(manifest["name"], "managed-skills");
                            h.sessions.get_mut(&session).unwrap()["manifestLoaded"] = json!(true);
                        } else {
                            let tag = h.sessions[&session]["tag"].as_str().unwrap();
                            let expected =
                                fs::read_to_string(h.root.join(format!("read-{tag}"))).unwrap();
                            assert_eq!(
                                body, expected,
                                "must read content supplied after caller exit"
                            );
                            h.sessions.get_mut(&session).unwrap()["lateSkill"] = json!(body);
                        }
                        h.log("resources.jsonl",json!({"kind":"response","phase":phase,"session":session,"clientId":client,"encoding":encoding,"body":body}));
                        continue;
                    }
                    let p = &request["params"];
                    let method = request["method"].as_str().unwrap();
                    let mut h = host.lock().await;
                    let mut reverse = None;
                    let response = match method {
                        "initialize" => {
                            client = p["clientId"].as_str().unwrap().into();
                            h.log(
                                "connections.jsonl",
                                json!({"kind":"initialize","clientId":client}),
                            );
                            json!({"protocolVersion":"1.1.0","serverSeq":h.seq})
                        }
                        "reconnect" => {
                            client = p["clientId"].as_str().unwrap().into();
                            assert!(
                                h.sessions.values().any(|s| s["owner"] == client),
                                "reconnect must keep the original owner identity"
                            );
                            h.log("connections.jsonl", json!({"kind":"reconnect","clientId":client,"subscriptions":p["subscriptions"]}));
                            json!({"type":"replay","serverSeq":h.seq,"actions":[],"missing":[]})
                        }
                        "createSession" => {
                            let id = p["channel"].as_str().unwrap().to_owned();
                            assert!(!h.sessions.contains_key(&id));
                            assert_eq!(p["provider"], "copilotcli");
                            assert_eq!(
                                p["config"],
                                json!({"isolation":"folder","mode":"interactive","autoApprove":"autoApprove"})
                            );
                            let checkpoint = h.checkpoint(Some(&id), None, "creating");
                            assert_eq!(checkpoint["clientId"], client);
                            if h.root.join("create-session-refused").exists() {
                                let session_count = h.sessions.len();
                                h.log("refusals.jsonl", json!({"method":method,"clientId":client,"checkpoint":checkpoint,"sessions":session_count}));
                                drop(h);
                                if ws.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"Loading your organization's managed settings took longer than 30 seconds. Please try again.","data":{"private":"private-host-diagnostic"}}}).to_string())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            let tag = format!("review-{}", h.sessions.len() + 1);
                            let chat = id.replace("ahp-session:", "ahp-chat:");
                            let uri = p["activeClient"]["customizations"]
                                .as_array()
                                .and_then(|a| a.iter().find(|v| v["type"] == "plugin"))
                                .and_then(|v| v["uri"].as_str())
                                .map(str::to_owned);
                            let mut config_values = p["config"].clone();
                            let restricted = h.root.join("approval-policy-unavailable").exists();
                            config_values["effectiveApprovalMode"] =
                                json!(if restricted { "default" } else { "autoApprove" });
                            config_values["availableApprovalModes"] = if restricted {
                                json!(["default"])
                            } else {
                                json!(["default", "autoApprove"])
                            };
                            h.sessions.insert(id.clone(),json!({"tag":tag,"chat":chat,"owner":client,"configValues":config_values,"workingDirectories":p["workingDirectories"],"turn":null,"pluginUri":uri,"nonce":p["activeClient"]["customizations"][0]["nonce"],"manifestLoaded":false,"lateRequested":false,"lateSkill":null}));
                            h.record(json!({"kind":"createSession","session":id,"chat":chat,"clientId":client,"config":p["config"],"checkpoint":checkpoint}));
                            if let Some(uri) = uri {
                                reverse = Some((id, tag, uri));
                            }
                            let held = h.root.join("hold-create-session");
                            if held.exists() {
                                h.log(
                                    "held-create-sessions.jsonl",
                                    json!({"clientId":client,"session":p["channel"]}),
                                );
                                drop(h);
                                while held.exists() {
                                    sleep(Duration::from_millis(20)).await;
                                }
                                h = host.lock().await;
                            }
                            Value::Null
                        }
                        "subscribe" => {
                            let channel = p["channel"].as_str().unwrap();
                            let held = h.sessions.values().find_map(|s| {
                                let marker = h.root.join(format!(
                                    "hold-observation-{}",
                                    s["tag"].as_str().unwrap()
                                ));
                                (s["chat"] == channel && s["owner"] == client && marker.exists())
                                    .then_some(marker)
                            });
                            if let Some(marker) = held {
                                h.log(
                                    "held-observations.jsonl",
                                    json!({"clientId":client,"channel":channel}),
                                );
                                drop(h);
                                while marker.exists() {
                                    sleep(Duration::from_millis(20)).await;
                                }
                                h = host.lock().await;
                            }
                            let state = h.snapshot(channel).expect("known channel");
                            h.log(
                                "observations.jsonl",
                                json!({"channel":channel,"clientId":client,"state":state}),
                            );
                            json!({"snapshot":{"resource":channel,"state":state},"serverSeq":h.seq})
                        }
                        "dispatchAction" => {
                            let action = &p["action"];
                            match action["type"].as_str().unwrap() {
                                "session/activeClientSet" => {
                                    let id = p["channel"].as_str().unwrap().to_owned();
                                    assert_eq!(
                                        h.sessions[&id]["owner"], client,
                                        "observer must never adopt"
                                    );
                                    assert_eq!(action["activeClient"]["clientId"], client);
                                    let uri = action["activeClient"]["customizations"]
                                        .as_array()
                                        .unwrap()
                                        .iter()
                                        .find(|v| v["type"] == "plugin")
                                        .unwrap()["uri"]
                                        .as_str()
                                        .unwrap()
                                        .to_owned();
                                    let tag = h.sessions[&id]["tag"].as_str().unwrap().to_owned();
                                    h.sessions.get_mut(&id).unwrap()["pluginUri"] = json!(uri);
                                    h.sessions.get_mut(&id).unwrap()["nonce"] =
                                        action["activeClient"]["customizations"][0]["nonce"]
                                            .clone();
                                    h.record(json!({"kind":"activeClientSet","session":id,"clientId":client}));
                                    reverse = Some((id, tag, uri));
                                }
                                "chat/turnStarted" => {
                                    let checkpoint =
                                        h.checkpoint(None, p["channel"].as_str(), "sending");
                                    assert_eq!(checkpoint["clientId"], client);
                                    assert_eq!(checkpoint["turnId"], action["turnId"]);
                                    let s = h
                                        .sessions
                                        .values_mut()
                                        .find(|s| s["chat"] == p["channel"])
                                        .unwrap();
                                    assert_eq!(s["owner"], client);
                                    assert_eq!(
                                        s["manifestLoaded"], true,
                                        "skills loaded before send"
                                    );
                                    assert!(s["turn"].is_null(), "no duplicate prompt");
                                    // The real host projects Copilot thinkingLevel to
                                    // reasoningEffort for clients without its marker.
                                    let mut message = action["message"].clone();
                                    if let Some(config) = message["model"]["config"].as_object_mut()
                                    {
                                        if let Some(level) = config.remove("thinkingLevel") {
                                            config.insert("reasoningEffort".into(), level);
                                        }
                                    }
                                    s["turn"] = json!({"id":action["turnId"],"message":message,"responseParts":[]});
                                    h.record(json!({"kind":"turnStarted","chat":p["channel"],"clientId":client,"turnId":action["turnId"],"model":action["message"]["model"],"prompt":action["message"]["text"],"checkpoint":checkpoint}));
                                }
                                other => panic!("unexpected mutation: {other}"),
                            }
                            Value::Null
                        }
                        other => panic!("unexpected RPC: {other}"),
                    };
                    let seq = h.seq;
                    drop(h);
                    if let Some((session, tag, uri)) = reverse {
                        let request_id = format!("manifest-{tag}");
                        pending.insert(request_id.clone(), (session.clone(), "manifest".into()));
                        host.lock().await.log("resources.jsonl",json!({"kind":"request","phase":"manifest","session":session,"clientId":client,"uri":format!("{uri}/plugin.json")}));
                        if ws.send(Message::text(json!({"jsonrpc":"2.0","id":request_id,"method":"resourceRead","params":{"uri":format!("{uri}/plugin.json")}}).to_string())).await.is_err(){break}
                    }
                    if !request["id"].is_null()
                        && ws
                            .send(Message::text(
                                json!({"jsonrpc":"2.0","id":request["id"],"result":response})
                                    .to_string(),
                            ))
                            .await
                            .is_err()
                    {
                        break;
                    }
                    let _ = seq;
                }
                if !client.is_empty() {
                    host.lock().await.log(
                        "connections.jsonl",
                        json!({"kind":"disconnect","clientId":client}),
                    );
                }
            });
        }
    }
}
#[cfg(unix)]
#[tokio::main]
async fn main() {
    fixture::run().await;
}
#[cfg(not(unix))]
fn main() {
    eprintln!("Controlled skill-service fixture requires Unix sockets");
    std::process::exit(2);
}
