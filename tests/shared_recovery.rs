#![cfg(unix)]
//! Shared recovery at the process boundary. Every native command here is the
//! real executable, and owners and recovery workers are its real detached
//! processes, so the per-action lifetime lock is contended across processes.
//!
//! The host is a controlled AHP peer inside this test. It is not an editor:
//! what it shows is that native keeps its own promises against a peer that
//! behaves as the frozen saved-chat contract describes. It proves nothing
//! about a real host's customization or history-transfer behavior.
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::{UnixListener, UnixStream},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, sleep},
};
use tokio_tungstenite::tungstenite::Message;

const PROVIDER: &str = "fixture";
const MODEL: &str = "fixture-model";
const SKILL: &str = "Prefer the narrowest change that keeps the promise.\n";

/// One saved session as a host durably holds it.
#[derive(Clone, Default)]
struct Session {
    provider: Option<String>,
    chat_config: Option<Value>,
    chat_provider: Option<Value>,
    omit_replay_reasoning: bool,
    input_state: Option<Value>,
    clear_input_on_chat_subscribe: bool,
    /// Durable history may exist while the runtime has no cached session.
    uncached: bool,
    /// The client that created the session. It stays an active client
    /// through the host's disconnect grace, and is empty once that expires.
    owner: String,
    /// Other clients active on the session.
    others: Vec<String>,
    chat: String,
    workspace: Value,
    config: Value,
    /// `{uri, nonce, clientId, loaded}` for the published plugin.
    plugin: Option<Value>,
    /// The accepted turn under its accepted ID. Active while it has no state.
    turn: Option<Value>,
    /// The original terminal turn, if this host recorded it when it ended.
    recorded: Option<Value>,
    /// The public ID a cold replay presents instead of the accepted ID.
    replay_id: Option<String>,
    /// Later turns in the same chat.
    later: Vec<Value>,
    /// Completed predecessors of the current turn in continuation cases.
    earlier: Vec<Value>,
    /// Advances with every durable change to this chat's history.
    durable: u64,
}

#[derive(Clone, Default)]
struct Saved {
    sessions: BTreeMap<String, Session>,
}

impl Saved {
    /// The same durable history on a host that only replays it. Public turn
    /// IDs differ, and a turn that was still running is projected as
    /// cancelled, with no recorded terminal evidence.
    fn cold_copy(&self) -> Self {
        let mut copy = self.clone();
        for (index, session) in copy.sessions.values_mut().enumerate() {
            session.plugin = None;
            if let Some(turn) = &mut session.turn {
                session.replay_id = Some(format!("replay-{index}"));
                if turn.get("state").is_none() {
                    turn["state"] = json!("cancelled");
                }
            }
        }
        copy
    }
}

#[derive(Default)]
struct State {
    saved: Saved,
    creates: usize,
    sends: usize,
    /// Every `session/activeClientSet` this host received.
    publications: Vec<Value>,
    /// Every resource read a client answered.
    reads: Vec<Value>,
    connections: BTreeMap<String, mpsc::UnboundedSender<Value>>,
    pending: BTreeMap<String, (String, String, String)>,
    requests: u64,
    subscriptions: Vec<String>,
    /// Requester, session and owner observed in each full session snapshot.
    session_observations: Vec<(String, String, String)>,
    initial_subscriptions: Vec<Value>,
    defer_saved_read: bool,
    deferred_saved_reply: Option<(mpsc::UnboundedSender<Value>, Value)>,
    complete_saved_submissions: bool,
    recovery_version: Option<u64>,
    /// Continuation fixture controls. No change to ordinary start/recovery cases.
    queued: BTreeMap<String, Value>,
    queue_submissions: Vec<Value>,
    hold_continuations: bool,
    drop_consumption: bool,
    race_external_on_queue: bool,
    without_accepted_turn_mapping: bool,
    saved_queries: usize,
    require_own_plugin_for_queue: bool,
}

impl State {
    /// Ask whichever connection currently speaks for the plugin's client.
    fn read(&mut self, session: &str, purpose: &str, path: &str) {
        let plugin = self.saved.sessions[session].plugin.clone().unwrap();
        let uri = format!("{}/{path}", plugin["uri"].as_str().unwrap());
        self.requests += 1;
        let id = format!("read-{}", self.requests);
        self.pending.insert(
            id.clone(),
            (session.to_owned(), purpose.to_owned(), uri.clone()),
        );
        let client = plugin["clientId"].as_str().unwrap();
        let _ = self.connections[client]
            .send(json!({"jsonrpc":"2.0","id":id,"method":"resourceRead","params":{"uri":uri}}));
    }

    fn presented(session: &Session) -> Vec<Value> {
        let mut turns = session.earlier.clone();
        if let Some(turn) = &session.turn {
            let mut turn = turn.clone();
            if let Some(replay) = &session.replay_id {
                turn["id"] = json!(replay);
                if session.omit_replay_reasoning {
                    turn["message"]["model"]
                        .as_object_mut()
                        .unwrap()
                        .remove("config");
                }
            }
            turns.push(turn);
        }
        turns.extend(session.later.iter().cloned());
        turns
    }

    fn snapshot(&self, channel: &str) -> Option<Value> {
        if channel == "ahp-root://" {
            return Some(
                json!({"agents":[{"provider":PROVIDER,"models":[{"id":MODEL,"provider":PROVIDER,"configSchema":{"properties":{"thinkingLevel":{"enum":["high"]}}}}]}]}),
            );
        }
        if let Some(session) = self.saved.sessions.get(channel) {
            if session.uncached {
                return None;
            }
            let status = if Self::presented(session)
                .iter()
                .any(|turn| turn.get("state").is_none())
            {
                8
            } else {
                1
            };
            // Ownership is an array; the singular form is only a request shape.
            let active = session
                .others
                .iter()
                .chain((!session.owner.is_empty()).then_some(&session.owner))
                .map(|client| json!({"clientId":client}))
                .collect::<Vec<_>>();
            let customizations = session.plugin.iter().map(|plugin| {
                json!({"type":"plugin","id":plugin["uri"],"uri":plugin["uri"],"clientId":plugin["clientId"],"nonce":plugin["nonce"],"load":{"kind":if plugin["loaded"] == true {"loaded"} else {"loading"}},"children":[{"type":"skill","name":"rule"}]})
            }).collect::<Vec<_>>();
            let mut snapshot = json!({"resource":channel,"provider":session.provider.as_deref().unwrap_or(PROVIDER),"status":status,"config":{"values":session.config},"workingDirectories":session.workspace,"defaultChat":session.chat,"chats":[{"resource":session.chat,"status":status}],"activeClients":active,"customizations":customizations,"inputNeeded":[]});
            if let Some(input) = &session.input_state {
                let mut inputs = serde_json::Map::new();
                inputs.insert(session.chat.clone(), input.clone());
                snapshot["_meta"] = json!({"vscode.chatInputState":inputs});
            }
            return Some(snapshot);
        }
        let session = self.saved.sessions.values().find(|s| s.chat == channel)?;
        let turns = Self::presented(session);
        let (active, ended): (Vec<_>, Vec<_>) = turns
            .into_iter()
            .partition(|turn| turn.get("state").is_none());
        let mut snapshot = json!({"resource":channel,"status":if active.is_empty(){1}else{8},"interactivity":"full","activeTurn":active.first(),"queuedMessages":self.queued.values().filter(|q| q["channel"] == channel).map(|q| q["action"].clone()).collect::<Vec<_>>(),"workingDirectories":session.workspace,"turns":ended});
        if let Some(values) = &session.chat_config {
            snapshot["config"] = json!({"values":values});
        }
        if let Some(provider) = &session.chat_provider {
            snapshot["provider"] = provider.clone();
        }
        Some(snapshot)
    }

    /// The passive saved read, with the accepted-turn answer when asked.
    fn saved_chat(&self, params: &Value) -> Option<Value> {
        let session = self.saved.sessions.get(params["session"].as_str()?)?;
        if params["chat"] != session.chat.as_str() {
            return None;
        }
        let mut saved = json!({
            "session":params["session"],"chat":session.chat,"provider":PROVIDER,
            "identity":format!("identity-{}", session.durable),
            "availability":{"kind":"available"},"title":"fixture",
            "turns":Self::presented(session),
            "workspace":{"kind":"folder","workingDirectories":session.workspace},
            // Independent of public replay IDs: it follows durable history.
            "recoveryIdentity":{"version":self.recovery_version.unwrap_or(1),"digest":format!("{:x}", Sha256::digest(format!("{}#{}", session.chat, session.durable)))},
        });
        if let Some(accepted) = params["acceptedTurnId"].as_str() {
            saved["acceptedTurn"] = match &session.turn {
                Some(turn) if turn["id"] == accepted => json!({
                    "version":1,"acceptedTurnId":accepted,"status":"match",
                    "replayTurnId":session.replay_id.as_deref().unwrap_or(accepted),
                    // This producer's returned root turn carries its event's ID.
                    "provenance":match &session.replay_id {
                        Some(replay) => json!({"kind":"root-event","eventId":replay}),
                        None => json!({"kind":"direct"}),
                    },
                    "terminalEvidence":match &session.recorded {
                        Some(turn) => json!({"kind":"recorded-accepted-terminal","digest":"d".repeat(64),"turn":turn}),
                        None => json!({"kind":"unconfirmed"}),
                    },
                }),
                _ => json!({"version":1,"acceptedTurnId":accepted,"status":"unresolved"}),
            };
        }
        Some(saved)
    }

    fn respond(
        &mut self,
        client: &mut String,
        sender: &mpsc::UnboundedSender<Value>,
        request: &Value,
    ) -> Option<Value> {
        let id = &request["id"];
        let params = &request["params"];
        let result = |value: Value| Some(json!({"jsonrpc":"2.0","id":id,"result":value}));
        let Some(method) = request["method"].as_str() else {
            // A client's answer to one of this host's resource reads.
            let (session, purpose, uri) = self.pending.remove(id.as_str()?)?;
            let body = String::from_utf8(
                STANDARD
                    .decode(request["result"]["data"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
            if purpose == "manifest" {
                self.saved
                    .sessions
                    .get_mut(&session)
                    .unwrap()
                    .plugin
                    .as_mut()
                    .unwrap()["loaded"] = json!(true);
            }
            self.reads
                .push(json!({"clientId":client,"purpose":purpose,"uri":uri,"body":body}));
            return None;
        };
        match method {
            "initialize" => {
                *client = params["clientId"].as_str().unwrap().to_owned();
                self.connections.insert(client.clone(), sender.clone());
                self.initial_subscriptions
                    .push(params["initialSubscriptions"].clone());
                let snapshots = params["initialSubscriptions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|channel| {
                        let channel = channel.as_str()?;
                        self.snapshot(channel)
                            .map(|state| json!({"resource":channel,"state":state,"fromSeq":1}))
                    })
                    .collect::<Vec<_>>();
                result(
                    json!({"protocolVersion":"1.1.0","serverSeq":1,"snapshots":snapshots,"_meta":{
                        "vscode.readSavedChat":true,
                        "vscode.readSavedChat.acceptedTurn":if self.without_accepted_turn_mapping {Value::Null}else{json!(1)},
                        "vscode.readSavedChat.recoveryIdentity":self.recovery_version.unwrap_or(1),
                    }}),
                )
            }
            "reconnect" => {
                let known = params["clientId"].as_str().unwrap();
                if !self.saved.sessions.values().any(|s| s.owner == known) {
                    return Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32008,"message":"unknown client"}}),
                    );
                }
                *client = known.to_owned();
                self.connections.insert(client.clone(), sender.clone());
                result(json!({"type":"replay","serverSeq":1,"actions":[],"missing":[]}))
            }
            "subscribe" => {
                let channel = params["channel"].as_str().unwrap();
                self.subscriptions.push(channel.to_owned());
                if let Some(session) = self
                    .saved
                    .sessions
                    .values_mut()
                    .find(|s| s.chat == channel && s.clear_input_on_chat_subscribe)
                {
                    session.input_state = None;
                }
                if let Some(session) = self.saved.sessions.get(channel) {
                    self.session_observations.push((
                        client.clone(),
                        channel.to_owned(),
                        session.owner.clone(),
                    ));
                }
                match self.snapshot(channel) {
                    Some(state) => {
                        result(json!({"snapshot":{"resource":channel,"state":state},"serverSeq":1}))
                    }
                    None => Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"unknown channel"}}),
                    ),
                }
            }
            "createSession" => {
                let session = params["channel"].as_str().unwrap().to_owned();
                assert!(!self.saved.sessions.contains_key(&session));
                self.creates += 1;
                let mut config = params["config"].clone();
                config["effectiveApprovalMode"] = config["autoApprove"].clone();
                let plugin = params["activeClient"]["customizations"]
                    .as_array()
                    .and_then(|published| published.first())
                    .map(|published| {
                        json!({"uri":published["uri"],"nonce":published["nonce"],"clientId":client,"loaded":false})
                    });
                self.saved.sessions.insert(
                    session.clone(),
                    Session {
                        owner: client.clone(),
                        chat: session.replace("ahp-session:", "ahp-chat:"),
                        workspace: params["workingDirectories"].clone(),
                        config,
                        plugin: plugin.clone(),
                        ..Default::default()
                    },
                );
                if plugin.is_some() {
                    self.read(&session, "manifest", "plugin.json");
                }
                result(Value::Null)
            }
            "dispatchAction" => {
                let action = &params["action"];
                let channel = params["channel"].as_str().unwrap();
                match action["type"].as_str().unwrap() {
                    "chat/pendingMessageSet" => {
                        assert_eq!(action["kind"], "queued");
                        if self.require_own_plugin_for_queue {
                            let session = self
                                .saved
                                .sessions
                                .values()
                                .find(|s| s.chat == channel)
                                .unwrap();
                            let plugin = session.plugin.as_ref().unwrap();
                            assert_eq!(
                                plugin["clientId"],
                                client.as_str(),
                                "retired metadata cannot serve a new turn"
                            );
                            assert_eq!(plugin["loaded"], true);
                            assert!(
                                self.reads
                                    .iter()
                                    .any(|read| read["clientId"] == client.as_str()
                                        && read["purpose"] == "manifest"),
                                "new owner must serve its plugin before enqueue"
                            );
                        }
                        if self.race_external_on_queue {
                            let session = self
                                .saved
                                .sessions
                                .values_mut()
                                .find(|s| s.chat == channel)
                                .unwrap();
                            if let Some(prior) = session.turn.take() {
                                session.earlier.push(prior);
                            }
                            session.turn = Some(
                                json!({"id":"outside-racing-turn","message":{"text":"Outside work","model":{"id":MODEL,"config":{"thinkingLevel":"high"}}},"responseParts":[]}),
                            );
                            session.others.push("outside-service".into());
                            session.durable += 1;
                            self.hold_continuations = true;
                        }
                        let id = action["id"].as_str().unwrap().to_owned();
                        self.queue_submissions.push(params.clone());
                        assert!(
                            self.queued
                                .insert(
                                    id.clone(),
                                    json!({"channel":channel,"action":action,"clientId":client})
                                )
                                .is_none(),
                            "native must not resend pending messages"
                        );
                        let _ = sender.send(json!({"jsonrpc":"2.0","method":"action","params":{"channel":channel,"serverSeq":200+self.queue_submissions.len(),"origin":{"clientId":client,"clientSeq":params["clientSeq"]},"action":action}}));
                        if !self.hold_continuations {
                            self.consume_queued(&id);
                        }
                    }
                    "chat/turnStarted" => {
                        self.sends += 1;
                        let session = self
                            .saved
                            .sessions
                            .values_mut()
                            .find(|s| s.chat == channel)
                            .unwrap();
                        if self.complete_saved_submissions {
                            if let Some(prior) = session.turn.take() {
                                session.later.push(prior);
                            }
                        } else {
                            assert!(session.turn.is_none(), "one prompt per conversation");
                        }
                        session.turn = Some(
                            json!({"id":action["turnId"],"message":action["message"],"responseParts":[]}),
                        );
                        session.durable += 1;
                        if self.complete_saved_submissions {
                            let turn = session.turn.as_mut().unwrap();
                            turn["state"] = json!("complete");
                            turn["responseParts"] =
                                json!([{"kind":"markdown","content":"synthetic saved follow-up"}]);
                            session.recorded = Some(turn.clone());
                            let _=sender.send(json!({"jsonrpc":"2.0","method":"action","params":{"channel":channel,"serverSeq":100+self.sends,"action":{"type":"chat/turnComplete","turnId":action["turnId"]}}}));
                        }
                    }
                    "session/activeClientSet" => {
                        let published = &action["activeClient"]["customizations"][0];
                        self.publications.push(json!({"connection":client,"clientId":action["activeClient"]["clientId"],"nonce":published["nonce"],"clientSeq":params["clientSeq"]}));
                        let session = self.saved.sessions.get_mut(channel).unwrap();
                        // A client publishes only for itself, and only on a
                        // session it already owns or that nobody owns.
                        if (session.owner.is_empty() || session.owner == *client)
                            && action["activeClient"]["clientId"] == client.as_str()
                        {
                            session.owner = client.clone();
                            session.plugin = Some(
                                json!({"uri":published["uri"],"nonce":published["nonce"],"clientId":client,"loaded":false}),
                            );
                            self.read(channel, "manifest", "plugin.json");
                        }
                    }
                    other => panic!("unexpected mutation: {other}"),
                }
                None
            }
            "vscode/readSavedChat" => {
                self.saved_queries += 1;
                let reply = match self.saved_chat(params) {
                    Some(saved) => result(saved),
                    None => Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"unknown saved chat"}}),
                    ),
                };
                if std::mem::take(&mut self.defer_saved_read) {
                    self.deferred_saved_reply = Some((sender.clone(), reply.unwrap()));
                    None
                } else {
                    reply
                }
            }
            other => panic!("unexpected request: {other}"),
        }
    }
}

impl State {
    /// Models the documented queue's correlation event, not a fabricated
    /// stable turn ID: each consumption gets a distinct host-generated ID.
    fn consume_queued(&mut self, id: &str) {
        let queued = self.queued.remove(id).unwrap();
        let channel = queued["channel"].as_str().unwrap();
        let session = self
            .saved
            .sessions
            .values_mut()
            .find(|s| s.chat == channel)
            .unwrap();
        assert!(
            session
                .turn
                .as_ref()
                .is_none_or(|turn| turn["state"].is_string()),
            "queue cannot overwrite active work"
        );
        // Restoration changes the presented old history, not the identity of
        // a newly consumed contribution. Keep completed outside turns in order.
        session.earlier = Self::presented(session);
        session.later.clear();
        session.replay_id = None;
        session.omit_replay_reasoning = false;
        let turn_id = format!("host-{}", uuid::Uuid::new_v4());
        session.turn =
            Some(json!({"id":turn_id,"message":queued["action"]["message"],"responseParts":[]}));
        session.recorded = None;
        session.durable += 1;
        self.sends += 1;
        if !self.drop_consumption {
            let event = json!({"jsonrpc":"2.0","method":"action","params":{"channel":channel,"serverSeq":300+self.sends,"action":{"type":"chat/turnStarted","queuedMessageId":id,"turnId":turn_id,"message":queued["action"]["message"]}}});
            for connection in self.connections.values() {
                let _ = connection.send(event.clone());
            }
        }
    }
}

#[path = "support/continuation.rs"]
mod continuation;

struct Host {
    instance: String,
    socket: PathBuf,
    state: Arc<Mutex<State>>,
    accept: JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Host {
    fn start(directory: &Path, instance: &str, saved: Saved) -> Self {
        let socket = directory.join(format!("{instance}.sock"));
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(State {
            saved,
            ..Default::default()
        }));
        let shared = state.clone();
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(connection(stream, shared.clone()));
            }
        });
        Self {
            instance: instance.to_owned(),
            socket,
            state,
            accept,
        }
    }

    fn with<T>(&self, read: impl FnOnce(&mut State) -> T) -> T {
        read(&mut self.state.lock().unwrap())
    }

    fn saved(&self) -> Saved {
        self.with(|state| state.saved.clone())
    }

    /// The accepted turn ends. `record` says whether this host captured the
    /// original terminal turn, as a real host does for new work.
    fn finish(&self, session: &str, record: bool) {
        self.with(|state| {
            let session = state.saved.sessions.get_mut(session).unwrap();
            let turn = session.turn.as_mut().unwrap();
            turn["state"] = json!("complete");
            turn["responseParts"] = json!([{"kind":"markdown","content":"the review"}]);
            if record {
                session.recorded = Some(turn.clone());
            }
            session.durable += 1;
        });
    }

    /// The disconnect grace ends: the absent client is no longer active on
    /// the session, and its published plugin goes with it.
    fn expire(&self, session: &str) {
        self.with(|state| {
            let session = state.saved.sessions.get_mut(session).unwrap();
            session.owner.clear();
            session.plugin = None;
        });
    }

    /// Ordinary later work in an existing chat.
    fn append(&self, session: &str) {
        self.with(|state| {
            let session = state.saved.sessions.get_mut(session).unwrap();
            let id = format!("later-{}", session.later.len());
            session.later.push(json!({"id":id,"state":"complete","message":{"text":"A later question","model":{"id":MODEL}},"responseParts":[]}));
            session.durable += 1;
        });
    }
}

async fn connection(stream: UnixStream, state: Arc<Mutex<State>>) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (sender, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let mut client = String::new();
    loop {
        let frame = tokio::select! {
            frame = socket.next() => frame,
            Some(request) = outgoing.recv() => {
                if socket.send(Message::text(request.to_string())).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let Some(Ok(frame)) = frame else { break };
        let request: Value = match frame {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            Message::Close(_) => break,
            _ => continue,
        };
        let reply = state
            .lock()
            .unwrap()
            .respond(&mut client, &sender, &request);
        if let Some(reply) = reply {
            if socket.send(Message::text(reply.to_string())).await.is_err() {
                break;
            }
        }
    }
}

struct Fixture {
    _temp: TempDir,
    dir: PathBuf,
    cli: PathBuf,
    profile: PathBuf,
    plugin: PathBuf,
    control: PathBuf,
    /// Detached native processes this test started and must not leave behind.
    processes: Mutex<Vec<i32>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for pid in self.processes.lock().unwrap().drain(..) {
            // A recorded PID may have exited and been reused. Only a process
            // that is still this test's native executable is stopped.
            let ours = std::process::Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .is_ok_and(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .contains(env!("CARGO_BIN_EXE_agent-delegation"))
                });
            if ours {
                // SAFETY: kill takes plain integers and has no memory preconditions.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let cli = dir.join("code");
        fs::write(
            &cli,
            "#!/bin/sh\n[ \"$1 $2 $3\" = \"agent endpoints --user-data-dir\" ] || exit 1\nexec /bin/cat \"$4/endpoints.json\"\n",
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let profile = dir.join("profile");
        let plugin = dir.join("plugin");
        fs::create_dir_all(plugin.join("skills/rule")).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(plugin.join("plugin.json"), r#"{"name":"reviews"}"#).unwrap();
        fs::write(plugin.join("skills/rule/SKILL.md"), SKILL).unwrap();
        Self {
            control: dir.join("control"),
            _temp: temp,
            dir,
            cli,
            profile,
            plugin,
            processes: Mutex::new(Vec::new()),
        }
    }

    fn host(&self, instance: &str, saved: Saved) -> Host {
        Host::start(&self.dir, instance, saved)
    }

    /// What the editor CLI reports for this profile.
    fn publish(&self, hosts: &[&Host]) {
        let endpoints = hosts.iter().map(|host| {
            json!({"type":"editor","pid":1,"instanceId":host.instance,"connectionToken":"fixture","endpoint":{"type":"socket","path":host.socket}})
        }).collect::<Vec<_>>();
        fs::write(
            self.profile.join("endpoints.json"),
            json!({"endpoints":endpoints}).to_string(),
        )
        .unwrap();
    }

    fn runtime(&self, instance: &str) -> Value {
        json!({"cli":self.cli,"profile":self.profile,"instanceId":instance})
    }

    /// A route file. `instance` names a per-chat editor, as routes did before
    /// a shared runtime; without it the route declares the shared runtime.
    fn route(&self, name: &str, instance: Option<&str>, skills: bool) -> PathBuf {
        let mut route = json!({"workspace":self.dir,"provider":PROVIDER,"model":{"id":MODEL,"thinkingLevel":"high"},"sessionPolicy":{"isolation":"folder","mode":"interactive","autoApprove":"autoApprove"}});
        match instance {
            Some(instance) => {
                route["cli"] = json!(self.cli);
                route["profile"] = json!(self.profile);
                route["instanceId"] = json!(instance);
            }
            None => route["runtime"] = json!("shared"),
        }
        if skills {
            route["pluginRoot"] = json!(self.plugin);
            route["pluginRevision"] = json!("r1");
            route["requiredSkills"] = json!(["rule"]);
        }
        let path = self.dir.join(format!("{name}.json"));
        fs::write(&path, route.to_string()).unwrap();
        path
    }

    async fn native(&self, arguments: &[&str], request: Option<&Value>) -> Result<Value, String> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-delegation"));
        command.args(arguments).kill_on_drop(true);
        if let Some(request) = request {
            let path = self
                .dir
                .join(format!("request-{}.json", uuid::Uuid::new_v4()));
            fs::write(&path, request.to_string()).unwrap();
            command.arg(path);
        }
        let output = command.output().await.unwrap();
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        Ok(serde_json::from_slice(&output.stdout).unwrap())
    }

    async fn admission(&self, verb: &str, request: Value) -> Result<Value, String> {
        self.native(
            &["ahp", "admission", verb, self.control.to_str().unwrap()],
            Some(&request),
        )
        .await
    }

    async fn scope(&self) -> Value {
        self.native(
            &["ahp", "admission", "status", self.control.to_str().unwrap()],
            None,
        )
        .await
        .unwrap()
    }

    async fn resume(&self) -> Value {
        let scope = self.scope().await;
        self.admission(
            "resume",
            json!({"expectedRevision":scope["revision"],"pauseId":scope["pause"]["id"]}),
        )
        .await
        .unwrap()
    }

    async fn pause(&self) -> Value {
        let scope = self.scope().await;
        self.admission(
            "pause",
            json!({"expectedRevision":scope["revision"],"pauseId":uuid::Uuid::new_v4().to_string(),"reason":"coordinator checkpoint"}),
        )
        .await
        .unwrap()
    }

    async fn action(&self, verb: &str, store: &Path, request: Value) -> Value {
        self.native(&["action", verb, store.to_str().unwrap()], Some(&request))
            .await
            .unwrap()
    }

    async fn status(&self, store: &Path, reference: &Value) -> Value {
        let status = self
            .action("status", store, json!({"action":reference}))
            .await;
        if let Some(pid) = status["owner"]["pid"].as_i64().filter(|pid| *pid > 1) {
            self.processes.lock().unwrap().push(pid as i32);
        }
        status
    }

    /// One start through the same commands the Glade bridge issues.
    async fn start(&self, store: &Path, call: &str, route: &Path, join: bool) -> Work {
        let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":call,"recordedInput":{"prompt":"Review the change"}});
        let mut prepare = json!({"original":original,"keys":["review"]});
        if join {
            prepare["sharedControl"] = json!(self.control);
        }
        self.action("prepare", store, prepare).await;
        let outcome = self
            .action("launch", store, json!({"original":original,"key":"review","kind":"start","target":"work","config":route,"prompt":"Review the change"}))
            .await;
        assert_eq!(outcome["status"], "accepted", "{outcome}");
        let reference = outcome["action"].clone();
        let record = store
            .join(reference["operation"].as_str().unwrap())
            .join("record.json");
        let action = journal(&record)["actions"]["review"].clone();
        self.status(store, &reference).await;
        Work {
            store: store.to_owned(),
            reference,
            record,
            action,
        }
    }
}

/// One started review: its reference and what the journal captured for it.
struct Work {
    store: PathBuf,
    reference: Value,
    record: PathBuf,
    action: Value,
}

impl Work {
    fn session(&self) -> &str {
        self.action["session"].as_str().unwrap()
    }
}

fn journal(record: &Path) -> Value {
    serde_json::from_slice(&fs::read(record).unwrap()).unwrap()
}

fn kill(pid: &Value) {
    // SAFETY: kill takes plain integers and has no memory preconditions.
    assert_eq!(
        unsafe { libc::kill(pid.as_i64().unwrap() as i32, libc::SIGKILL) },
        0
    );
}

/// Poll until `read` yields a value, or fail with what was last seen.
async fn eventually<T, F: Future<Output = Result<T, String>>>(
    what: &str,
    mut read: impl FnMut() -> F,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match read().await {
            Ok(value) => return value,
            Err(seen) if Instant::now() >= deadline => panic!("{what}: {seen}"),
            Err(_) => sleep(Duration::from_millis(50)).await,
        }
    }
}

async fn owner_state(fixture: &Fixture, work: &Work, wanted: &str) -> Value {
    let status = eventually(wanted, || async move {
        let status = fixture.status(&work.store, &work.reference).await;
        if status["owner"]["state"] == wanted {
            Ok(status)
        } else {
            Err(status.to_string())
        }
    })
    .await;
    if wanted == "stopped" {
        // `action status` reports "stopped" as soon as a terminal result is
        // recorded, even while the owner process is still tearing down and
        // holding its lifetime lock file. Wait for the OS lock to actually
        // release so follow-up continuations never race owner exit.
        let op_dir = work.record.parent().unwrap();
        eventually("owner lock released", || async move {
            for entry in fs::read_dir(op_dir).map_err(|e| e.to_string())? {
                let path = entry.map_err(|e| e.to_string())?.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with("owner-") && name.ends_with(".lock") {
                    let file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)
                        .map_err(|e| e.to_string())?;
                    file.try_lock_shared()
                        .map_err(|_| format!("owner lock still held: {}", path.display()))?;
                }
            }
            Ok(())
        })
        .await;
    }
    status
}

async fn collected(fixture: &Fixture, work: &Work) -> Value {
    eventually("terminal result", || async move {
        let result = fixture
            .action("result", &work.store, json!({"assignment":work.reference}))
            .await;
        if result["status"] == "terminal" {
            Ok(result)
        } else {
            Err(result.to_string())
        }
    })
    .await
}

fn decisions(report: &Value) -> Vec<&str> {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["decision"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn nested_new_stores_need_no_precreated_parent_for_join_or_enrollment() {
    for mode in ["join", "enroll", "extend"] {
        let fixture = Fixture::new();
        if mode != "enroll" {
            fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[fixture.dir.join("member")],"runtime":fixture.runtime("g1")})).await.unwrap();
        }
        // Existing ancestor aliases are supported, but membership uses the
        // resolved path rather than an alternate spelling of the same store.
        std::os::unix::fs::symlink(&fixture.dir, fixture.dir.join("alias")).unwrap();
        let root = fixture.dir.join("alias/new/nested/store");
        let resolved = fixture.dir.join("new/nested/store");
        assert!(!root.parent().unwrap().exists());
        if mode == "join" {
            let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"nested","recordedInput":{}});
            let prepared = fixture
                .action(
                    "prepare",
                    &root,
                    json!({"original":original,"keys":["review"],"sharedControl":fixture.control}),
                )
                .await;
            assert!(
                root.join(prepared["operation"].as_str().unwrap())
                    .join("record.json")
                    .is_file()
            );
        } else {
            fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":if mode == "extend" {Some(0)} else {None},"stores":[root],"runtime":fixture.runtime("g1")})).await.unwrap();
        }
        let state = fixture.scope().await;
        assert!(
            state["stores"]
                .as_array()
                .unwrap()
                .contains(&json!(resolved))
        );
        for marker in [
            ".admission.json",
            ".admission-required.json",
            ".runtime-required.json",
        ] {
            assert!(root.join(marker).is_file());
        }
    }
}

#[tokio::test]
async fn nested_store_validation_does_not_create_paths_before_scope_checks() {
    for mode in ["join", "enroll"] {
        for invalid in [
            "control-overlap",
            "member-overlap",
            "ancestor-alias-overlap",
            "store-link",
            "missing-control",
            "parent-traversal",
        ] {
            let fixture = Fixture::new();
            let member = fixture.dir.join("member");
            fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[member],"runtime":fixture.runtime("g1")})).await.unwrap();
            let (root, forbidden) = match invalid {
                "control-overlap" => (
                    fixture.control.join("new/deep/store"),
                    fixture.control.join("new"),
                ),
                "member-overlap" => (member.join("new/deep/store"), member.join("new")),
                "ancestor-alias-overlap" => {
                    let alias = fixture.dir.join("alias");
                    std::os::unix::fs::symlink(&member, &alias).unwrap();
                    (alias.join("new/deep/store"), member.join("new"))
                }
                "store-link" => {
                    let target = fixture.dir.join("target");
                    fs::create_dir(&target).unwrap();
                    let alias = fixture.dir.join("alias");
                    std::os::unix::fs::symlink(&target, &alias).unwrap();
                    (alias, target.join(".admission.json"))
                }
                "parent-traversal" => (
                    fixture.dir.join("missing/../new/deep/store"),
                    fixture.dir.join("missing"),
                ),
                "missing-control" => {
                    fs::remove_file(fixture.control.join("control.json")).unwrap();
                    (fixture.dir.join("new/deep/store"), fixture.dir.join("new"))
                }
                _ => unreachable!(),
            };
            let control_before = fs::read(fixture.control.join("control.json")).ok();
            let outcome = if mode == "join" {
                let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"invalid","recordedInput":{}});
                fixture.native(&["action", "prepare", root.to_str().unwrap()], Some(&json!({"original":original,"keys":["review"],"sharedControl":fixture.control}))).await
            } else {
                fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":0,"stores":[root],"runtime":fixture.runtime("g1")})).await
            };
            assert!(outcome.is_err(), "{mode}/{invalid}: {outcome:?}");
            assert!(!forbidden.exists(), "{mode}/{invalid}");
            assert!(!fixture.dir.join("new").exists(), "{mode}/{invalid}");
            assert_eq!(
                fs::read(fixture.control.join("control.json")).ok(),
                control_before,
                "{mode}/{invalid}"
            );
        }
    }
}

#[tokio::test]
async fn an_enrolled_callers_prepare_and_launch_retain_unavailable_admission() {
    for damage in [
        "missing-control",
        "empty-control",
        "uncommitted",
        "corrupt-control",
        "missing-directory",
        "missing-binding",
        "missing-required",
        "missing-runtime",
        "paused-missing-runtime",
        "missing-evidence",
        "changed-evidence",
    ] {
        let fixture = Fixture::new();
        fs::write(
            &fixture.cli,
            "#!/bin/sh\nprintf contacted > \"$0.called\"\nexit 1\n",
        )
        .unwrap();
        let mut store = fixture.dir.join("reviews");
        let enrolled = fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":fixture.runtime("g1")})).await.unwrap();
        if damage != "paused-missing-runtime" {
            fixture.resume().await;
        }
        let old = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"prior","recordedInput":{"prompt":"Earlier work"}});
        if !matches!(damage, "empty-control" | "uncommitted") {
            fixture
                .action(
                    "prepare",
                    &store,
                    json!({"original":old,"keys":["review"],"sharedControl":fixture.control}),
                )
                .await;
        }
        if damage == "uncommitted" {
            // A complete interrupted declaration is enough to retain refusal,
            // but proves neither membership nor permission to dispatch.
            let fresh = fixture.dir.join("interrupted");
            fs::create_dir(&fresh).unwrap();
            for name in [
                ".admission.json",
                ".admission-required.json",
                ".runtime-required.json",
            ] {
                fs::copy(store.join(name), fresh.join(name)).unwrap();
            }
            store = fresh;
        }
        let evidence = fixture
            .control
            .join(enrolled["runtime"]["evidence"]["file"].as_str().unwrap());
        match damage {
            "missing-control" | "empty-control" | "uncommitted" => {
                fs::remove_file(fixture.control.join("control.json")).unwrap()
            }
            "corrupt-control" => {
                fs::write(fixture.control.join("control.json"), b"broken").unwrap()
            }
            "missing-directory" => fs::remove_dir_all(&fixture.control).unwrap(),
            "missing-binding" => fs::remove_file(store.join(".admission.json")).unwrap(),
            "missing-required" => fs::remove_file(store.join(".admission-required.json")).unwrap(),
            "missing-runtime" | "paused-missing-runtime" => {
                fs::remove_file(store.join(".runtime-required.json")).unwrap()
            }
            "missing-evidence" => fs::remove_file(evidence).unwrap(),
            "changed-evidence" => fs::write(evidence, b"{}").unwrap(),
            _ => unreachable!(),
        }
        let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"after-damage","recordedInput":{"prompt":"Review the change"}});
        let prepared = fixture
            .native(
                &["action", "prepare", store.to_str().unwrap()],
                Some(
                    &json!({"original":original,"keys":["review"],"sharedControl":fixture.control}),
                ),
            )
            .await
            .expect(damage);
        // Even a missing route cannot replace the admission diagnosis.
        let request = json!({"original":original,"key":"review","kind":"start","target":"work","config":fixture.dir.join("absent-route.json"),"prompt":"Review the change"});
        let outcome = fixture.action("launch", &store, request.clone()).await;
        assert_eq!(outcome["status"], "not-dispatched", "{damage}: {outcome}");
        let status = fixture.status(&store, &outcome["action"]).await;
        assert_eq!(
            status["owner"]["setupFailure"]["code"], "admission-unavailable",
            "{damage}: {status}"
        );
        let path = store
            .join(prepared["operation"].as_str().unwrap())
            .join("record.json");
        let before = fs::read(&path).unwrap();
        let record = journal(&path);
        assert!(
            record["actions"].as_object().unwrap().is_empty(),
            "{damage}"
        );
        assert_eq!(
            record["rejections"].as_object().unwrap().len(),
            1,
            "{damage}"
        );
        assert_eq!(
            fixture.action("launch", &store, request).await,
            outcome,
            "{damage}"
        );
        assert_eq!(fs::read(path).unwrap(), before, "{damage}");
        assert!(!fixture.dir.join("code.called").exists(), "{damage}");
        if damage == "uncommitted" {
            assert!(!fixture.control.join("control.json").exists());
        }
    }
}

#[tokio::test]
async fn prepare_refuses_unenrolled_broken_or_contradictory_controls() {
    for damage in [
        "fresh",
        "partial-join",
        "different-control",
        "contradictory",
    ] {
        let fixture = Fixture::new();
        let member = fixture.dir.join("member");
        fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[member],"runtime":fixture.runtime("g1")})).await.unwrap();
        let store = if matches!(damage, "different-control" | "contradictory") {
            member.clone()
        } else {
            fixture.dir.join("fresh")
        };
        if damage == "partial-join" {
            fs::create_dir(&store).unwrap();
            fs::copy(
                member.join(".runtime-required.json"),
                store.join(".runtime-required.json"),
            )
            .unwrap();
        }
        if damage == "contradictory" {
            let path = store.join(".admission-required.json");
            let mut declaration = journal(&path);
            declaration["scopeId"] = json!("another-scope");
            fs::write(path, declaration.to_string()).unwrap();
        }
        fs::remove_file(fixture.control.join("control.json")).unwrap();
        let control = if damage == "different-control" {
            fixture.dir.join("another-control")
        } else {
            fixture.control.clone()
        };
        let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"unregistered","recordedInput":{}});
        assert!(
            fixture
                .native(
                    &["action", "prepare", store.to_str().unwrap()],
                    Some(&json!({"original":original,"keys":["review"],"sharedControl":control}))
                )
                .await
                .is_err(),
            "{damage}"
        );
        if store.exists() {
            assert!(
                fs::read_dir(&store).unwrap().all(|entry| !entry
                    .unwrap()
                    .file_type()
                    .unwrap()
                    .is_dir()),
                "{damage}"
            );
        }
    }
}

#[tokio::test]
async fn damaged_generation_evidence_refuses_resume_and_new_members() {
    for missing in [false, true] {
        let fixture = Fixture::new();
        let store = fixture.dir.join("member");
        let enrolled = fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":fixture.runtime("g1")})).await.unwrap();
        let before = fs::read(fixture.control.join("control.json")).unwrap();
        let evidence = fixture
            .control
            .join(enrolled["runtime"]["evidence"]["file"].as_str().unwrap());
        if missing {
            fs::remove_file(evidence).unwrap();
        } else {
            fs::write(evidence, b"{}").unwrap();
        }
        assert!(fixture.admission("resume", json!({"expectedRevision":enrolled["revision"],"pauseId":enrolled["pause"]["id"]})).await.is_err());
        let fresh = fixture.dir.join("fresh");
        let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"fresh","recordedInput":{}});
        assert!(fixture.native(&["action", "prepare", fresh.to_str().unwrap()], Some(&json!({"original":original,"keys":["review"],"sharedControl":fixture.control}))).await.is_err());
        assert!(!fresh.exists());
        assert_eq!(
            fs::read(fixture.control.join("control.json")).unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn an_owner_failure_before_recording_is_a_launch_error() {
    let fixture = Fixture::new();
    let store = fixture.dir.join("legacy");
    let original = json!({"reference":{"runId":"run","stepId":"review"},"submissionId":"submission","callId":"broken-route","recordedInput":{}});
    let prepared = fixture
        .action(
            "prepare",
            &store,
            json!({"original":original,"keys":["review"]}),
        )
        .await;
    let path = store
        .join(prepared["operation"].as_str().unwrap())
        .join("record.json");
    let before = fs::read(&path).unwrap();
    // The detached child fails before claiming an action. A missing route
    // would instead produce a valid, durable invalid-route rejection.
    fs::create_dir(
        path.parent()
            .unwrap()
            .join(format!("owner-{:x}.lock", Sha256::digest(b"review"))),
    )
    .unwrap();
    let outcome = fixture.native(&["action", "launch", store.to_str().unwrap()], Some(&json!({"original":original,"key":"review","kind":"start","target":"work","config":fixture.dir.join("missing-route.json"),"prompt":"Review the change"}))).await;
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_startup_never_borrows_the_dead_owners_readiness() {
    let fixture = Fixture::new();
    let host = fixture.host("g1", Saved::default());
    fixture.publish(&[&host]);
    let store = fixture.dir.join("reviews");
    fixture
        .admission(
            "enroll",
            json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":fixture.runtime("g1")}),
        )
        .await
        .unwrap();
    fixture.resume().await;
    let route = fixture.route("skilled", None, true);
    let work = fixture.start(&store, "call-1", &route, false).await;
    let mut previous = owner_state(&fixture, &work, "running").await;
    let original = fs::read(&work.record).unwrap();
    let scoped = json!({"version":1,"actions":[{"store":store,"action":work.reference}]});

    // Cover both an original owner and an earlier recovered service: neither
    // one's PID or readiness belongs to the worker currently checking the host.
    for generation in 1..=2 {
        kill(&previous["owner"]["pid"]);
        owner_state(&fixture, &work, "needs-recovery").await;
        host.with(|state| state.defer_saved_read = true);
        let inspect_startup = async {
            eventually("recovery passive read is held", || async {
                host.with(|state| {
                    state
                        .deferred_saved_reply
                        .as_ref()
                        .map(|_| ())
                        .ok_or_else(|| "recovery has not requested saved history".into())
                })
            })
            .await;
            // Both local observations must finish while the network reply is
            // withheld. A journal guard held over that await would deadlock.
            let observations = tokio::time::timeout(Duration::from_secs(5), async {
                let status = fixture.status(&store, &work.reference).await;
                let repeated = fixture.admission("recover", scoped.clone()).await.unwrap();
                (status, repeated)
            })
            .await;
            let (sender, reply) = host.with(|state| state.deferred_saved_reply.take().unwrap());
            sender.send(reply).unwrap();
            observations.expect("local status/recover must not wait for a host read")
        };
        let (restored, (starting, repeated)) = tokio::join!(
            fixture.admission("recover", scoped.clone()),
            inspect_startup
        );
        let restored = restored.unwrap();
        // Track the actual replacement before asserting intermediate snapshots,
        // so a failing regression still cleans up its detached worker.
        let serving = fixture.status(&store, &work.reference).await;
        for status in [&starting, &repeated["actions"][0]["status"]] {
            assert_ne!(status["owner"]["pid"], previous["owner"]["pid"], "{status}");
            assert_eq!(status["owner"]["pid"], serving["owner"]["pid"]);
            assert_eq!(status["owner"]["connected"], false);
            assert_eq!(status["owner"]["transportConnected"], false);
            assert_eq!(status["owner"]["skills"], "unavailable");
            assert_eq!(status["observation"]["state"], "unknown");
            assert_eq!(status["owner"]["recovery"]["outcome"], "checking");
            assert_eq!(status["owner"]["service"], previous["owner"]["service"]);
        }
        assert_eq!(decisions(&repeated), ["starting"]);
        assert_eq!(decisions(&restored), ["restored"]);
        assert_eq!(serving["owner"]["service"]["generation"], generation);
        assert!(serving["owner"]["service"]["readyAt"].is_string());
        assert_eq!(serving["owner"]["skills"], "serving");
        assert_eq!(fs::read(&work.record).unwrap(), original);
        assert_eq!(host.with(|state| (state.creates, state.sends)), (1, 1));
        previous = serving;
    }
    host.finish(work.session(), true);
    collected(&fixture, &work).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_owner_is_replaced_by_one_service_that_never_dispatches() {
    let owned = Fixture::new();
    let fixture = &owned;
    let host = fixture.host("g1", Saved::default());
    fixture.publish(&[&host]);
    let store = fixture.dir.join("reviews");
    let enrolled = fixture
        .admission(
            "enroll",
            json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":fixture.runtime("g1")}),
        )
        .await
        .unwrap();
    assert_eq!(enrolled["state"], "paused");
    fixture.resume().await;

    let route = fixture.route("skilled", None, true);
    let work = fixture.start(&store, "call-1", &route, false).await;
    let running = owner_state(fixture, &work, "running").await;
    assert_eq!(running["owner"]["skills"], "serving");
    assert_eq!(running["owner"]["bindingGeneration"], 1);
    assert!(running["owner"].get("service").is_none());
    let original_nonce = host.with(|state| {
        state.saved.sessions[work.session()].plugin.clone().unwrap()["nonce"].clone()
    });

    // The caller is gone. Now only the service owner dies.
    kill(&running["owner"]["pid"]);
    owner_state(fixture, &work, "needs-recovery").await;
    // An author's reads observe. They repair nothing and publish nothing.
    let subscriptions = host.with(|state| state.subscriptions.len());
    let reconciled = fixture
        .action("reconcile", &work.store, json!({"action":work.reference}))
        .await;
    assert_eq!(reconciled["status"], "accepted");
    assert_eq!(reconciled["observed"]["binding"]["generation"], 1);
    assert_eq!(host.with(|state| state.subscriptions.len()), subscriptions);
    assert_eq!(
        fixture
            .action("result", &work.store, json!({"assignment":work.reference}))
            .await["status"],
        "unknown"
    );
    let dead = fixture.status(&work.store, &work.reference).await;
    assert_eq!(dead["owner"]["state"], "needs-recovery");
    assert_eq!(dead["owner"]["skills"], "unavailable");
    assert!(host.with(|state| state.publications.is_empty()));

    let scoped =
        json!({"version":1,"actions":[{"store":enrolled["stores"][0],"action":work.reference}]});
    // A session another client is active on is not taken from it.
    host.with(|state| {
        state
            .saved
            .sessions
            .get_mut(work.session())
            .unwrap()
            .others
            .push("another-client".into())
    });
    let refused = fixture.admission("recover", scoped.clone()).await.unwrap();
    assert_eq!(decisions(&refused), ["refused"], "{refused}");
    assert_eq!(refused["actions"][0]["reason"], "unrelated-active-client");
    host.with(|state| {
        state
            .saved
            .sessions
            .get_mut(work.session())
            .unwrap()
            .others
            .clear()
    });

    // Two coordinator requests at once, one scoped to the exact reference.
    let (first, second) = tokio::join!(
        fixture.admission("recover", json!({"version":1})),
        fixture.admission("recover", scoped.clone())
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    let both = [decisions(&first), decisions(&second)].concat();
    assert!(both.contains(&"restored"), "{first} {second}");
    assert!(
        both.iter()
            .all(|decision| matches!(*decision, "restored" | "running" | "starting")),
        "{first} {second}"
    );
    let serving = owner_state(fixture, &work, "running").await;
    assert_eq!(serving["owner"]["service"]["generation"], 1);
    assert_eq!(serving["owner"]["service"]["pluginBaseline"], "original");
    assert!(serving["owner"]["service"]["readyAt"].is_string());
    assert_eq!(serving["owner"]["skills"], "serving");
    assert_ne!(serving["owner"]["pid"], running["owner"]["pid"]);
    // Within the host's disconnect grace the session still holds the
    // original client's plugin. Connecting as that client is what moves the
    // host's reads to the replacement; nothing is published again.
    assert!(host.with(|state| state.publications.is_empty()));
    // Asking again finds the live service and leaves it alone.
    let again = fixture.admission("recover", scoped.clone()).await.unwrap();
    assert_eq!(decisions(&again), ["running"]);

    // A skill read made only now is answered by the replacement process.
    let late = |host: &Host, purpose: &'static str| {
        host.with(|state| state.read(work.session(), purpose, "skills/rule/SKILL.md"));
    };
    let answered = |purpose: &'static str| {
        let host = &host;
        async move {
            eventually(purpose, || async move {
                host.with(|state| {
                    state
                        .reads
                        .iter()
                        .find(|read| read["purpose"] == purpose)
                        .cloned()
                        .ok_or_else(|| format!("{:?}", state.reads))
                })
            })
            .await
        }
    };
    late(&host, "after-first-recovery");
    let read = answered("after-first-recovery").await;
    assert_eq!(read["body"], SKILL);
    assert_eq!(read["clientId"], work.action["clientId"]);

    // The replacement dies too, and this time the host's grace runs out
    // before anyone recovers: the session no longer holds the plugin.
    kill(&serving["owner"]["pid"]);
    owner_state(fixture, &work, "needs-recovery").await;
    host.expire(work.session());
    let second = fixture.admission("recover", scoped).await.unwrap();
    assert_eq!(decisions(&second), ["restored"], "{second}");
    let replaced = owner_state(fixture, &work, "running").await;
    assert_eq!(replaced["owner"]["service"]["generation"], 2);
    // The plugin is republished once, as the original client, with the
    // captured nonce unchanged and a sequence no earlier process used.
    let publications = host.with(|state| state.publications.clone());
    assert_eq!(publications.len(), 1, "{publications:?}");
    assert_eq!(publications[0]["clientId"], work.action["clientId"]);
    assert_eq!(publications[0]["nonce"], original_nonce);
    assert_eq!(publications[0]["clientSeq"], 3);
    late(&host, "after-second-recovery");
    assert_eq!(answered("after-second-recovery").await["body"], SKILL);
    // The service samples its counters between polls, so they follow shortly.
    let served = &work;
    eventually("recorded reads", || async move {
        let status = fixture.status(&served.store, &served.reference).await;
        if status["owner"]["resourceReads"].as_u64() >= Some(2) {
            Ok(())
        } else {
            Err(status.to_string())
        }
    })
    .await;

    // The original turn finishes and its exact result is collected.
    host.finish(work.session(), true);
    let result = collected(fixture, &work).await;
    assert_eq!(result["turn"]["id"], work.action["turnId"]);
    assert_eq!(result["turnId"], work.action["turnId"]);
    assert_eq!(result["turn"]["responseParts"][0]["content"], "the review");
    owner_state(fixture, &work, "stopped").await;

    // Throughout: one conversation, one prompt, and the captured identity.
    assert_eq!(host.with(|state| (state.creates, state.sends)), (1, 1));
    let recorded = journal(&work.record)["actions"]["review"].clone();
    for field in [
        "turnId",
        "clientId",
        "clientSeq",
        "session",
        "owner",
        "routeDigest",
    ] {
        assert_eq!(recorded[field], work.action[field], "{field}");
    }
    assert_eq!(recorded["clientSeq"], 1);
    assert_eq!(
        host.with(|state| state.subscriptions.len()),
        subscriptions,
        "recovery, skill reloading and collection must not ordinary-subscribe"
    );
    host.with(|state| {
        assert!(state.initial_subscriptions.iter().all(|channels| {
            channels.as_array().unwrap().iter().all(|channel| {
                channel == "ahp-root://" || channel.as_str().unwrap().starts_with("ahp-session:/")
            })
        }))
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn later_chat_activity_serves_resources_without_relabeling_the_original_turn() {
    let fixture = Fixture::new();
    let host = fixture.host("g1", Saved::default());
    fixture.publish(&[&host]);
    let store = fixture.dir.join("reviews");
    let enrolled = fixture.admission("enroll", json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":fixture.runtime("g1")})).await.unwrap();
    fixture.resume().await;
    let route = fixture.route("skilled", None, true);
    let work = fixture.start(&store, "call-1", &route, false).await;
    let owner = owner_state(&fixture, &work, "running").await;
    kill(&owner["owner"]["pid"]);
    owner_state(&fixture, &work, "needs-recovery").await;
    let subscriptions = host.with(|state| state.subscriptions.len());
    let recover =
        json!({"version":1,"actions":[{"store":enrolled["stores"][0],"action":work.reference}]});

    // Missing cache never triggers a restoring subscription to find activity.
    host.with(|state| {
        state
            .saved
            .sessions
            .get_mut(work.session())
            .unwrap()
            .uncached = true
    });
    let unavailable = fixture.admission("recover", recover.clone()).await.unwrap();
    assert_eq!(decisions(&unavailable), ["refused"]);
    assert_eq!(unavailable["actions"][0]["reason"], "turn-unobserved");
    assert_eq!(host.with(|state| state.subscriptions.len()), subscriptions);

    // A replay can project the original as cancelled while a different turn
    // is now active. That permits original resource service, not a result or
    // an assertion that this accepted turn is still running.
    let later = json!({"id":"different-later-turn","message":{"text":"later work","model":{"id":MODEL}},"responseParts":[]});
    host.with(|state| {
        let session = state.saved.sessions.get_mut(work.session()).unwrap();
        session.uncached = false;
        session.turn.as_mut().unwrap()["state"] = json!("cancelled");
        session.later.push(later.clone());
        session.durable += 1;
    });
    let recovered = fixture.admission("recover", recover).await.unwrap();
    assert_eq!(decisions(&recovered), ["restored"], "{recovered}");
    let result = fixture
        .action("result", &work.store, json!({"assignment":work.reference}))
        .await;
    assert_eq!(result["status"], "unknown");
    assert_eq!(result["savedReplay"]["terminalEvidence"], "unconfirmed");
    assert_eq!(result["savedReplay"]["turn"]["id"], work.action["turnId"]);
    assert!(journal(&work.record)["actions"]["review"]["terminal"].is_null());

    // Only a host checkpoint naming the original accepted ID settles it.
    host.finish(work.session(), true);
    let result = collected(&fixture, &work).await;
    assert_eq!(result["turn"]["id"], work.action["turnId"]);
    owner_state(&fixture, &work, "stopped").await;
    assert_eq!(
        host.with(|state| state.saved.sessions[work.session()].later.clone()),
        [later]
    );
    assert_eq!(host.with(|state| (state.creates, state.sends)), (1, 1));
    assert_eq!(host.with(|state| state.subscriptions.len()), subscriptions);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_follows_the_latest_checkpoint_and_original_references_still_collect() {
    let owned = Fixture::new();
    let fixture = &owned;
    let source = fixture.host("g1", Saved::default());
    fixture.publish(&[&source]);

    // A populated store whose work predates any registration.
    let store = fixture.dir.join("reviews");
    let legacy = fixture.route("legacy", Some("g1"), false);
    let finished = fixture.start(&store, "call-1", &legacy, false).await;
    source.finish(finished.session(), true);
    let first_result = collected(fixture, &finished).await;
    owner_state(fixture, &finished, "stopped").await;
    let stranded = fixture.start(&store, "call-2", &legacy, false).await;
    let owner = owner_state(fixture, &stranded, "running").await;
    kill(&owner["owner"]["pid"]);
    owner_state(fixture, &stranded, "needs-recovery").await;
    let bytes = [&finished, &stranded].map(|work| fs::read(&work.record).unwrap());

    // It enrolls only against the runtime its unfinished work lives on.
    let enroll = |runtime: Value| {
        fixture.admission(
            "enroll",
            json!({"version":1,"scopeId":"reviews","expectedRevision":null,"stores":[store],"runtime":runtime}),
        )
    };
    assert!(enroll(fixture.runtime("another")).await.is_err());
    assert!(!store.join(".runtime-required.json").exists());
    let enrolled = enroll(fixture.runtime("g1")).await.unwrap();
    assert_eq!(enrolled["recordsUnchanged"], true);
    assert_eq!(enrolled["legacyProcessesRespectGate"], false);
    for (work, bytes) in [&finished, &stranded].into_iter().zip(&bytes) {
        assert_eq!(&fs::read(&work.record).unwrap(), bytes);
    }
    assert_eq!(collected(fixture, &finished).await, first_result);

    // Unreviewed unfinished work is not a drained population.
    let checkpoint = |retained: Value| async move {
        let scope = fixture.scope().await;
        fixture
            .admission(
                "checkpoint",
                json!({"version":1,"expectedRevision":scope["revision"],"retainedActions":retained}),
            )
            .await
            .unwrap()
    };
    let blocked = checkpoint(json!([])).await;
    assert_eq!(blocked["ready"], false);
    assert_eq!(
        blocked["blockers"][0]["reason"],
        "unresolved-action-needs-review"
    );
    // Each checkpoint reviews the stranded journal as it is at that moment.
    let retained = || {
        let reviewed = format!("{:x}", Sha256::digest(fs::read(&stranded.record).unwrap()));
        json!([{"store":enrolled["stores"][0],"operation":stranded.reference["operation"],"key":"review","recordSha256":reviewed,"reason":"Accepted; its owner stopped before a result"}])
    };
    // Reviewing an unresolved journal cannot override known active remote work.
    let active = checkpoint(retained()).await;
    assert_eq!(active["ready"], false);
    assert!(
        active["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["reason"] == "recorded-chat-active")
    );
    // A genuinely absent runtime cache remains explicit unknown. Reading the
    // durable transcript must not materialize it just to decide whether to drain.
    source.with(|state| {
        state
            .saved
            .sessions
            .get_mut(stranded.session())
            .unwrap()
            .uncached = true
    });
    let before = checkpoint(retained()).await;
    assert_eq!(before["ready"], true, "{before}");
    assert_eq!(before["chats"], 2);
    assert!(
        before["remoteActivity"]["chats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| chat["session"] == stranded.session() && chat["activity"] == "unknown")
    );
    assert_eq!(before["remoteActivity"]["queue"], "unreported");
    let at_first_checkpoint = source.saved();

    // Ordinary work continues: a new caller's empty store joins on its first
    // start, and an existing chat gains a later turn.
    fixture.resume().await;
    let joined = fixture.dir.join("later-caller");
    let shared = fixture.route("shared", None, false);
    let newer = fixture.start(&joined, "call-3", &shared, true).await;
    source.finish(newer.session(), true);
    collected(fixture, &newer).await;
    owner_state(fixture, &newer, "stopped").await;
    source.append(finished.session());
    assert_eq!(fixture.scope().await["stores"].as_array().unwrap().len(), 2);
    fixture.pause().await;

    // Settled action journals still cover later active work in the same chat.
    source.with(|state| {
        let session = state.saved.sessions.get_mut(finished.session()).unwrap();
        session
            .later
            .last_mut()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("state");
    });
    let later_active = checkpoint(retained()).await;
    assert_eq!(later_active["ready"], false);
    assert!(
        later_active["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["reason"] == "recorded-chat-active"
                && blocker["session"] == finished.session())
    );
    source.with(|state| {
        state
            .saved
            .sessions
            .get_mut(finished.session())
            .unwrap()
            .later
            .last_mut()
            .unwrap()["state"] = json!("complete")
    });

    let switch = |checkpoint: &Value, instance: &str, purpose: &str| {
        let (checkpoint, destination, purpose) = (
            checkpoint["checkpoint"].clone(),
            fixture.runtime(instance),
            purpose.to_owned(),
        );
        async move {
            let scope = fixture.scope().await;
            fixture
                .admission(
                    "switch",
                    json!({"version":1,"expectedRevision":scope["revision"],"expectedGeneration":scope["runtime"]["generation"],"checkpoint":checkpoint,"destination":destination,"purpose":purpose}),
                )
                .await
        }
    };
    // A destination holding only the history of the first checkpoint.
    let outdated = fixture.host("g2", at_first_checkpoint);
    fixture.publish(&[&source, &outdated]);
    // The first checkpoint no longer describes the source.
    let stale = switch(&before, "g2", "replace").await.unwrap_err();
    assert!(stale.contains("fresh checkpoint"), "{stale}");
    let current = checkpoint(retained()).await;
    assert_eq!(current["ready"], true, "{current}");
    assert_eq!(current["chats"], 3);
    // Against the fresh checkpoint the outdated destination is refused, and
    // every store still resolves the old generation.
    let refused = switch(&current, "g2", "replace").await.unwrap();
    assert_eq!(refused["committed"], false);
    assert!(
        refused["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["ready"] == false)
    );
    assert_eq!(fixture.scope().await["runtime"]["generation"], 1);

    // The host owner transfers current history to a replacement that only
    // replays it. Native verifies the host's own comparison and commits once.
    let replacement = fixture.host("g3", source.saved().cold_copy());
    fixture.publish(&[&source, &outdated, &replacement]);
    let switched = switch(&current, "g3", "replace").await.unwrap();
    assert_eq!(switched["committed"], true, "{switched}");
    assert_eq!(switched["runtime"]["generation"], 2);
    assert_eq!(switched["runtime"]["instanceId"], "g3");
    drop(source);
    fixture.publish(&[&outdated, &replacement]);
    fixture.resume().await;

    // Original references. A retained exact result needs no host at all.
    assert_eq!(collected(fixture, &finished).await, first_result);
    // The stranded review is read through the committed generation. The
    // replacement replays its turn under another ID, as cancelled, and
    // recorded no terminal evidence: identified, and honestly unfinished.
    let reconciled = fixture
        .action(
            "reconcile",
            &stranded.store,
            json!({"action":stranded.reference}),
        )
        .await;
    assert_eq!(reconciled["status"], "accepted");
    assert_eq!(
        reconciled["observed"],
        json!({"binding":{"shared":true,"generation":2},"acceptedTurn":"match"})
    );
    let unfinished = fixture
        .action(
            "result",
            &stranded.store,
            json!({"assignment":stranded.reference}),
        )
        .await;
    assert_eq!(unfinished["status"], "unknown");
    assert_eq!(unfinished["savedReplay"]["terminalEvidence"], "unconfirmed");
    assert_eq!(unfinished["savedReplay"]["replayState"], "cancelled");
    assert_ne!(
        unfinished["savedReplay"]["turn"]["id"],
        stranded.action["turnId"]
    );
    // Its service is still honestly gone, and nothing was sent again.
    assert_eq!(
        fixture.status(&stranded.store, &stranded.reference).await["owner"]["state"],
        "needs-recovery"
    );
    assert_eq!(
        replacement.with(|state| (state.creates, state.sends)),
        (0, 0)
    );
    for (work, bytes) in [&finished, &stranded].into_iter().zip(&bytes) {
        let recorded = journal(&work.record)["actions"]["review"].clone();
        let captured: Value =
            serde_json::from_slice::<Value>(bytes).unwrap()["actions"]["review"].clone();
        for field in [
            "turnId",
            "clientId",
            "clientSeq",
            "session",
            "route",
            "routeDigest",
            "request",
        ] {
            assert_eq!(recorded[field], captured[field], "{field}");
        }
    }

    // New work through an old per-chat route file reaches the committed
    // generation, not the instance that file still names.
    let fresh = fixture.start(&store, "call-4", &legacy, false).await;
    assert_eq!(fresh.action["route"]["instanceId"], "g3");
    assert_eq!(
        replacement.with(|state| (state.creates, state.sends)),
        (1, 1)
    );
    replacement.finish(fresh.session(), true);
    collected(fixture, &fresh).await;
    owner_state(fixture, &fresh, "stopped").await;

    // Returning to an earlier endpoint is the same switch. It needs a fresh
    // checkpoint, and an old instance that lacks the latest history is
    // refused however reachable it is.
    fixture.pause().await;
    let latest = checkpoint(retained()).await;
    assert_eq!(latest["ready"], true, "{latest}");
    assert_eq!(latest["chats"], 4);
    let refused = switch(&latest, "g2", "rollback").await.unwrap();
    assert_eq!(refused["committed"], false);
    assert_eq!(fixture.scope().await["runtime"]["instanceId"], "g3");
    // With the latest history transferred back, it commits.
    let restored = fixture.host("g4", replacement.saved());
    fixture.publish(&[&outdated, &replacement, &restored]);
    let rolled = switch(&latest, "g4", "rollback").await.unwrap();
    assert_eq!(rolled["committed"], true, "{rolled}");
    assert_eq!(rolled["runtime"]["generation"], 3);
    assert_eq!(
        collected(fixture, &fresh).await["turn"]["id"],
        fresh.action["turnId"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saved_pairs_follow_one_shared_generation_through_later_work_and_distinct_transport_rollback()
 {
    let fixture = Fixture::new();
    let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let config = fixture.route("saved-original", Some("old"), false);
    let route = journal(&config);
    let session = "ahp-session:/saved-pair";
    let chat = "ahp-chat:/saved-pair";
    let original_turn = json!({"id":"original-saved-turn","state":"complete","message":{"text":"original question","model":{"id":MODEL,"config":{"thinkingLevel":"high"}}},"responseParts":[{"kind":"markdown","content":"original exact result"}]});
    let mut saved = Saved::default();
    saved.sessions.insert(session.into(), Session {chat:chat.into(),workspace:json!([url::Url::from_directory_path(&fixture.dir).unwrap().as_str()]),config:json!({"isolation":"folder","mode":"interactive","autoApprove":"autoApprove","effectiveApprovalMode":"autoApprove"}),turn:Some(original_turn.clone()),recorded:Some(original_turn.clone()),durable:1,..Default::default()});
    let source = fixture.host("old", saved);
    let original = fixture.dir.join("original-receipt.json");
    let followup = fixture.dir.join("followup-receipt.json");
    let later_followup = fixture.dir.join("later-followup-receipt.json");
    for (receipt, client, attempt) in [
        (
            &original,
            "original-client",
            json!({"turnId":"original-saved-turn","outcome":"complete","promptSha256":digest(b"original question")}),
        ),
        (&followup, "followup-client", Value::Null),
        (&later_followup, "later-followup-client", Value::Null),
    ] {
        fs::write(receipt,json!({"target":route,"session":session,"chat":chat,"clientId":client,"clientSeq":0,"serverSeq":0,"attempt":attempt}).to_string()).unwrap();
    }
    fs::write(
        fixture.dir.join("original-receipt.json.chat.json"),
        json!({"resource":chat,"turns":[original_turn]}).to_string(),
    )
    .unwrap();
    let original_bytes = fs::read(&original).unwrap();
    let config_bytes = fs::read(&config).unwrap();
    let original_result = fixture
        .native(&["ahp", "result", original.to_str().unwrap()], None)
        .await
        .unwrap();
    let install_runtime = |cli: &Path, profile: &Path, host: &Host| {
        fs::create_dir_all(profile).unwrap();
        fs::write(cli,"#!/bin/sh\nfor arg do profile=\"$arg\"; done\ncase \"$2\" in\nps) exec /bin/cat \"$profile/hosts.json\" ;;\nendpoints) exec /bin/cat \"$profile/endpoints.json\" ;;\n*) exit 1 ;;\nesac\n").unwrap();
        fs::set_permissions(cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            profile.join("hosts.json"),
            json!([{"host":{"pid":1},"sessions":[{"resource":session}]}]).to_string(),
        )
        .unwrap();
        fs::write(profile.join("endpoints.json"),json!({"endpoints":[{"type":"editor","pid":1,"instanceId":host.instance,"connectionToken":"fixture","endpoint":{"type":"socket","path":host.socket}}]}).to_string()).unwrap();
        json!({"cli":cli,"profile":profile,"instanceId":host.instance})
    };
    let old_runtime = install_runtime(&fixture.cli, &fixture.profile, &source);
    let store = fixture.dir.join("managed-store");
    let pairs = [&original,&followup,&later_followup].map(|receipt|json!({"config":config,"receipt":receipt,"configSha256":digest(&config_bytes),"receiptSha256":digest(&fs::read(receipt).unwrap()),"provider":PROVIDER}));
    fixture.admission("enroll",json!({"version":1,"scopeId":"saved-and-managed","expectedRevision":null,"stores":[store],"runtime":old_runtime,"savedPairs":pairs})).await.unwrap();
    assert!(
        fixture
            .native(
                &[
                    "ahp",
                    "check",
                    config.to_str().unwrap(),
                    original.to_str().unwrap()
                ],
                None
            )
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .native(&["ahp", "result", original.to_str().unwrap()], None)
            .await
            .unwrap(),
        original_result
    );
    fixture.resume().await;
    fixture
        .native(
            &[
                "ahp",
                "check",
                config.to_str().unwrap(),
                original.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    fixture.pause().await;
    let checkpoint = || async {
        let state = fixture.scope().await;
        fixture
            .admission(
                "checkpoint",
                json!({"version":1,"expectedRevision":state["revision"]}),
            )
            .await
            .unwrap()
    };
    for unsupported in [0, 2] {
        source.with(|state| state.recovery_version = Some(unsupported));
        assert_eq!(checkpoint().await["ready"], false);
    }
    source.with(|state| state.recovery_version = None);
    let first = checkpoint().await;
    assert_eq!(first["ready"], true);
    assert_eq!(first["chats"], 1, "all saved receipts cover the same chat");
    let replacement = fixture.host("forward", source.saved());
    replacement.with(|state| state.complete_saved_submissions = true);
    let central_cli = fixture.dir.join("central-cli");
    let central_profile = fixture.dir.join("central-profile");
    let forward_runtime = install_runtime(&central_cli, &central_profile, &replacement);
    let switch = |checkpoint: Value, destination: Value| {
        let fixture = &fixture;
        async move {
            let state = fixture.scope().await;
            fixture.admission("switch",json!({"version":1,"expectedRevision":state["revision"],"expectedGeneration":state["runtime"]["generation"],"checkpoint":checkpoint["checkpoint"],"destination":destination,"purpose":"synthetic distinct package"})).await
        }
    };
    assert_eq!(
        switch(first.clone(), forward_runtime).await.unwrap()["committed"],
        true
    );
    fixture.resume().await;
    // Any accidental fallback to the captured CLI/profile now fails discovery.
    fs::remove_file(fixture.profile.join("endpoints.json")).unwrap();
    fixture
        .native(
            &[
                "ahp",
                "check",
                config.to_str().unwrap(),
                original.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    let prompt = fixture.dir.join("later.txt");
    fs::write(&prompt, "A synthetic later question").unwrap();
    let l1 = fixture
        .native(
            &[
                "ahp",
                "submit",
                config.to_str().unwrap(),
                followup.to_str().unwrap(),
                prompt.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(l1["outcome"], "complete");
    fixture
        .native(
            &[
                "ahp",
                "watch",
                config.to_str().unwrap(),
                followup.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        replacement.with(|state| state.sends),
        1,
        "watch must not submit again"
    );
    let followup_at_checkpoint = fs::read(&followup).unwrap();
    let l1_result = fixture
        .native(&["ahp", "result", followup.to_str().unwrap()], None)
        .await
        .unwrap();
    assert_eq!(l1_result["turnId"], l1["turnId"]);
    fixture.pause().await;
    let latest = checkpoint().await;
    let rollback = fixture.host("rollback", source.saved());
    rollback.with(|state| state.complete_saved_submissions = true);
    let rollback_runtime = install_runtime(&central_cli, &central_profile, &rollback);
    assert!(switch(first, rollback_runtime.clone()).await.is_err());
    assert_eq!(
        switch(latest.clone(), rollback_runtime.clone())
            .await
            .unwrap()["committed"],
        false,
        "old history cannot replace later work"
    );
    rollback.with(|state| state.saved = replacement.saved());
    let rolled = switch(latest, rollback_runtime).await.unwrap();
    assert_eq!(rolled["committed"], true);
    assert_eq!(rolled["runtime"]["generation"], 3);
    assert_eq!(
        fs::read(&followup).unwrap(),
        followup_at_checkpoint,
        "switch preserves current receipt bytes"
    );
    fixture.resume().await;
    fixture
        .native(
            &[
                "ahp",
                "check",
                config.to_str().unwrap(),
                original.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    let l2 = fixture
        .native(
            &[
                "ahp",
                "submit",
                config.to_str().unwrap(),
                later_followup.to_str().unwrap(),
                prompt.to_str().unwrap(),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(l2["outcome"], "complete");
    assert_ne!(l1["turnId"], l2["turnId"]);
    assert_eq!(fs::read(&followup).unwrap(), followup_at_checkpoint);
    assert_eq!(
        fixture
            .native(&["ahp", "result", followup.to_str().unwrap()], None)
            .await
            .unwrap(),
        l1_result
    );
    assert_eq!(
        fixture
            .native(&["ahp", "result", later_followup.to_str().unwrap()], None)
            .await
            .unwrap()["turnId"],
        l2["turnId"]
    );
    assert_eq!(source.with(|state| state.sends), 0);
    assert_eq!(replacement.with(|state| state.sends), 1);
    assert_eq!(rollback.with(|state| state.sends), 1);
    assert_eq!(fs::read(&original).unwrap(), original_bytes);
    assert_eq!(fs::read(&config).unwrap(), config_bytes);
    fs::remove_file(
        fixture
            .dir
            .join("original-receipt.json.shared-runtime.json"),
    )
    .unwrap();
    assert!(
        fixture
            .native(
                &[
                    "ahp",
                    "check",
                    config.to_str().unwrap(),
                    original.to_str().unwrap()
                ],
                None
            )
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .native(&["ahp", "result", original.to_str().unwrap()], None)
            .await
            .unwrap(),
        original_result
    );
}
