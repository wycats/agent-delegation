//! A fresh, drained checkpoint of the registered population, and the single
//! compare-and-swap that moves every enrolled store to a verified endpoint.
//!
//! A checkpoint is taken from the currently committed runtime under an explicit
//! admission pause. It therefore includes work finished since the last one,
//! new actions and new chats, and it is bound to the exact paused revision and
//! generation it describes. A destination is compared with that checkpoint,
//! never with an earlier generation's history.
//!
//! Rollback is not a separate path. It is the same switch pointed at a former
//! endpoint, so it also needs a fresh checkpoint of the current source and a
//! destination whose histories equal it. An old instance being reachable is
//! not evidence that it holds the latest history.
//!
//! Native only verifies that histories are equal. Moving history between hosts
//! belongs to the host owner and is never attempted here.
use super::{
    admission::{self, Coordinated, Evidence},
    binding::Transport,
    migration::{self, Member},
    *,
};
use serde::{Deserialize, Serialize};

const KIND: &str = "shared-runtime-checkpoint";
const HISTORY_ALGORITHM: &str = "sha256-full-turns-json-v1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CheckpointRequest {
    version: u32,
    expected_revision: u64,
    // Exact reviewed uncertainties, in the migration guard's own form.
    #[serde(default)]
    retained_actions: Vec<Value>,
    #[serde(default)]
    omitted_chats: Vec<OmittedChat>,
    #[serde(default)]
    acknowledge_unknown_queue: bool,
}
/// A chat left out of history capture. Allowed only when every action that
/// refers to it is settled, so its result no longer depends on the chat.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OmittedChat {
    session: String,
    chat: String,
    reason: String,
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

/// One saved chat the registered population refers to.
struct Chat<'a> {
    session: &'a str,
    chat: &'a str,
    /// An action on this chat, supplying the workspace and provider the chat
    /// must still have when it is read.
    witness: &'a ActionRecord,
    actions: Vec<Value>,
    /// Every action on this chat has a retained result or a closing refusal.
    settled: bool,
}

/// The chats of the guarded population, in the guard's deterministic order.
fn chats(members: &[Member]) -> Vec<Chat<'_>> {
    let mut chats: Vec<Chat<'_>> = Vec::new();
    for member in members {
        let Some(action) = &member.action else {
            continue;
        };
        let Some(chat) = action.progress.chat() else {
            continue;
        };
        let entry = json!({"store":member.store,"action":member.reference,"turnId":action.turn_id});
        match chats
            .iter_mut()
            .find(|known| known.session == action.session && known.chat == chat)
        {
            Some(known) => {
                known.actions.push(entry);
                known.settled &= member.terminal;
            }
            None => chats.push(Chat {
                session: &action.session,
                chat,
                witness: action,
                actions: vec![entry],
                settled: member.terminal,
            }),
        }
    }
    chats
}

/// One chat's exact saved history through `observer`, or why it could not be
/// read. `ready` means idle with no queued work; an unreported queue counts
/// only when that uncertainty was explicitly acknowledged.
async fn read_history(
    observer: &mut Ahp,
    chat: &Chat<'_>,
    acknowledge_unknown_queue: bool,
) -> Value {
    let read = match observer.history(chat.witness, chat.chat).await {
        Ok(state) => crate::assignment::migration::saved_history(&state).map_err(str::to_owned),
        Err(error) => Err(error),
    };
    match read {
        Ok(history) => {
            json!({"session":chat.session,"chat":chat.chat,"actions":chat.actions,"active":history.active,"queuedMessages":history.queued,"historySha256":history.sha256,"historyFieldsSha256":history.fields,"historyTurnCount":history.turns,"ready":!history.active && history.queued.is_none_or(|queued| queued == 0) && (history.queued.is_some() || acknowledge_unknown_queue)})
        }
        Err(diagnostic) => {
            json!({"session":chat.session,"chat":chat.chat,"actions":chat.actions,"ready":false,"diagnostic":diagnostic})
        }
    }
}

/// The names of history fields whose digests differ between two reads.
fn difference_fields(a: &Value, b: &Value) -> Vec<String> {
    let keys: BTreeSet<&String> = a
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys())
        .chain(b.as_object().into_iter().flat_map(|fields| fields.keys()))
        .collect();
    keys.into_iter()
        .filter(|key| a[key.as_str()] != b[key.as_str()])
        .cloned()
        .collect()
}

/// Capture the current registered population and the saved histories it
/// refers to. Nothing is written unless the population is drained: no live
/// owner, no unreviewed unresolved action, and no active or queued chat.
pub(super) async fn capture(control: &Path, request: &Path) -> Result<Value> {
    let mut request: CheckpointRequest = read(request)?;
    if request.version != 1 {
        return Err("invalid checkpoint request".into());
    }
    let scope = Coordinated::open(control, request.expected_revision)?;
    migration::canonical_retained(&mut request.retained_actions)?;
    let guard = migration_guard(scope.stores(), &request.retained_actions)?;
    let records = migration::record_digests(scope.stores())?;
    let population = chats(&guard.members);
    for omitted in &request.omitted_chats {
        if omitted.reason.trim().is_empty()
            || !population.iter().any(|known| {
                known.session == omitted.session && known.chat == omitted.chat && known.settled
            })
        {
            return Err(
                "an omitted chat must be recorded, fully settled, and carry a reason".into(),
            );
        }
    }
    let included: Vec<&Chat<'_>> = population
        .iter()
        .filter(|known| {
            !request
                .omitted_chats
                .iter()
                .any(|omitted| known.session == omitted.session && known.chat == omitted.chat)
        })
        .collect();
    let mut histories = Vec::new();
    if let Some(first) = included.first() {
        // The committed generation, and nothing discovered in its place.
        let mut observer = Ahp::connect(
            first.witness,
            Role::Observer,
            scope.runtime().transport.clone(),
        )
        .await
        .map_err(|_| "the committed runtime is unavailable; no other instance was tried")?;
        for chat in &included {
            histories
                .push(read_history(&mut observer, chat, request.acknowledge_unknown_queue).await);
        }
    }
    let mut blockers = guard.blockers.clone();
    for history in &histories {
        if history["ready"] != true {
            blockers.push(json!({"reason":"chat-not-drained","session":history["session"],"chat":history["chat"],"active":history["active"],"queuedMessages":history["queuedMessages"],"diagnostic":history["diagnostic"]}));
        }
    }
    if migration::record_digests(scope.stores())? != records {
        return Err("a registered journal changed during capture".into());
    }
    let generation = scope.runtime().generation;
    if !blockers.is_empty() {
        return Ok(
            json!({"ready":false,"checkpoint":null,"generation":generation,"revision":scope.revision(),"blockers":blockers}),
        );
    }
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
            "omittedChats":request.omitted_chats,
            "acknowledgeUnknownQueue":request.acknowledge_unknown_queue,
            "chats":histories,
            "historyAlgorithm":HISTORY_ALGORITHM,
            // The record that established this generation. Each switch names
            // the checkpoint it used, so earlier evidence stays reachable.
            "previous":scope.runtime().evidence,
            "remoteWritersFrozen":false,
            "legacyProcessesRespectGate":false,
        }),
    )?;
    Ok(
        json!({"ready":true,"checkpoint":checkpoint,"generation":generation,"revision":scope.revision(),"chats":histories.len(),"blockers":[]}),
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
    let runtime = scope.runtime().clone();
    if runtime.generation != request.expected_generation {
        return Err("runtime generation differs".into());
    }
    if runtime.transport == request.destination {
        return Err("the destination is already the committed runtime".into());
    }
    let checkpoint = admission::read_evidence(scope.control(), &request.checkpoint, "checkpoint")?;
    // Only a checkpoint of exactly this paused state describes the current
    // source. Any resume, enrollment or earlier switch makes it stale.
    if checkpoint["version"] != 1
        || checkpoint["kind"] != KIND
        || checkpoint["historyAlgorithm"] != HISTORY_ALGORITHM
        || checkpoint["scopeId"] != scope.scope_id()
        || checkpoint["revision"] != scope.revision()
        || checkpoint["pauseId"] != scope.pause_id()
        || checkpoint["runtime"]
            != json!({"generation":runtime.generation,"transport":runtime.transport})
        || checkpoint["stores"] != json!(scope.stores())
    {
        return Err(
            "the checkpoint does not describe the current paused generation; capture a fresh checkpoint"
                .into(),
        );
    }
    let retained: Vec<Value> = serde_json::from_value(checkpoint["retainedActions"].clone())
        .map_err(|_| "invalid checkpoint")?;
    let guard = migration_guard(scope.stores(), &retained)?;
    if !guard.blockers.is_empty() || guard.inventory != checkpoint["inventory"] {
        return Err(
            "registered work changed after the checkpoint; capture a fresh checkpoint".into(),
        );
    }
    let records = migration::record_digests(scope.stores())?;
    let population = chats(&guard.members);
    let expected = checkpoint["chats"].as_array().ok_or("invalid checkpoint")?;
    let acknowledge = checkpoint["acknowledgeUnknownQueue"] == true;
    let mut observer = None;
    let mut checks = Vec::new();
    for saved in expected {
        let Some(chat) = population
            .iter()
            .find(|known| saved["session"] == known.session && saved["chat"] == known.chat)
        else {
            return Err(
                "the checkpoint names a chat the registered stores no longer record".into(),
            );
        };
        if observer.is_none() {
            observer = Some(
                Ahp::connect(chat.witness, Role::Observer, request.destination.clone())
                    .await
                    .map_err(|_| "the destination runtime is unavailable")?,
            );
        }
        let Some(reader) = observer.as_mut() else {
            return Err("the destination runtime is unavailable".into());
        };
        let mut check = read_history(reader, chat, acknowledge).await;
        let same = check["historySha256"].is_string()
            && check["historySha256"] == saved["historySha256"]
            && check["historyTurnCount"] == saved["historyTurnCount"];
        check["historyMatchesCheckpoint"] = json!(same);
        check["historyDifferenceFields"] = json!(difference_fields(
            &saved["historyFieldsSha256"],
            &check["historyFieldsSha256"]
        ));
        if !same {
            check["ready"] = json!(false);
        }
        checks.push(check);
    }
    if expected.is_empty() {
        // No chat can vouch for an empty population's destination. It must at
        // least be the exact instance named, reachable and authenticated.
        drop(
            Ahp::socket(&request.destination)
                .await
                .map_err(|_| "the destination runtime is unavailable")?,
        );
    }
    if migration::record_digests(scope.stores())? != records {
        return Err("a registered journal changed during verification".into());
    }
    if checks.iter().any(|check| check["ready"] != true) {
        // Nothing was published: every store still resolves the old generation.
        return Ok(
            json!({"committed":false,"generation":runtime.generation,"revision":scope.revision(),"checks":checks}),
        );
    }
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
            "inventory":guard.inventory,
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
