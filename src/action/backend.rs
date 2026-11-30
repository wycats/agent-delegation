//! The service owns durable state. Backends can mutate only with a permit that
//! the service issues after committing the corresponding pre-send checkpoint.
use super::{SendPermit, types::*};
use crate::{LocalStream, assignment::profile::Config, code_agent, connect_endpoint};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::future::Future;
use tokio::time::{Duration, timeout};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

pub(super) trait AssignmentBackend {
    type Intent;
    type Locator;
    fn create(
        &mut self,
        action: &Self::Intent,
        permit: SendPermit,
    ) -> impl Future<Output = Result<Self::Locator>>;
    fn start(
        &mut self,
        action: &Self::Intent,
        chat: &Self::Locator,
        permit: SendPermit,
    ) -> impl Future<Output = Result<()>>;
    /// Read-only toward the delegate. This method can never obtain a send permit.
    fn observe(
        &mut self,
        action: &Self::Intent,
        chat: &Self::Locator,
    ) -> impl Future<Output = Result<Option<Value>>>;
}

pub(super) struct Ahp {
    socket: WebSocketStream<LocalStream>,
    config: Config,
    route: Value,
    sequence: u64,
}
impl Ahp {
    pub fn validate_route(route: &Value) -> std::result::Result<(), RouteRejection> {
        let config = Config::from_route(route.clone()).map_err(RouteRejection::invalid)?;
        if config.target.plugin_root.is_some() || !config.required_skills.is_empty() {
            return Err(RouteRejection {
                code: RejectionCode::UnsupportedCapability,
                reason: "start requires an independently owned skill service; plugin routes are unsupported in this controlled slice".into(),
            });
        }
        if config.target.provider.as_deref().unwrap_or("").is_empty() {
            return Err(RouteRejection::invalid("action route requires a provider"));
        }
        Ok(())
    }
    pub async fn connect(action: &ActionRecord, observer: bool) -> Result<Self> {
        Self::validate_route(&action.route).map_err(|rejection| rejection.reason)?;
        let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
        let t = &config.target;
        let mut command = code_agent(
            t.cli.to_str().ok_or("invalid editor CLI path")?,
            &["endpoints"],
            Some(t.profile.to_str().ok_or("invalid editor profile path")?),
        )
        .map_err(str::to_owned)?;
        command.env_remove("VSCODE_IPC_HOOK_CLI").kill_on_drop(true);
        let output = timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| "editor discovery timed out")?
            .map_err(|_| "editor discovery failed")?;
        if !output.status.success() {
            return Err("editor discovery failed".into());
        }
        let endpoints: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| "invalid editor inventory")?;
        let mut matched = endpoints["endpoints"]
            .as_array()
            .ok_or("missing endpoints")?
            .iter()
            .filter(|e| e["type"] == "editor" && e["instanceId"] == t.instance_id);
        let endpoint = matched
            .next()
            .ok_or("recorded editor instance unavailable")?;
        if matched.next().is_some() {
            return Err("recorded editor instance ambiguous".into());
        }
        let socket = timeout(Duration::from_secs(30), connect_endpoint(endpoint))
            .await
            .map_err(|_| "editor connection timed out")?
            .map_err(str::to_owned)?;
        let mut ahp = Self {
            socket,
            config,
            route: action.route.clone(),
            sequence: 0,
        };
        let client = if observer {
            uuid::Uuid::new_v4().to_string()
        } else {
            action.client_id.clone()
        };
        let init=ahp.rpc("initialize",json!({"channel":"ahp-root://","clientId":client,"protocolVersions":["1.1.0"],"initialSubscriptions":[]})).await?;
        if init["protocolVersion"] != "1.1.0" {
            return Err("actions require AHP 1.1.0".into());
        }
        if !observer {
            let root = ahp.snapshot("ahp-root://").await?;
            ahp.config
                .verify_model(&root, ahp.config.target.provider.as_deref().unwrap())
                .map_err(str::to_owned)?;
        }
        Ok(ahp)
    }
    async fn send(&mut self, value: Value) -> Result<()> {
        timeout(
            Duration::from_secs(30),
            self.socket.send(Message::text(value.to_string())),
        )
        .await
        .map_err(|_| "host send timed out")?
        .map_err(|_| "host disconnected".into())
    }
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        timeout(Duration::from_secs(30), async {
            while let Some(message) = self.socket.next().await {
                let message = message.map_err(|_| "host disconnected")?;
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let value: Value =
                    serde_json::from_str(text).map_err(|_| "invalid host response")?;
                if value["id"] != id {
                    continue;
                }
                if value.get("error").is_some() {
                    return Err("host rejected request".into());
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "missing host result".into());
            }
            Err("host disconnected".into())
        })
        .await
        .map_err(|_| "host request timed out")?
    }
    async fn snapshot(&mut self, channel: &str) -> Result<Value> {
        let reply = self.rpc("subscribe", json!({"channel":channel})).await?;
        if reply["snapshot"]["resource"] != channel || !reply["snapshot"]["state"].is_object() {
            return Err("unexpected channel snapshot".into());
        }
        Ok(reply["snapshot"]["state"].clone())
    }
}
impl AssignmentBackend for Ahp {
    type Intent = ActionRecord;
    type Locator = String;
    async fn create(&mut self, a: &ActionRecord, permit: SendPermit) -> Result<String> {
        permit.check(a, "create")?;
        let workspace = url::Url::from_file_path(&self.config.target.workspace)
            .map_err(|_| "invalid workspace path")?;
        let policy = self.route.get("sessionPolicy").cloned().unwrap_or_else(
            || json!({"isolation":"folder","mode":"interactive","autoApprove":"default"}),
        );
        self.rpc(
            "createSession",
            json!({
                "channel": a.session,
                "provider": self.config.target.provider,
                "workingDirectories": [workspace.as_str()],
                "config": policy,
                "activeClient": {
                    "clientId": a.client_id,
                    "displayName": "agent-delegation action owner",
                    "tools": [],
                    "customizations": []
                }
            }),
        )
        .await?;
        let state = self.snapshot(&a.session).await?;
        self.config
            .verify_workspace(&state["workingDirectories"])
            .map_err(str::to_owned)?;
        if state["provider"] != self.config.target.provider.as_deref().unwrap() {
            return Err("created session provider differs".into());
        }
        state["defaultChat"]
            .as_str()
            .filter(|s| s.starts_with("ahp-chat:/"))
            .map(str::to_owned)
            .ok_or_else(|| "created session lacks default chat".into())
    }
    async fn start(&mut self, a: &ActionRecord, chat: &String, permit: SendPermit) -> Result<()> {
        permit.check(a, "turn")?;
        let model = self.config.target.model.selection();
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "dispatchAction",
            "params": {
                "channel": chat,
                "clientSeq": a.client_seq,
                "action": {
                    "type": "chat/turnStarted",
                    "turnId": a.turn_id,
                    "startedAt": chrono::Utc::now().to_rfc3339(),
                    "message": {
                        "origin": {"kind":"user"},
                        "text": a.request.prompt,
                        "model": model
                    }
                }
            }
        }))
        .await
    }
    async fn observe(&mut self, a: &ActionRecord, chat: &String) -> Result<Option<Value>> {
        let session = self.snapshot(&a.session).await?;
        self.config
            .verify_workspace(&session["workingDirectories"])
            .map_err(str::to_owned)?;
        if session["provider"] != self.config.target.provider.as_deref().unwrap()
            || (session["defaultChat"] != *chat
                && !session["chats"]
                    .as_array()
                    .is_some_and(|v| v.iter().any(|v| v["resource"] == *chat)))
        {
            return Err("recorded conversation binding differs".into());
        }
        let state = self.snapshot(chat).await?;
        let mut matches = state["turns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["id"] == a.turn_id)
            .collect::<Vec<_>>();
        if matches.iter().any(|turn| {
            !matches!(
                turn["state"].as_str(),
                Some("complete" | "error" | "cancelled")
            )
        }) {
            return Err("invalid historical turn evidence".into());
        }
        if state["activeTurn"]["id"] == a.turn_id {
            matches.push(&state["activeTurn"]);
        }
        if matches.len() > 1 {
            return Err("duplicate exact turn evidence".into());
        }
        let Some(turn) = matches.first() else {
            return Ok(None);
        };
        if turn["message"]["text"] != a.request.prompt
            || turn["message"]["model"]["id"] != self.config.target.model.id
        {
            return Err("exact turn request differs from action".into());
        }
        Ok(Some((*turn).clone()))
    }
}
