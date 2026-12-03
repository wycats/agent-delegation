//! A managed assignment has one native service owner. Launch transfers the
//! request over a private pipe; only the detached child can claim dispatch.
//! Reopening a reference can observe it, never recreate that authority.
use super::service::ServiceLease;
use super::*;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, process::Stdio};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Duration, Instant, sleep},
};

/// A recovered service, recorded apart from the original dispatch identity in
/// the journal. The original owner has no such record.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServiceRecord {
    /// Counts service owners after the original: the first recovery is 1.
    pub generation: u64,
    /// The last action sequence this service reserved on the original client
    /// identity. It is saved here before anything is published with it, so a
    /// later generation never reuses one. The journal's original dispatch
    /// sequence is never reused or changed.
    pub client_seq: u64,
    pub started_at: String,
    /// Set once the service is connected as the original client with its
    /// plugin, if any, loaded on the session. A reserved generation that
    /// never became ready served nothing.
    #[serde(default)]
    pub ready_at: Option<String>,
    pub plugin_baseline: PluginBaseline,
}
/// What the served plugin content was compared against.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum PluginBaseline {
    /// Equal to the digest the original owner recorded when it began serving.
    Original,
    NotRequired,
}
/// The last recovery attempt that held the service lease.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RecoveryAttempt {
    pub at: String,
    pub outcome: RecoveryOutcome,
}
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum RecoveryOutcome {
    /// This worker holds the lifetime lock but has not verified host state.
    Checking,
    Restored,
    /// No exact evidence of acceptance; the action stays uncertain and unserved.
    Uncertain,
    /// The accepted turn is not visible by its exact ID on the bound runtime.
    TurnUnobserved,
    /// The turn is no longer running and the host recorded no terminal
    /// evidence for it. There is nothing to serve and no result to retain.
    TerminalUnconfirmed,
    UnrelatedActiveClient,
    /// The session did not report its active clients, so it is not known to
    /// be free of another owner.
    OwnershipUnverified,
    SkillBindingChanged,
    ApprovalPolicyChanged,
    PluginContentChanged,
    /// The original owner recorded no plugin content to compare with.
    PluginContentUnrecorded,
    SkillsUnavailable,
    BindingUnavailable,
    HostUnavailable,
    SessionMismatch,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Health {
    pid: u32,
    connected: bool,
    skills: bool,
    observed: bool,
    resource_reads: u64,
    last_resource_read_at: Option<String>,
    pending_approvals: Option<u64>,
    input_needed: Option<bool>,
    #[serde(default)]
    attention_digest: Option<String>,
    updated_at: String,
    detail: Option<String>,
    #[serde(default)]
    setup_failure: Option<backend::SetupDiagnostic>,
    // These describe validated turn evidence, independently of save's owner
    // heartbeat. Old health files have no such evidence timestamps.
    #[serde(default)]
    observed_at: Option<String>,
    #[serde(default)]
    last_changed_at: Option<String>,
    #[serde(default)]
    observed_turn_digest: Option<String>,
    // The shared binding generation this process last connected through;
    // absent for a store outside any shared runtime and in older files.
    #[serde(default)]
    pub(super) binding_generation: Option<u64>,
    // The declared plugin content when the original owner began serving.
    #[serde(default)]
    plugin_sha256: Option<String>,
    #[serde(default)]
    service: Option<ServiceRecord>,
    #[serde(default)]
    recovery: Option<RecoveryAttempt>,
    // Reads served by earlier processes for this action.
    #[serde(skip)]
    earlier_resource_reads: u64,
}
impl Health {
    /// The saved health of an action that has had a managed owner.
    pub(super) fn load(store: &Store, reference: &ActionRef) -> Result<Option<Self>> {
        match fs::File::open(store.owner_path(reference, "json")) {
            Ok(file) => serde_json::from_reader(file)
                .map(Some)
                .map_err(|_| "invalid owner status".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("owner status unavailable".into()),
        }
    }
    pub(super) fn plugin_sha256(&self) -> Option<&str> {
        self.plugin_sha256.as_deref()
    }
    /// The service generation and sequence a new recovery continues from.
    pub(super) fn last_service(&self) -> Option<(u64, u64)> {
        self.service
            .as_ref()
            .map(|service| (service.generation, service.client_seq))
    }
    /// Publish the process that now holds the lifetime lock before it checks
    /// the host. Previous generations and read counters remain historical;
    /// none of the previous process's live flags describe this worker.
    pub(super) fn begin_recovery(&mut self) {
        self.pid = std::process::id();
        self.earlier_resource_reads = self.resource_reads;
        self.disconnected("Service recovery is checking the original session.");
        self.note_recovery(RecoveryOutcome::Checking);
    }
    /// Record a service generation and the sequence it is about to use. The
    /// caller saves this before publishing anything under either.
    pub(super) fn reserve_service(
        &mut self,
        generation: u64,
        client_seq: u64,
        plugin_baseline: PluginBaseline,
    ) {
        let continuing = self
            .service
            .take()
            .filter(|service| service.generation == generation);
        if continuing.is_none() {
            // This process takes over from an owner that is gone. Counters
            // continue; the dead process's live flags do not.
            self.pid = std::process::id();
            self.earlier_resource_reads = self.resource_reads;
            self.disconnected("Service recovery is restoring the original session.");
        }
        self.service = Some(ServiceRecord {
            generation,
            client_seq,
            started_at: continuing
                .as_ref()
                .map(|service| service.started_at.clone())
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
            ready_at: continuing.and_then(|service| service.ready_at),
            plugin_baseline,
        });
    }
    /// The reserved generation is connected and serving.
    pub(super) fn service_ready(&mut self, backend: &Ahp, binding_generation: Option<u64>) {
        let now = chrono::Utc::now().to_rfc3339();
        self.connected = backend.is_connected();
        self.skills = backend.has_skills();
        self.detail = None;
        self.binding_generation = binding_generation;
        self.recovery = Some(RecoveryAttempt {
            at: now.clone(),
            outcome: RecoveryOutcome::Restored,
        });
        if let Some(service) = &mut self.service {
            service.ready_at = Some(now);
        }
    }
    pub(super) fn note_recovery(&mut self, outcome: RecoveryOutcome) {
        self.recovery = Some(RecoveryAttempt {
            at: chrono::Utc::now().to_rfc3339(),
            outcome,
        });
    }
    fn observe_turn(&mut self, turn: &Value, at: String) -> Result<()> {
        let digest = turn_digest(turn)?;
        if self.observed_turn_digest.as_ref() != Some(&digest) {
            self.last_changed_at = Some(at.clone());
        }
        self.observed_at = Some(at);
        self.observed_turn_digest = Some(digest);
        Ok(())
    }
    pub(super) fn sample(&mut self, backend: &Ahp) {
        self.resource_reads = self.earlier_resource_reads + backend.resource_reads;
        if backend.last_resource_read.is_some() || self.earlier_resource_reads == 0 {
            self.last_resource_read_at = backend.last_resource_read.clone();
        }
        self.pending_approvals = backend.pending_approvals;
        self.input_needed = backend.input_needed;
        self.attention_digest = backend.attention_digest.clone();
    }
    pub(super) fn save(&mut self, store: &Store, reference: &ActionRef) -> Result<()> {
        self.updated_at = chrono::Utc::now().to_rfc3339();
        let path = store.owner_path(reference, "json");
        let parent = path.parent().ok_or("invalid owner status path")?;
        let mut file = NamedTempFile::new_in(parent).map_err(|_| "cannot prepare owner status")?;
        serde_json::to_writer(&mut file, self).map_err(|_| "cannot encode owner status")?;
        file.write_all(b"\n")
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| "cannot flush owner status")?;
        file.persist(path)
            .map_err(|_| "cannot publish owner status")?;
        Ok(())
    }
    pub(super) fn disconnected(&mut self, detail: &str) {
        self.connected = false;
        self.skills = false;
        self.observed = false;
        self.pending_approvals = None;
        self.input_needed = None;
        self.attention_digest = None;
        self.detail = Some(detail.into());
    }
}

fn turn_digest(turn: &Value) -> Result<String> {
    // serde_json's object maps have stable key ordering. Hash only the exact
    // turn, never its snapshot envelope (fromSeq), local heartbeat or read time.
    // A changed turn is evidence of change, not proof of current model health.
    serde_json::to_vec(turn)
        .map(|bytes| hash(&bytes))
        .map_err(|_| "cannot encode observed turn".into())
}

fn expected(req: &Start) -> ExpectedStart {
    ExpectedStart {
        key: req.key.clone(),
        request: req.request(),
    }
}

fn admission_failure(
    store: &Store,
    owner: &Owner,
    health: &mut Health,
    failure: admission::Refusal,
) -> Result<()> {
    health.setup_failure = Some(backend::SetupDiagnostic::admission(failure));
    health.disconnected(failure.reason());
    health.save(store, &owner.reference)
}

fn begin(
    store: &Store,
    owner: &Owner,
    health: &mut Health,
    next: Stage,
) -> Result<Option<(ActionRecord, SendPermit)>> {
    match owner.begin_checked(store, next, |failure| {
        admission_failure(store, owner, health, failure)
    })? {
        Begin::Admitted(action, permit) => Ok(Some((action, permit))),
        Begin::Refused(_) => Ok(None),
    }
}

fn rejected(store: &Store, owner: &Owner, health: &mut Health) -> Result<Value> {
    let detail = "The host rejected the exact original turn; no retry was sent.";
    let chat = store.lock_ref(&owner.reference)?.record.actions[&owner.reference.key]
        .progress
        .chat()
        .ok_or("rejected turn has no recorded chat")?
        .to_owned();
    health.disconnected(detail);
    health.save(store, &owner.reference)?;
    owner.advance(
        store,
        Stage::Rejected {
            chat,
            reason: detail.into(),
        },
    )?;
    outcome(store, &owner.reference)
}

/// Start this executable as a detached native process for one action and
/// hand it a private request. An original owner and a recovery worker share
/// these mechanics; the subcommand alone decides what the child is able to do.
pub(super) async fn spawn_detached(
    store: &Store,
    root: &Path,
    reference: &ActionRef,
    subcommand: &str,
    handoff: &[u8],
) -> Result<tokio::process::Child> {
    let executable =
        std::env::current_exe().map_err(|_| "cannot locate native owner executable")?;
    let mut log_options = fs::OpenOptions::new();
    log_options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_options.mode(0o600);
    }
    let log = log_options
        .open(store.owner_path(reference, "log"))
        .map_err(|_| "cannot open owner log")?;
    let mut command = Command::new(executable);
    command
        .args(["action", subcommand])
        .arg(root)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(false);
    #[cfg(unix)]
    unsafe {
        // Only async-signal-safe work belongs between fork and exec. setsid
        // detaches the owner's lifetime from the invoking terminal/process group.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    command.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    let mut child = command
        .spawn()
        .map_err(|_| "cannot launch native assignment owner")?;
    let mut input = child.stdin.take().ok_or("owner handoff unavailable")?;
    // A partial handoff is not valid JSON. The child parses through EOF before
    // it can acquire a claim, including when the launch process disappears.
    input
        .write_all(handoff)
        .await
        .map_err(|_| "owner handoff interrupted; inspect the original action")?;
    input
        .shutdown()
        .await
        .map_err(|_| "owner handoff interrupted; inspect the original action")?;
    drop(input);
    Ok(child)
}

pub(super) async fn launch(store: &Store, root: &Path, req: Start) -> Result<Value> {
    let reference = req.reference()?;
    let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
    if recovered[&req.key]["status"] != "not-recorded" {
        return Ok(recovered[&req.key].clone());
    }
    let bytes = serde_json::to_vec(&req).map_err(|_| "cannot encode owner handoff")?;
    let mut child = spawn_detached(store, root, &reference, "owner", &bytes).await?;
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
        let outcome = recovered[&req.key].clone();
        if matches!(
            outcome["status"].as_str(),
            Some("accepted" | "rejected" | "not-dispatched")
        ) {
            return Ok(outcome);
        }
        let exited = child
            .try_wait()
            .map_err(|_| "cannot inspect owner handoff")?;
        if exited.is_some() || Instant::now() >= deadline {
            // The child may have committed between our read and its exit.
            // Preserve that durable outcome, but do not disguise an owner
            // failure before publication as a normal not-recorded result.
            let outcome =
                recover_expected(store, &req.original, Some(&expected(&req)))?[&req.key].clone();
            if exited.is_some_and(|status| !status.success()) && outcome["status"] == "not-recorded"
            {
                return Err("assignment owner exited before recording an outcome; inspect the original action".into());
            }
            return Ok(outcome);
        }
        sleep(Duration::from_millis(50)).await;
    }
}

pub(super) async fn own(store: &Store, req: Start) -> Result<Value> {
    let reference = req.reference()?;
    let mut attempt = 0;
    let lifetime = loop {
        let locked = store.lock(&req.original)?;
        let recovered = recover_record(&locked.record, Some(&expected(&req)))?;
        if recovered[&req.key]["status"] != "not-recorded" {
            return Ok(recovered[&req.key].clone());
        }
        let lifetime = store::open_lock(&store.owner_path(&reference, "lock"))?;
        match lifetime.try_lock() {
            Ok(()) => break lifetime,
            Err(std::fs::TryLockError::WouldBlock) if attempt < 3 => {
                // A short shared status probe is not another dispatch owner.
                drop(lifetime);
                drop(locked);
                attempt += 1;
                sleep(Duration::from_millis(10)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Ok(recovered[&req.key].clone());
            }
            Err(_) => return Err("cannot acquire owner lifetime lock".into()),
        }
    };
    // The manifest check and lifetime acquisition are one local observation.
    // A stale launch child cannot borrow a later owner's saved health or
    // reconstruct its claim after that owner exits.
    let mut health = Health {
        pid: std::process::id(),
        ..Default::default()
    };
    let (outcome, claimed) = claim_with_runtime(store, &req, true)?;
    let Some((owner, a)) = claimed else {
        return Ok(outcome);
    };
    // Recorded so a later recovered service can show it serves the same
    // declared plugin content. Unavailable content records no baseline.
    health.plugin_sha256 = crate::assignment::migration::plugin_fingerprint(&a.route);
    health.save(store, &reference)?;
    if !owner.preflight_admission(store, |failure| {
        admission_failure(store, &owner, &mut health, failure)
    })? {
        return super::outcome(store, &reference);
    }
    let mut backend = match connect(store, &a, Role::Owner).await {
        Ok((backend, resolved)) => {
            health.binding_generation = resolved.generation;
            backend
        }
        Err(_) => {
            health.disconnected("Preflight failed before any remote mutation.");
            health.save(store, &reference)?;
            owner.advance(
                store,
                Stage::Closed {
                    reason: "The original owner closed before dispatch after preflight failed."
                        .into(),
                },
            )?;
            return super::outcome(store, &reference);
        }
    };
    health.connected = true;
    health.save(store, &reference)?;
    let run = async {
        // The original owner can prove it never reached turn dispatch even if
        // session creation happened remotely before an acknowledgement failed.
        // Closing here must never make this address dispatchable again.
        let setup = if let Some(guard) = &owner._conversation {
            let lease = match owner.admission(store, |failure| {
                admission_failure(store, &owner, &mut health, failure)
            })? {
                Admission::Granted(lease) => lease,
                Admission::Refused(_) => return super::outcome(store, &reference),
            };
            let permit = SendPermit {
                owner: owner.token.clone(),
                session: a.session.clone(),
                turn_id: a.turn_id.clone(),
                step: "continuation-setup",
                admission: lease,
            };
            backend
                .prepare_continuation(store.root(), &a, &guard.predecessor, permit)
                .await
                .map(|()| a.progress.chat().unwrap().to_owned())
        } else {
            let Some((creating, permit)) = begin(store, &owner, &mut health, Stage::Creating)?
            else {
                return super::outcome(store, &reference);
            };
            backend.create(&creating, permit).await
        };
        let chat = match setup {
            Ok(chat) => chat,
            Err(_) => {
                let reason = backend
                    .setup_failure
                    .as_ref()
                    .map(backend::SetupDiagnostic::reason)
                    .unwrap_or_else(|| {
                        "Conversation setup could not be verified; no prompt was sent.".into()
                    });
                health.sample(&backend);
                health.setup_failure = backend.setup_failure.clone();
                health.disconnected(&reason);
                health.save(store, &reference)?;
                owner.advance(
                    store,
                    Stage::Closed {
                        reason: reason.clone(),
                    },
                )?;
                return super::outcome(store, &reference);
            }
        };
        if a.delivery.is_none() {
            owner.advance(store, Stage::Located { chat: chat.clone() })?;
        }
        let Some((sending, permit)) = begin(
            store,
            &owner,
            &mut health,
            Stage::Sending { chat: chat.clone() },
        )?
        else {
            return super::outcome(store, &reference);
        };
        // Once sending begins, a lost acknowledgement is uncertainty. Never
        // invoke start again, even if the transport reports an error.
        let _ = backend.start(&sending, &chat, permit).await;
        serve(
            store,
            &reference,
            &mut backend,
            &mut health,
            Authority::Dispatch(&owner),
            sending,
            &chat,
        )
        .await
    }
    .await;
    if run.is_err() {
        // Error details are static local descriptions, never raw remote payloads
        // that could contain endpoint tokens or transcript content.
        if health.setup_failure.is_none() {
            health.disconnected(
                "Owner stopped before retaining a terminal result; recovery is required.",
            );
        }
        health.save(store, &reference)?;
    }
    drop(lifetime);
    run
}

/// Which authority keeps an action's service running.
pub(super) enum Authority<'a> {
    /// The original owner, which may still learn its exact turn was refused.
    Dispatch(&'a Owner),
    /// A recovered service. It exists only for committed acceptance and may
    /// republish the captured plugin; it can never create a session or send.
    Service(&'a mut ServiceLease),
}

/// Serve the captured plugin and observe the exact turn until its terminal
/// result, or the original refusal, is retained. The original owner and a
/// recovered service both run this loop. Neither can mint a send permit here,
/// so no failure inside it can dispatch the prompt again.
pub(super) async fn serve(
    store: &Store,
    reference: &ActionRef,
    backend: &mut Ahp,
    health: &mut Health,
    mut authority: Authority<'_>,
    mut action: ActionRecord,
    chat: &String,
) -> Result<Value> {
    let mut retry_delay = Duration::from_secs(1);
    let mut persistence_failed = false;
    loop {
        // After dispatch, local bookkeeping and evidence errors must not
        // destroy the service on which the accepted remote work depends.
        // Keep the immutable original identity in memory while retrying
        // persistence; no branch can mint another send permit.
        let journal_read = match store.lock_ref(reference) {
            Ok(locked) => {
                action = locked.record.actions[&reference.key].clone();
                true
            }
            Err(_) => false,
        };
        if let Some(delivery) = backend.delivery_evidence()
            && action.delivery.as_ref() != Some(delivery)
            && continuation::retain_delivery(store, reference, delivery).is_ok()
        {
            if let Ok(locked) = store.lock_ref(reference) {
                action = locked.record.actions[&reference.key].clone();
            }
        }
        health.sample(backend);
        if action.terminal.is_some() {
            health.disconnected("Exact terminal result retained.");
            let _ = health.save(store, reference);
            return super::outcome(store, reference);
        }
        if matches!(action.progress, Stage::Rejected { .. }) {
            health.disconnected("Exact original rejection retained; no prompt was resent.");
            let _ = health.save(store, reference);
            return super::outcome(store, reference);
        }
        if matches!(action.progress, Stage::Accepted { .. }) {
            // A delayed refusal cannot undo previously verified acceptance.
            backend.rejected = false;
        } else if backend.rejected {
            match &authority {
                Authority::Dispatch(owner) => match rejected(store, owner, health) {
                    Ok(outcome) => return Ok(outcome),
                    Err(_) => {
                        health.detail = Some("Exact rejection could not yet be retained.".into());
                    }
                },
                // Recovery serves only committed acceptance. A refusal echo for
                // unaccepted work means this lease should never have served.
                Authority::Service(_) => {
                    return Err("a service authority cannot record a refusal".into());
                }
            }
        }
        if !backend.is_connected() {
            health.disconnected("Connection lost; observing the original turn only.");
            let _ = health.save(store, reference);
            sleep(retry_delay).await;
            // This process retains its original client and skill service.
            // An observer cannot restart it or acquire dispatch authority.
            // The store's binding names the runtime to return to on every
            // attempt, so a superseded instance is never retried in its place.
            let resolved = binding::resolve(store.root(), &action.route);
            let unbound = resolved.is_err();
            let reconnected = match resolved {
                Ok(resolved) => {
                    health.binding_generation = resolved.generation;
                    backend.reconnect(&action, resolved.transport).await
                }
                Err(error) => Err(error),
            };
            match reconnected {
                Ok(()) => retry_delay = Duration::from_secs(1),
                Err(error) => {
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    health.sample(backend);
                    health.connected = backend.is_connected();
                    health.detail = Some(if unbound {
                        "The store's runtime binding is unavailable; no captured instance was substituted and no prompt was resent."
                    } else if error == "host message exceeds the 64 MiB receive limit" {
                        "Original host message exceeds the 64 MiB receive limit; no prompt was resent."
                    } else if health.connected {
                        "Connected to the original host; observation could not be verified."
                    } else {
                        "Original host unavailable; no prompt was resent."
                    }.into());
                    let _ = health.save(store, reference);
                    continue;
                }
            }
            // The original owner never republishes its plugin. Restoring it
            // is exactly what a service lease is for, and each publication
            // uses a sequence made durable first.
            if let Authority::Service(lease) = &mut authority
                && backend.needs_customizations()
            {
                let restored = match lease.reserve(store, reference, health, &action) {
                    Ok(reserved) => backend.restore_customizations(&action, reserved).await,
                    Err(error) => Err(error),
                };
                if restored.is_err() {
                    health.detail = Some("Required skills could not be restored on the original session; exact-turn observation continues.".into());
                }
            }
        }
        match backend.observe(&action, chat).await {
            Ok(turn) => {
                health.connected = backend.is_connected();
                health.skills = backend.has_skills();
                health.observed = turn.is_some();
                health.detail = backend.skill_readiness_detail().map(str::to_owned);
                if let Some(turn) = turn {
                    let trust = backend.trust();
                    match commit_observed(store, reference, &turn, trust)
                        .and_then(|()| health.observe_turn(&turn, chrono::Utc::now().to_rfc3339()))
                    {
                        Ok(()) if terminal_state(&turn) => {
                            if trust == Trust::Identity {
                                // This process did not watch the turn run on
                                // this instance, so its terminal state may be
                                // a replay's projection. Only the host's
                                // recorded evidence can end this service with
                                // a result.
                                let recorded = match binding::resolve(store.root(), &action.route) {
                                    Ok(resolved) => {
                                        evidence::lookup(
                                            store, reference, &action, chat, backend, &resolved,
                                        )
                                        .await
                                    }
                                    Err(_) => None,
                                };
                                if recorded != Some("recorded-terminal") {
                                    health.disconnected("The original turn is no longer running on this runtime and the host recorded no terminal evidence for it; nothing remains to serve.");
                                    let _ = health.save(store, reference);
                                    return super::outcome(store, reference);
                                }
                            }
                            continue;
                        }
                        Ok(()) => (),
                        Err(_) => {
                            health.observed = false;
                            health.detail = Some("Original turn evidence could not be verified or retained; the skill service remains available.".into());
                        }
                    }
                }
            }
            Err(error) => {
                health.connected = backend.is_connected();
                health.skills = health.connected && backend.has_skills();
                health.observed = false;
                health.detail = Some(if error == "host message exceeds the 64 MiB receive limit" {
                    "Original host message exceeds the 64 MiB receive limit; no prompt was resent."
                } else {
                    "Original turn observation is unavailable; no prompt was resent."
                }.into());
            }
        }
        health.sample(backend);
        if !journal_read {
            health.observed = false;
            health.detail = Some("The action journal is temporarily unavailable; the original skill service continues.".into());
        }
        let failed = health.save(store, reference).is_err();
        if failed && !persistence_failed {
            eprintln!("Owner status could not be saved; continuing the original skill service.");
        }
        persistence_failed = failed;
        // A failed read/validation/persistence does not replace a healthy
        // socket. Reverse resource requests remain serviced between polls.
        let _ = backend
            .serve_until(Instant::now() + Duration::from_millis(250))
            .await;
    }
}

pub(super) fn status(store: &Store, reference: &ActionRef) -> Result<Value> {
    // A recovery worker takes this same guard while acquiring its lifetime
    // lock and publishing its initial health. Never combine an old owner's
    // health with a replacement's held lock.
    let locked = store.lock_manifest_ref(reference)?;
    let health = Health::load(store, reference)?;
    let lifetime = health
        .as_ref()
        .map(|_| store::open_lock(&store.owner_path(reference, "lock")))
        .transpose()?;
    let running = if let Some(lifetime) = &lifetime {
        match lifetime.try_lock_shared() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(_) => return Err("cannot inspect owner lifetime".into()),
        }
    } else {
        false
    };
    // Shared probes cannot masquerade as live owners to one another. The
    // journal stays locked through this snapshot, so its result and owner
    // lifetime belong to the same observation.
    let record = locked.record.clone();
    drop(lifetime);
    drop(locked);
    let a = record.actions.get(&reference.key);
    // Runtime resolution can fail before an owner exists. This diagnostic is
    // retained with the refusal itself, so it survives without a health file.
    let admission_refused = record
        .rejections
        .get(&reference.key)
        .is_some_and(|rejected| {
            matches!(rejected.rejection.code, RejectionCode::AdmissionUnavailable)
        });
    let setup_failure = health
        .as_ref()
        .and_then(|h| h.setup_failure.clone())
        .or_else(|| {
            admission_refused
                .then(|| backend::SetupDiagnostic::admission(admission::Refusal::Unavailable))
        });
    let terminal = a.and_then(|a| a.terminal.as_ref());
    let closed = a
        .is_some_and(|a| matches!(a.progress, Stage::Closed { .. } | Stage::Rejected { .. }))
        || record.rejections.contains_key(&reference.key);
    let connected = running && !closed && health.as_ref().is_some_and(|h| h.connected);
    let skill_required = a.is_some_and(|a| a.route.get("pluginRoot").is_some_and(|p| !p.is_null()));
    let state = if admission_refused {
        "stopped"
    } else if health.is_none() {
        "not-managed"
    } else if terminal.is_some() || closed {
        "stopped"
    } else if running {
        "running"
    } else {
        "needs-recovery"
    };
    let live = health.as_ref().filter(|_| connected && terminal.is_none());
    let observed = live.filter(|h| h.observed);
    // A result may have been retained by a separate reconciler. Never attach
    // the last active snapshot's timestamp to a different terminal result.
    let sampled = health.as_ref().filter(|h| {
        h.observed_turn_digest.is_some()
            && terminal.is_none_or(|turn| {
                turn_digest(turn).ok().as_ref() == h.observed_turn_digest.as_ref()
            })
    });
    let stale_detail = "Owner service is no longer running; the recorded assignment is unchanged.";
    let mut status = json!({
        "submission":record.outcome_for(reference),
        "owner":{
            // connected remains a compatibility alias for outer AHP transport
            // connectivity. Neither name establishes provider availability.
            "state":state, "connected":connected && terminal.is_none(),
            "transportConnected":connected && terminal.is_none(),
            "skills":if !skill_required { "not-required" } else if live.is_some_and(|h| h.skills) { "serving" } else { "unavailable" },
            "pid":health.as_ref().map(|h|h.pid), "updatedAt":health.as_ref().map(|h|&h.updated_at),
            "detail":if state == "needs-recovery" { Some(stale_detail) } else { health.as_ref().and_then(|h|h.detail.as_deref()) },
            "resourceReads":health.as_ref().map_or(0,|h|h.resource_reads),
            "lastResourceReadAt":health.as_ref().and_then(|h|h.last_resource_read_at.as_ref()),
            "setupFailure":setup_failure,
        },
        // AHP snapshots may outlive the inner provider. Available diagnostics
        // can start/reconfigure that shared runtime, so observation must not use
        // them as probes or infer health from a socket, skill read or quiet turn.
        "provider":{"state":"unknown", "reason":"no-provider-health-signal"},
        "observation":{
            "state":if terminal.is_some() { "terminal" } else if live.is_some_and(|h|h.observed) { "active" } else { "unknown" },
            "source":if terminal.is_some() { Some("retained-result") } else if sampled.is_some() { Some("host-snapshot") } else { None },
            "observedAt":sampled.and_then(|h|h.observed_at.as_ref()),
            "lastChangedAt":sampled.and_then(|h|h.last_changed_at.as_ref()),
            "turnId":a.filter(|a|!a.turn_id.is_empty()).map(|a|&a.turn_id), "terminalState":terminal.and_then(|t|t["state"].as_str()),
            "localSettlement":terminal.and_then(settlement::local_settlement),
            "completion":super::completion::describe(terminal),
            "pendingApprovals":if terminal.is_some() { Some(0) } else { observed.and_then(|h|h.pending_approvals) },
            "attentionDigest":observed.and_then(|h|h.attention_digest.as_deref()),
            "inputNeeded":if terminal.is_some() { Some(false) } else { observed.and_then(|h|h.input_needed) },
        }
    });
    // A recovered service, the last recovery attempt and the shared binding
    // generation are reported beside the owner, never merged into the
    // submission's original dispatch identity. Each key appears only when
    // there is something to report, so earlier status shapes are unchanged.
    if let Some(health) = &health {
        if let Some(service) = &health.service {
            status["owner"]["service"] = json!({"generation":service.generation,"startedAt":service.started_at,"readyAt":service.ready_at,"pluginBaseline":service.plugin_baseline});
        }
        if let Some(recovery) = &health.recovery {
            status["owner"]["recovery"] = json!(recovery);
        }
        if let Some(generation) = health.binding_generation {
            status["owner"]["bindingGeneration"] = json!(generation);
        }
    }
    // Saved identity evidence is validated against this exact action before
    // it is shown. It identifies a turn; it is not a terminal result.
    if let Some(mapping) = a.and_then(|a| evidence::load(store, reference, a).ok().flatten()) {
        status["observation"]["acceptedTurn"] = mapping.summary();
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{setup, terminal};
    use super::*;

    fn registered_setup() -> (tempfile::TempDir, Store, Start, PathBuf, Value) {
        let (temp, _legacy, request) = setup();
        let control = temp.path().join("admission");
        let root = temp.path().join("registered");
        let scope = temp.path().join("scope.json");
        fs::write(
            &scope,
            json!({"version":1,"scopeId":"managed","stores":[root]}).to_string(),
        )
        .unwrap();
        let initial = admission::run(
            crate::invocation::AdmissionCommand::Configure(scope),
            &control,
        )
        .unwrap();
        let store = Store::new(&root);
        store
            .prepare(&request.original, ["fable".into(), "neon".into()].into())
            .unwrap();
        (temp, store, request, control, initial)
    }

    fn enroll_registered(temp: &Path, store: &Store, req: &Start, control: &Path) -> Value {
        let route: Value = read(req.config.as_ref().unwrap()).unwrap();
        let request = temp.join("enroll.json");
        fs::write(&request, json!({
            "version":1,"scopeId":"managed","expectedRevision":0,"stores":[store.root()],
            "runtime":{"cli":route["cli"],"profile":route["profile"],"instanceId":route["instanceId"]}
        }).to_string()).unwrap();
        admission::run(
            crate::invocation::AdmissionCommand::Enroll(request),
            control,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn missing_shared_control_retains_admission_refusal_without_a_route_or_owner() {
        for managed in [false, true] {
            let (temp, store, req, control, _) = registered_setup();
            enroll_registered(temp.path(), &store, &req, &control);
            let mut route: Value = read(req.config.as_ref().unwrap()).unwrap();
            for field in ["cli", "profile", "instanceId"] {
                route.as_object_mut().unwrap().remove(field);
            }
            route["runtime"] = json!("shared");
            fs::write(req.config.as_ref().unwrap(), route.to_string()).unwrap();
            let state_path = control.join("control.json");
            let state = fs::read(&state_path).unwrap();
            fs::remove_file(&state_path).unwrap();
            let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
            let request = serde_json::to_value(&req).unwrap();
            let returned = if managed {
                own(&store, serde_json::from_value(request.clone()).unwrap()).await
            } else {
                super::super::start(&store, serde_json::from_value(request.clone()).unwrap()).await
            }
            .unwrap();
            assert_eq!(returned["status"], "not-dispatched");
            assert_eq!(returned["action"], json!(reference));
            assert!(returned.get("code").is_none());
            let inspected = status(&store, &reference).unwrap();
            assert_eq!(
                inspected["owner"]["setupFailure"],
                json!({"phase":"admission","code":"admission-unavailable","rpcCode":null})
            );
            let locked = store.lock(&req.original).unwrap();
            assert!(locked.record.actions.is_empty());
            assert_eq!(locked.record.rejections.len(), 1);
            drop(locked);
            fs::write(state_path, state).unwrap();
            assert_eq!(
                super::super::start(&store, serde_json::from_value(request).unwrap())
                    .await
                    .unwrap(),
                returned
            );
            assert_eq!(recover(&store, &req.original).unwrap()[&req.key], returned);
        }
    }

    #[test]
    fn missing_or_altered_generation_evidence_never_claims_a_captured_route() {
        let (temp, store, req, control, _) = registered_setup();
        let enrolled = enroll_registered(temp.path(), &store, &req, &control);
        let resume = temp.path().join("resume.json");
        fs::write(
            &resume,
            json!({"expectedRevision":enrolled["revision"],"pauseId":enrolled["pause"]["id"]})
                .to_string(),
        )
        .unwrap();
        admission::run(
            crate::invocation::AdmissionCommand::Resume(resume),
            &control,
        )
        .unwrap();
        let evidence = control.join(enrolled["runtime"]["evidence"]["file"].as_str().unwrap());
        let original = fs::read(&evidence).unwrap();
        for missing in [true, false] {
            if missing {
                fs::remove_file(&evidence).unwrap();
            } else {
                fs::write(&evidence, b"{}").unwrap();
            }
            assert_eq!(
                admission::enter(store.root()).err(),
                Some(admission::Refusal::Unavailable)
            );
            let (outcome, owner) = claim_with_runtime(&store, &req, true).unwrap();
            assert_eq!(outcome["status"], "not-dispatched");
            assert!(owner.is_none());
            let locked = store.lock(&req.original).unwrap();
            assert!(locked.record.actions.is_empty());
            assert_eq!(locked.record.rejections.len(), 1);
            drop(locked);
            fs::write(&evidence, &original).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn paused_or_unavailable_preflight_never_discovers_or_connects_to_the_editor() {
        use std::os::unix::fs::PermissionsExt;
        for managed in [false, true] {
            for unavailable in [false, true] {
                let (temp, store, req, control, _initial) = registered_setup();
                let cli = temp.path().join("record-discovery");
                fs::write(
                    &cli,
                    "#!/bin/sh\nprintf contacted > \"$0.called\"\nexit 1\n",
                )
                .unwrap();
                fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
                let mut route: Value =
                    serde_json::from_reader(File::open(req.config.as_ref().unwrap()).unwrap())
                        .unwrap();
                route["cli"] = json!(cli);
                fs::write(req.config.as_ref().unwrap(), route.to_string()).unwrap();
                if unavailable {
                    fs::remove_file(control.join("control.json")).unwrap();
                }
                let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
                let returned = if managed {
                    own(&store, req).await
                } else {
                    super::super::start(&store, req).await
                }
                .unwrap();
                assert_eq!(returned["status"], "not-dispatched");
                assert!(!temp.path().join("record-discovery.called").exists());
                assert!(returned["reason"].as_str().unwrap().contains("Admission"));
                if managed {
                    let inspected = status(&store, &reference).unwrap();
                    assert_eq!(inspected["owner"]["setupFailure"]["phase"], "admission");
                    assert_eq!(
                        inspected["owner"]["setupFailure"]["code"],
                        if unavailable {
                            "admission-unavailable"
                        } else {
                            "admission-paused"
                        }
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn an_immediate_launch_return_and_status_always_include_the_admission_diagnostic() {
        for before_send in [false, true] {
            let (temp, store, req, control, initial) = registered_setup();
            let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
            let next = if before_send {
                let resume = temp.path().join("resume.json");
                fs::write(
                    &resume,
                    json!({"expectedRevision":0,"pauseId":initial["pause"]["id"]}).to_string(),
                )
                .unwrap();
                admission::run(
                    crate::invocation::AdmissionCommand::Resume(resume),
                    &control,
                )
                .unwrap();
                owner.begin(&store, Stage::Creating).unwrap();
                owner
                    .advance(
                        &store,
                        Stage::Located {
                            chat: "ahp-chat:/created".into(),
                        },
                    )
                    .unwrap();
                let pause = temp.path().join("pause.json");
                fs::write(&pause, json!({"expectedRevision":1,"pauseId":"before-send","reason":"check ordered refusal"}).to_string()).unwrap();
                admission::run(crate::invocation::AdmissionCommand::Pause(pause), &control)
                    .unwrap();
                Stage::Sending {
                    chat: "ahp-chat:/created".into(),
                }
            } else {
                Stage::Creating
            };
            let mut health = Health {
                pid: std::process::id(),
                connected: true,
                ..Default::default()
            };
            health.save(&store, &owner.reference).unwrap();
            assert!(begin(&store, &owner, &mut health, next).unwrap().is_none());
            // launch's ordinary completed-address path returns as soon as Closed
            // is visible. Its immediately following inspect must have the cause.
            let returned = launch(&store, store.root(), req).await.unwrap();
            assert_eq!(returned["status"], "not-dispatched");
            let inspected = status(&store, &owner.reference).unwrap();
            assert_eq!(inspected["owner"]["state"], "stopped");
            assert_eq!(inspected["owner"]["setupFailure"]["phase"], "admission");
            assert_eq!(
                inspected["owner"]["setupFailure"]["code"],
                "admission-paused"
            );
            assert_eq!(inspected["owner"]["detail"], returned["reason"]);
        }
    }

    #[tokio::test]
    async fn failed_admission_diagnostic_publication_cannot_expose_closed_or_reopen_dispatch() {
        let (_temp, store, req, _control, _initial) = registered_setup();
        let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
        let mut health = Health {
            pid: std::process::id(),
            ..Default::default()
        };
        health.save(&store, &owner.reference).unwrap();
        let path = store.owner_path(&owner.reference, "json");
        let original_health = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(begin(&store, &owner, &mut health, Stage::Creating).is_err());
        assert_eq!(
            super::super::outcome(&store, &owner.reference).unwrap()["status"],
            "uncertain"
        );
        assert!(matches!(
            store.lock_ref(&owner.reference).unwrap().record.actions[&req.key].progress,
            Stage::Claimed
        ));
        assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
        fs::remove_dir(&path).unwrap();
        fs::write(path, original_health).unwrap();
        assert_eq!(
            launch(
                &store,
                store.root(),
                serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap()
            )
            .await
            .unwrap()["status"],
            "uncertain"
        );
        assert_eq!(own(&store, req).await.unwrap()["status"], "uncertain");
    }

    #[tokio::test]
    async fn lifetime_lock_overrides_stale_pid_and_reopening_never_recreates_an_owner() {
        let (root, store, req) = setup();
        let config = req.config.as_ref().unwrap();
        let mut route: Value = serde_json::from_reader(File::open(config).unwrap()).unwrap();
        route["pluginRoot"] = json!(root.path());
        route["pluginRevision"] = json!("revision");
        route["requiredSkills"] = json!(["rule"]);
        fs::write(config, route.to_string()).unwrap();
        let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/managed".into(),
                },
            )
            .unwrap();
        let (a, _) = owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/managed".into(),
                },
            )
            .unwrap();
        let mut active = terminal(&a);
        active.as_object_mut().unwrap().remove("state");
        commit_evidence(&store, &owner.reference, &active).unwrap();
        let lifetime = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        lifetime.lock().unwrap();
        let mut health = Health {
            pid: std::process::id(),
            connected: true,
            skills: true,
            observed: true,
            resource_reads: 2,
            pending_approvals: Some(1),
            input_needed: Some(true),
            ..Default::default()
        };
        health
            .observe_turn(&active, "2026-11-30T20:00:00Z".into())
            .unwrap();
        health.save(&store, &owner.reference).unwrap();
        let live = status(&store, &owner.reference).unwrap();
        assert_eq!(live["submission"]["status"], "accepted");
        assert_eq!(live["owner"]["state"], "running");
        assert_eq!(live["owner"]["skills"], "serving");
        assert_eq!(live["owner"]["transportConnected"], true);
        assert_eq!(live["provider"]["state"], "unknown");
        assert_eq!(live["observation"]["source"], "host-snapshot");
        assert_eq!(live["observation"]["lastChangedAt"], "2026-11-30T20:00:00Z");
        assert_eq!(live["observation"]["pendingApprovals"], 1);

        // A response changed once. Subsequently a living outer host can return
        // this same cached active turn even after its inner provider has died.
        active["responseParts"] = json!([{"kind":"markdown", "content":"Partial answer"}]);
        commit_evidence(&store, &owner.reference, &active).unwrap();
        health
            .observe_turn(&active, "2026-11-30T20:00:01Z".into())
            .unwrap();
        health.save(&store, &owner.reference).unwrap();
        health
            .observe_turn(&active, "2026-11-30T20:05:00Z".into())
            .unwrap();
        health.resource_reads += 1;
        health.save(&store, &owner.reference).unwrap();
        let cached = status(&store, &owner.reference).unwrap();
        assert_eq!(cached["submission"], live["submission"]);
        assert_eq!(cached["owner"]["connected"], true);
        assert_eq!(cached["owner"]["transportConnected"], true);
        assert_eq!(cached["owner"]["skills"], "serving");
        assert_eq!(cached["provider"]["state"], "unknown");
        assert_eq!(cached["observation"]["state"], "active");
        assert_eq!(cached["observation"]["observedAt"], "2026-11-30T20:05:00Z");
        assert_eq!(
            cached["observation"]["lastChangedAt"],
            "2026-11-30T20:00:01Z"
        );
        assert_ne!(
            cached["owner"]["updatedAt"],
            cached["observation"]["observedAt"]
        );
        health.observed = false;
        health.save(&store, &owner.reference).unwrap();
        let unknown = status(&store, &owner.reference).unwrap();
        assert_eq!(unknown["owner"]["skills"], "serving");
        assert_eq!(unknown["observation"]["state"], "unknown");
        assert_eq!(unknown["observation"]["source"], "host-snapshot");
        assert_eq!(
            unknown["observation"]["observedAt"],
            cached["observation"]["observedAt"]
        );
        assert_eq!(
            unknown["observation"]["lastChangedAt"],
            cached["observation"]["lastChangedAt"]
        );
        assert!(unknown["observation"]["pendingApprovals"].is_null());
        assert!(unknown["observation"]["inputNeeded"].is_null());
        health.observed = true;
        health.save(&store, &owner.reference).unwrap();
        let before = fs::read(store.owner_path(&owner.reference, "json")).unwrap();
        drop(lifetime);
        let inspector = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        inspector.try_lock_shared().unwrap();
        let stopped = status(&store, &owner.reference).unwrap();
        assert_eq!(stopped["submission"]["status"], "accepted");
        assert_eq!(stopped["owner"]["state"], "needs-recovery");
        assert_eq!(stopped["owner"]["connected"], false);
        assert_eq!(stopped["owner"]["transportConnected"], false);
        assert_eq!(stopped["provider"]["state"], "unknown");
        assert_eq!(stopped["owner"]["skills"], "unavailable");
        assert_eq!(stopped["observation"]["state"], "unknown");
        assert!(stopped["observation"]["pendingApprovals"].is_null());
        assert_eq!(stopped["owner"]["resourceReads"], 3);
        drop(inspector);
        assert_eq!(
            launch(
                &store,
                &root.path().join("store"),
                serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap()
            )
            .await
            .unwrap()["status"],
            "accepted"
        );
        assert_eq!(own(&store, req).await.unwrap()["status"], "accepted");
        assert_eq!(
            fs::read(store.owner_path(&owner.reference, "json")).unwrap(),
            before
        );
        commit_evidence(&store, &owner.reference, &terminal(&a)).unwrap();
        let retained = status(&store, &owner.reference).unwrap();
        assert_eq!(retained["owner"]["state"], "stopped");
        assert_eq!(retained["observation"]["state"], "terminal");
        assert_eq!(retained["observation"]["source"], "retained-result");
        // This terminal evidence arrived independently, after the owner's last
        // active snapshot. Its observation time is not the active sample's time.
        assert!(retained["observation"]["observedAt"].is_null());
        assert!(retained["observation"]["lastChangedAt"].is_null());
        assert_eq!(
            result(&store, &owner.reference).unwrap()["turn"],
            terminal(&a)
        );
    }

    #[test]
    fn legacy_health_does_not_invent_turn_observation_times() {
        let mut legacy = serde_json::to_value(Health {
            connected: true,
            observed: true,
            updated_at: "2026-11-30T20:00:00Z".into(),
            ..Default::default()
        })
        .unwrap();
        for key in ["observedAt", "lastChangedAt", "observedTurnDigest"] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let health: Health = serde_json::from_value(legacy).unwrap();
        assert!(health.observed);
        assert!(health.observed_at.is_none());
        assert!(health.last_changed_at.is_none());
        assert!(health.observed_turn_digest.is_none());
    }

    #[tokio::test]
    async fn exact_host_rejection_is_durable_and_cannot_relaunch() {
        let (_root, store, req) = setup();
        let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/rejected".into(),
                },
            )
            .unwrap();
        owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/rejected".into(),
                },
            )
            .unwrap();
        let mut health = Health {
            pid: std::process::id(),
            ..Default::default()
        };
        let refused = rejected(&store, &owner, &mut health).unwrap();
        assert_eq!(refused["status"], "rejected");
        assert_eq!(refused["code"], "host-rejected");
        assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
        assert_eq!(own(&store, req).await.unwrap(), refused);
        let lifetime = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        lifetime.lock().unwrap();
        health.connected = true;
        health.skills = true;
        health.save(&store, &owner.reference).unwrap();
        let stopped = status(&store, &owner.reference).unwrap();
        assert_eq!(stopped["owner"]["connected"], false);
        assert_eq!(stopped["observation"]["state"], "unknown");
        assert_eq!(stopped["owner"]["state"], "stopped");
        assert_eq!(
            store.lock_ref(&owner.reference).unwrap().record.actions[&owner.reference.key]
                .progress
                .chat(),
            Some("ahp-chat:/rejected")
        );
    }
}
