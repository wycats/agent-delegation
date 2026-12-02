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
    runtime::{self, Authority, Health, PluginBaseline, RecoveryOutcome, ServiceRecord},
    *,
};
use crate::lease::FileLease;
use serde::Deserialize;
use tokio::time::{Duration, Instant, sleep};

/// Sole permission to serve one accepted action, held for the life of the
/// service. It is the action's lifetime lock together with the identity that
/// lock was taken for. It has no owner token, so it cannot advance a dispatch
/// stage or obtain a send permit.
pub(super) struct ServiceLease {
    session: String,
    client_id: String,
    sequence: u64,
    _lifetime: FileLease,
}
impl ServiceLease {
    /// The next action sequence for this service on the original client
    /// identity. The journal's original dispatch sequence is never reused.
    pub fn next_sequence(&mut self, action: &ActionRecord) -> Result<u64> {
        if action.session != self.session || action.client_id != self.client_id {
            return Err("service lease belongs to a different action".into());
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("service sequence exhausted")?;
        Ok(self.sequence)
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}

/// The private request a recovery worker receives on stdin.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Handoff {
    pub action: ActionRef,
}

/// Why a worker that held the lease did not end up serving.
enum Stop {
    /// A terminal result is retained; there is nothing left to serve.
    NotNeeded,
    Refused(RecoveryOutcome),
}
fn refused<E>(outcome: RecoveryOutcome) -> impl FnOnce(E) -> Stop {
    move |_| Stop::Refused(outcome)
}

/// Establish that the accepted work is still on the runtime this store is
/// bound to, then reattach the original client's plugin service.
///
/// The read-only checks use a fresh identity. The original client identity is
/// presented only after they pass, and only under the lease, because the host
/// routes plugin reads to the client that published the customization.
async fn restore(
    store: &Store,
    reference: &ActionRef,
    recorded: &ActionRecord,
    chat: &String,
    health: &Health,
    lease: &mut ServiceLease,
) -> std::result::Result<(Ahp, ActionRecord, PluginBaseline, Option<u64>), Stop> {
    let resolved = binding::resolve(store.root(), &recorded.route)
        .map_err(refused(RecoveryOutcome::BindingUnavailable))?;
    let mut observer = Ahp::connect(recorded, Role::Observer, resolved.transport.clone())
        .await
        .map_err(refused(RecoveryOutcome::HostUnavailable))?;
    let claim = observer
        .service_claim(recorded, chat)
        .await
        .map_err(refused(RecoveryOutcome::SessionMismatch))?;
    let turn = observer
        .observe(recorded, chat)
        .await
        .map_err(refused(RecoveryOutcome::SessionMismatch))?;
    drop(observer);
    // Exact evidence is the only thing that turns a send intent into
    // acceptance. Without it the action stays as it was, and unserved.
    let Some(turn) = turn else {
        return Err(Stop::Refused(
            if matches!(recorded.progress, Stage::Accepted { .. }) {
                RecoveryOutcome::TurnUnobserved
            } else {
                RecoveryOutcome::Uncertain
            },
        ));
    };
    commit_evidence(store, reference, &turn).map_err(refused(RecoveryOutcome::SessionMismatch))?;
    let action = store
        .lock_ref(reference)
        .map_err(refused(RecoveryOutcome::SessionMismatch))?
        .record
        .actions[&reference.key]
        .clone();
    if action.terminal.is_some() {
        return Err(Stop::NotNeeded);
    }
    match claim {
        ServiceClaim::Free => {}
        ServiceClaim::Unrelated => {
            return Err(Stop::Refused(RecoveryOutcome::UnrelatedActiveClient));
        }
        ServiceClaim::Changed => return Err(Stop::Refused(RecoveryOutcome::SkillBindingChanged)),
    }
    let baseline = if action.route.get("pluginRoot").is_none_or(Value::is_null) {
        PluginBaseline::NotRequired
    } else {
        // The declared manifest and required skill files must be what the
        // original owner served. An owner that recorded no baseline cannot be
        // compared, and the service says so instead of claiming equality.
        match (
            health.plugin_sha256(),
            crate::assignment::migration::plugin_fingerprint(&action.route),
        ) {
            (Some(original), Some(current)) if original == current => PluginBaseline::Original,
            (Some(_), _) => return Err(Stop::Refused(RecoveryOutcome::PluginContentChanged)),
            (None, Some(_)) => PluginBaseline::Unrecorded,
            (None, None) => return Err(Stop::Refused(RecoveryOutcome::SkillsUnavailable)),
        }
    };
    let mut backend = Ahp::connect(&action, Role::Service, resolved.transport)
        .await
        .map_err(refused(RecoveryOutcome::HostUnavailable))?;
    if backend.needs_customizations() {
        backend
            .restore_customizations(&action, lease)
            .await
            .map_err(refused(RecoveryOutcome::SkillsUnavailable))?;
    }
    Ok((backend, action, baseline, resolved.generation))
}

/// One recovery worker for one action. It returns without replacing anything
/// when another owner or service holds the lifetime lock, and it serves only
/// accepted, unfinished work. Losing or failing here leaves the action exactly
/// as dispatchable as before: not at all.
pub(super) async fn serve_recovered(store: &Store, reference: &ActionRef) -> Result<Value> {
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
    // Everything below rereads the journal under the lease.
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
    let (generation, sequence) = health.last_service().unwrap_or((0, recorded.client_seq));
    let mut lease = ServiceLease {
        session: recorded.session.clone(),
        client_id: recorded.client_id.clone(),
        sequence,
        _lifetime: lifetime,
    };
    let (mut backend, action, baseline, binding_generation) =
        match restore(store, reference, &recorded, &chat, &health, &mut lease).await {
            Ok(restored) => restored,
            Err(Stop::NotNeeded) => return Ok(json!({"service":"not-needed"})),
            Err(Stop::Refused(outcome)) => return refuse(store, reference, &mut health, outcome),
        };
    health.begin_service(
        ServiceRecord {
            generation: generation + 1,
            client_seq: lease.sequence(),
            started_at: chrono::Utc::now().to_rfc3339(),
            plugin_baseline: baseline,
        },
        &backend,
        binding_generation,
    );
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
        Some("running")
            if before.is_some_and(|before| {
                owner["service"]["generation"].as_u64().unwrap_or(0) > before
            }) =>
        {
            ("restored", Value::Null)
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
        let handoff = serde_json::to_vec(&json!({"action":reference}))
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
            let settled = matches!(decision(&status, Some(before)).0, "restored" | "not-needed");
            if settled || exited || Instant::now() >= deadline {
                reports.push(report(&root, &reference, status, Some(before)));
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(json!({"version":1,"scopeId":scope.scope_id,"actions":reports}))
}
