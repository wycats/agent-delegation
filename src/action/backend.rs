//! The service owns durable state. Backends can mutate only with a permit that
//! the service issues after committing the corresponding pre-send checkpoint.
use super::{SendPermit, Trust, binding::Transport, service::Reserved, types::*};
use crate::{
    LocalStream,
    assignment::{plugin::Plugin, profile::Config},
    code_agent, connect_endpoint,
};
use futures_util::{Sink, SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{future::Future, path::Path};
use tokio::time::{Duration, Instant, timeout, timeout_at};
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
    /// What the last observation may establish about how the turn ended.
    fn trust(&self) -> Trust {
        Trust::Terminal
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SetupPhase {
    Admission,
    CreateSession,
    VerifySession,
    VerifyContinuation,
    LoadSkills,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SetupCode {
    AdmissionPaused,
    AdmissionUnavailable,
    HostRefused,
    ManagedSettingsTimeout,
    ClientTimeout,
    Disconnected,
    InvalidResponse,
    InvalidBinding,
    RequiredSkillsUnavailable,
    ApprovalPolicyUnavailable,
    OwnershipUnreported,
    ConversationOccupied,
    PluginCollision,
    ApprovalPolicyChanged,
    ApprovalPolicyUnreported,
    InputRequired,
    ConversationUnwritable,
    PendingWork,
    PredecessorCleanupTimeout,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum PredecessorAuthority {
    RetainedLocalChain,
}

#[derive(Clone, Copy)]
struct RpcFailure {
    code: SetupCode,
    rpc_code: Option<i64>,
}
impl RpcFailure {
    fn transport(error: &str) -> Self {
        let code = match error {
            "host request timed out" | "host send timed out" => SetupCode::ClientTimeout,
            "host disconnected" => SetupCode::Disconnected,
            _ => SetupCode::InvalidResponse,
        };
        Self {
            code,
            rpc_code: None,
        }
    }
    fn refusal(error: &Value) -> Self {
        // This exact, known host message is classified, never copied. Unknown
        // messages/data may contain paths, tokens or transcript excerpts.
        const MANAGED_SETTINGS_TIMEOUT: &str = "Loading your organization's managed settings took longer than 30 seconds. Please try again.";
        Self {
            code: if error["message"] == MANAGED_SETTINGS_TIMEOUT {
                SetupCode::ManagedSettingsTimeout
            } else {
                SetupCode::HostRefused
            },
            rpc_code: error["code"].as_i64(),
        }
    }
}

/// Only local enums and an optional numeric RPC code cross into the journal's
/// diagnostics. Remote error messages and data are never persisted.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SetupDiagnostic {
    phase: SetupPhase,
    code: SetupCode,
    rpc_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    predecessor_authority: Option<PredecessorAuthority>,
}
impl SetupDiagnostic {
    pub fn admission(failure: super::admission::Refusal) -> Self {
        Self {
            phase: SetupPhase::Admission,
            code: match failure {
                super::admission::Refusal::Paused => SetupCode::AdmissionPaused,
                super::admission::Refusal::Unavailable => SetupCode::AdmissionUnavailable,
            },
            rpc_code: None,
            predecessor_authority: None,
        }
    }
    pub fn reason(&self) -> String {
        let phase = match self.phase {
            SetupPhase::Admission => "Admission",
            SetupPhase::CreateSession => "Session creation",
            SetupPhase::VerifySession => "Session verification",
            SetupPhase::VerifyContinuation => "Continuation verification",
            SetupPhase::LoadSkills => "Required skill loading",
        };
        let cause = match self.code {
            SetupCode::AdmissionPaused => "its coordinator explicitly paused new work",
            SetupCode::AdmissionUnavailable => "its control could not be verified",
            SetupCode::HostRefused => "the editor refused the request",
            SetupCode::ManagedSettingsTimeout => {
                "the editor reported that its organization settings did not load in time"
            }
            SetupCode::ClientTimeout => "the local client timed out waiting for the editor",
            SetupCode::Disconnected => "the editor connection was lost",
            SetupCode::InvalidResponse => "the editor response could not be verified",
            SetupCode::InvalidBinding => "the conversation did not match the captured route",
            SetupCode::RequiredSkillsUnavailable => "the required skills could not be verified",
            SetupCode::ApprovalPolicyUnavailable => {
                "the editor did not grant the requested full approval policy"
            }
            SetupCode::OwnershipUnreported => "the editor did not report conversation ownership",
            SetupCode::ConversationOccupied => "another client owns the conversation",
            SetupCode::PluginCollision => "another client serves the captured plugin",
            SetupCode::ApprovalPolicyChanged => {
                "the conversation's approval policy differs from the captured policy"
            }
            SetupCode::ApprovalPolicyUnreported => {
                "the conversation's effective approval policy could not be verified"
            }
            SetupCode::InputRequired => "the conversation is awaiting input",
            SetupCode::ConversationUnwritable => {
                "the conversation is archived, blocked, or not writable"
            }
            SetupCode::PendingWork => "the conversation has active or queued work",
            SetupCode::PredecessorCleanupTimeout => {
                "the predecessor client's disconnect cleanup did not finish in time"
            }
        };
        format!("{phase} failed: {cause}. No prompt was sent.")
    }
}

enum ContinuationReadiness {
    Ready,
    WaitingForPredecessor,
}

/// What a connection is for. The role decides which client identity is
/// presented and whether the captured plugin is served.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Role {
    /// The process that claimed dispatch, as the original client.
    Owner,
    /// Read-only: a fresh client identity that never serves or adopts.
    Observer,
    /// Serves the original client's plugin for accepted work. It holds no
    /// send permit, so `create` and `start` are unreachable for it.
    Service,
}

/// What the exact session says about who serves this action's plugin.
pub(super) enum ServiceClaim {
    /// No other client is active, and any entry of ours is the captured one.
    Free,
    /// Another client is active on the session or serves this plugin.
    Unrelated,
    /// The session did not report its active clients in the documented form,
    /// so it has not shown that it is free.
    Unverified,
    /// Our client's entry names a different plugin, revision or format.
    Changed,
    /// The session no longer reports the approval policy the route captured.
    PolicyChanged,
}

/// The one point-in-time cache read returned by a fresh initialize. Only root
/// and exact session channels are requested: chat subscriptions can restore
/// executable provider state. Missing cache entries remain unavailable.
pub(super) struct SessionSnapshots {
    snapshots: Vec<Value>,
}

impl SessionSnapshots {
    fn from_initialize(reply: &Value, channels: &[String]) -> Result<Self> {
        let snapshots = reply["snapshots"]
            .as_array()
            .ok_or("initialize omitted its cache snapshots")?;
        let mut seen = std::collections::BTreeSet::new();
        for snapshot in snapshots {
            let resource = snapshot["resource"]
                .as_str()
                .ok_or("invalid initial snapshot resource")?;
            if !channels.iter().any(|channel| channel == resource)
                || !seen.insert(resource)
                || !snapshot["state"].is_object()
                || snapshot["fromSeq"].as_u64().is_none()
            {
                return Err("invalid initial cache snapshot".into());
            }
        }
        Ok(Self {
            snapshots: snapshots.clone(),
        })
    }

    pub fn session(&self, session: &str) -> Option<&Value> {
        self.snapshots
            .iter()
            .find(|snapshot| snapshot["resource"] == session)
            .map(|snapshot| &snapshot["state"])
    }

    /// Retain the actual snapshot, including its sequence, separately from
    /// the activity summary. Queue state is absent from this protocol surface.
    pub fn evidence(&self) -> Value {
        json!({"basis":"initialize-session-cache","snapshots":self.snapshots,"queue":"unreported","lifecycleEffectsPossible":true})
    }

    pub fn activity(&self, session: &str, chat: &str) -> Value {
        let cached = self.session(session);
        let summary = cached
            .and_then(|session| session["chats"].as_array())
            .and_then(|chats| {
                let mut matches = chats
                    .iter()
                    .filter(|candidate| candidate["resource"] == chat);
                let first = matches.next()?;
                matches.next().is_none().then_some(first)
            });
        let status = summary.and_then(|summary| summary["status"].as_u64());
        let active = status.and_then(|status| {
            if status & 8 != 0 {
                Some(true)
            } else if status & 16 == 0 && status & 3 != 0 {
                Some(false)
            } else {
                None
            }
        });
        json!({"basis":"initialize-session-cache","session":session,"chat":chat,
            "sessionAvailable":cached.is_some(),"sessionStatus":cached.map(|session| &session["status"]),
            "chatStatus":status,"turnActive":active,
            "activity":match active { Some(true) => "active", Some(false) => "inactive", None => "unknown" },
            "queue":"unreported"})
    }
}

fn session_channels(sessions: &[&str]) -> Result<Vec<String>> {
    let mut channels = vec!["ahp-root://".to_owned()];
    for session in sessions {
        let uri = url::Url::parse(session).map_err(|_| "invalid session channel")?;
        if uri.scheme() != "ahp-session"
            || uri.host_str().is_some()
            || uri.query().is_some()
            || uri.fragment().is_some()
            || !uri.path().starts_with('/')
            || uri.path()[1..].is_empty()
            || uri.path()[1..].contains('/')
        {
            return Err("nonrestoring reads require exact session channels".into());
        }
        if !channels.iter().any(|channel| channel.as_str() == *session) {
            channels.push((*session).to_owned());
        }
    }
    Ok(channels)
}

pub(super) struct Ahp {
    socket: Option<WebSocketStream<LocalStream>>,
    connected: bool,
    role: Role,
    // Where the editor is. Chosen by the store's binding, never by `config`.
    transport: Transport,
    saved_accepted_turn: bool,
    recovery_identity: bool,
    // This process dispatched the exact turn, or watched it run, on the
    // editor instance it is connected to now.
    causal: bool,
    config: Config,
    route: Value,
    sequence: u64,
    plugin: Option<Plugin>,
    skills_ready: bool,
    client_id: String,
    turn_id: String,
    client_seq: u64,
    server_seq: u64,
    pub resource_reads: u64,
    pub last_resource_read: Option<String>,
    pub rejected: bool,
    pub pending_approvals: Option<u64>,
    pub input_needed: Option<bool>,
    pub attention_digest: Option<String>,
    rpc_failure: Option<RpcFailure>,
    pub setup_failure: Option<SetupDiagnostic>,
    pub queue_delivery: Option<Delivery>,
    queue_chat: Option<String>,
    queue_prompt: Option<String>,
    queue_conflict: bool,
    queue_dispatched: bool,
}

/// A route that explicitly requests full approval is satisfied only by a
/// session reporting it as both configured and effective.
fn approval_granted(route: &Value, session: &Value) -> bool {
    !route
        .pointer("/sessionPolicy/autoApprove")
        .is_some_and(|value| value == "autoApprove")
        || (session.pointer("/config/values/autoApprove") == Some(&json!("autoApprove"))
            && session.pointer("/config/values/effectiveApprovalMode")
                == Some(&json!("autoApprove")))
}

/// The installed host treats its default chat's schema-less config as an
/// overlay. Missing keys inherit, but an own approval selection discards the
/// session's effective-approval report. Other chat/config forms need their
/// own schema/default semantics; this adapter does not guess those defaults.
fn continuation_approval(
    route: &Value,
    session: &Value,
    chat: &str,
    state: &Value,
) -> std::result::Result<(), SetupCode> {
    let configured = route
        .pointer("/sessionPolicy/autoApprove")
        .cloned()
        .unwrap_or(json!("default"));
    if session.pointer("/config/values/autoApprove") != Some(&configured)
        || !approval_granted(route, session)
    {
        return Err(SetupCode::ApprovalPolicyChanged);
    }
    if session["defaultChat"] != chat {
        return Err(SetupCode::ApprovalPolicyUnreported);
    }
    let own = match state.get("config") {
        None => return Ok(()),
        Some(config) if config.is_object() && config.get("schema").is_none() => config
            .get("values")
            .and_then(Value::as_object)
            .ok_or(SetupCode::ApprovalPolicyUnreported)?,
        Some(_) => return Err(SetupCode::ApprovalPolicyUnreported),
    };
    // A provider with a different approval property needs a matching adapter,
    // not accidental inheritance of our autoApprove proof.
    if own.contains_key("approvalMode") {
        return Err(SetupCode::ApprovalPolicyUnreported);
    }
    if own.get("autoApprove").is_some_and(|v| v != &configured)
        || own
            .get("effectiveApprovalMode")
            .is_some_and(|v| v != &configured)
        || (configured == "autoApprove"
            && own.contains_key("autoApprove")
            && own.get("effectiveApprovalMode") != Some(&configured))
    {
        return Err(SetupCode::ApprovalPolicyChanged);
    }
    Ok(())
}

/// Ownership metadata only: no filesystem access, host reads or publication.
fn continuation_ownership_state(
    a: &ActionRecord,
    prior: &ActionRecord,
    session: &Value,
    plugin_uri: Option<&str>,
) -> std::result::Result<ContinuationReadiness, SetupCode> {
    let clients = session["activeClients"]
        .as_array()
        .ok_or(SetupCode::OwnershipUnreported)?;
    if clients
        .iter()
        .any(|c| c["clientId"].as_str().is_none_or(str::is_empty))
    {
        return Err(SetupCode::OwnershipUnreported);
    }
    if clients
        .iter()
        .any(|c| c["clientId"] != a.client_id && c["clientId"] != prior.client_id)
    {
        return Err(SetupCode::ConversationOccupied);
    }
    let predecessor_present = clients.iter().any(|c| c["clientId"] == prior.client_id);
    let predecessor_nonce = crate::assignment::plugin::nonce(
        prior.route.get("pluginRevision").and_then(Value::as_str),
        &prior.client_id,
    );
    if let Some(plugin_uri) = plugin_uri
        && session["customizations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| {
                c["clientId"] != a.client_id
                    // Active-client removal and merged-customization cleanup
                    // are separate host updates. The exact retired declaration
                    // can remain cached. Native preparation already holds its
                    // lifetime lease and verified its captured plugin bytes.
                    // This exception is not skill readiness: the new owner's
                    // own client/nonce must load before anything is queued.
                    && !(c["type"] == "plugin"
                        && c["id"] == plugin_uri
                        && c["uri"] == plugin_uri
                        && c["clientId"] == prior.client_id
                        && c["nonce"] == predecessor_nonce)
                    && (c["id"] == plugin_uri || c["uri"] == plugin_uri)
            })
    {
        return Err(SetupCode::PluginCollision);
    }
    Ok(if predecessor_present {
        ContinuationReadiness::WaitingForPredecessor
    } else {
        ContinuationReadiness::Ready
    })
}

/// Cancelling SinkExt::send does not remove a buffered frame from the sink.
/// Destroy a failed transport before its admission lease can be released; a
/// later observation must never flush the old prompt after pause acknowledges.
async fn send_frame<S: Sink<Message> + Unpin>(
    socket: &mut Option<S>,
    message: Message,
    budget: Duration,
) -> Result<()> {
    let sent = timeout(
        budget,
        socket.as_mut().ok_or("host disconnected")?.send(message),
    )
    .await;
    match sent {
        Ok(Ok(())) => Ok(()),
        failed => {
            // Do not gracefully close: close may itself flush queued writes.
            drop(socket.take());
            Err(if failed.is_err() {
                "host send timed out"
            } else {
                "host disconnected"
            }
            .into())
        }
    }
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
        Self::validate_managed_route(route)
    }
    pub fn validate_managed_route(route: &Value) -> std::result::Result<(), RouteRejection> {
        let config = Config::from_route(route.clone()).map_err(RouteRejection::invalid)?;
        if config.target.provider.as_deref().unwrap_or("").is_empty() {
            return Err(RouteRejection::invalid("action route requires a provider"));
        }
        if let Some(policy) = route.get("sessionPolicy") {
            let policy = policy.as_object().ok_or_else(|| {
                RouteRejection::invalid("action route sessionPolicy must be an object")
            })?;
            if let Some(approval) = policy.get("autoApprove") {
                if !matches!(
                    approval.as_str(),
                    Some("default" | "assisted" | "autoApprove")
                ) {
                    return Err(RouteRejection::invalid(
                        "action route sessionPolicy.autoApprove must be default, assisted, or autoApprove",
                    ));
                }
            }
        }
        Ok(())
    }
    /// Connect to exactly the named instance. A missing or ambiguous instance
    /// is an error; no other editor is discovered in its place.
    pub(super) async fn socket(t: &Transport) -> Result<WebSocketStream<LocalStream>> {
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
        let endpoints =
            crate::parse_editor_inventory(&output.stdout, crate::InventoryKind::Endpoints)?;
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
        timeout(Duration::from_secs(30), connect_endpoint(endpoint))
            .await
            .map_err(|_| "editor connection timed out")?
            .map_err(str::to_owned)
    }
    /// `transport` comes from the store's binding resolver. The route supplies
    /// only what the work is; its own editor fields are not consulted here.
    pub async fn connect(action: &ActionRecord, role: Role, transport: Transport) -> Result<Self> {
        Self::validate_managed_route(&action.route).map_err(|rejection| rejection.reason)?;
        let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
        let plugin = match role {
            Role::Observer => None,
            Role::Owner | Role::Service => config
                .target
                .plugin_root
                .as_ref()
                .map(|path| Plugin::open(path).map_err(str::to_owned))
                .transpose()?,
        };
        let mut ahp = Self::unconnected(config, action.route.clone(), role, transport, plugin);
        // Only an observer keeps its fresh identity.
        if role != Role::Observer {
            ahp.client_id = action.client_id.clone();
        }
        ahp.turn_id = action.turn_id.clone();
        ahp.client_seq = action.client_seq;
        ahp.queue_delivery = action.delivery.clone();
        ahp.queue_chat = action.progress.chat().map(str::to_owned);
        ahp.queue_prompt = action
            .delivery
            .as_ref()
            .map(|_| action.request.prompt.clone());
        match role {
            Role::Owner => {
                ahp.open().await?;
                ahp.initialize().await?;
                let root = ahp.snapshot("ahp-root://").await?;
                ahp.config
                    .verify_model(&root, ahp.config.target.provider.as_deref().unwrap())
                    .map_err(str::to_owned)?;
            }
            Role::Observer => {
                ahp.open().await?;
                ahp.initialize().await?;
            }
            // A service resumes the original client on its recorded session,
            // exactly as that client's own reconnect would.
            Role::Service => {
                let transport = ahp.transport.clone();
                ahp.reconnect(action, transport).await?;
            }
        }
        Ok(ahp)
    }
    /// A fresh observer of cached session summaries and passive saved history.
    /// Initial session subscriptions do not restore missing sessions. They do
    /// affect subscriber residency; callers retain that lifecycle limitation.
    pub async fn observer_sessions(
        route: &Value,
        transport: Transport,
        sessions: &[&str],
    ) -> Result<(Self, SessionSnapshots)> {
        let channels = session_channels(sessions)?;
        let config = Config::from_route(route.clone()).map_err(str::to_owned)?;
        let mut ahp = Self::unconnected(config, route.clone(), Role::Observer, transport, None);
        ahp.open().await?;
        let reply = ahp.initialize_with(&channels).await?;
        let snapshots = SessionSnapshots::from_initialize(&reply, &channels)?;
        Ok((ahp, snapshots))
    }
    fn unconnected(
        config: Config,
        route: Value,
        role: Role,
        transport: Transport,
        plugin: Option<Plugin>,
    ) -> Self {
        Self {
            socket: None,
            connected: false,
            role,
            transport,
            saved_accepted_turn: false,
            recovery_identity: false,
            causal: false,
            config,
            route,
            sequence: 0,
            plugin,
            skills_ready: false,
            // A fresh identity that matches no recorded turn or sequence.
            client_id: uuid::Uuid::new_v4().to_string(),
            turn_id: String::new(),
            client_seq: 0,
            server_seq: 0,
            resource_reads: 0,
            last_resource_read: None,
            rejected: false,
            pending_approvals: None,
            input_needed: None,
            attention_digest: None,
            rpc_failure: None,
            setup_failure: None,
            queue_delivery: None,
            queue_chat: None,
            queue_prompt: None,
            queue_conflict: false,
            queue_dispatched: false,
        }
    }
    async fn open(&mut self) -> Result<()> {
        self.socket = Some(Self::socket(&self.transport).await?);
        self.connected = true;
        Ok(())
    }
    async fn initialize(&mut self) -> Result<()> {
        self.initialize_with(&[]).await.map(|_| ())
    }
    async fn initialize_with(&mut self, channels: &[String]) -> Result<Value> {
        let init=self.rpc("initialize",json!({"channel":"ahp-root://","clientId":self.client_id,"protocolVersions":["1.1.0"],"initialSubscriptions":channels})).await?;
        if init["protocolVersion"] != "1.1.0" {
            return Err("actions require AHP 1.1.0".into());
        }
        self.server_seq = init["serverSeq"].as_u64().unwrap_or(0);
        // Each saved-chat extension is advertised separately, as the literal
        // number 1. None is inferred from another or from saved-chat reads.
        let meta = &init["_meta"];
        let saved_chat = meta["vscode.readSavedChat"] == true;
        self.saved_accepted_turn =
            saved_chat && meta["vscode.readSavedChat.acceptedTurn"].as_u64() == Some(1);
        self.recovery_identity =
            saved_chat && meta["vscode.readSavedChat.recoveryIdentity"].as_u64() == Some(1);
        Ok(init)
    }
    /// Return to the runtime the store's binding names now. The caller resolves
    /// `transport` again for every attempt, so a superseded instance is not kept.
    pub async fn reconnect(&mut self, action: &ActionRecord, transport: Transport) -> Result<()> {
        self.skills_ready = false;
        self.connected = false;
        drop(self.socket.take());
        // What was watched on one editor instance says nothing about another.
        if transport.instance_id != self.transport.instance_id {
            self.causal = false;
            self.queue_dispatched = false;
        }
        self.transport = transport;
        self.open().await?;
        if self.role == Role::Service {
            // Re-presenting the original client restores its resource routing,
            // not executable chat state. Never reconnect/subscribe a chat here.
            let checked = self.initialize_service(action).await;
            if checked.is_err() {
                self.connected = false;
                drop(self.socket.take());
            }
            return checked;
        }
        let reply = self.rpc_envelope("reconnect", json!({"channel":"ahp-root://","clientId":self.client_id,"lastSeenServerSeq":self.server_seq,"subscriptions":[action.session,action.progress.chat()]})).await?;
        if reply["error"]["code"] == -32008 {
            self.initialize().await?;
        } else if !reply["error"].is_null() || !reply["result"].is_object() {
            return Err("owner reconnect rejected".into());
        } else if let Some(events) = reply["result"]["actions"].as_array() {
            for event in events {
                self.action(event);
            }
        }
        let session = self.snapshot(&action.session).await?;
        self.config
            .verify_session(
                &session,
                action.progress.chat().ok_or("recorded chat unavailable")?,
                self.config.target.provider.as_deref(),
            )
            .map_err(str::to_owned)?;
        // Missing customizations do not make the exact turn unreadable. Keep
        // its result collectible while reporting the service as unavailable.
        self.skills_ready = self.skills_loaded(&session);
        Ok(())
    }
    async fn initialize_service(&mut self, action: &ActionRecord) -> Result<()> {
        let channels = session_channels(&[&action.session])?;
        let reply = self.initialize_with(&channels).await?;
        let snapshots = SessionSnapshots::from_initialize(&reply, &channels)?;
        let chat = action.progress.chat().ok_or("recorded chat unavailable")?;
        let session = snapshots
            .session(&action.session)
            .ok_or("cached session unavailable")?;
        if !matches!(
            self.service_claim(action, chat, &snapshots)?,
            ServiceClaim::Free
        ) || snapshots.activity(&action.session, chat)["turnActive"] != true
        {
            return Err("original resource service could not be verified".into());
        }
        self.skills_ready = self.skills_loaded(session);
        Ok(())
    }
    pub fn is_connected(&self) -> bool {
        self.connected
    }
    pub fn delivery_evidence(&self) -> Option<&Delivery> {
        (!self.queue_conflict)
            .then_some(self.queue_delivery.as_ref())
            .flatten()
    }
    pub fn skill_readiness_detail(&self) -> Option<&'static str> {
        (self.plugin.is_some() && !self.skills_ready).then_some("Required skills are not verified on the original session; exact-turn observation continues.")
    }
    pub fn has_skills(&self) -> bool {
        self.plugin.is_some() && self.skills_ready
    }
    /// A plugin is captured for this action but the session has not loaded it.
    pub fn needs_customizations(&self) -> bool {
        self.plugin.is_some() && !self.skills_ready
    }
    fn nonce(&self) -> String {
        crate::assignment::plugin::nonce(self.config.plugin_revision.as_deref(), &self.client_id)
    }
    pub fn looks_up_accepted_turns(&self) -> bool {
        self.saved_accepted_turn
    }
    pub fn compares_recovery(&self) -> bool {
        self.recovery_identity
    }
    fn customizations(&self) -> Value {
        let Some(plugin) = &self.plugin else {
            return json!([]);
        };
        let name = self
            .config
            .plugin_name
            .clone()
            .or_else(|| plugin.manifest_name())
            .unwrap_or_else(|| "delegation skills".into());
        json!([{"type":"plugin","id":plugin.uri,"uri":plugin.uri,"name":name,"enabled":true,"nonce":self.nonce()}])
    }
    fn skills_loaded(&self, state: &Value) -> bool {
        let Some(plugin) = &self.plugin else {
            return true;
        };
        state["customizations"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["type"] == "plugin"
                    && item["id"] == plugin.uri
                    && item["uri"] == plugin.uri
                    && item["clientId"] == self.client_id
                    && item["nonce"] == self.nonce()
                    && item["load"]["kind"] == "loaded"
                    && self.config.required_skills.iter().all(|name| {
                        item["children"].as_array().is_some_and(|children| {
                            children
                                .iter()
                                .any(|child| child["type"] == "skill" && child["name"] == *name)
                        })
                    })
            })
        })
    }
    async fn wait_skills(&mut self, session: &str) -> Result<()> {
        if self.plugin.is_none() {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        timeout_at(deadline, async {
            loop {
                let state = if self.role == Role::Service {
                    let (_observer, snapshots) =
                        Self::observer_sessions(&self.route, self.transport.clone(), &[session])
                            .await?;
                    snapshots
                        .session(session)
                        .cloned()
                        .ok_or("cached session unavailable")?
                } else {
                    self.snapshot(session).await?
                };
                if self.skills_loaded(&state) {
                    self.skills_ready = true;
                    return Ok(());
                }
                if state["customizations"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        self.plugin
                            .as_ref()
                            .is_some_and(|plugin| item["id"] == plugin.uri)
                            && item["clientId"] == self.client_id
                            && item["nonce"] == self.nonce()
                            && matches!(
                                item["load"]["kind"].as_str(),
                                Some("error" | "degraded" | "loaded")
                            )
                    })
                }) {
                    return Err("required owner plugin skills unavailable".into());
                }
                self.serve_until((Instant::now() + Duration::from_millis(250)).min(deadline))
                    .await?;
            }
        })
        .await
        .map_err(|_| "required owner plugin skills did not load")?
    }
    async fn send(&mut self, value: Value) -> Result<()> {
        let sent = send_frame(
            &mut self.socket,
            Message::text(value.to_string()),
            Duration::from_secs(30),
        )
        .await;
        if sent.is_err() {
            self.connected = false;
            self.skills_ready = false;
        }
        sent
    }
    fn action(&mut self, envelope: &Value) {
        self.server_seq = self
            .server_seq
            .max(envelope["serverSeq"].as_u64().unwrap_or(0));
        if envelope["action"]["type"] == "chat/turnStarted"
            && envelope["action"]["turnId"] == self.turn_id
            && envelope["origin"]["clientId"] == self.client_id
            && envelope["origin"]["clientSeq"] == self.client_seq
            && envelope["rejectionReason"].is_string()
        {
            self.rejected = true;
        }
        let Some(delivery) = self.queue_delivery.as_mut() else {
            return;
        };
        if self.queue_conflict || envelope["channel"].as_str() != self.queue_chat.as_deref() {
            return;
        }
        let event = &envelope["action"];
        let ours = event["type"] == "chat/pendingMessageSet"
            && event["kind"] == "queued"
            && event["id"] == delivery.pending_message_id
            && envelope["origin"]["clientId"] == self.client_id
            && envelope["origin"]["clientSeq"] == self.client_seq;
        if ours && envelope["rejectionReason"].is_string() {
            self.rejected = true;
            return;
        }
        let consumed = event["type"] == "chat/turnStarted"
            && event["queuedMessageId"] == delivery.pending_message_id;
        if consumed && (!envelope["origin"].is_null() || !envelope["rejectionReason"].is_null()) {
            self.queue_conflict = true;
            return;
        }
        if !ours && !consumed {
            return;
        }
        if event["message"]["text"].as_str() != self.queue_prompt.as_deref()
            || !self.config.target.model.matches_observed(
                &event["message"]["model"],
                self.config.target.provider.as_deref(),
            )
        {
            self.queue_conflict = true;
            return;
        }
        if consumed {
            let (Some(id), Some(server_seq)) = (
                event["turnId"].as_str().filter(|id| !id.is_empty()),
                envelope["serverSeq"].as_u64(),
            ) else {
                self.queue_conflict = true;
                return;
            };
            let consumption = Consumed {
                turn_id: id.into(),
                server_seq,
            };
            if delivery
                .consumed
                .as_ref()
                .is_some_and(|old| old != &consumption)
            {
                self.queue_conflict = true;
                return;
            }
            delivery.consumed = Some(consumption);
            // Durable correlation is identity, not proof of execution on this
            // runtime. Only the owner that enqueued here gains causal trust.
            self.causal |= self.queue_dispatched;
        }
        delivery.queued = true;
    }
    async fn receive_until(&mut self, deadline: Instant) -> Result<Option<Value>> {
        let socket = self.socket.as_mut().ok_or("host disconnected")?;
        let Ok(frame) = timeout_at(deadline, socket.next()).await else {
            return Ok(None);
        };
        let frame = match frame {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => {
                self.connected = false;
                return Err(crate::websocket_receive_error(error).into());
            }
            None => {
                self.connected = false;
                return Err("host disconnected".into());
            }
        };
        let message: Value = match frame {
            Message::Text(text) => serde_json::from_slice(text.as_bytes()),
            Message::Binary(bytes) => serde_json::from_slice(&bytes),
            Message::Close(_) => {
                self.connected = false;
                return Err("host disconnected".into());
            }
            _ => return Ok(None),
        }
        .map_err(|_| "invalid host response")?;
        if let Some(method) = message["method"].as_str() {
            if !message["id"].is_null() {
                let result = self
                    .plugin
                    .as_ref()
                    .and_then(|plugin| plugin.resource(method, &message["params"]));
                if method == "resourceRead" && result.is_some() {
                    self.resource_reads += 1;
                    self.last_resource_read = Some(chrono::Utc::now().to_rfc3339());
                }
                let reply = match result {
                    Some(result) => json!({"jsonrpc":"2.0","id":message["id"],"result":result}),
                    None => {
                        json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32009,"message":"Resource unavailable"}})
                    }
                };
                self.send(reply).await?;
            } else if method == "action" {
                self.action(&message["params"]);
            }
            Ok(None)
        } else {
            Ok(Some(message))
        }
    }
    pub async fn serve_until(&mut self, deadline: Instant) -> Result<()> {
        while Instant::now() < deadline {
            self.receive_until(deadline).await?;
            if self.rejected {
                return Err("host rejected the original turn; no retry was sent".into());
            }
        }
        Ok(())
    }
    async fn rpc_envelope(&mut self, method: &str, params: Value) -> Result<Value> {
        self.rpc_envelope_admitted(method, params, None).await
    }
    async fn rpc_envelope_admitted(
        &mut self,
        method: &str,
        params: Value,
        admission: Option<crate::lease::FileLease>,
    ) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        drop(admission);
        // The editor reports a managed-settings refusal only after its own
        // 30-second timer. Leave headroom to receive that exact setup outcome;
        // the launcher's shorter wait bounds handoff, not owner setup.
        let response_timeout = Duration::from_secs(if method == "createSession" { 45 } else { 30 });
        let deadline = Instant::now() + response_timeout;
        timeout_at(deadline, async {
            while Instant::now() < deadline {
                if let Some(value) = self.receive_until(deadline).await? {
                    if value["id"] == id {
                        self.server_seq = self
                            .server_seq
                            .max(value["result"]["serverSeq"].as_u64().unwrap_or(0));
                        return Ok(value);
                    }
                }
            }
            Err("host request timed out".into())
        })
        .await
        .map_err(|_| "host request timed out")?
    }
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.rpc_admitted(method, params, None).await
    }
    async fn rpc_admitted(
        &mut self,
        method: &str,
        params: Value,
        admission: Option<crate::lease::FileLease>,
    ) -> Result<Value> {
        self.rpc_failure = None;
        let value = self
            .rpc_envelope_admitted(method, params, admission)
            .await
            .map_err(|error| {
                self.rpc_failure = Some(RpcFailure::transport(&error));
                error
            })?;
        if !value["error"].is_null() {
            self.rpc_failure = Some(RpcFailure::refusal(&value["error"]));
            return Err("host rejected request".into());
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| "missing host result".into())
    }
    fn setup_error(&mut self, phase: SetupPhase, fallback: SetupCode) -> String {
        let cause = self.rpc_failure.take().unwrap_or(RpcFailure {
            code: fallback,
            rpc_code: None,
        });
        let diagnostic = SetupDiagnostic {
            phase,
            code: cause.code,
            rpc_code: cause.rpc_code,
            predecessor_authority: matches!(phase, SetupPhase::VerifyContinuation)
                .then_some(PredecessorAuthority::RetainedLocalChain),
        };
        let reason = diagnostic.reason();
        self.setup_failure = Some(diagnostic);
        reason
    }
    fn verify_requested_approval(&mut self, session: &Value) -> Result<()> {
        if !approval_granted(&self.route, session) {
            return Err(self.setup_error(
                SetupPhase::VerifySession,
                SetupCode::ApprovalPolicyUnavailable,
            ));
        }
        Ok(())
    }
    async fn snapshot(&mut self, channel: &str) -> Result<Value> {
        let reply = self.rpc("subscribe", json!({"channel":channel})).await?;
        if reply["snapshot"]["resource"] != channel || !reply["snapshot"]["state"].is_object() {
            return Err("unexpected channel snapshot".into());
        }
        Ok(reply["snapshot"]["state"].clone())
    }
    /// The recorded session as this connection sees it, only while it is still
    /// the conversation the action captured: same workspace, provider and chat.
    async fn recorded_session(&mut self, a: &ActionRecord, chat: &str) -> Result<Value> {
        let session = self.snapshot(&a.session).await?;
        self.skills_ready = self.skills_loaded(&session);
        self.config
            .verify_workspace(&session["workingDirectories"])
            .map_err(str::to_owned)?;
        if session["provider"] != self.config.target.provider.as_deref().unwrap()
            || (session["defaultChat"] != chat
                && !session["chats"]
                    .as_array()
                    .is_some_and(|v| v.iter().any(|v| v["resource"] == chat)))
        {
            return Err("recorded conversation binding differs".into());
        }
        Ok(session)
    }
    /// Whether the exact session can take this action's plugin service back.
    /// Asked with a fresh identity, before the original client is presented.
    pub fn service_claim(
        &self,
        a: &ActionRecord,
        chat: &str,
        snapshots: &SessionSnapshots,
    ) -> Result<ServiceClaim> {
        let Some(session) = snapshots.session(&a.session) else {
            return Ok(ServiceClaim::Unverified);
        };
        self.config
            .verify_workspace(&session["workingDirectories"])
            .map_err(str::to_owned)?;
        if session["provider"] != self.config.target.provider.as_deref().unwrap()
            || !session["chats"].as_array().is_some_and(|chats| {
                chats.iter().filter(|item| item["resource"] == chat).count() == 1
            })
        {
            return Err("recorded conversation binding differs".into());
        }
        if !approval_granted(&self.route, &session) {
            return Ok(ServiceClaim::PolicyChanged);
        }
        // Session ownership is the `activeClients` array, and every entry
        // counts. A disconnected client stays listed for a grace period, so
        // our own ID may still be there. A session that does not report the
        // array has not shown that nobody else owns it.
        let Some(clients) = session["activeClients"].as_array() else {
            return Ok(ServiceClaim::Unverified);
        };
        for client in clients {
            match client["clientId"].as_str() {
                Some(id) if id == a.client_id.as_str() => {}
                Some(_) => return Ok(ServiceClaim::Unrelated),
                None => return Ok(ServiceClaim::Unverified),
            }
        }
        let Some(root) = &self.config.target.plugin_root else {
            return Ok(ServiceClaim::Free);
        };
        let uri = Plugin::open(root).map_err(str::to_owned)?.uri;
        let nonce =
            crate::assignment::plugin::nonce(self.config.plugin_revision.as_deref(), &a.client_id);
        for item in session["customizations"].as_array().into_iter().flatten() {
            let ours = item["clientId"] == a.client_id;
            if !ours && (item["id"] == uri || item["uri"] == uri) {
                return Ok(ServiceClaim::Unrelated);
            }
            if ours
                && item["type"] == "plugin"
                && (item["id"] != uri || item["uri"] != uri || item["nonce"] != nonce)
            {
                return Ok(ServiceClaim::Changed);
            }
        }
        Ok(ServiceClaim::Free)
    }
    /// Republish the original client's captured plugin on its exact session
    /// through the host's active-client action, then wait for the required
    /// skills. The plugin URI and nonce are exactly the captured ones, and the
    /// sequence is already durable in the service record. This creates no
    /// session and starts no turn.
    ///
    /// A host may satisfy an unchanged URI and nonce from its plugin cache
    /// without reading anything. Loaded skills therefore show the session has
    /// the plugin, not that reads reach this process.
    pub async fn restore_customizations(
        &mut self,
        a: &ActionRecord,
        reserved: Reserved,
    ) -> Result<()> {
        if self.role != Role::Service || self.plugin.is_none() {
            return Err("only a plugin service can restore customizations".into());
        }
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "dispatchAction",
            "params": {
                "channel": a.session,
                "clientSeq": reserved.sequence(),
                "action": {
                    "type": "session/activeClientSet",
                    "activeClient": {
                        "clientId": self.client_id,
                        "displayName": "agent-delegation action service",
                        "tools": [],
                        "customizations": self.customizations()
                    }
                }
            }
        }))
        .await?;
        self.wait_skills(&a.session).await
    }
    /// One chat's passive saved read: no provider restore, nothing started.
    pub async fn saved_chat(&mut self, session: &str, chat: &str) -> Result<Value> {
        self.rpc(
            "vscode/readSavedChat",
            json!({"session":session,"chat":chat}),
        )
        .await
    }
    /// The host's separate, capability-gated answer about one accepted turn.
    /// `None` means the host does not advertise version 1 of that lookup; the
    /// answer is never inferred from an ordinary saved-chat read.
    pub async fn saved_accepted_turn(
        &mut self,
        a: &ActionRecord,
        chat: &str,
    ) -> Result<Option<Value>> {
        if !self.saved_accepted_turn || a.turn_id.is_empty() {
            return Ok(None);
        }
        self.rpc(
            "vscode/readSavedChat",
            json!({"session":a.session,"chat":chat,"acceptedTurnId":a.turn_id}),
        )
        .await
        .map(Some)
    }

    /// Register this new client additively and verify the old conversation.
    /// No turn is sent here. The queue operation is separately admitted and
    /// remains safe if an outside client starts after our final observation.
    pub async fn prepare_continuation(
        &mut self,
        store: &Path,
        a: &ActionRecord,
        prior: &ActionRecord,
        permit: SendPermit,
    ) -> Result<()> {
        let admission = permit
            .check(a, "continuation-setup")
            .map_err(|_| self.continuation_error(SetupCode::AdmissionUnavailable))?;
        // Do not retain the short mutation lease across snapshot RPCs.
        drop(admission);
        let cleanup_deadline = Instant::now() + Duration::from_secs(35);
        loop {
            let readiness = timeout_at(cleanup_deadline, self.check_continuation(a, prior))
                .await
                .map_err(|_| self.continuation_error(SetupCode::PredecessorCleanupTimeout))??;
            match readiness {
                ContinuationReadiness::WaitingForPredecessor => {
                    // The local guard holds the retired predecessor's lifetime
                    // lock shared. Wait for normal host cleanup; never remove a
                    // client or publish over an unrelated active service.
                    self.serve_until(
                        (Instant::now() + Duration::from_millis(250)).min(cleanup_deadline),
                    )
                    .await
                    .map_err(|_| self.continuation_error(SetupCode::Disconnected))?;
                }
                ContinuationReadiness::Ready => break,
            }
        }
        let admission = super::admission::enter(store).map_err(|r| {
            self.continuation_error(match r {
                super::admission::Refusal::Paused => SetupCode::AdmissionPaused,
                super::admission::Refusal::Unavailable => SetupCode::AdmissionUnavailable,
            })
        })?;
        let sent = self.send(json!({"jsonrpc":"2.0","method":"dispatchAction","params":{
            "channel":a.session,"clientSeq":1,"action":{"type":"session/activeClientSet","activeClient":{
                "clientId":a.client_id,"displayName":"agent-delegation continuation owner","tools":[],"customizations":self.customizations()
            }}}})).await;
        drop(admission);
        sent.map_err(|error| {
            self.rpc_failure = Some(RpcFailure::transport(&error));
            self.continuation_error(SetupCode::Disconnected)
        })?;
        self.wait_skills(&a.session)
            .await
            .map_err(|_| self.continuation_error(SetupCode::RequiredSkillsUnavailable))?;
        match self.check_continuation(a, prior).await? {
            ContinuationReadiness::Ready => Ok(()),
            ContinuationReadiness::WaitingForPredecessor => {
                Err(self.continuation_error(SetupCode::ConversationOccupied))
            }
        }
    }

    fn continuation_error(&mut self, code: SetupCode) -> String {
        self.setup_error(SetupPhase::VerifyContinuation, code)
    }

    fn continuation_ownership(
        &mut self,
        a: &ActionRecord,
        prior: &ActionRecord,
        session: &Value,
    ) -> Result<ContinuationReadiness> {
        continuation_ownership_state(
            a,
            prior,
            session,
            self.plugin.as_ref().map(|p| p.uri.as_str()),
        )
        .map_err(|code| self.continuation_error(code))
    }

    async fn check_continuation(
        &mut self,
        a: &ActionRecord,
        prior: &ActionRecord,
    ) -> Result<ContinuationReadiness> {
        let chat = a
            .progress
            .chat()
            .ok_or_else(|| self.continuation_error(SetupCode::InvalidBinding))?;
        let before = self
            .recorded_session(a, chat)
            .await
            .map_err(|_| self.continuation_error(SetupCode::InvalidBinding))?;
        if matches!(
            self.continuation_ownership(a, prior, &before)?,
            ContinuationReadiness::WaitingForPredecessor
        ) {
            return Ok(ContinuationReadiness::WaitingForPredecessor);
        }
        let state = self
            .snapshot(chat)
            .await
            .map_err(|_| self.continuation_error(SetupCode::InvalidResponse))?;
        // Subscribing can restore provider/chat state and clear a cached input
        // restriction. Verify fresh session state after that subscription.
        let session = self
            .recorded_session(a, chat)
            .await
            .map_err(|_| self.continuation_error(SetupCode::InvalidBinding))?;
        if matches!(
            self.continuation_ownership(a, prior, &session)?,
            ContinuationReadiness::WaitingForPredecessor
        ) {
            return Ok(ContinuationReadiness::WaitingForPredecessor);
        }
        if state
            .get("provider")
            .is_some_and(|provider| Some(provider) != a.route.get("provider"))
        {
            return Err(self.continuation_error(SetupCode::InvalidBinding));
        }
        if let Some(workspace) = state.get("workingDirectories") {
            self.config
                .verify_workspace(workspace)
                .map_err(|_| self.continuation_error(SetupCode::InvalidBinding))?;
        }
        continuation_approval(&a.route, &session, chat, &state)
            .map_err(|code| self.continuation_error(code))?;
        if session.get("inputNeeded").is_some_and(|v| {
            v.as_array().is_none_or(|requests| {
                requests
                    .iter()
                    .any(|r| r["chat"].as_str().is_none() || r["chat"] == chat)
            })
        }) {
            return Err(self.continuation_error(SetupCode::InputRequired));
        }
        if !state["activeTurn"].is_null()
            || !state["steeringMessage"].is_null()
            || state
                .get("queuedMessages")
                .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            return Err(self.continuation_error(SetupCode::PendingWork));
        }
        if session["status"].as_u64().is_none_or(|s| s & 64 != 0)
            || state["status"]
                .as_u64()
                .is_none_or(|s| s & (8 | 16 | 64) != 0 || s & 3 == 0)
            || state.get("interactivity").is_some_and(|v| v != "full")
            || session["_meta"]["vscode.chatInputState"]
                .get(chat)
                .is_some()
        {
            return Err(self.continuation_error(SetupCode::ConversationUnwritable));
        }
        // The retained predecessor is a local contribution-chain anchor. A
        // restored transcript may reidentify old turns, omit their reasoning,
        // or contain later outside contributions. None identifies or replaces
        // our retained result, and none is used as a remote-head assertion.
        // Exact correlation is still required for THIS queued contribution.
        Ok(ContinuationReadiness::Ready)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use tokio_tungstenite::tungstenite::protocol::Role;

    pub(super) async fn pair(
        with_plugin: bool,
    ) -> (tempfile::TempDir, Ahp, WebSocketStream<LocalStream>) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("skill.txt"), "keep é and binary \0 bytes").unwrap();
        let route = json!({"cli":root.path().join("code"),"profile":root.path(),"instanceId":"editor","workspace":root.path(),"provider":"fixture","model":{"id":"fixture"},"pluginRoot":root.path(),"pluginRevision":"revision","requiredSkills":["rule"]});
        let (left, right) = LocalStream::pair().unwrap();
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let ahp = Ahp {
            socket: Some(left),
            connected: true,
            role: if with_plugin {
                super::Role::Owner
            } else {
                super::Role::Observer
            },
            transport: Transport::captured(&route).unwrap(),
            saved_accepted_turn: false,
            recovery_identity: false,
            causal: false,
            config: Config::from_route(route.clone()).unwrap(),
            route,
            sequence: 0,
            plugin: with_plugin.then(|| Plugin::open(root.path()).unwrap()),
            skills_ready: false,
            client_id: "owner".into(),
            turn_id: "turn".into(),
            client_seq: 1,
            server_seq: 0,
            resource_reads: 0,
            last_resource_read: None,
            rejected: false,
            pending_approvals: None,
            input_needed: None,
            attention_digest: None,
            rpc_failure: None,
            setup_failure: None,
            queue_delivery: None,
            queue_chat: None,
            queue_prompt: None,
            queue_conflict: false,
            queue_dispatched: false,
        };
        (root, ahp, right)
    }

    fn queued(ahp: &mut Ahp) -> Value {
        ahp.queue_delivery = Some(Delivery {
            pending_message_id: "pending-one".into(),
            queued: false,
            consumed: None,
        });
        ahp.queue_chat = Some("ahp-chat:/original".into());
        ahp.queue_prompt = Some("new contribution".into());
        ahp.client_seq = 2;
        json!({"channel":"ahp-chat:/original","serverSeq":50,"action":{
            "type":"chat/turnStarted","queuedMessageId":"pending-one","turnId":"host-generated",
            "message":{"text":"new contribution","model":ahp.config.target.model.selection()}}})
    }

    #[tokio::test]
    async fn queue_ack_is_not_turn_acceptance_and_consumption_requires_exact_host_correlation() {
        let (_root, mut ahp, _peer) = pair(false).await;
        let consumed = queued(&mut ahp);
        let ack = json!({"channel":"ahp-chat:/original","serverSeq":49,"origin":{"clientId":ahp.client_id,"clientSeq":2},
            "action":{"type":"chat/pendingMessageSet","kind":"queued","id":"pending-one","message":consumed["action"]["message"]}});
        ahp.action(&ack);
        assert!(ahp.delivery_evidence().unwrap().queued);
        assert!(ahp.delivery_evidence().unwrap().consumed.is_none());
        let mut unrelated = consumed.clone();
        unrelated["action"]["queuedMessageId"] = json!("another-prompt");
        ahp.action(&unrelated);
        assert!(ahp.delivery_evidence().unwrap().consumed.is_none());
        ahp.queue_dispatched = true;
        ahp.action(&consumed);
        assert_eq!(
            ahp.delivery_evidence()
                .unwrap()
                .consumed
                .as_ref()
                .unwrap()
                .turn_id,
            "host-generated"
        );
        assert!(ahp.causal);
    }

    #[tokio::test]
    async fn malformed_or_conflicting_correlated_consumption_cannot_be_repaired_by_a_later_echo() {
        for field in [
            "/action/turnId",
            "/serverSeq",
            "/action/message/text",
            "/action/message/model",
            "/origin",
            "/rejectionReason",
        ] {
            let (_root, mut ahp, _peer) = pair(false).await;
            let valid = queued(&mut ahp);
            let mut bad = valid.clone();
            if matches!(field, "/origin" | "/rejectionReason") {
                bad[field.trim_start_matches('/')] = json!("malformed");
            } else {
                *bad.pointer_mut(field).unwrap() = json!(false);
            }
            ahp.action(&bad);
            assert!(ahp.queue_conflict, "{field}");
            ahp.action(&valid);
            assert!(ahp.delivery_evidence().is_none(), "{field}");
        }
    }

    #[tokio::test]
    async fn consumption_accepts_only_the_documented_reasoning_alias_and_never_confers_cold_causal_trust()
     {
        let (_root, mut ahp, _peer) = pair(false).await;
        let mut route = ahp.route.clone();
        route["provider"] = json!("copilotcli");
        route["model"] = json!({"id":"fixture","thinkingLevel":"high"});
        ahp.config = Config::from_route(route).unwrap();
        ahp.saved_accepted_turn = true;
        let mut event = queued(&mut ahp);
        event["action"]["message"]["model"]["config"] = json!({"reasoningEffort":"high"});
        ahp.action(&event);
        assert!(ahp.delivery_evidence().unwrap().consumed.is_some());
        assert!(!ahp.causal);
        assert!(ahp.trust() == Trust::Identity);
        queued(&mut ahp);
        event["action"]["message"]["model"]["config"] =
            json!({"reasoningEffort":"low","thinkingLevel":"high"});
        ahp.action(&event);
        assert!(ahp.delivery_evidence().is_none());
    }

    #[tokio::test]
    async fn cold_durable_consumption_mapping_does_not_trust_replayed_terminal_or_interleaved_conflict()
     {
        for conflict in [false, true] {
            let (_root, mut ahp, mut peer) = pair(false).await;
            let consumption = queued(&mut ahp);
            let mut delivery = ahp.queue_delivery.clone().unwrap();
            delivery.queued = true;
            delivery.consumed = Some(Consumed {
                turn_id: "host-generated".into(),
                server_seq: 50,
            });
            // This mapping came from the journal, not an observed current
            // execution. It is sufficient to identify, never to settle a turn.
            ahp.queue_delivery = Some(delivery.clone());
            ahp.saved_accepted_turn = true;
            let a = ActionRecord {
                request: Request {
                    kind: "continue".into(),
                    target: "fixture".into(),
                    prompt: "new contribution".into(),
                    predecessor: None,
                },
                request_digest: "unused".into(),
                route: ahp.route.clone(),
                route_digest: "unused".into(),
                owner: "owner".into(),
                session: "ahp-session:/original".into(),
                turn_id: "host-generated".into(),
                client_id: "owner".into(),
                client_seq: 2,
                progress: Stage::Accepted {
                    chat: "ahp-chat:/original".into(),
                },
                terminal: None,
                delivery: Some(delivery),
            };
            let workspace = url::Url::from_file_path(&ahp.config.target.workspace)
                .unwrap()
                .to_string();
            let terminal = json!({"id":"host-generated","state":"complete","message":consumption["action"]["message"],"responseParts":[]});
            let server = tokio::spawn(async move {
                for (channel, state) in [
                    (
                        "ahp-session:/original",
                        json!({"provider":"fixture","workingDirectories":[workspace],"defaultChat":"ahp-chat:/original","inputNeeded":[]}),
                    ),
                    ("ahp-chat:/original", json!({"turns":[terminal]})),
                ] {
                    let rpc: Value =
                        serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data())
                            .unwrap();
                    if conflict && channel == "ahp-chat:/original" {
                        let mut changed = consumption.clone();
                        changed["action"]["turnId"] = json!("conflicting-turn");
                        changed["serverSeq"] = json!(51);
                        peer.send(Message::text(
                            json!({"jsonrpc":"2.0","method":"action","params":changed}).to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                    peer.send(Message::text(json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"snapshot":{"resource":channel,"state":state}}}).to_string())).await.unwrap();
                }
            });
            let observed = ahp.observe(&a, &"ahp-chat:/original".into()).await;
            if conflict {
                assert!(observed.is_err());
            } else {
                assert!(observed.unwrap().is_some());
                assert!(ahp.trust() == Trust::Identity);
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn reverse_resource_requests_win_over_colliding_rpc_ids_and_control_frames() {
        let (_root, mut ahp, mut peer) = pair(true).await;
        let uri = format!("{}/skill.txt", ahp.plugin.as_ref().unwrap().uri);
        let server = tokio::spawn(async move {
            let request: Value =
                serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
            peer.send(Message::Ping(vec![1, 2, 3].into()))
                .await
                .unwrap();
            peer.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"method":"resourceRead","params":{"uri":uri}}).to_string())).await.unwrap();
            loop {
                match peer.next().await.unwrap().unwrap() {
                    Message::Pong(bytes) => assert_eq!(&bytes[..], &[1, 2, 3]),
                    Message::Text(text) => {
                        let reply: Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(reply["id"], request["id"]);
                        assert_eq!(reply["result"]["encoding"], "base64");
                        assert_eq!(
                            STANDARD
                                .decode(reply["result"]["data"].as_str().unwrap())
                                .unwrap(),
                            "keep é and binary \0 bytes".as_bytes()
                        );
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            peer.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"error":null,"result":{"answer":"real RPC response","serverSeq":7}}).to_string())).await.unwrap();
        });
        assert_eq!(
            ahp.rpc("subscribe", json!({"channel":"test"}))
                .await
                .unwrap()["answer"],
            "real RPC response"
        );
        assert_eq!(ahp.resource_reads, 1);
        assert!(ahp.last_resource_read.is_some());
        assert_eq!(ahp.server_seq, 7);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn observer_has_no_plugin_even_when_route_requires_one() {
        let (root, mut ahp, mut peer) = pair(false).await;
        let uri = url::Url::from_file_path(root.path().join("skill.txt"))
            .unwrap()
            .to_string();
        assert_eq!(ahp.customizations(), json!([]));
        let server = tokio::spawn(async move {
            let request: Value =
                serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
            peer.send(Message::text(
                json!({"jsonrpc":"2.0","id":1,"method":"resourceRead","params":{"uri":uri}})
                    .to_string(),
            ))
            .await
            .unwrap();
            let reply: Value =
                serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(reply["error"]["code"], -32009);
            peer.send(Message::text(
                json!({"jsonrpc":"2.0","id":request["id"],"result":{}}).to_string(),
            ))
            .await
            .unwrap();
        });
        ahp.rpc("subscribe", json!({"channel":"test"}))
            .await
            .unwrap();
        assert_eq!(ahp.resource_reads, 0);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn skill_readiness_requires_this_owner_revision_uri_and_required_children() {
        let (_root, ahp, _peer) = pair(true).await;
        let mut item = ahp.customizations()[0].clone();
        item["clientId"] = json!("owner");
        item["load"] = json!({"kind":"loaded"});
        item["children"] = json!([{"type":"skill","name":"rule"}]);
        let state = json!({"customizations":[item]});
        assert!(ahp.skills_loaded(&state));
        for (field, value) in [
            ("id", json!("other")),
            ("uri", json!("file:/other")),
            ("clientId", json!("other")),
            ("nonce", json!("old-revision")),
            ("load", json!({"kind":"loading"})),
            ("children", json!([])),
        ] {
            let mut wrong = state.clone();
            wrong["customizations"][0][field] = value;
            assert!(!ahp.skills_loaded(&wrong), "{field} must match");
        }
    }

    #[tokio::test]
    async fn rejected_action_must_match_client_sequence_and_turn() {
        let (_root, mut ahp, _peer) = pair(false).await;
        let exact = json!({"serverSeq":9,"origin":{"clientId":"owner","clientSeq":1},"action":{"type":"chat/turnStarted","turnId":"turn"},"rejectionReason":"fixture refusal"});
        for pointer in [
            "/origin/clientId",
            "/origin/clientSeq",
            "/action/turnId",
            "/action/type",
        ] {
            let mut other = exact.clone();
            *other.pointer_mut(pointer).unwrap() = json!("different");
            ahp.action(&other);
            assert!(!ahp.rejected);
        }
        ahp.action(&exact);
        assert!(ahp.rejected);
        assert_eq!(ahp.server_seq, 9);
    }

    #[tokio::test]
    async fn setup_refusals_keep_phase_and_known_code_without_remote_text() {
        for (message, expected_code) in [
            (
                "Loading your organization's managed settings took longer than 30 seconds. Please try again.",
                "managed-settings-timeout",
            ),
            (
                "Loading your organization's managed settings took longer than 30 seconds. Please try again. token=fixture-secret",
                "host-refused",
            ),
            ("private prompt and token=fixture-secret", "host-refused"),
        ] {
            let (_root, mut ahp, mut peer) = pair(false).await;
            let server = tokio::spawn(async move {
                let request: Value =
                    serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data())
                        .unwrap();
                peer.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":message,"data":{"private":"fixture-secret"}}}).to_string())).await.unwrap();
            });
            assert!(ahp.rpc("createSession", json!({})).await.is_err());
            assert!(
                ahp.is_connected(),
                "a host RPC refusal is not a closed socket"
            );
            let reason = ahp.setup_error(SetupPhase::CreateSession, SetupCode::InvalidResponse);
            let diagnostic = serde_json::to_value(&ahp.setup_failure).unwrap();
            assert_eq!(diagnostic["phase"], "create-session");
            assert_eq!(diagnostic["code"], expected_code);
            assert_eq!(diagnostic["rpcCode"], -32603);
            assert!(!diagnostic.to_string().contains("fixture-secret"));
            assert!(!reason.contains("fixture-secret"));
            assert!(reason.starts_with("Session creation failed:"));
            assert!(reason.ends_with("No prompt was sent."));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn local_client_timeout_is_distinct_from_the_hosts_managed_settings_refusal() {
        let (_root, mut ahp, _unresponsive_peer) = pair(false).await;
        assert_eq!(
            ahp.rpc("createSession", json!({})).await.unwrap_err(),
            "host request timed out"
        );
        let reason = ahp.setup_error(SetupPhase::CreateSession, SetupCode::InvalidResponse);
        let diagnostic = serde_json::to_value(&ahp.setup_failure).unwrap();
        assert_eq!(diagnostic["phase"], "create-session");
        assert_eq!(diagnostic["code"], "client-timeout");
        assert!(diagnostic["rpcCode"].is_null());
        assert!(reason.contains("local client timed out"));
        assert!(!reason.contains("organization settings"));
        assert!(
            ahp.is_connected(),
            "a reply deadline is not proof of socket failure"
        );
    }

    #[tokio::test]
    async fn create_session_retains_a_managed_settings_refusal_after_thirty_seconds() {
        let (_root, mut ahp, mut peer) = pair(false).await;
        let server = tokio::spawn(async move {
            let request: Value =
                serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(request["method"], "createSession");
            tokio::time::sleep(Duration::from_secs(31)).await;
            peer.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"Loading your organization's managed settings took longer than 30 seconds. Please try again."}}).to_string())).await.unwrap();
        });
        assert_eq!(
            ahp.rpc("createSession", json!({})).await.unwrap_err(),
            "host rejected request"
        );
        ahp.setup_error(SetupPhase::CreateSession, SetupCode::InvalidResponse);
        let diagnostic = serde_json::to_value(&ahp.setup_failure).unwrap();
        assert_eq!(diagnostic["phase"], "create-session");
        assert_eq!(diagnostic["code"], "managed-settings-timeout");
        assert_eq!(diagnostic["rpcCode"], -32603);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn malformed_approval_policy_is_rejected_before_managed_dispatch() {
        let (_root, ahp, _peer) = pair(false).await;
        assert!(Ahp::validate_managed_route(&ahp.route).is_ok());
        for policy in [
            json!({}),
            json!({"autoApprove":"default"}),
            json!({"autoApprove":"assisted"}),
            json!({"autoApprove":"autoApprove"}),
        ] {
            let mut route = ahp.route.clone();
            route["sessionPolicy"] = policy;
            assert!(Ahp::validate_managed_route(&route).is_ok());
        }
        for policy in [
            json!(null),
            json!([]),
            json!("autoApprove"),
            json!(true),
            json!({"autoApprove":"autoapprove"}),
            json!({"autoApprove":"AutoApprove"}),
            json!({"autoApprove":"autoApprove "}),
            json!({"autoApprove":"unknown"}),
            json!({"autoApprove":null}),
            json!({"autoApprove":true}),
            json!({"autoApprove":1}),
        ] {
            let mut route = ahp.route.clone();
            route["sessionPolicy"] = policy.clone();
            let error = Ahp::validate_managed_route(&route).err().unwrap();
            assert_eq!(
                serde_json::to_value(error.code).unwrap(),
                "invalid-route",
                "{policy}"
            );
        }
    }

    #[tokio::test]
    async fn explicit_full_approval_requires_both_configured_and_effective_policy() {
        let (_root, mut ahp, _peer) = pair(false).await;
        // No explicit full-approval request preserves the existing route behavior.
        assert!(ahp.verify_requested_approval(&json!({})).is_ok());
        ahp.route["sessionPolicy"] = json!({"autoApprove":"autoApprove"});
        for values in [
            json!({}),
            json!({"autoApprove":"autoApprove"}),
            json!({"autoApprove":"default","effectiveApprovalMode":"autoApprove"}),
            json!({"autoApprove":"autoApprove","effectiveApprovalMode":"default"}),
        ] {
            let error = ahp
                .verify_requested_approval(&json!({"config":{"values":values}}))
                .unwrap_err();
            let diagnostic = serde_json::to_value(&ahp.setup_failure).unwrap();
            assert_eq!(diagnostic["phase"], "verify-session");
            assert_eq!(diagnostic["code"], "approval-policy-unavailable");
            assert!(error.contains("requested full approval policy"));
        }
        assert!(ahp.verify_requested_approval(&json!({"config":{"values":{"autoApprove":"autoApprove","effectiveApprovalMode":"autoApprove"}}})).is_ok());
        ahp.route["sessionPolicy"] = json!({"autoApprove":"default"});
        assert!(ahp.verify_requested_approval(&json!({})).is_ok());
    }

    #[test]
    fn continuation_approval_honors_own_selection_without_inheriting_a_full_report() {
        let route = json!({"sessionPolicy":{"autoApprove":"autoApprove"}});
        let session = json!({"defaultChat":"chat", "config":{"values":{
            "autoApprove":"autoApprove", "effectiveApprovalMode":"autoApprove"}}});
        for state in [
            json!({}),
            json!({"config":{"values":{}}}),
            json!({"config":{"values":{"mode":"interactive"}}}),
            json!({"config":{"values":{"autoApprove":"autoApprove","effectiveApprovalMode":"autoApprove"}}}),
            json!({"config":{"values":{"effectiveApprovalMode":"autoApprove"}}}),
        ] {
            assert!(
                continuation_approval(&route, &session, "chat", &state).is_ok(),
                "{state}"
            );
        }
        for state in [
            json!({"config":null}),
            json!({"config":{}}),
            json!({"config":{"values":null}}),
            json!({"config":{"schema":{},"values":{}}}),
            json!({"config":{"values":{"approvalMode":"allow-all"}}}),
            json!({"config":{"values":{"autoApprove":"autoApprove"}}}),
            json!({"config":{"values":{"autoApprove":"default","effectiveApprovalMode":"default"}}}),
            json!({"config":{"values":{"effectiveApprovalMode":"default"}}}),
            json!({"config":{"values":{"autoApprove":null}}}),
        ] {
            assert!(
                continuation_approval(&route, &session, "chat", &state).is_err(),
                "{state}"
            );
        }
        assert!(continuation_approval(&route, &session, "nondefault", &json!({})).is_err());
        let mut downgraded = session;
        downgraded["config"]["values"]["autoApprove"] = json!("default");
        assert!(
            continuation_approval(
                &route,
                &downgraded,
                "chat",
                &json!({"config":{"values":{
            "autoApprove":"autoApprove", "effectiveApprovalMode":"autoApprove"}}})
            )
            .is_err()
        );
        // A default route retains its existing non-full policy semantics.
        let route = json!({"sessionPolicy":{"autoApprove":"default"}});
        let session = json!({"defaultChat":"chat","config":{"values":{"autoApprove":"default"}}});
        assert!(
            continuation_approval(
                &route,
                &session,
                "chat",
                &json!({"config":{"values":{"autoApprove":"default"}}})
            )
            .is_ok()
        );
        assert!(
            continuation_approval(
                &route,
                &session,
                "chat",
                &json!({"config":{"values":{"effectiveApprovalMode":"autoApprove"}}})
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn continuation_diagnostics_identify_local_authority_without_remote_error_text() {
        let (_root, mut ahp, _peer) = pair(false).await;
        ahp.rpc_failure = Some(RpcFailure::refusal(&json!({"code":-32603,
            "message":"fixture-secret endpoint", "data":{"transcript":"private-content"}})));
        let reason = ahp.continuation_error(SetupCode::InvalidBinding);
        let diagnostic = serde_json::to_value(&ahp.setup_failure).unwrap();
        assert_eq!(diagnostic["phase"], "verify-continuation");
        assert_eq!(diagnostic["code"], "host-refused");
        assert_eq!(diagnostic["predecessorAuthority"], "retained-local-chain");
        assert_eq!(diagnostic["rpcCode"], -32603);
        assert!(!diagnostic.to_string().contains("fixture-secret"));
        assert!(!diagnostic.to_string().contains("private-content"));
        assert!(!reason.contains("fixture-secret"));
        assert!(reason.ends_with("No prompt was sent."));
    }

    fn ownership_fixture() -> (ActionRecord, ActionRecord, Value, &'static str) {
        let prior = ActionRecord {
            request: Request {
                kind: "start".into(),
                target: "fixture".into(),
                prompt: "prior".into(),
                predecessor: None,
            },
            request_digest: "fixture".into(),
            route: json!({"pluginRevision":"fixture-revision"}),
            route_digest: "fixture".into(),
            owner: "prior".into(),
            session: "ahp-session:/fixture".into(),
            turn_id: "prior-turn".into(),
            client_id: "prior-client".into(),
            client_seq: 1,
            progress: Stage::Accepted {
                chat: "ahp-chat:/fixture".into(),
            },
            terminal: Some(json!({"id":"prior-turn","state":"complete"})),
            delivery: None,
        };
        let mut action = prior.clone();
        action.client_id = "next-client".into();
        let uri = "file:///fixture/skills";
        // The actual fd90 cache shape: inactive original client, retained
        // merged plugin with its original client-specific nonce and load.
        let session = json!({"activeClients":[],"customizations":[{
            "type":"plugin","id":uri,"uri":uri,"name":"fixture skills","enabled":true,
            "clientId":"prior-client","nonce":"fixture-revision:prior-client:resource-base64-v1",
            "load":{"kind":"loaded"},"children":[{"type":"skill","name":"rule"}]
        }]});
        (action, prior, session, uri)
    }

    #[test]
    fn exact_retired_predecessor_plugin_metadata_allows_new_owner_preflight() {
        let (a, prior, session, uri) = ownership_fixture();
        let observed = continuation_ownership_state(&a, &prior, &session, Some(uri));
        let diagnostic = observed
            .as_ref()
            .err()
            .map(|code| serde_json::to_value(code).unwrap());
        assert!(
            matches!(observed, Ok(ContinuationReadiness::Ready)),
            "{diagnostic:?}"
        );
        let mut waiting = session.clone();
        waiting["activeClients"] = json!([{"clientId":prior.client_id}]);
        assert!(matches!(
            continuation_ownership_state(&a, &prior, &waiting, Some(uri)),
            Ok(ContinuationReadiness::WaitingForPredecessor)
        ));
    }

    #[test]
    fn retired_plugin_exemption_never_accepts_foreign_ownerless_or_changed_provenance() {
        let (a, prior, original, uri) = ownership_fixture();
        for (field, value) in [
            ("type", json!("directory")),
            ("id", json!("different")),
            ("uri", json!("file:///different")),
            ("clientId", json!("foreign-client")),
            ("clientId", Value::Null),
            ("nonce", json!("different")),
            ("nonce", Value::Null),
        ] {
            let mut session = original.clone();
            session["customizations"][0][field] = value;
            assert!(
                matches!(
                    continuation_ownership_state(&a, &prior, &session, Some(uri)),
                    Err(SetupCode::PluginCollision)
                ),
                "{field}"
            );
        }
        let mut session = original;
        session["customizations"][0]
            .as_object_mut()
            .unwrap()
            .remove("clientId");
        assert!(matches!(
            continuation_ownership_state(&a, &prior, &session, Some(uri)),
            Err(SetupCode::PluginCollision)
        ));
        let (_, _, mut session, _) = ownership_fixture();
        let mut foreign = session["customizations"][0].clone();
        foreign["clientId"] = json!("foreign-client");
        session["customizations"]
            .as_array_mut()
            .unwrap()
            .push(foreign);
        assert!(matches!(
            continuation_ownership_state(&a, &prior, &session, Some(uri)),
            Err(SetupCode::PluginCollision)
        ));
    }

    #[test]
    #[ignore = "explicit private metadata replay; never connects or serves resources"]
    fn replay_private_continuation_ownership_snapshot() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Snapshot {
            action: ActionRecord,
            predecessor: ActionRecord,
            session: Value,
            plugin_uri: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            version: u32,
            snapshots: Vec<Snapshot>,
        }
        let path = std::env::var_os("AGENT_DELEGATION_OWNERSHIP_FIXTURE")
            .expect("explicit private fixture path required");
        let input: Input = serde_json::from_reader(
            std::fs::File::open(path).expect("private fixture unavailable"),
        )
        .expect("invalid private fixture");
        assert_eq!(input.version, 1);
        assert!(!input.snapshots.is_empty());
        for snapshot in input.snapshots {
            assert_eq!(snapshot.action.session, snapshot.predecessor.session);
            assert_eq!(
                snapshot.action.route_digest,
                snapshot.predecessor.route_digest
            );
            let root = snapshot.action.route["pluginRoot"]
                .as_str()
                .expect("captured plugin root required");
            assert_eq!(
                url::Url::from_file_path(root)
                    .expect("absolute captured root")
                    .as_str(),
                snapshot.plugin_uri
            );
            let observed = continuation_ownership_state(
                &snapshot.action,
                &snapshot.predecessor,
                &snapshot.session,
                Some(&snapshot.plugin_uri),
            );
            let diagnostic = observed
                .as_ref()
                .err()
                .map(|code| serde_json::to_value(code).unwrap());
            assert!(
                matches!(observed, Ok(ContinuationReadiness::Ready)),
                "{diagnostic:?}"
            );
        }
    }

    #[tokio::test]
    async fn observation_validation_keeps_the_socket_while_a_close_marks_it_disconnected() {
        let (_root, mut ahp, mut peer) = pair(true).await;
        let server = tokio::spawn(async move {
            let request: Value =
                serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
            peer.send(Message::text(json!({"jsonrpc":"2.0","id":request["id"],"result":{"snapshot":{"resource":"different-chat","state":{}}}}).to_string())).await.unwrap();
            peer.send(Message::Close(None)).await.unwrap();
        });
        assert_eq!(
            ahp.snapshot("ahp-chat:/original").await.unwrap_err(),
            "unexpected channel snapshot"
        );
        assert!(ahp.is_connected());
        assert!(ahp.skill_readiness_detail().is_some());
        assert_eq!(
            ahp.receive_until(Instant::now() + Duration::from_secs(1))
                .await
                .unwrap_err(),
            "host disconnected"
        );
        assert!(!ahp.is_connected());
        server.await.unwrap();
    }
}
impl AssignmentBackend for Ahp {
    type Intent = ActionRecord;
    type Locator = String;
    async fn create(&mut self, a: &ActionRecord, permit: SendPermit) -> Result<String> {
        let admission = permit.check(a, "create")?;
        let workspace = url::Url::from_file_path(&self.config.target.workspace)
            .map_err(|_| "invalid workspace path")?;
        let policy = self.route.get("sessionPolicy").cloned().unwrap_or_else(
            || json!({"isolation":"folder","mode":"interactive","autoApprove":"default"}),
        );
        self.rpc_admitted(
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
                    "customizations": self.customizations()
                }
            }),
            admission,
        )
        .await
        .map_err(|_| self.setup_error(SetupPhase::CreateSession, SetupCode::InvalidResponse))?;
        let state = self
            .snapshot(&a.session)
            .await
            .map_err(|_| self.setup_error(SetupPhase::VerifySession, SetupCode::InvalidResponse))?;
        self.config
            .verify_workspace(&state["workingDirectories"])
            .map_err(|_| self.setup_error(SetupPhase::VerifySession, SetupCode::InvalidBinding))?;
        if state["provider"] != self.config.target.provider.as_deref().unwrap() {
            return Err(self.setup_error(SetupPhase::VerifySession, SetupCode::InvalidBinding));
        }
        self.verify_requested_approval(&state)?;
        self.wait_skills(&a.session).await.map_err(|_| {
            self.setup_error(SetupPhase::LoadSkills, SetupCode::RequiredSkillsUnavailable)
        })?;
        let chat = state["defaultChat"]
            .as_str()
            .filter(|s| s.starts_with("ahp-chat:/"))
            .map(str::to_owned)
            .ok_or_else(|| {
                self.setup_error(SetupPhase::VerifySession, SetupCode::InvalidBinding)
            })?;
        // Subscribe before turn start so completion/rejection notifications
        // cannot fall between dispatch and the first chat observation.
        self.snapshot(&chat)
            .await
            .map_err(|_| self.setup_error(SetupPhase::VerifySession, SetupCode::InvalidResponse))?;
        Ok(chat)
    }
    async fn start(&mut self, a: &ActionRecord, chat: &String, permit: SendPermit) -> Result<()> {
        let admission = permit.check(a, "turn")?;
        // Whatever becomes of this write, the turn runs on this instance.
        self.causal = a.delivery.is_none();
        self.queue_dispatched = a.delivery.is_some();
        let model = self.config.target.model.selection();
        let message = json!({"origin":{"kind":"user"},"text":a.request.prompt,"model":model});
        let action = match &a.delivery {
            Some(delivery) => {
                json!({"type":"chat/pendingMessageSet","kind":"queued","id":delivery.pending_message_id,"message":message})
            }
            None => {
                json!({"type":"chat/turnStarted","turnId":a.turn_id,"startedAt":chrono::Utc::now().to_rfc3339(),"message":message})
            }
        };
        let result = self
            .send(json!({
                "jsonrpc": "2.0",
                "method": "dispatchAction",
                "params": {
                    "channel": chat,
                    "clientSeq": a.client_seq,
                    "action": action
                }
            }))
            .await;
        drop(admission);
        result
    }
    async fn observe(&mut self, a: &ActionRecord, chat: &String) -> Result<Option<Value>> {
        if a.delivery.is_some() {
            if self.queue_conflict {
                return Err("conflicting pending-message consumption evidence".into());
            }
            if a.turn_id.is_empty() {
                return Ok(None);
            }
            // Only a mapping already retained by the journal changes the exact
            // turn this owner observes; a same-prompt turn is never a fallback.
            self.turn_id = a.turn_id.clone();
        }
        if self.role == Role::Service {
            return Err("resource services collect through passive accepted-turn lookup".into());
        }
        let session = self.recorded_session(a, chat).await?;
        let requests = session["inputNeeded"].as_array();
        self.pending_approvals = Some(
            requests
                .into_iter()
                .flatten()
                .filter(|request| {
                    request["chat"] == *chat
                        && request["turnId"] == a.turn_id
                        && request["kind"] == "toolConfirmation"
                })
                .count() as u64,
        );
        self.input_needed = Some(requests.into_iter().flatten().any(|request| {
            request["chat"] == *chat
                && (request["turnId"] == a.turn_id || request["kind"] == "chatInput")
                && request["kind"] != "toolClientExecution"
        }));
        let mut attention: Vec<String> = requests
            .into_iter()
            .flatten()
            .filter(|request| {
                request["chat"] == *chat
                    && (request["turnId"] == a.turn_id || request["kind"] == "chatInput")
                    && request["kind"] != "toolClientExecution"
            })
            .map(|request| serde_json::to_string(request).unwrap())
            .collect();
        attention.sort();
        self.attention_digest = (!attention.is_empty())
            .then(|| hash(serde_json::to_string(&attention).unwrap().as_bytes()));
        let state = self.snapshot(chat).await?;
        if self.rejected {
            return Err("host rejected the exact turn".into());
        }
        if self.queue_conflict {
            return Err("conflicting pending-message consumption evidence".into());
        }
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
            self.causal = true;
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
    fn trust(&self) -> Trust {
        // A host that records terminal evidence is the authority on how a
        // turn ended, unless this process itself dispatched or watched the
        // turn on this instance. A terminal state seen cold may be a replay's
        // projection of an interrupted turn.
        if self.saved_accepted_turn && !self.causal {
            Trust::Identity
        } else {
            Trust::Terminal
        }
    }
}

#[cfg(all(test, unix))]
#[path = "nonrestoring_tests.rs"]
mod nonrestoring_tests;

#[cfg(test)]
mod send_tests {
    use super::*;
    use crate::{
        action::{self, Stage, admission, store::Store},
        invocation::AdmissionCommand,
    };
    use std::{
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    #[derive(Default)]
    struct Trace {
        buffered: Vec<String>,
        delivered: Vec<String>,
        dropped: usize,
        closed: usize,
    }
    struct Backpressure {
        trace: Arc<Mutex<Trace>>,
        started: Arc<tokio::sync::Notify>,
        blocked: bool,
        pending: Option<Message>,
    }
    impl Sink<Message> for Backpressure {
        type Error = std::io::Error;
        fn poll_ready(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(
            mut self: Pin<&mut Self>,
            message: Message,
        ) -> std::result::Result<(), Self::Error> {
            self.trace
                .lock()
                .unwrap()
                .buffered
                .push(message.to_string());
            self.pending = Some(message);
            self.started.notify_one();
            Ok(())
        }
        fn poll_flush(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            if self.blocked {
                return Poll::Pending;
            }
            if let Some(message) = self.pending.take() {
                self.trace
                    .lock()
                    .unwrap()
                    .delivered
                    .push(message.to_string());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            // A graceful close would release the buffered prompt: the production
            // timeout path must drop the transport rather than invoke this.
            self.trace.lock().unwrap().closed += 1;
            if let Some(message) = self.pending.take() {
                self.trace
                    .lock()
                    .unwrap()
                    .delivered
                    .push(message.to_string());
            }
            Poll::Ready(Ok(()))
        }
    }
    impl Drop for Backpressure {
        fn drop(&mut self) {
            self.trace.lock().unwrap().dropped += 1;
        }
    }

    #[tokio::test]
    async fn timed_out_buffered_prompt_is_disposed_before_pause_and_cannot_flush_on_observation() {
        let (temp, _legacy, request) = action::tests::setup();
        let control = temp.path().join("admission");
        let root = temp.path().join("registered");
        let write = |name: &str, value: Value| {
            let path = temp.path().join(name);
            std::fs::write(&path, value.to_string()).unwrap();
            path
        };
        let configured = admission::run(
            AdmissionCommand::Configure(write(
                "scope.json",
                json!({"version":1,"scopeId":"timeout","stores":[root]}),
            )),
            &control,
        )
        .unwrap();
        admission::run(
            AdmissionCommand::Resume(write(
                "resume.json",
                json!({"expectedRevision":0,"pauseId":configured["pause"]["id"]}),
            )),
            &control,
        )
        .unwrap();
        let pause = write(
            "pause.json",
            json!({"expectedRevision":1,"pauseId":"after-timeout","reason":"test write boundary"}),
        );
        let store = Store::new(&root);
        store
            .prepare(&request.original, [request.key.clone()].into())
            .unwrap();
        let (_, claimed) = action::claim(&store, &request).unwrap();
        let (owner, _) = claimed.unwrap();
        let (creating, permit) = owner.begin(&store, Stage::Creating).unwrap();
        drop(permit.check(&creating, "create").unwrap());
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/original".into(),
                },
            )
            .unwrap();
        let (sending, permit) = owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/original".into(),
                },
            )
            .unwrap();
        let lease = permit.check(&sending, "turn").unwrap();
        let trace = Arc::new(Mutex::new(Trace::default()));
        let started = Arc::new(tokio::sync::Notify::new());
        let mut socket = Some(Backpressure {
            trace: trace.clone(),
            started: started.clone(),
            blocked: true,
            pending: None,
        });
        let mut sending_once = Box::pin(async {
            let result = send_frame(
                &mut socket,
                Message::text("original prompt"),
                Duration::from_millis(50),
            )
            .await;
            drop(lease);
            result
        });
        tokio::select! {
            result = &mut sending_once => panic!("send ended before backpressure checkpoint: {result:?}"),
            _ = started.notified() => {}
        }
        assert!(admission::run(AdmissionCommand::Pause(pause.clone()), &control).is_err());
        assert_eq!(sending_once.await.unwrap_err(), "host send timed out");
        assert!(socket.is_none());
        assert_eq!(trace.lock().unwrap().dropped, 1);
        admission::run(AdmissionCommand::Pause(pause), &control).unwrap();
        assert_eq!(
            action::outcome(&store, &owner.reference).unwrap()["status"],
            "uncertain"
        );
        let recorded =
            store.lock_ref(&owner.reference).unwrap().record.actions[&request.key].clone();
        assert_eq!(recorded.turn_id, sending.turn_id);
        assert_eq!(recorded.session, sending.session);
        assert_eq!(recorded.route, sending.route);
        assert!(
            send_frame(
                &mut socket,
                Message::text("observe"),
                Duration::from_millis(50)
            )
            .await
            .is_err()
        );
        // Reconnection uses a fresh transport. Only observation is written;
        // the original prompt was never retained in a reconnect/send queue.
        socket = Some(Backpressure {
            trace: trace.clone(),
            started,
            blocked: false,
            pending: None,
        });
        send_frame(
            &mut socket,
            Message::text("observe original turn"),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        let trace = trace.lock().unwrap();
        assert_eq!(trace.closed, 0);
        assert_eq!(trace.buffered, ["original prompt", "observe original turn"]);
        assert_eq!(trace.delivered, ["observe original turn"]);
    }
}
