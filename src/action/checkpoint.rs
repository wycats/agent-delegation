//! A fresh, drained checkpoint of the registered population, and the single
//! compare-and-swap that moves every enrolled store to a verified endpoint.
//!
//! A checkpoint is taken from the currently committed runtime under an explicit
//! admission pause. It covers every chat the registered stores record, settled
//! or not, plus any saved receipt pairs the coordinator names. It therefore
//! includes work finished since the last checkpoint, new actions and new
//! chats, and it is bound to the exact paused revision and generation it
//! describes. A destination is compared with that checkpoint, never with an
//! earlier generation's history.
//!
//! Both sides are read through the same passive surface: the host's
//! `vscode/readSavedChat`, whose `recoveryIdentity` is the host's own complete
//! comparison of one chat. Native does not hash live turns, compare live IDs
//! with replayed ones, or normalize anything. A host that cannot produce the
//! comparison cannot be a source or a destination.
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
use crate::assignment::{
    migration::{SavedPair, drained_pair},
    profile::Config,
};
use serde::{Deserialize, Serialize};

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
    // Saved receipt pairs whose chats belong in this checkpoint.
    #[serde(default)]
    pairs: Vec<PairRequest>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairRequest {
    config: PathBuf,
    receipt: PathBuf,
    // Keeps a saved attempt with no settled outcome exactly as uncertain.
    #[serde(default)]
    retain_unresolved: bool,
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
    /// The registered actions and saved pairs that refer to this chat.
    sources: Vec<Value>,
}

/// Every chat the guarded stores record, settled or not, then the named
/// pairs, in a deterministic order. A chat reached both ways appears once.
fn population(members: &[Member], pairs: &[SavedPair]) -> Result<Vec<Chat>> {
    let mut chats: Vec<Chat> = Vec::new();
    let mut add = |session: &str,
                   chat: &str,
                   provider: Option<&str>,
                   route: &Value,
                   source: Value|
     -> Result<()> {
        match chats
            .iter_mut()
            .find(|known| known.session == session && known.chat == chat)
        {
            Some(known) => known.sources.push(source),
            None => chats.push(Chat {
                session: session.into(),
                chat: chat.into(),
                provider: provider.map(str::to_owned),
                config: Config::from_route(route.clone()).map_err(str::to_owned)?,
                route: route.clone(),
                sources: vec![source],
            }),
        }
        Ok(())
    };
    for member in members {
        let Some(action) = &member.action else {
            continue;
        };
        let Some(chat) = action.progress.chat() else {
            continue;
        };
        add(
            &action.session,
            chat,
            action.route["provider"].as_str(),
            &action.route,
            json!({"store":member.store,"action":member.reference,"turnId":action.turn_id}),
        )?;
    }
    for pair in pairs {
        add(
            &pair.session,
            &pair.chat,
            pair.provider.as_deref(),
            &pair.route,
            json!({"config":pair.config,"receipt":pair.receipt}),
        )?;
    }
    Ok(chats)
}

/// The host's complete comparison of one chat, after checking the read is of
/// the nominated chat.
async fn identity(observer: &mut Ahp, chat: &Chat) -> Result<(String, Option<usize>)> {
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
    Ok((digest, saved["turns"].as_array().map(Vec::len)))
}

/// One chat's checkpoint entry as read through `observer`, or why it could
/// not be read. An entry without the host's comparison is never ready.
async fn read_chat(observer: &mut Ahp, chat: &Chat) -> Value {
    match identity(observer, chat).await {
        Ok((digest, turns)) => {
            json!({"session":chat.session,"chat":chat.chat,"sources":chat.sources,"recoveryIdentity":{"version":1,"digest":digest},"turnCount":turns,"ready":true})
        }
        Err(diagnostic) => {
            json!({"session":chat.session,"chat":chat.chat,"sources":chat.sources,"ready":false,"diagnostic":diagnostic})
        }
    }
}

/// Hold every named pair's gate and report the ones that are not drained.
fn drained_pairs(requests: &[PairRequest], blockers: &mut Vec<Value>) -> Result<Vec<SavedPair>> {
    let mut pairs = Vec::new();
    for request in requests {
        let pair = drained_pair(&request.config, &request.receipt).map_err(str::to_owned)?;
        if pair.unresolved && !request.retain_unresolved {
            blockers.push(json!({"reason":"saved-receipt-unresolved","receipt":pair.receipt}));
        }
        pairs.push(pair);
    }
    Ok(pairs)
}

fn pair_records(requests: &[PairRequest], pairs: &[SavedPair]) -> Vec<Value> {
    requests
        .iter()
        .zip(pairs)
        .map(|(request, pair)| json!({"config":pair.config,"receipt":pair.receipt,"receiptSha256":pair.receipt_sha256,"retainUnresolved":request.retain_unresolved}))
        .collect()
}

/// Capture the current registered population and the host's comparison of
/// every chat it refers to. Nothing is written unless the population is
/// drained: no live owner, no unreviewed unresolved action, no saved operator,
/// and a complete comparison for every chat.
pub(super) async fn capture(control: &Path, request: &Path) -> Result<Value> {
    let mut request: CheckpointRequest = read(request)?;
    if request.version != 1 {
        return Err("invalid checkpoint request".into());
    }
    let scope = Coordinated::open(control, request.expected_revision)?;
    migration::canonical_retained(&mut request.retained_actions)?;
    let guard = migration_guard(scope.stores(), &request.retained_actions)?;
    let records = migration::record_digests(scope.stores())?;
    let mut blockers = guard.blockers.clone();
    let pairs = drained_pairs(&request.pairs, &mut blockers)?;
    let chats = population(&guard.members, &pairs)?;
    let mut entries = Vec::new();
    if let Some(first) = chats.first() {
        // The committed generation, and nothing discovered in its place.
        let mut observer = Ahp::observer(&first.route, scope.runtime().transport.clone())
            .await
            .map_err(|_| "the committed runtime is unavailable; no other instance was tried")?;
        for chat in &chats {
            entries.push(read_chat(&mut observer, chat).await);
        }
    }
    for entry in &entries {
        if entry["ready"] != true {
            blockers.push(json!({"reason":"chat-comparison-unavailable","session":entry["session"],"chat":entry["chat"],"diagnostic":entry["diagnostic"]}));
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
            "pairs":pair_records(&request.pairs, &pairs),
            "chats":entries,
            "comparison":COMPARISON,
            // The record that established this generation. Each switch names
            // the checkpoint it used, so earlier evidence stays reachable.
            "previous":scope.runtime().evidence,
            "remoteWritersFrozen":false,
            "legacyProcessesRespectGate":false,
        }),
    )?;
    Ok(
        json!({"ready":true,"checkpoint":checkpoint,"generation":generation,"revision":scope.revision(),"chats":entries.len(),"blockers":[]}),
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
    let guard = migration_guard(scope.stores(), &retained)?;
    if !guard.blockers.is_empty() || guard.inventory != checkpoint["inventory"] {
        return Err(stale());
    }
    let records = migration::record_digests(scope.stores())?;
    let requests: Vec<PairRequest> =
        serde_json::from_value(json!(checkpoint["pairs"].as_array().into_iter().flatten().map(|pair| json!({"config":pair["config"],"receipt":pair["receipt"],"retainUnresolved":pair["retainUnresolved"]})).collect::<Vec<_>>()))
            .map_err(|_| "invalid checkpoint")?;
    let mut blockers = Vec::new();
    let pairs = drained_pairs(&requests, &mut blockers)?;
    if !blockers.is_empty() || json!(pair_records(&requests, &pairs)) != checkpoint["pairs"] {
        return Err(stale());
    }
    let chats = population(&guard.members, &pairs)?;
    let expected = checkpoint["chats"].as_array().ok_or("invalid checkpoint")?;
    if expected.len() != chats.len() {
        return Err(stale());
    }
    let mut checks = Vec::new();
    match chats.first() {
        Some(first) => {
            let mut observer = Ahp::observer(&first.route, request.destination.clone())
                .await
                .map_err(|_| "the destination runtime is unavailable")?;
            for (saved, chat) in expected.iter().zip(&chats) {
                if saved["session"] != chat.session || saved["chat"] != chat.chat {
                    return Err(stale());
                }
                let mut check = read_chat(&mut observer, chat).await;
                // Equal digests from the host's own comparison, and nothing
                // weaker: no turn count, text or ordering stands in for it.
                let same = check["recoveryIdentity"]["digest"].is_string()
                    && check["recoveryIdentity"] == saved["recoveryIdentity"];
                check["matchesCheckpoint"] = json!(same);
                if !same {
                    check["ready"] = json!(false);
                }
                checks.push(check);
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
            "comparison":COMPARISON,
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
