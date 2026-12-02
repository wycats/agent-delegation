//! Explicit recovery of the one replaceable part of a managed action: the
//! process that serves its plugin and observes its turn.
//!
//! Dispatch authority is created once, by the original claim, and is never
//! reconstructed. A recovery worker instead takes the action's lifetime lock
//! as a `ServiceLease`, establishes from the journal and the host that the
//! accepted work is still there, and republishes the original client's plugin.
//! Nothing here can reach `createSession` or `chat/turnStarted`: both need a
//! `SendPermit`, and only an `Owner` can mint one.
//!
//! Only the coordinator starts recovery. Inspecting, reconciling or collecting
//! an action never does.
use super::{
    backend::ServiceClaim,
    runtime::{self, Authority, Health, PluginBaseline, RecoveryOutcome},
    *,
};
use crate::lease::FileLease;
use serde::Deserialize;
use tokio::time::{Duration, Instant, sleep};

/// Sole permission to serve one accepted action, held for the life of the
/// service. It is the action's lifetime lock together with the identity that
/// lock was taken for and this service's own generation. It has no owner
/// token, so it cannot advance a dispatch stage or obtain a send permit.
pub(super) struct ServiceLease {
    session: String,
    client_id: String,
    generation: u64,
    sequence: u64,
    baseline: PluginBaseline,
    _lifetime: FileLease,
}
/// An action sequence that is already durable in the service record.
pub(super) struct Reserved(u64);
impl Reserved {
    pub fn sequence(&self) -> u64 {
        self.0
    }
}
impl ServiceLease {
    /// Reserve the next action sequence on the original client identity and
    /// save it, with this generation, before anything is published under
    /// either. A worker that stops after this point leaves a generation that
    /// served nothing, and the next recovery starts above both numbers. The
    /// journal's original dispatch sequence is never reused or changed.
    pub fn reserve(
        &mut self,
        store: &Store,
        reference: &ActionRef,
        health: &mut Health,
        action: &ActionRecord,
    ) -> Result<Reserved> {
        if action.session != self.session || action.client_id != self.client_id {
            return Err("service lease belongs to a different action".into());
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("service sequence exhausted")?;
        health.reserve_service(self.generation, sequence, self.baseline);
        health.save(store, reference)?;
        self.sequence = sequence;
        Ok(Reserved(sequence))
    }
}

/// The private request a recovery worker receives on stdin.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Handoff {
    pub action: ActionRef,
    #[serde(default, rename = "acknowledgeUnrecordedPluginContent")]
    pub acknowledge_unrecorded_plugin_content: bool,
}

/// Why a worker that held the lifetime lock did not end up serving.
enum Stop {
    /// A terminal result is retained; there is nothing left to serve.
    NotNeeded,
    Refused(RecoveryOutcome),
}
fn refused<E>(outcome: RecoveryOutcome) -> impl FnOnce(E) -> Stop {
    move |_| Stop::Refused(outcome)
}

/// What the read-only checks established before any service is published.
struct Checked {
    action: ActionRecord,
    baseline: PluginBaseline,
    resolved: binding::Resolved,
    /// The observer saw the exact turn running on this editor instance.
    watched: bool,
    /// The host answers accepted-turn lookups.
    lookup: bool,
}

/// Establish, with a fresh read-only identity, that the accepted turn is
/// still running in its exact session on the runtime this store is bound to,
/// and that the session, its approval policy and the plugin content are what
/// the action captured. Nothing is published here.
///
/// A terminal state this observer did not watch arrive is not taken at its
/// word on a host that records terminal evidence: only that evidence retains
/// a result. Without it the turn is unconfirmed, and there is nothing to
/// serve.
async fn check(
    store: &Store,
    reference: &ActionRef,
    recorded: &ActionRecord,
    chat: &String,
    health: &Health,
    generations: u64,
    acknowledge_unrecorded_plugin_content: bool,
) -> std::result::Result<Checked, Stop> {
    let resolved = binding::resolve(store.root(), &recorded.route)
        .map_err(refused(RecoveryOutcome::BindingUnavailable))?;
    let mut observer = Ahp::connect(recorded, Role::Observer, resolved.transport.clone())
        .await
        .map_err(refused(RecoveryOutcome::HostUnavailable))?;
    let claim = observer
        .service_claim(recorded, chat, generations)
        .await
        .map_err(refused(RecoveryOutcome::SessionMismatch))?;
    let turn = observer
        .observe(recorded, chat)
        .await
        .map_err(refused(RecoveryOutcome::SessionMismatch))?;
    match &turn {
        Some(turn) => {
            let trust = observer.trust();
            commit_observed(store, reference, turn, trust)
                .map_err(refused(RecoveryOutcome::SessionMismatch))?;
            if trust == Trust::Identity && terminal_state(turn) {
                evidence::lookup(store, reference, recorded, chat, &mut observer, &resolved).await;
            }
        }
        // The exact ID is not visible live. The host's mapping may still
        // settle acceptance or supply its recorded result.
        None => {
            evidence::lookup(store, reference, recorded, chat, &mut observer, &resolved).await;
        }
    }
    let (watched, lookup) = (observer.watched(), observer.looks_up_accepted_turns());
    drop(observer);
    let action = store
        .lock_ref(reference)
        .map_err(refused(RecoveryOutcome::SessionMismatch))?
        .record
        .actions[&reference.key]
        .clone();
    if action.terminal.is_some() {
        return Err(Stop::NotNeeded);
    }
    // Exact evidence is the only thing that turns a send intent into
    // acceptance. Without it the action stays as it was, and unserved.
    if !matches!(action.progress, Stage::Accepted { .. }) {
        return Err(Stop::Refused(RecoveryOutcome::Uncertain));
    }
    match turn {
        None => return Err(Stop::Refused(RecoveryOutcome::TurnUnobserved)),
        Some(turn) if terminal_state(&turn) => {
            return Err(Stop::Refused(RecoveryOutcome::TerminalUnconfirmed));
        }
        Some(_) => {}
    }
    match claim {
        ServiceClaim::Free => {}
        ServiceClaim::Unrelated => {
            return Err(Stop::Refused(RecoveryOutcome::UnrelatedActiveClient));
        }
        ServiceClaim::Changed => return Err(Stop::Refused(RecoveryOutcome::SkillBindingChanged)),
        ServiceClaim::PolicyChanged => {
            return Err(Stop::Refused(RecoveryOutcome::ApprovalPolicyChanged));
        }
    }
    let baseline = if action.route.get("pluginRoot").is_none_or(Value::is_null) {
        PluginBaseline::NotRequired
    } else {
        // The declared manifest and required skill files must be the bytes
        // the original owner served. A matching client, URI and nonce do not
        // show that. Where the original owner recorded nothing to compare
        // with, only an explicit acknowledgement lets the service proceed,
        // and it is then reported as unverified.
        match (
            health.plugin_sha256(),
            crate::assignment::migration::plugin_fingerprint(&action.route),
        ) {
            (Some(original), Some(current)) if original == current => PluginBaseline::Original,
            (Some(_), _) => return Err(Stop::Refused(RecoveryOutcome::PluginContentChanged)),
            (None, Some(_)) if acknowledge_unrecorded_plugin_content => PluginBaseline::Unrecorded,
            (None, Some(_)) => {
                return Err(Stop::Refused(RecoveryOutcome::PluginContentUnrecorded));
            }
            (None, None) => return Err(Stop::Refused(RecoveryOutcome::SkillsUnavailable)),
        }
    };
    Ok(Checked {
        action,
        baseline,
        resolved,
        watched,
        lookup,
    })
}

/// One recovery worker for one action. It returns without replacing anything
/// when another owner or service holds the lifetime lock, and it serves only
/// accepted work that is still running. Losing or failing here leaves the
/// action exactly as dispatchable as before: not at all.
pub(super) async fn serve_recovered(store: &Store, handoff: &Handoff) -> Result<Value> {
    let reference = &handoff.action;
    if !admission::is_registered(store.root())? {
        return Err("service recovery requires a registered store".into());
    }
    // Validate the external address before deriving any owner file path.
    drop(store.lock_manifest_ref(reference)?);
    let lifetime = store::open_lock(&store.owner_path(reference, "lock"))?;
    for attempt in 0..4 {
        match lifetime.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if attempt < 3 => {
                // A short shared status probe is not another service owner.
                sleep(Duration::from_millis(10)).await;
            }
            // Another owner or service is alive. It is never replaced.
            Err(std::fs::TryLockError::WouldBlock) => {
                return Ok(json!({"service":"owner-alive"}));
            }
            Err(_) => return Err("cannot acquire service lifetime lock".into()),
        }
    }
    let lifetime = FileLease::acquired(lifetime);
    // Everything below rereads the journal under the lifetime lock.
    let Some(mut health) = Health::load(store, reference)? else {
        return Ok(json!({"service":"not-managed"}));
    };
    let recorded = match store
        .lock_manifest_ref(reference)?
        .record
        .actions
        .get(&reference.key)
    {
        Some(action) => action.clone(),
        None => return Ok(json!({"service":"not-needed"})),
    };
    if recorded.terminal.is_some()
        || matches!(
            recorded.progress,
            Stage::Closed { .. } | Stage::Rejected { .. }
        )
    {
        return Ok(json!({"service":"not-needed"}));
    }
    let chat = match &recorded.progress {
        Stage::Sending { chat } | Stage::Accepted { chat } => chat.clone(),
        // Nothing was sent, and only the original owner could have said so.
        _ => return refuse(store, reference, &mut health, RecoveryOutcome::Uncertain),
    };
    let (generations, sequence) = health.last_service().unwrap_or((0, recorded.client_seq));
    let checked = match check(
        store,
        reference,
        &recorded,
        &chat,
        &health,
        generations,
        handoff.acknowledge_unrecorded_plugin_content,
    )
    .await
    {
        Ok(checked) => checked,
        Err(Stop::NotNeeded) => return Ok(json!({"service":"not-needed"})),
        Err(Stop::Refused(outcome)) => return refuse(store, reference, &mut health, outcome),
    };
    let Checked {
        action,
        baseline,
        resolved,
        watched,
        lookup,
    } = checked;
    let mut lease = ServiceLease {
        session: action.session.clone(),
        client_id: action.client_id.clone(),
        generation: generations + 1,
        sequence,
        baseline,
        _lifetime: lifetime,
    };
    // The generation and its first sequence are durable before the original
    // client identity is presented to the host.
    let reserved = lease.reserve(store, reference, &mut health, &action)?;
    // Only a captured plugin needs the original client identity. Work
    // without one is observed with a fresh identity and adopts nothing.
    let role = if baseline == PluginBaseline::NotRequired {
        Role::Observer
    } else {
        Role::Service {
            generation: lease.generation,
        }
    };
    let mut backend = match Ahp::connect(&action, role, resolved.transport).await {
        Ok(backend) => backend,
        Err(_) => {
            return refuse(
                store,
                reference,
                &mut health,
                RecoveryOutcome::HostUnavailable,
            );
        }
    };
    backend.witness(watched, lookup);
    // Always republished under this generation's nonce. A load left behind
    // by the dead owner does not show that reads reach this connection.
    if baseline != PluginBaseline::NotRequired
        && backend
            .restore_customizations(&action, reserved)
            .await
            .is_err()
    {
        return refuse(
            store,
            reference,
            &mut health,
            RecoveryOutcome::SkillsUnavailable,
        );
    }
    health.service_ready(&backend, resolved.generation);
    health.save(store, reference)?;
    let served = runtime::serve(
        store,
        reference,
        &mut backend,
        &mut health,
        Authority::Service(&mut lease),
        action,
        &chat,
    )
    .await;
    if served.is_err() {
        health.disconnected(
            "Recovered service stopped before retaining a terminal result; recovery is required.",
        );
        health.save(store, reference)?;
    }
    served
}

/// Record why a lease holder did not serve. The action is unchanged and its
/// status stays `needs-recovery`; this is not a repair and not a dispatch.
fn refuse(
    store: &Store,
    reference: &ActionRef,
    health: &mut Health,
    outcome: RecoveryOutcome,
) -> Result<Value> {
    health.note_recovery(outcome);
    health.save(store, reference)?;
    Ok(json!({"service":"refused","outcome":outcome}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverRequest {
    version: u32,
    // Omitted: every action in the registered stores that needs a service.
    #[serde(default)]
    actions: Option<Vec<Scoped>>,
    // Lets work whose original owner recorded no plugin content be served,
    // reported as unverified. Without it such work is refused.
    #[serde(default, rename = "acknowledgeUnrecordedPluginContent")]
    acknowledge_unrecorded_plugin_content: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scoped {
    store: PathBuf,
    action: ActionRef,
}

/// What recovery concluded for one action, from its saved status.
fn decision(status: &Value, before: Option<u64>) -> (&'static str, Value) {
    let owner = &status["owner"];
    match owner["state"].as_str() {
        // A generation that is reserved but not yet ready serves nothing.
        Some("running")
            if owner["service"]["readyAt"].is_string()
                && before.is_some_and(|before| {
                    owner["service"]["generation"].as_u64().unwrap_or(0) > before
                }) =>
        {
            if owner["service"]["pluginBaseline"] == "unrecorded" {
                ("restored-unverified-content", Value::Null)
            } else {
                ("restored", Value::Null)
            }
        }
        // An original owner, or a service some other request restored.
        Some("running") => ("running", Value::Null),
        Some("stopped") => ("not-needed", Value::Null),
        Some("not-managed") => ("not-managed", Value::Null),
        _ => match owner["recovery"]["outcome"].as_str() {
            Some("uncertain") => ("uncertain", owner["recovery"]["outcome"].clone()),
            Some(_) if before.is_some() => ("refused", owner["recovery"]["outcome"].clone()),
            _ => ("needs-recovery", Value::Null),
        },
    }
}

fn report(root: &Path, reference: &ActionRef, status: Value, before: Option<u64>) -> Value {
    let (decision, reason) = decision(&status, before);
    json!({"store":root,"action":reference,"decision":decision,"reason":reason,"status":status})
}

/// The coordinator's explicit service recovery across registered stores,
/// optionally limited to exact action references. Repeating it is harmless:
/// a live owner or service is reported and left alone, and concurrent
/// requests still yield at most one service because workers contend for the
/// action's lifetime lock.
pub(super) async fn recover(control: &Path, request: &Path) -> Result<Value> {
    let request: RecoverRequest = read(request)?;
    if request.version != 1 {
        return Err("invalid recovery request".into());
    }
    let scope = admission::registered(control)?;
    let mut candidates = Vec::new();
    match request.actions {
        Some(actions) => {
            for scoped in actions {
                if !scope.stores.contains(&scoped.store) {
                    return Err("recovery names a store outside the registered scope".into());
                }
                candidates.push((scoped.store, scoped.action));
            }
        }
        None => {
            for root in &scope.stores {
                for reference in Store::new(root).references()? {
                    candidates.push((root.clone(), reference));
                }
            }
        }
    }
    let mut reports = Vec::new();
    let mut workers = Vec::new();
    for (root, reference) in candidates {
        let store = Store::new(&root);
        let status = runtime::status(&store, &reference)?;
        if status["owner"]["state"] != "needs-recovery" {
            reports.push(report(&root, &reference, status, None));
            continue;
        }
        let before = status["owner"]["service"]["generation"]
            .as_u64()
            .unwrap_or(0);
        let handoff = serde_json::to_vec(&json!({"action":reference,"acknowledgeUnrecordedPluginContent":request.acknowledge_unrecorded_plugin_content}))
            .map_err(|_| "cannot encode service handoff")?;
        let child = runtime::spawn_detached(&store, &root, &reference, "service", &handoff).await?;
        workers.push((root, reference, before, child));
    }
    // Skill loading alone may take thirty seconds after two connections.
    let deadline = Instant::now() + Duration::from_secs(90);
    for (root, reference, before, mut child) in workers {
        let store = Store::new(&root);
        loop {
            let exited = child
                .try_wait()
                .map_err(|_| "cannot inspect service worker")?
                .is_some();
            // Read after the liveness probe: a worker that just published
            // and exited must not be reported from its earlier state.
            let status = runtime::status(&store, &reference)?;
            let settled = matches!(
                decision(&status, Some(before)).0,
                "restored" | "restored-unverified-content" | "not-needed"
            );
            if settled || exited || Instant::now() >= deadline {
                reports.push(report(&root, &reference, status, Some(before)));
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(json!({"version":1,"scopeId":scope.scope_id,"actions":reports}))
}
