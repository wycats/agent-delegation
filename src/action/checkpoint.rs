//! A fresh, drained checkpoint of the registered population, and the single
//! compare-and-swap that moves every enrolled store to a verified endpoint.
//!
//! A checkpoint is taken from the currently committed runtime under an explicit
//! admission pause. It covers every chat the registered managed action stores
//! record, settled or not. It therefore includes work finished since the last
//! checkpoint, new actions and new chats, and it is bound to the exact paused
//! revision and generation it describes. A destination is compared with that
//! checkpoint, never with an earlier generation's history. Explicit saved
//! receipt members share this population without rewriting original identities.
//!
//! Both sides are read through the same passive surface: the host's
//! `vscode/readSavedChat`, whose `recoveryIdentity` is the host's own complete
//! comparison of one chat. Native does not hash live turns, compare live IDs
//! with replayed ones, or normalize anything. A host that cannot produce the
//! comparison cannot be a source or a destination.
//!
//! "Drained" is a statement about the registered journals: no live owner and
//! no unreviewed unfinished action. It is not a statement about the host.
//! Ordinary subscriptions can restore executable provider state, so activity
//! is read only from fresh initialize snapshots of the exact session channels.
//! Known active work blocks, including later work in a settled action's chat.
//! Missing cache state stays unknown and remote queues stay unreported. These
//! subscriptions still affect residency; history comparison retains lifecycle
//! changes rather than filtering them out.
//!
//! Rollback is not a separate path. It is the same switch pointed at a former
//! endpoint, so it also needs a fresh checkpoint of the current source and a
//! destination that equals it. An old instance being reachable is not evidence
//! that it holds the latest history.
//!
//! Native only verifies equality. Moving history between hosts belongs to the
//! host owner and is never attempted here.
use super::{
    admission::{self, Coordinated, Evidence},
    binding::Transport,
    migration::{self, Member},
    *,
};
use crate::assignment::profile::Config;
use crate::assignment::shared as saved;
use serde::Deserialize;

const KIND: &str = "shared-runtime-checkpoint";
const COMPARISON: &str = "host-recovery-identity-v1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CheckpointRequest {
    version: u32,
    expected_revision: u64,
    // Exact reviewed uncertainties, in the migration guard's own form.
    #[serde(default)]
    retained_actions: Vec<Value>,
    #[serde(default)]
    retained_saved_pairs: Vec<saved::Retained>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SwitchRequest {
    version: u32,
    expected_revision: u64,
    expected_generation: u64,
    checkpoint: Evidence,
    destination: Transport,
    // Recorded with the evidence, for example "rollback". It changes nothing.
    #[serde(default)]
    purpose: Option<String>,
}

/// One saved chat a checkpoint covers, with the scope its read must have.
struct Chat {
    session: String,
    chat: String,
    provider: Option<String>,
    /// Supplies the workspace this chat was captured with.
    config: Config,
    route: Value,
    /// The registered actions that refer to this chat.
    actions: Vec<Value>,
}

/// Every chat the guarded stores record, settled or not, in the guard's
/// deterministic order.
fn population(members: &[Member], saved_pairs: &[saved::Member]) -> Result<Vec<Chat>> {
    let mut chats: Vec<Chat> = Vec::new();
    for member in members {
        let Some(action) = &member.action else {
            continue;
        };
        let Some(chat) = action.progress.chat() else {
            continue;
        };
        let source =
            json!({"store":member.store,"action":member.reference,"turnId":action.turn_id});
        match chats
            .iter_mut()
            .find(|known| known.session == action.session && known.chat == chat)
        {
            Some(known) => known.actions.push(source),
            None => {
                let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
                chats.push(Chat {
                    session: action.session.clone(),
                    chat: chat.to_owned(),
                    provider: config.target.provider.clone(),
                    config,
                    route: action.route.clone(),
                    actions: vec![source],
                });
            }
        }
    }
    for member in saved_pairs {
        let route = member.route()?;
        let config = Config::from_route(route.clone()).map_err(str::to_owned)?;
        let source = json!({"savedReceipt":member.receipt,"config":member.config});
        match chats
            .iter_mut()
            .find(|known| known.session == member.session() && known.chat == member.chat())
        {
            Some(known) => {
                if known.config.target.workspace != config.target.workspace
                    || known.config.target.model != config.target.model
                    || known.provider.as_deref() != Some(&member.provider)
                {
                    return Err("shared chat has contradictory managed and saved scope".into());
                }
                known.actions.push(source);
            }
            None => chats.push(Chat {
                session: member.session().into(),
                chat: member.chat().into(),
                provider: Some(member.provider.clone()),
                config,
                route,
                actions: vec![source],
            }),
        }
    }
    Ok(chats)
}

/// The host's complete comparison of one chat and the read it came from,
/// after checking the read is of the nominated chat.
async fn identity(observer: &mut Ahp, chat: &Chat) -> Result<(String, Value)> {
    if !observer.compares_recovery() {
        return Err("the runtime does not advertise a complete recovery comparison".into());
    }
    let saved = observer.saved_chat(&chat.session, &chat.chat).await?;
    evidence::nominated(
        &saved,
        &chat.session,
        &chat.chat,
        chat.provider.as_deref(),
        &chat.config,
    )?;
    let digest = evidence::recovery_identity(&saved)?.to_owned();
    Ok((digest, saved))
}

/// Every chat's entry as read through `observer`, and the full reads those
/// entries summarize. An entry without the host's comparison is never ready.
/// Entries hold no chat content; the reads do, and are kept as their own
/// evidence file.
async fn read_chats(
    observer: &mut Ahp,
    chats: &[Chat],
    snapshots: &backend::SessionSnapshots,
) -> (Vec<Value>, Vec<Value>) {
    let (mut entries, mut reads) = (Vec::new(), Vec::new());
    for chat in chats {
        let activity = snapshots.activity(&chat.session, &chat.chat);
        match identity(observer, chat).await {
            Ok((digest, saved)) => {
                entries.push(json!({"session":chat.session,"chat":chat.chat,"actions":chat.actions,"recoveryIdentity":{"version":1,"digest":digest},"savedIdentity":saved["identity"],"turnCount":saved["turns"].as_array().map(Vec::len),"ready":true,"activity":activity}));
                reads.push(json!({"session":chat.session,"chat":chat.chat,"saved":saved}));
            }
            Err(diagnostic) => entries.push(
                json!({"session":chat.session,"chat":chat.chat,"actions":chat.actions,"ready":false,"diagnostic":diagnostic,"activity":activity}),
            ),
        }
    }
    (entries, reads)
}

/// The complete passive reads behind one set of entries, written once.
fn record_reads(
    scope: &Coordinated,
    transport: &Transport,
    reads: Vec<Value>,
    activity: &Value,
) -> Result<Evidence> {
    admission::record_evidence(
        scope.control(),
        "reads",
        &json!({"version":1,"kind":"shared-runtime-saved-reads","readAt":chrono::Utc::now().to_rfc3339(),"transport":transport,"reads":reads,"activity":activity}),
    )
}

/// What a checkpoint or switch did and did not observe about the host.
fn remote_activity(entries: &[Value]) -> Value {
    json!({"observed":!entries.is_empty(),"basis":"initialize-session-cache","chats":entries.iter().map(|entry| &entry["activity"]).collect::<Vec<_>>(),"queue":"unreported","lifecycleEffectsPossible":true,"note":"Missing session or chat status is unknown. Cached activity does not establish an empty remote queue; initial session subscriptions affect residency."})
}

fn active_blocker(entry: &Value) -> Option<Value> {
    (entry["activity"]["turnActive"] == true).then(|| json!({"reason":"recorded-chat-active","session":entry["session"],"chat":entry["chat"],"activity":entry["activity"]}))
}

/// Capture the current registered population and the host's comparison of
/// every chat it refers to. Nothing is written unless the registered journals
/// are drained, with no live owner and no unreviewed unresolved action, and
/// the host produced a complete comparison for every chat.
pub(super) async fn capture(control: &Path, request: &Path) -> Result<Value> {
    let mut request: CheckpointRequest = read(request)?;
    if request.version != 1 {
        return Err("invalid checkpoint request".into());
    }
    let scope = Coordinated::open(control, request.expected_revision)?;
    let _saved_guards = saved::guards(scope.saved_pairs())?;
    let saved_inventory = saved::inventory(scope.saved_pairs(), &request.retained_saved_pairs)?;
    migration::canonical_retained(&mut request.retained_actions)?;
    let guard = migration_guard(scope.stores(), &request.retained_actions)?;
    let records = migration::record_digests(scope.stores())?;
    let mut blockers = guard.blockers.clone();
    let chats = population(&guard.members, scope.saved_pairs())?;
    let (mut entries, mut reads) = (Vec::new(), Vec::new());
    let mut activity_reads =
        json!({"basis":"initialize-session-cache","snapshots":[],"queue":"unreported"});
    if let Some(first) = chats.first() {
        // The committed generation, and nothing discovered in its place.
        let sessions = chats
            .iter()
            .map(|chat| chat.session.as_str())
            .collect::<Vec<_>>();
        let (mut observer, snapshots) =
            Ahp::observer_sessions(&first.route, scope.runtime().transport.clone(), &sessions)
                .await
                .map_err(|_| "the committed runtime is unavailable; no other instance was tried")?;
        (entries, reads) = read_chats(&mut observer, &chats, &snapshots).await;
        activity_reads = snapshots.evidence();
    }
    for entry in &entries {
        if entry["ready"] != true {
            blockers.push(json!({"reason":"chat-comparison-unavailable","session":entry["session"],"chat":entry["chat"],"diagnostic":entry["diagnostic"]}));
        }
        if let Some(blocker) = active_blocker(entry) {
            blockers.push(blocker);
        }
    }
    let remote_activity = remote_activity(&entries);
    if migration::record_digests(scope.stores())? != records {
        return Err("a registered journal changed during capture".into());
    }
    if saved::inventory(scope.saved_pairs(), &request.retained_saved_pairs)? != saved_inventory {
        return Err("registered saved artifacts changed during capture".into());
    }
    let generation = scope.runtime().generation;
    if !blockers.is_empty() {
        return Ok(
            json!({"ready":false,"checkpoint":null,"generation":generation,"revision":scope.revision(),"blockers":blockers,"remoteActivity":remote_activity}),
        );
    }
    let reads = record_reads(&scope, &scope.runtime().transport, reads, &activity_reads)?;
    let checkpoint = admission::record_evidence(
        scope.control(),
        "checkpoint",
        &json!({
            "version":1,"kind":KIND,"capturedAt":chrono::Utc::now().to_rfc3339(),
            "scopeId":scope.scope_id(),"revision":scope.revision(),"pauseId":scope.pause_id(),
            "runtime":{"generation":generation,"transport":scope.runtime().transport},
            "stores":scope.stores(),
            "inventory":guard.inventory,
            "retainedActions":request.retained_actions,
            "savedPairs":scope.saved_pairs(),"savedPairInventory":saved_inventory,
            "retainedSavedPairs":request.retained_saved_pairs,
            "chats":entries,
            // The complete passive reads these entries summarize.
            "reads":reads,
            "comparison":COMPARISON,
            "remoteActivity":remote_activity,
            // The record that established this generation. Each switch names
            // the checkpoint it used, so earlier evidence stays reachable.
            "previous":scope.runtime().evidence,
            "remoteWritersFrozen":false,
            "legacyProcessesRespectGate":false,
        }),
    )?;
    Ok(
        json!({"ready":true,"checkpoint":checkpoint,"generation":generation,"revision":scope.revision(),"chats":entries.len(),"blockers":[],"remoteActivity":remote_activity}),
    )
}

/// Move every enrolled store to `destination` if, and only if, it holds the
/// histories of a checkpoint that describes the current paused generation.
pub(super) async fn switch(control: &Path, request: &Path) -> Result<Value> {
    let request: SwitchRequest = read(request)?;
    if request.version != 1
        || request
            .purpose
            .as_ref()
            .is_some_and(|purpose| purpose.trim().is_empty())
    {
        return Err("invalid switch request".into());
    }
    request.destination.validate()?;
    let scope = Coordinated::open(control, request.expected_revision)?;
    let _saved_guards = saved::guards(scope.saved_pairs())?;
    let runtime = scope.runtime().clone();
    if runtime.generation != request.expected_generation {
        return Err("runtime generation differs".into());
    }
    if runtime.transport == request.destination {
        return Err("the destination is already the committed runtime".into());
    }
    let checkpoint = admission::read_evidence(scope.control(), &request.checkpoint, "checkpoint")?;
    // Only a checkpoint of exactly this paused state describes the current
    // source. Any resume, enrollment, join or earlier switch makes it stale.
    if checkpoint["version"] != 1
        || checkpoint["kind"] != KIND
        || checkpoint["comparison"] != COMPARISON
        || checkpoint["scopeId"] != scope.scope_id()
        || checkpoint["revision"] != scope.revision()
        || checkpoint["pauseId"] != scope.pause_id()
        || checkpoint["runtime"]
            != json!({"generation":runtime.generation,"transport":runtime.transport})
        || checkpoint["stores"] != json!(scope.stores())
        || checkpoint.get("savedPairs").cloned().unwrap_or(json!([])) != json!(scope.saved_pairs())
    {
        return Err(
            "the checkpoint does not describe the current paused generation; capture a fresh checkpoint"
                .into(),
        );
    }
    let stale =
        || String::from("registered work changed after the checkpoint; capture a fresh checkpoint");
    let retained: Vec<Value> = serde_json::from_value(checkpoint["retainedActions"].clone())
        .map_err(|_| "invalid checkpoint")?;
    let retained_saved: Vec<saved::Retained> = serde_json::from_value(
        checkpoint
            .get("retainedSavedPairs")
            .cloned()
            .unwrap_or(json!([])),
    )
    .map_err(|_| "invalid saved-pair checkpoint retention")?;
    let saved_inventory = saved::inventory(scope.saved_pairs(), &retained_saved)?;
    if saved_inventory
        != checkpoint
            .get("savedPairInventory")
            .cloned()
            .unwrap_or(json!([]))
    {
        return Err(stale());
    }
    let guard = migration_guard(scope.stores(), &retained)?;
    if !guard.blockers.is_empty() || guard.inventory != checkpoint["inventory"] {
        return Err(stale());
    }
    let records = migration::record_digests(scope.stores())?;
    let chats = population(&guard.members, scope.saved_pairs())?;
    let expected = checkpoint["chats"].as_array().ok_or("invalid checkpoint")?;
    if expected.len() != chats.len()
        || expected
            .iter()
            .zip(&chats)
            .any(|(saved, chat)| saved["session"] != chat.session || saved["chat"] != chat.chat)
    {
        return Err(stale());
    }
    let (mut checks, mut reads) = (Vec::new(), Vec::new());
    let mut activity_reads =
        json!({"basis":"initialize-session-cache","snapshots":[],"queue":"unreported"});
    match chats.first() {
        Some(first) => {
            let sessions = chats
                .iter()
                .map(|chat| chat.session.as_str())
                .collect::<Vec<_>>();
            let (mut observer, snapshots) =
                Ahp::observer_sessions(&first.route, request.destination.clone(), &sessions)
                    .await
                    .map_err(|_| "the destination runtime is unavailable")?;
            (checks, reads) = read_chats(&mut observer, &chats, &snapshots).await;
            activity_reads = snapshots.evidence();
            for (saved, check) in expected.iter().zip(&mut checks) {
                // Equal digests from the host's own comparison, and nothing
                // weaker: no turn count, text or ordering stands in for it.
                let same = check["recoveryIdentity"]["digest"].is_string()
                    && check["recoveryIdentity"] == saved["recoveryIdentity"];
                check["matchesCheckpoint"] = json!(same);
                if !same || active_blocker(check).is_some() {
                    check["ready"] = json!(false);
                }
            }
        }
        // No chat can vouch for an empty population's destination. It must at
        // least be the exact instance named, reachable and authenticated.
        None => drop(
            Ahp::socket(&request.destination)
                .await
                .map_err(|_| "the destination runtime is unavailable")?,
        ),
    }
    if migration::record_digests(scope.stores())? != records {
        return Err("a registered journal changed during verification".into());
    }
    if saved::inventory(scope.saved_pairs(), &retained_saved)? != saved_inventory {
        return Err("registered saved artifacts changed during verification".into());
    }
    if checks.iter().any(|check| check["ready"] != true) {
        // Nothing was published: every store still resolves the old generation.
        return Ok(
            json!({"committed":false,"generation":runtime.generation,"revision":scope.revision(),"checks":checks}),
        );
    }
    let reads = record_reads(&scope, &request.destination, reads, &activity_reads)?;
    let evidence = admission::record_evidence(
        scope.control(),
        "switch",
        &json!({
            "version":1,"kind":"shared-runtime-switch","committedAt":chrono::Utc::now().to_rfc3339(),
            "purpose":request.purpose,"scopeId":scope.scope_id(),"fromRevision":scope.revision(),
            "from":{"generation":runtime.generation,"transport":runtime.transport},
            "to":{"generation":runtime.generation + 1,"transport":request.destination},
            "checkpoint":request.checkpoint,
            "previous":runtime.evidence,
            "checks":checks,
            // The complete passive reads of the destination.
            "reads":reads,
            "inventory":guard.inventory,
            "savedPairs":scope.saved_pairs(),"savedPairInventory":saved_inventory,
            "comparison":COMPARISON,
            "remoteActivity":remote_activity(&checks),
            "historyTransfer":"not-performed-by-native",
            "remoteWritersFrozen":false,
            "legacyProcessesRespectGate":false,
        }),
    )?;
    let mut committed = scope.commit(request.destination, evidence)?;
    committed["committed"] = json!(true);
    committed["checks"] = json!(checks);
    Ok(committed)
}
