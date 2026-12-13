//! Explicit recovery of the one replaceable part of a managed action: the
//! process that serves its plugin and observes its turn.
//!
//! Dispatch authority is created once, by the original claim, and is never
//! reconstructed. A recovery worker instead takes the action's lifetime lock
//! as a `ServiceLease`, verifies the accepted work remains unsettled and its
//! cached chat is active, and serves the original client's plugin. Cached chat
//! activity does not identify the running turn. Passive host-recorded evidence
//! alone can supply the original accepted turn's terminal result.
//! Nothing here can reach `createSession` or `chat/turnStarted`: both need a
//! `SendPermit`, and only an `Owner` can mint one.
//!
//! Only the coordinator starts recovery. Inspecting, reconciling or collecting
//! an action never does.
use super::{
    backend::ServiceClaim,
    runtime::{self, Health, PluginBaseline, RecoveryOutcome},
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
}

/// Establish, with a fresh read-only identity, that the original action remains
/// accepted and unsettled, with its exact chat cached as active on this runtime,
/// and that the session, its approval policy and the plugin content are what
/// the action captured. Nothing is published here.
///
/// Chat activity authorizes serving the original resources under the lifetime
/// lease. It does not identify the running turn or show model progress. Only
/// passive accepted-turn evidence can retain a result or settle acceptance.
async fn check(
    store: &Store,
    reference: &ActionRef,
    recorded: &ActionRecord,
    chat: &String,
    health: &Health,
) -> std::result::Result<Checked, Stop> {
    let resolved = binding::resolve(store.root(), &recorded.route)
        .map_err(refused(RecoveryOutcome::BindingUnavailable))?;
    let (mut observer, snapshots) = Ahp::observer_sessions(
        &recorded.route,
        resolved.transport.clone(),
        &[&recorded.session],
    )
    .await
    .map_err(refused(RecoveryOutcome::HostUnavailable))?;
    evidence::lookup(store, reference, recorded, chat, &mut observer, &resolved).await;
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
    let claim = observer
        .service_claim(recorded, chat, &snapshots)
        .map_err(refused(RecoveryOutcome::SessionMismatch))?;
    drop(observer);
    if snapshots.activity(&recorded.session, chat)["turnActive"] != true {
        // Missing cache is unknown, not an ended turn. Even a cached idle
        // chat cannot supply this accepted turn's terminal result.
        return Err(Stop::Refused(RecoveryOutcome::TurnUnobserved));
    }
    match claim {
        ServiceClaim::Free => {}
        ServiceClaim::Unrelated => {
            return Err(Stop::Refused(RecoveryOutcome::UnrelatedActiveClient));
        }
        ServiceClaim::Unverified => {
            return Err(Stop::Refused(RecoveryOutcome::OwnershipUnverified));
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
        // show that. An owner that recorded no content left nothing to
        // compare with, and no baseline is invented from today's files: that
        // work is refused, with its accepted reference intact.
        match (
            health.plugin_sha256(),
            crate::assignment::migration::plugin_fingerprint(&action.route),
        ) {
            (Some(original), Some(current)) if original == current => PluginBaseline::Original,
            (Some(_), _) => return Err(Stop::Refused(RecoveryOutcome::PluginContentChanged)),
            (None, _) => return Err(Stop::Refused(RecoveryOutcome::PluginContentUnrecorded)),
        }
    };
    Ok(Checked {
        action,
        baseline,
        resolved,
    })
}

/// One recovery worker for one action. It returns without replacing anything
/// when another owner or service holds the lifetime lock, and it serves only
/// original resources while its accepted work is unsettled and chat active.
/// Losing or failing here leaves the action exactly as dispatchable as before:
/// not at all.
pub(super) async fn serve_recovered(store: &Store, handoff: &Handoff) -> Result<Value> {
    let reference = &handoff.action;
    if !admission::is_registered(store.root())? {
        return Err("service recovery requires a registered store".into());
    }
    let mut attempt = 0;
    let (lifetime, mut health, recorded) = loop {
        // Status holds this same guard across health and lifetime inspection.
        // Publish the new PID with no live flags before making the held
        // lifetime lock visible to it. No host work runs under this guard.
        let locked = store.lock_manifest_ref(reference)?;
        let lifetime = store::open_lock(&store.owner_path(reference, "lock"))?;
        match lifetime.try_lock() {
            Ok(()) => {
                // Declared after the manifest guard, so any load/save error
                // releases the lifetime lock before another status can read.
                let lifetime = FileLease::acquired(lifetime);
                let Some(mut health) = Health::load(store, reference)? else {
                    return Ok(json!({"service":"not-managed"}));
                };
                let Some(recorded) = locked.record.actions.get(&reference.key).cloned() else {
                    return Ok(json!({"service":"not-needed"}));
                };
                if recorded.terminal.is_some()
                    || matches!(
                        recorded.progress,
                        Stage::Closed { .. } | Stage::Rejected { .. }
                    )
                {
                    return Ok(json!({"service":"not-needed"}));
                }
                health.begin_recovery();
                health.save(store, reference)?;
                break (lifetime, health, recorded);
            }
            Err(std::fs::TryLockError::WouldBlock) if attempt < 3 => {
                // A short shared status probe is not another service owner.
                drop(lifetime);
                drop(locked);
                attempt += 1;
                sleep(Duration::from_millis(10)).await;
            }
            // Another owner or service is alive. It is never replaced.
            Err(std::fs::TryLockError::WouldBlock) => {
                return Ok(json!({"service":"owner-alive"}));
            }
            Err(_) => return Err("cannot acquire service lifetime lock".into()),
        }
    };
    let chat = match &recorded.progress {
        Stage::Sending { chat } | Stage::Accepted { chat } => chat.clone(),
        // Nothing was sent, and only the original owner could have said so.
        _ => return refuse(store, reference, &mut health, RecoveryOutcome::Uncertain),
    };
    let (generations, sequence) = health.last_service().unwrap_or((0, recorded.client_seq));
    let checked = match check(store, reference, &recorded, &chat, &health).await {
        Ok(checked) => checked,
        Err(Stop::NotNeeded) => return Ok(json!({"service":"not-needed"})),
        Err(Stop::Refused(outcome)) => return refuse(store, reference, &mut health, outcome),
    };
    let Checked {
        action,
        baseline,
        resolved,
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
    let mut backend = match Ahp::connect(&action, Role::Service, resolved.transport.clone()).await {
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
    // Connecting as the original client is what moves the host's resource
    // reads to this process. The plugin is republished, unchanged, only when
    // the session no longer holds it, as after the host's disconnect grace.
    if backend.needs_customizations()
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
    let served = serve_resources(
        store,
        reference,
        &mut backend,
        &mut health,
        &mut lease,
        action,
        &chat,
        resolved,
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

/// A recovered resource owner never uses the dispatch owner's live-chat
/// observer. It serves reverse reads and collects only the host's exact saved
/// terminal checkpoint; chat activity never becomes turn evidence. Failure to
/// retain/read a result leaves the service available and the action unsettled.
async fn serve_resources(
    store: &Store,
    reference: &ActionRef,
    backend: &mut Ahp,
    health: &mut Health,
    lease: &mut ServiceLease,
    mut action: ActionRecord,
    chat: &String,
    mut resolved: binding::Resolved,
) -> Result<Value> {
    let mut retry_delay = Duration::from_secs(1);
    let mut next_result_read = Instant::now();
    let mut last_retained_read = None;
    loop {
        if let Ok(locked) = store.lock_ref(reference) {
            action = locked.record.actions[&reference.key].clone();
        }
        health.sample(backend);
        if action.terminal.is_some() {
            health.disconnected("Exact host-recorded terminal result retained.");
            let _ = health.save(store, reference);
            return super::outcome(store, reference);
        }
        if !backend.is_connected() {
            health.disconnected(
                "Resource transport lost; the original accepted turn remains unresolved.",
            );
            let _ = health.save(store, reference);
            sleep(retry_delay).await;
            // Recheck the original binding, policy, bytes, ownership and cached
            // activity before presenting the original service identity again.
            let checked = match check(store, reference, &action, chat, health).await {
                Ok(checked) => checked,
                Err(Stop::NotNeeded) => continue,
                Err(Stop::Refused(outcome)) => {
                    health.note_recovery(outcome);
                    let _ = health.save(store, reference);
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            resolved = checked.resolved;
            action = checked.action;
            if backend
                .reconnect(&action, resolved.transport.clone())
                .await
                .is_err()
            {
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                continue;
            }
            if backend.needs_customizations() {
                let reserved = lease.reserve(store, reference, health, &action)?;
                if backend
                    .restore_customizations(&action, reserved)
                    .await
                    .is_err()
                {
                    return Err(
                        "original resource service could not restore required skills".into(),
                    );
                }
            }
            health.service_ready(backend, resolved.generation);
            retry_delay = Duration::from_secs(1);
            last_retained_read = None;
            next_result_read = Instant::now();
        }
        if Instant::now() >= next_result_read {
            // Saved history may require a full provider decode. Poll it at a
            // separate cadence while the resource pump continues below and
            // inside the RPC receive loop. Equal successful reads need no
            // second evidence/journal write; changed reads stay unmodified.
            if let Ok(Some(saved)) = backend.saved_accepted_turn(&action, chat).await
                && last_retained_read.as_ref() != Some(&saved)
                && let Ok(evidence::Resolution::Match(mapping)) =
                    evidence::resolve(&action, chat, &saved)
                && evidence::retain(store, reference, mapping, &resolved).is_ok()
            {
                last_retained_read = Some(saved);
            }
            next_result_read = Instant::now() + Duration::from_secs(3);
        }
        health.sample(backend);
        let _ = health.save(store, reference);
        let _ = backend
            .serve_until(Instant::now() + Duration::from_millis(250))
            .await;
    }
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
        // Any prior generation's readiness is historical while this worker
        // checks the host, before reserving a new generation or connecting.
        Some("running") if owner["recovery"]["outcome"] == "checking" => ("starting", Value::Null),
        // A generation that is reserved but not yet ready serves nothing.
        Some("running")
            if owner["service"]["readyAt"].is_string()
                && before.is_some_and(|before| {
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
            // The worker exited before it could finish checking. This is no
            // more a refusal than a dead owner with no recovery attempt.
            Some("checking") => ("needs-recovery", Value::Null),
            Some("uncertain") => ("uncertain", owner["recovery"]["outcome"].clone()),
            Some(_) if before.is_some() => ("refused", owner["recovery"]["outcome"].clone()),
            _ => ("needs-recovery", Value::Null),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_check_is_not_a_refusal_or_prior_service_readiness() {
        let mut status = json!({"owner":{
            "state":"running", "recovery":{"outcome":"checking"},
            "service":{"generation":1,"readyAt":"earlier-process"}
        }});
        assert_eq!(decision(&status, Some(0)), ("starting", Value::Null));
        status["owner"]["state"] = json!("needs-recovery");
        assert_eq!(decision(&status, Some(0)), ("needs-recovery", Value::Null));
        assert_eq!(decision(&status, None), ("needs-recovery", Value::Null));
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
