//! Controlled AHP peer for the cross-process Glade qualification. Never discovers
//! an editor or contacts a model. Its wire log is independent of the client store.
#[cfg(unix)]
mod fixture {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, fs, io::Write, path::PathBuf, sync::Arc};
    use tokio::{net::UnixListener, sync::Mutex};
    use tokio_tungstenite::tungstenite::Message;

    struct Host {
        root: PathBuf,
        sessions: BTreeMap<String, Value>,
        seq: u64,
    }

    impl Host {
        fn checkpoint(&self, session: Option<&str>, chat: Option<&str>, stage: &str) -> Value {
            let store = self.root.parent().unwrap().join("store");
            let actions: Vec<Value> = fs::read_dir(store)
                .unwrap()
                .flatten()
                .filter(|entry| entry.path().is_dir())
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
                .filter(|action| {
                    session.is_some_and(|s| action["session"] == s)
                        || chat.is_some_and(|c| action["progress"]["chat"] == c)
                })
                .collect();
            assert_eq!(
                actions.len(),
                1,
                "one committed intent must precede the remote mutation"
            );
            let action = &actions[0];
            assert_eq!(action["progress"]["stage"], stage);
            json!({"stage":stage,"session":action["session"],"turnId":action["turnId"],"clientId":action["clientId"],"clientSeq":action["clientSeq"]})
        }

        fn record(&mut self, event: Value) {
            let mut log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join("wire.jsonl"))
                .unwrap();
            writeln!(log, "{event}").unwrap();
            log.sync_all().unwrap();
            fs::write(
                self.root.join("remote-state.json"),
                serde_json::to_vec(&self.sessions).unwrap(),
            )
            .unwrap();
            self.seq += 1;
        }

        fn snapshot(&self, channel: &str) -> Option<Value> {
            if channel == "ahp-root://" {
                return Some(json!({"agents":[{"provider":"fixture","models":
                    (["fixture-fable", "fixture-neon"].map(|id| json!({"id":id,"provider":"fixture",
                        "configSchema":{"properties":{"thinkingLevel":{"enum":["high"]}}}})))}]}));
            }
            if let Some(session) = self.sessions.get(channel) {
                return Some(json!({"resource":channel,"provider":"fixture",
                    "workingDirectories":session["workingDirectories"],"defaultChat":session["chat"],
                    "chats":[{"resource":session["chat"]}],"customizations":[]}));
            }
            let session = self.sessions.values().find(|s| s["chat"] == channel)?;
            let turn = &session["turn"];
            let hidden = turn["message"]["model"]["id"] == "fixture-neon"
                && !self.root.join("reveal-neon").exists();
            let delayed = turn["message"]["model"]["id"] == "fixture-fable"
                && self.root.join("delay-fable").exists();
            let completion = if delayed {
                fs::read_to_string(self.root.join("finish-fable")).ok()
            } else {
                None
            };
            let active = delayed && completion.is_none();
            let mut observed = turn.clone();
            if let Some(reply) = completion {
                observed["state"] = json!("complete");
                observed["responseParts"] = json!([{"kind":"markdown","content":reply}]);
            }
            Some(json!({"resource":channel,"status":if active {2} else {1},
                "activeTurn":if active {observed.clone()} else {Value::Null},"queuedMessages":[],
                "workingDirectories":session["workingDirectories"],
                "turns":if turn.is_null() || hidden || active {json!([])} else {json!([observed])}}))
        }
    }

    pub async fn run() {
        // A failed protocol assertion in a connection task must fail the whole
        // fixture, rather than looking like an ordinary dropped connection.
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default_hook(info);
            std::process::exit(101);
        }));
        let root = PathBuf::from(std::env::args().nth(1).expect("fixture directory"));
        fs::create_dir_all(&root).unwrap();
        let socket = root.join("ahp.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = root.join("remote-state.json");
        let sessions = if state.exists() {
            serde_json::from_slice(&fs::read(state).unwrap()).unwrap()
        } else {
            BTreeMap::new()
        };
        fs::write(root.join("endpoints.json"), json!({"endpoints":[{"pid":std::process::id(),"type":"editor",
            "instanceId":"fixture","connectionToken":"fixture-only","endpoint":{"type":"socket","path":socket}}]}).to_string()).unwrap();
        let host = Arc::new(Mutex::new(Host {
            root: root.clone(),
            sessions,
            seq: 1,
        }));
        fs::write(root.join("ready"), "ready").unwrap();
        println!("{}", json!({"ready":true,"socket":socket}));
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let host = host.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut client_id = Value::Null;
                while let Some(Ok(message)) = ws.next().await {
                    let Ok(text) = message.to_text() else {
                        continue;
                    };
                    let Ok(request) = serde_json::from_str::<Value>(text) else {
                        continue;
                    };
                    let p = &request["params"];
                    let method = request["method"].as_str().unwrap_or("");
                    let mut h = host.lock().await;
                    let mut drop_connection = false;
                    let mut hold_connection = false;
                    let mut notification = None;
                    let response = match method {
                        "initialize" => {
                            client_id = p["clientId"].clone();
                            json!({"protocolVersion":"1.1.0","serverSeq":h.seq})
                        }
                        "createSession" => {
                            let session = p["channel"].as_str().unwrap().to_owned();
                            assert!(
                                !h.sessions.contains_key(&session),
                                "duplicate session creation"
                            );
                            assert_eq!(p["provider"], "fixture");
                            let chat = session.replace("ahp-session:", "ahp-chat:");
                            let checkpoint = h.checkpoint(Some(&session), None, "creating");
                            h.sessions.insert(session.clone(), json!({"chat":chat,"workingDirectories":p["workingDirectories"],"turn":null}));
                            h.record(json!({"kind":"createSession","session":session,"chat":chat,"checkpoint":checkpoint}));
                            Value::Null
                        }
                        "subscribe" => {
                            let channel = p["channel"].as_str().unwrap();
                            if let Some(state) = h.snapshot(channel) {
                                let mut observations = fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(h.root.join("observations.jsonl"))
                                    .unwrap();
                                writeln!(
                                    observations,
                                    "{}",
                                    json!({"channel":channel,"state":state})
                                )
                                .unwrap();
                                json!({"snapshot":{"resource":channel,"state":state},"serverSeq":h.seq})
                            } else {
                                drop(h);
                                let error = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32001,"message":"unknown fixture channel"}});
                                if ws.send(Message::text(error.to_string())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                        "dispatchAction" => {
                            let action = &p["action"];
                            match action["type"].as_str().unwrap_or("") {
                                "chat/turnStarted" => {
                                    let checkpoint =
                                        h.checkpoint(None, p["channel"].as_str(), "sending");
                                    assert_eq!(checkpoint["turnId"], action["turnId"]);
                                    assert_eq!(checkpoint["clientId"], client_id);
                                    assert_eq!(checkpoint["clientSeq"], p["clientSeq"]);
                                    let delayed_fable = h.root.join("delay-fable").exists()
                                        && action["message"]["model"]["id"] == "fixture-fable";
                                    let session = h
                                        .sessions
                                        .values_mut()
                                        .find(|s| s["chat"] == p["channel"])
                                        .expect("created chat");
                                    assert!(
                                        session["turn"].is_null(),
                                        "duplicate prompt on a conversation"
                                    );
                                    let is_neon =
                                        action["message"]["model"]["id"] == "fixture-neon";
                                    let reply = if is_neon {
                                        "Neon: the lost acknowledgement was reconciled."
                                    } else {
                                        "Fable: an accepted review survives the coordinator stopping."
                                    };
                                    session["turn"] = if delayed_fable {
                                        json!({"id":action["turnId"],"message":action["message"],"responseParts":[]})
                                    } else {
                                        json!({"id":action["turnId"],"state":"complete","message":action["message"],
                                        "responseParts":[{"kind":"markdown","content":reply}]})
                                    };
                                    h.record(json!({"kind":"turnStarted","chat":p["channel"],"turnId":action["turnId"],
                                        "model":action["message"]["model"],"prompt":action["message"]["text"],"clientId":client_id,"clientSeq":p["clientSeq"],"checkpoint":checkpoint}));
                                    drop_connection = is_neon;
                                    hold_connection = is_neon && h.root.join("hold-neon").exists();
                                    notification = Some(
                                        json!({"jsonrpc":"2.0","method":"action","params":{"channel":p["channel"],"serverSeq":h.seq,
                                        "origin":{"clientId":client_id,"clientSeq":p["clientSeq"]},"action":action}}),
                                    );
                                }
                                other => panic!("unexpected fixture mutation: {other}"),
                            }
                            Value::Null
                        }
                        other => panic!("unexpected fixture RPC: {other}"),
                    };
                    drop(h);
                    if hold_connection {
                        // The runner kills this exact native caller only after
                        // the wire log proves Sending intent and prompt receipt.
                        std::future::pending::<()>().await;
                    }
                    if drop_connection {
                        let _ = ws.close(None).await;
                        break;
                    }
                    if let Some(event) = notification
                        && ws.send(Message::text(event.to_string())).await.is_err()
                    {
                        break;
                    }
                    if !request["id"].is_null() {
                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":response});
                        if ws.send(Message::text(reply.to_string())).await.is_err() {
                            break;
                        }
                    }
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
    eprintln!("The Glade controlled-host qualification currently requires Unix sockets.");
    std::process::exit(2);
}
