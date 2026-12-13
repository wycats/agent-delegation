//! Full assignments attach to a saved AHP 1.1 session for the lifetime of its turn.
use crate::invocation::AssignmentCommand;
mod binding;
mod connection;
pub(crate) mod migration;
pub(crate) mod plugin;
pub(crate) mod profile;
mod result;
pub(crate) mod shared;

pub(crate) use result::{saved_result, verify_terminal_turn};

use binding::Binding;
use connection::{Connection, InstanceBinding};
use plugin::Plugin;
use profile::{Config, ReceiptLock, read_json, save, save_new, sidecar};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tokio::time::{Duration, Instant, timeout};
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn terminal_turn<'a>(state: &'a Value, id: &str) -> Option<&'a Value> {
    state["turns"].as_array()?.iter().find(|turn| {
        turn["id"] == id
            && matches!(
                turn["state"].as_str(),
                Some("complete" | "error" | "cancelled")
            )
    })
}

fn settled(attempt: &Value) -> bool {
    matches!(
        attempt["outcome"].as_str(),
        Some("complete" | "error" | "cancelled" | "rejected")
    )
}

fn report_rejected(receipt: &Value) {
    println!(
        "{}",
        json!({
            "outcome": "rejected", "turnId": receipt["attempt"]["turnId"],
            "clientId": receipt["clientId"], "session": receipt["session"], "chat": receipt["chat"]
        })
    );
}

struct Assignment {
    config: Config,
    receipt_path: PathBuf,
    receipt: Value,
    conn: Connection,
    bound_provider: Option<String>,
}

async fn observe_scope(
    config: &Config,
    conn: &mut Connection,
    bound_provider: Option<&str>,
) -> Result<(Value, Value, String)> {
    let session = conn.session.clone();
    let chat = conn.chat.clone();
    let session_state = conn.snapshot(&session).await?;
    let provider = config.verify_session(&session_state, &chat, bound_provider)?;
    let state = conn.snapshot(&chat).await?;
    if !state["workingDirectories"].is_null() {
        config.verify_workspace(&state["workingDirectories"])?;
    }
    Ok((session_state, state, provider))
}

/// Both check and explicit connection repair use a fresh, read-only observer.
/// This path never adopts the saved client or opens a client-served plugin.
async fn observe_fresh(
    config: &Config,
    conn: &mut Connection,
    bound_provider: Option<&str>,
) -> Result<(Value, String)> {
    conn.attach(&Uuid::new_v4().to_string(), false).await?;
    let (_, state, provider) = observe_scope(config, conn, bound_provider).await?;
    config.verify_model(&conn.snapshot("ahp-root://").await?, &provider)?;
    let model = config.verify_reported_model(&state)?;
    Ok((
        json!({"status":state["status"],"turnActive":!state["activeTurn"].is_null(),
        "queuedMessages":state["queuedMessages"].as_array().map(Vec::len),"lastModelId":model}),
        provider,
    ))
}

async fn reconnect(
    config: &Config,
    receipt: &Value,
    path: &Path,
    previous: Option<&Binding>,
) -> Result<()> {
    let mut conn = timeout(
        Duration::from_secs(30),
        Connection::open(config, receipt, InstanceBinding::Rediscover),
    )
    .await
    .map_err(|_| "editor connection timed out")??;
    let (summary, provider) =
        observe_fresh(config, &mut conn, previous.map(|b| b.provider.as_str())).await?;
    let binding = Binding::verified(receipt, conn.instance_id.clone(), provider)?;
    // No ordinary assignment persistence occurs on this path, including errors.
    // Atomic publication is the final fallible operation after verification.
    binding.publish(path)?;
    println!(
        "{}",
        json!({"outcome":"reconnected","savedInstanceId":config.target.instance_id,
        "previousInstanceId":previous.map(|b|b.instance_id.as_str()).unwrap_or(&config.target.instance_id),
        "currentInstanceId":binding.instance_id,"provider":binding.provider,
        "session":receipt["session"],"chat":receipt["chat"],"connection":Binding::path(path),
        "preserved":{"config":true,"receipt":true,"status":true,"transcripts":true,"results":true},
        "check":summary})
    );
    Ok(())
}

/// Prepare distinct future work in the same idle conversation without turning
/// an unresolved predecessor into a fabricated terminal result. This operation
/// observes only; a separate, deliberate submit supplies the new assignment.
async fn new_receipt(
    config: &Config,
    receipt: &Value,
    path: &Path,
    previous: Option<&Binding>,
    destination: &Path,
) -> Result<()> {
    let absolute = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| "current directory unavailable")?
            .join(destination)
    };
    let parent = absolute
        .parent()
        .ok_or("new receipt needs a parent directory")?
        .canonicalize()
        .map_err(|_| "new receipt directory unavailable")?;
    let destination = parent.join(absolute.file_name().ok_or("invalid new receipt path")?);
    // `path` is canonical from run(), and the destination's parent is now
    // canonical too. Reserve both receipts' artifact names even when those
    // files do not yet exist, including through an aliased parent directory.
    let owned_paths = |receipt: &Path| {
        [
            "",
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
            ".lock",
            ".migration.json",
            ".migration-guard.lock",
        ]
        .map(|suffix| sidecar(receipt, suffix))
    };
    let previous_paths = owned_paths(path);
    if owned_paths(&destination)
        .iter()
        .any(|candidate| previous_paths.contains(candidate))
    {
        return Err("new receipt and predecessor must have separate receipt and sidecar paths");
    }
    if destination.exists()
        || [
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
            ".migration.json",
            ".migration-guard.lock",
        ]
        .iter()
        .any(|suffix| sidecar(&destination, suffix).exists())
    {
        return Err("new receipt and its sidecar destinations must not exist");
    }
    let _destination_lock = ReceiptLock::acquire(&destination)?;
    let prior_bytes = fs::read(path).map_err(|_| "prior receipt unavailable")?;
    let mut conn = timeout(
        Duration::from_secs(30),
        Connection::open(config, receipt, InstanceBinding::Rediscover),
    )
    .await
    .map_err(|_| "editor connection timed out")??;
    let (summary, provider) =
        observe_fresh(config, &mut conn, previous.map(|b| b.provider.as_str())).await?;
    if summary["turnActive"] != false || summary["queuedMessages"].as_u64().unwrap_or(0) > 0 {
        return Err("the saved chat has active or queued work; no new receipt was created");
    }
    let next = json!({
        "target":receipt["target"], "session":receipt["session"], "chat":receipt["chat"],
        "clientId":Uuid::new_v4().to_string(), "clientSeq":0, "serverSeq":0,
        "attempt":null, "createdAt":now(),
        "previousAssignment":{
            "receipt":path, "receiptSha256":format!("{:x}",Sha256::digest(&prior_bytes)),
            "attempt":receipt["attempt"], "outcomePreserved":true
        }
    });
    let binding = Binding::verified(&next, conn.instance_id.clone(), provider)?;
    // Publish without replacing either destination. The original receipt,
    // connection, transcripts and result artifacts are never written here.
    binding.publish_new(&destination)?;
    if let Err(error) = save_new(&destination, &next) {
        let _ = fs::remove_file(Binding::path(&destination));
        return Err(error);
    }
    println!(
        "{}",
        json!({
            "outcome":"new-receipt", "receipt":destination, "previousReceipt":path,
            "previousAttempt":receipt["attempt"], "session":next["session"], "chat":next["chat"],
            "clientId":next["clientId"], "promptSent":false, "previousOutcomeChanged":false,
            "check":summary
        })
    );
    Ok(())
}

impl Assignment {
    fn persist(&mut self) -> Result<()> {
        if self.conn.terminal == Some("rejected") {
            self.receipt["attempt"]["outcome"] = "rejected".into();
        }
        self.receipt["serverSeq"] = self.conn.server_seq.into();
        save(&self.receipt_path, &self.receipt)
    }

    fn progress(&self, connected: bool) -> Result<()> {
        let conn = &self.conn;
        save(
            &sidecar(&self.receipt_path, ".status.json"),
            &json!({
                "pid": std::process::id(), "connected": connected,
                "session": conn.session, "chat": conn.chat, "attempt": self.receipt["attempt"],
                "events": conn.events, "lastEvent": conn.last_event,
                "observedTerminal": conn.terminal, "snapshots": conn.snapshots, "updatedAt": now()
            }),
        )
    }

    async fn dispatch(&mut self, channel: &str, action: Value) -> Result<()> {
        let seq = self.receipt["clientSeq"]
            .as_u64()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("invalid client sequence")?;
        self.receipt["clientSeq"] = seq.into();
        if action["type"] == "chat/turnStarted" {
            self.conn.turn = action["turnId"].as_str().map(str::to_owned);
            self.conn.start_seq = Some(seq);
            self.conn.terminal = None;
            self.receipt["attempt"]["clientSeq"] = seq.into();
        }
        self.persist()?;
        self.conn.dispatch(channel, seq, action).await
    }

    fn skills_loaded(&self, state: &Value, uri: &str) -> bool {
        state["customizations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| {
                p["type"] == "plugin"
                    && p["id"] == uri
                    && p["uri"] == uri
                    && p["clientId"] == self.receipt["clientId"]
                    && p["nonce"]
                        == plugin::nonce(
                            self.config.plugin_revision.as_deref(),
                            self.receipt["clientId"].as_str().unwrap(),
                        )
                    && p["load"]["kind"] == "loaded"
                    && self.config.required_skills.iter().all(|name| {
                        p["children"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|s| s["type"] == "skill" && &s["name"] == name)
                    })
            })
    }

    async fn restore(&mut self, session: &str, provider: &str) -> Result<()> {
        self.config
            .verify_model(&self.conn.snapshot("ahp-root://").await?, provider)?;
        let Some(path) = &self.config.target.plugin_root else {
            return Ok(());
        };
        if self.conn.plugin.is_none() {
            self.conn.plugin = Some(Plugin::open(path)?);
        }
        let plugin = self.conn.plugin.as_ref().ok_or("plugin unavailable")?;
        let uri = plugin.uri.clone();
        let manifest_name = plugin.manifest_name();
        let name = self
            .config
            .plugin_name
            .as_deref()
            .or(manifest_name.as_deref())
            .or_else(|| path.file_name()?.to_str())
            .unwrap_or("skills");
        let action = json!({
            "type": "session/activeClientSet",
            "activeClient": {
                "clientId": self.receipt["clientId"], "displayName": "Codex delegation", "tools": [],
                "customizations": [{
                    "type": "plugin", "id": uri, "uri": uri, "name": name,
                    "enabled": true, "nonce": plugin::nonce(self.config.plugin_revision.as_deref(), self.receipt["clientId"].as_str().unwrap())
                }]
            }
        });
        self.dispatch(session, action).await?;
        let deadline = Instant::now() + Duration::from_secs(30);
        tokio::time::timeout_at(deadline, async {
            loop {
                let revision = self.conn.session_revision;
                let state = self.conn.snapshot(session).await?;
                if self.skills_loaded(&state, &uri) {
                    return Ok(());
                }
                // Session actions announce catalog changes. Keep serving the
                // plugin even if the file request precedes the next change.
                while self.conn.session_revision == revision {
                    if Instant::now() >= deadline {
                        return Err("required plugin skills did not load");
                    }
                    self.conn.receive_until(deadline).await?;
                }
            }
        })
        .await
        .map_err(|_| "required plugin skills did not load")?
    }

    fn finish(&mut self, turn: &Value, state: &Value) -> Result<()> {
        let path = sidecar(&self.receipt_path, ".chat.json");
        save(&path, state)?;
        self.receipt["attempt"]["outcome"] = turn["state"].clone();
        self.persist()?;
        let has_written_reply = turn["responseParts"].as_array().is_some_and(|parts| {
            parts.iter().any(|p| {
                p["kind"] == "markdown"
                    && p["content"].as_str().is_some_and(|s| !s.trim().is_empty())
            })
        });
        println!(
            "{}",
            json!({"clientId":self.receipt["clientId"],"session":self.conn.session,"chat":self.conn.chat,
            "outcome":turn["state"],"turnId":turn["id"],"hasWrittenReply":has_written_reply,
            "transcript":path,"snapshots":self.conn.snapshots})
        );
        Ok(())
    }

    async fn wait(&mut self, chat: &str, turn: &str) -> Result<()> {
        let delay = Duration::from_millis(self.config.wait_ms.unwrap_or(240_000));
        let mut waiting = Some(Instant::now().checked_add(delay).ok_or("invalid waitMs")?);
        let mut progress = Instant::now() + Duration::from_secs(5);
        let mut ping = Instant::now() + Duration::from_secs(60);
        let mut events = self.conn.events;
        loop {
            if self.conn.terminal == Some("rejected") {
                return Ok(());
            }
            if let Some(expected) = self.conn.terminal {
                let state = self.conn.snapshot(chat).await?;
                let saved = terminal_turn(&state, turn)
                    .filter(|t| t["state"] == expected)
                    .ok_or("terminal event and saved turn disagree")?;
                return self.finish(saved, &state);
            }
            let now = Instant::now();
            if waiting.is_some_and(|d| d <= now) {
                println!(
                    "{}",
                    json!({"outcome":"waiting","turnId":turn,"session":self.conn.session,"chat":chat})
                );
                waiting = None;
            }
            if now >= progress {
                if self.conn.events != events {
                    self.progress(true)?;
                    events = self.conn.events;
                    ping = now + Duration::from_secs(60);
                }
                progress = now + Duration::from_secs(5);
            }
            if now >= ping {
                self.conn.request("ping", json!({})).await?;
                ping = Instant::now() + Duration::from_secs(60);
            }
            self.conn
                .receive_until(waiting.unwrap_or(progress).min(progress).min(ping))
                .await?;
        }
    }

    async fn operate(&mut self, mode: &AssignmentCommand, prompt: Option<String>) -> Result<()> {
        if matches!(mode, AssignmentCommand::Check) {
            let (summary, _) =
                observe_fresh(&self.config, &mut self.conn, self.bound_provider.as_deref()).await?;
            println!("{summary}");
            return Ok(());
        }
        let session = self.conn.session.clone();
        let chat = self.conn.chat.clone();
        let previous = self.receipt["attempt"]["turnId"]
            .as_str()
            .map(str::to_owned);
        let turn = match mode {
            AssignmentCommand::Submit(_) => Some(Uuid::new_v4().to_string()),
            AssignmentCommand::Watch => {
                Some(previous.clone().ok_or("no recorded attempt to watch")?)
            }
            _ => None,
        };
        // A resuming host can request a skill as soon as it recognizes its
        // original client ID, before the reconnect response arrives.
        if matches!(mode, AssignmentCommand::Watch | AssignmentCommand::Inspect)
            && let Some(path) = &self.config.target.plugin_root
        {
            self.conn.plugin = Some(Plugin::open(path)?);
        }
        let client_id = self.receipt["clientId"].as_str().unwrap().to_owned();
        self.conn.attach(&client_id, true).await?;
        let (session_state, mut state, provider) =
            observe_scope(&self.config, &mut self.conn, self.bound_provider.as_deref()).await?;
        if self.conn.terminal == Some("rejected") {
            self.persist()?;
        } else if !settled(&self.receipt["attempt"])
            && let Some(ref id) = previous
            && let Some(saved) = terminal_turn(&state, id)
        {
            self.receipt["attempt"]["outcome"] = saved["state"].clone();
        }
        self.progress(true)?;
        if matches!(mode, AssignmentCommand::Inspect) {
            let path = sidecar(&self.receipt_path, ".inspect.json");
            save(&path, &state)?;
            self.persist()?;
            let uri = target_plugin_uri(&self.config);
            println!(
                "{}",
                json!({
                    "session": session, "chat": chat, "clientId": client_id,
                    "status": state["status"], "activeTurnId": state["activeTurn"]["id"],
                    "attempt": self.receipt["attempt"],
                    "skillsAvailable": uri.is_some_and(|uri| self.skills_loaded(&session_state, &uri)),
                    "transcript": path, "snapshots": self.conn.snapshots
                })
            );
            return Ok(());
        }
        let turn = turn.ok_or("missing turn")?;
        let can_submit = self.receipt["attempt"].is_null() || settled(&self.receipt["attempt"]);
        if matches!(mode, AssignmentCommand::Submit(_)) {
            if !can_submit || !state["activeTurn"].is_null() {
                return Err("a turn is active or a previous attempt is unresolved");
            }
            // The previous attempt is settled. Subsequent events belong to the
            // new assignment only once its own start dispatch is recorded.
            self.conn.turn = None;
            self.conn.start_seq = None;
            self.conn.terminal = None;
        } else {
            if self.conn.terminal == Some("rejected") {
                return Ok(());
            }
            if let Some(saved) = terminal_turn(&state, &turn) {
                return self.finish(saved, &state);
            }
            if state["activeTurn"]["id"] != turn && self.conn.terminal.is_none() {
                return Err(
                    "recorded turn is neither active nor terminal; inspect before continuing",
                );
            }
        }
        self.restore(&session, &provider).await?;
        if let Some(prompt) = prompt {
            // Another client may have started work while the host loaded the plugin.
            state = self.conn.snapshot(&chat).await?;
            if !state["activeTurn"].is_null() {
                return Err("another turn started during setup");
            }
            let start = now();
            self.receipt["attempt"] = json!({
                "turnId": turn, "submittedAt": start, "outcome": "uncertain",
                "promptSha256": format!("{:x}", Sha256::digest(prompt.as_bytes()))
            });
            let model = &self.config.target.model;
            let mut wire_model = json!({"id": model.id});
            if let Some(level) = &model.thinking {
                wire_model["config"] = json!({"thinkingLevel": level});
            }
            let action = json!({
                "type": "chat/turnStarted", "turnId": turn, "startedAt": start,
                "message": {
                    "origin": {"kind": "user"}, "text": prompt,
                    "model": wire_model
                }
            });
            self.dispatch(&chat, action).await?;
            self.progress(true)?;
        }
        self.wait(&chat, &turn).await
    }
}

fn target_plugin_uri(config: &Config) -> Option<String> {
    url::Url::from_file_path(config.target.plugin_root.as_ref()?.canonicalize().ok()?)
        .ok()
        .map(String::from)
}

/// Stable identity at an explicitly deployed saved-pair ingress. Attempt and
/// result bytes may evolve; the conversation and effective route may not.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeploymentIdentity {
    pub session: String,
    pub chat: String,
    pub cli: PathBuf,
    pub profile: PathBuf,
    pub workspace: PathBuf,
    pub provider: Option<String>,
    pub model: Value,
}

pub(super) async fn run(
    config_path: &Path,
    receipt_path: &Path,
    mode: AssignmentCommand,
) -> Result<()> {
    run_inner(config_path, receipt_path, mode, None, None).await
}

pub(crate) async fn run_deployed(
    config_path: &Path,
    receipt_path: &Path,
    mode: AssignmentCommand,
    identity: &DeploymentIdentity,
    shared_control: Option<&Path>,
) -> Result<()> {
    run_inner(
        config_path,
        receipt_path,
        mode,
        Some(identity),
        shared_control,
    )
    .await
}

async fn run_inner(
    config_path: &Path,
    receipt_path: &Path,
    mode: AssignmentCommand,
    identity: Option<&DeploymentIdentity>,
    shared_control: Option<&Path>,
) -> Result<()> {
    let prompt = if let AssignmentCommand::Submit(prompt_path) = &mode {
        let text = fs::read_to_string(prompt_path).map_err(|_| "cannot read UTF-8 prompt file")?;
        if text.trim().is_empty() {
            return Err("empty prompt");
        }
        Some(text)
    } else {
        None
    };
    let path = receipt_path
        .canonicalize()
        .map_err(|_| "receipt unavailable")?;
    let _migration_guard = migration::receipt_guard(&path)?;
    let _lock = if !matches!(mode, AssignmentCommand::Check) {
        Some(ReceiptLock::acquire(&path)?)
    } else {
        None
    };
    let receipt = read_json(&path)?;
    let mut config = Config::read(config_path, &receipt)?;
    let binding = Binding::read(&path, &receipt)?;
    let migrated_provider = migration::saved_override(config_path, &path, &mut config, &receipt)?;
    if let Some(identity) = identity {
        let declared_provider = config.target.provider.as_deref().or(config
            .target
            .ws_module
            .as_ref()
            .map(|_| "copilotcli"));
        let mut effective_provider: Option<&str> = None;
        for provider in [
            declared_provider,
            migrated_provider.as_deref(),
            binding.as_ref().map(|b| b.provider.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if provider.is_empty() || effective_provider.is_some_and(|known| known != provider) {
                return Err("saved pair has contradictory deployment provider evidence");
            }
            effective_provider = Some(provider);
        }
        let actual = DeploymentIdentity {
            session: receipt["session"]
                .as_str()
                .ok_or("missing session")?
                .to_owned(),
            chat: receipt["chat"].as_str().ok_or("missing chat")?.to_owned(),
            cli: config.target.cli.clone(),
            profile: config.target.profile.clone(),
            workspace: config.target.workspace.clone(),
            provider: effective_provider.map(str::to_owned),
            model: config.target.model.selection(),
        };
        if &actual != identity {
            return Err("saved pair differs from the deployment conversation or effective route");
        }
    }
    let mut shared = crate::action::admission::saved_operation(config_path, &path)
        .map_err(|_| "shared saved-pair binding is unavailable, incomplete, or paused")?;
    if let Some(control) = shared_control {
        if shared
            .as_ref()
            .is_none_or(|binding| binding.control != control)
        {
            return Err("deployment requires this saved pair in its declared shared runtime");
        }
    }
    if let Some(shared) = &shared {
        shared.apply(&mut config);
    }
    if migrated_provider.is_some() || shared.is_some() {
        match mode {
            AssignmentCommand::Reconnect => {
                return Err(
                    "this receipt belongs to central routing; use its coordinator to replace the shared binding",
                );
            }
            AssignmentCommand::NewReceipt(_) => {
                return Err(
                    "successor receipts are not yet supported for centrally migrated pairs; central reconnect does not enable a successor; use managed fresh routes for independent new work",
                );
            }
            _ => {}
        }
    }
    if matches!(mode, AssignmentCommand::Reconnect) {
        return reconnect(&config, &receipt, &path, binding.as_ref()).await;
    }
    if let AssignmentCommand::NewReceipt(destination) = &mode {
        return new_receipt(&config, &receipt, &path, binding.as_ref(), destination).await;
    }
    let previous_turn = receipt["attempt"]["turnId"].clone();
    if matches!(mode, AssignmentCommand::Watch) && receipt["attempt"]["outcome"] == "rejected" {
        report_rejected(&receipt);
        return Ok(());
    }
    if matches!(
        mode,
        AssignmentCommand::Submit(_) | AssignmentCommand::Watch | AssignmentCommand::Inspect
    ) && let Some(shared) = &mut shared
    {
        // Inspect reattaches the saved client and serves its skills, just as
        // Watch does. Only Check uses a fresh passive observer.
        shared
            .reserve_conversation()
            .map_err(|_| "conversation has another native owner or saved operator")?;
    }
    let instance = if migrated_provider.is_some() || shared.is_some() {
        &config.target.instance_id
    } else {
        binding
            .as_ref()
            .map(|b| b.instance_id.as_str())
            .unwrap_or(&config.target.instance_id)
    };
    let conn = timeout(
        Duration::from_secs(30),
        Connection::open(&config, &receipt, InstanceBinding::Pinned(instance)),
    )
    .await
    .map_err(|_| "editor connection timed out")??;
    let mut assignment = Assignment {
        config,
        receipt,
        receipt_path: path,
        conn,
        bound_provider: migrated_provider
            .or_else(|| shared.as_ref().map(|s| s.provider.clone()))
            .or_else(|| binding.map(|b| b.provider)),
    };
    let result = assignment.operate(&mode, prompt).await;
    if !matches!(mode, AssignmentCommand::Check) {
        assignment.persist()?;
        assignment.progress(false)?;
        // The host can disconnect immediately after replaying the rejected
        // dispatch. That proof survives even if a later snapshot failed.
        let watching_this_attempt = matches!(mode, AssignmentCommand::Watch)
            || (matches!(mode, AssignmentCommand::Submit(_))
                && assignment.receipt["attempt"]["turnId"] != previous_turn);
        if watching_this_attempt && assignment.conn.terminal == Some("rejected") {
            report_rejected(&assignment.receipt);
            return Ok(());
        }
    }
    result
}

/// Resolve low-level named chat operations from the same files used for full turns.
/// Assignment commands themselves load the receipt after acquiring its owner lock.
pub(crate) fn saved_chat(
    config_path: &Path,
    receipt_path: &Path,
) -> Result<crate::targets::ChatTarget> {
    let receipt_path = receipt_path
        .canonicalize()
        .map_err(|_| "receipt unavailable")?;
    let _guard = migration::receipt_guard(&receipt_path)?;
    let receipt = read_json(&receipt_path)?;
    let mut config = Config::read(config_path, &receipt)?;
    migration::saved_override(config_path, &receipt_path, &mut config, &receipt)?;
    let shared = crate::action::admission::saved_operation(config_path, &receipt_path)
        .map_err(|_| "shared saved-pair binding is unavailable, incomplete, or paused")?;
    if let Some(shared) = &shared {
        shared.apply(&mut config);
    }
    let target = config.target;
    Ok(crate::targets::ChatTarget {
        code: Some(
            target
                .cli
                .into_os_string()
                .into_string()
                .map_err(|_| "invalid editor CLI path")?,
        ),
        user_data_dir: Some(
            target
                .profile
                .into_os_string()
                .into_string()
                .map_err(|_| "invalid editor profile path")?,
        ),
        session: receipt["session"]
            .as_str()
            .ok_or("missing session")?
            .to_owned(),
        chat: receipt["chat"].as_str().ok_or("missing chat")?.to_owned(),
        model: target.model.id,
    })
}

/// Resolve and execute while holding the same admission gate as migration.
pub(crate) async fn run_saved_chat(
    config_path: &Path,
    receipt_path: &Path,
    args: &[String],
) -> Result<()> {
    let path = receipt_path
        .canonicalize()
        .map_err(|_| "receipt unavailable")?;
    let _guard = migration::receipt_guard(&path)?;
    let receipt = read_json(&path)?;
    let mut config = Config::read(config_path, &receipt)?;
    let binding = Binding::read(&path, &receipt)?;
    let migrated = migration::saved_override(config_path, &path, &mut config, &receipt)?.is_some();
    let mut shared = crate::action::admission::saved_operation(config_path, &path)
        .map_err(|_| "shared saved-pair binding is unavailable, incomplete, or paused")?;
    if let Some(shared) = &shared {
        shared.apply(&mut config);
    }
    let instance = if migrated || shared.is_some() {
        config.target.instance_id.clone()
    } else {
        binding
            .map(|b| b.instance_id)
            .unwrap_or(config.target.instance_id.clone())
    };
    let target = saved_chat(config_path, &path)?;
    let (verb, operands) = args.split_first().ok_or("missing saved chat command")?;
    let crate::invocation::Invocation::Chat {
        editor,
        session,
        command,
    } = crate::targets::chat_call(verb, operands, Some(&target))
        .map_err(|_| "invalid saved chat command")?
    else {
        return Err("invalid saved chat invocation");
    };
    if matches!(
        &command,
        crate::invocation::ChatCommand::OnChat {
            action: crate::invocation::ChatAction::Message { .. },
            ..
        }
    ) && let Some(shared) = &mut shared
    {
        shared
            .reserve_conversation()
            .map_err(|_| "conversation has another native owner or saved operator")?;
    }
    timeout(
        Duration::from_secs(45),
        crate::run_chat(editor, &session, command, Some(&instance)),
    )
    .await
    .map_err(|_| "saved chat command timed out")?
}
