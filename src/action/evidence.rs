//! What a host's passive saved-chat read can establish about recorded work.
//!
//! The journal records the turn ID this client sent. A host replaying a saved
//! chat can return that turn under a different public ID, and can present a
//! turn that was interrupted as cancelled, failed or complete. So a replayed
//! turn is neither identity nor a result by itself. The host states both
//! separately, through the capability-gated accepted-turn lookup on
//! `vscode/readSavedChat`:
//!
//! - a *match* names the one returned turn that is the accepted turn, with
//!   the durable boundary that proves it. That is identity. It settles
//!   uncertain acceptance and nothing else.
//! - *recorded terminal evidence* is the original accepted turn as the host
//!   captured it when the turn ended. It carries the accepted ID itself, so it
//!   passes the same exact-turn checks as a directly observed result and is
//!   retained in the journal's one terminal slot. Without it a match stays
//!   unconfirmed, whatever state the replay shows.
//!
//! The returned replay turn and the host's answer are kept verbatim beside
//! the journal, never in it. The same read's `recoveryIdentity` is the host's
//! complete comparison of one chat, which checkpoints use.
use super::{
    backend::Ahp,
    binding::Resolved,
    store::{self, Store},
    types::*,
    verify_evidence,
};
use crate::assignment::profile::Config;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const KIND: &str = "accepted-turn-mapping";

/// The host's answer about one accepted turn, after validation.
pub(super) enum Resolution {
    Unresolved,
    Ambiguous,
    Match(Mapping),
}

/// A validated match, holding the host's data exactly as it was returned.
pub(super) struct Mapping {
    accepted_turn: Value,
    replay_turn: Value,
    saved_chat: Value,
    /// The host-recorded original terminal turn, already verified as this
    /// action's exact turn. `None` when the host's evidence is unconfirmed.
    recorded_terminal: Option<Value>,
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| String::from("saved-chat evidence needs nonempty strings"))
}

/// The object has exactly these fields.
fn closed(value: &Value, fields: &[&str]) -> Result<()> {
    let object = value
        .as_object()
        .ok_or("saved-chat evidence must be an object")?;
    if object.len() != fields.len() || fields.iter().any(|key| !object.contains_key(*key)) {
        return Err("saved-chat evidence has missing or unsupported fields".into());
    }
    Ok(())
}

/// The enclosing saved chat is the nominated scope: the exact session and
/// chat, on the expected provider, with the captured workspace. Nothing a
/// read says about a turn or a history means anything before this holds.
pub(super) fn nominated(
    saved: &Value,
    session: &str,
    chat: &str,
    provider: Option<&str>,
    config: &Config,
) -> Result<()> {
    if saved["session"] != session
        || saved["chat"] != chat
        || provider.is_some_and(|provider| saved["provider"] != provider)
    {
        return Err("saved chat belongs to a different session, chat or provider".into());
    }
    text(&saved["provider"])?;
    text(&saved["identity"])?;
    if !matches!(
        saved["workspace"]["kind"].as_str(),
        Some("folder" | "managed")
    ) {
        return Err("saved chat has no workspace to compare".into());
    }
    config
        .verify_workspace(&saved["workspace"]["workingDirectories"])
        .map_err(str::to_owned)
}

/// The host's complete comparison of one chat's durable history, or an error
/// when the host could not produce one. It is opaque: equal digests from two
/// hosts are the comparison, and nothing in it is recomputed or normalized.
pub(super) fn recovery_identity(saved: &Value) -> Result<&str> {
    let identity = saved
        .get("recoveryIdentity")
        .ok_or("the host could not produce a complete recovery comparison for this chat")?;
    closed(identity, &["version", "digest"])?;
    if identity["version"].as_u64() != Some(1) {
        return Err("unsupported recovery comparison version".into());
    }
    let digest = text(&identity["digest"])?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("recovery comparison has no SHA-256 fingerprint".into());
    }
    Ok(digest)
}

/// Provenance for an action recorded on its own session's root chat, checked
/// against the returned turn it names. It returns whether the mapping is the
/// accepted ID itself.
fn provenance(value: &Value, replay: &str, accepted: &str) -> Result<bool> {
    match value["kind"].as_str() {
        // Direct is exact ID equality and nothing else.
        Some("direct") => {
            closed(value, &["kind"])?;
            if replay != accepted {
                return Err("direct provenance requires the accepted ID itself".into());
            }
            Ok(true)
        }
        // A root event names the persisted user event the accepted turn
        // mapped to, and this producer's returned root turn carries that
        // event's ID. The IDs may also coincide with the accepted ID; that
        // does not make the relation any less the host's.
        Some("root-event") => {
            closed(value, &["kind", "eventId"])?;
            if text(&value["eventId"])? != replay {
                return Err("root-event provenance names a different returned turn".into());
            }
            Ok(false)
        }
        Some("child-event") => {
            closed(value, &["kind", "eventId", "parentChat", "spawnToolCallId"])?;
            for field in ["eventId", "parentChat", "spawnToolCallId"] {
                text(&value[field])?;
            }
            // A managed action is recorded on the root chat its own session
            // created. It has no recorded parent or spawn relation to check a
            // child mapping against, so a child mapping is never its scope.
            Err("a child relation was returned for an action recorded on a root chat".into())
        }
        _ => Err("unsupported accepted-turn provenance".into()),
    }
}

/// The host's statement of how the accepted turn ended, if it recorded one.
/// A recorded turn is the original accepted turn: it carries the accepted ID
/// and must be this action's exact, terminal turn.
fn recorded_terminal(action: &ActionRecord, evidence: &Value) -> Result<Option<Value>> {
    match evidence["kind"].as_str() {
        Some("unconfirmed") => {
            closed(evidence, &["kind"])?;
            Ok(None)
        }
        Some("recorded-accepted-terminal") => {
            closed(evidence, &["kind", "digest", "turn"])?;
            // A SHA-256 fingerprint of the host's stored evidence. It is
            // opaque: its form is checked and it is kept, but reserializing
            // the turn is not expected to reproduce it.
            let digest = text(&evidence["digest"])?;
            if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("recorded terminal evidence has no SHA-256 fingerprint".into());
            }
            if !verify_evidence(action, &evidence["turn"])? {
                return Err("recorded terminal evidence is not a terminal turn".into());
            }
            Ok(Some(evidence["turn"].clone()))
        }
        _ => Err("unsupported terminal evidence".into()),
    }
}

/// Validate the host's answer for exactly this action. Anything malformed,
/// outside the nominated session and chat, or self-contradictory is an error
/// and leaves the action as it was. Identity comes only from the host's
/// mapping, never from text, order, timing or metadata.
pub(super) fn resolve(action: &ActionRecord, chat: &str, saved: &Value) -> Result<Resolution> {
    let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
    let provider = config
        .target
        .provider
        .as_deref()
        .ok_or("action route requires a provider")?;
    nominated(saved, &action.session, chat, Some(provider), &config)?;
    let turns = saved["turns"]
        .as_array()
        .ok_or("saved chat has no turn history")?;
    let accepted = saved
        .get("acceptedTurn")
        .ok_or("the host omitted the requested accepted-turn resolution")?;
    if accepted["version"].as_u64() != Some(1) || accepted["acceptedTurnId"] != action.turn_id {
        return Err("accepted-turn resolution answers a different query".into());
    }
    match accepted["status"].as_str() {
        // Neither of these statuses carries a replay ID, provenance or evidence.
        Some("unresolved") => {
            closed(accepted, &["version", "acceptedTurnId", "status"])?;
            Ok(Resolution::Unresolved)
        }
        Some("ambiguous") => {
            closed(accepted, &["version", "acceptedTurnId", "status"])?;
            Ok(Resolution::Ambiguous)
        }
        Some("match") => {
            closed(
                accepted,
                &[
                    "version",
                    "acceptedTurnId",
                    "status",
                    "replayTurnId",
                    "provenance",
                    "terminalEvidence",
                ],
            )?;
            let replay = text(&accepted["replayTurnId"])?;
            provenance(&accepted["provenance"], replay, &action.turn_id)?;
            let mut matching = turns.iter().filter(|turn| turn["id"] == replay);
            let (Some(turn), None) = (matching.next(), matching.next()) else {
                return Err("a match must identify exactly one returned turn".into());
            };
            // A safeguard after identity, never identity. A replayed message
            // can lose the submitted file's final newline. The model is
            // checked on the host's recorded original turn, where one exists.
            let prompt = action.request.prompt.as_str();
            let returned = turn["message"]["text"]
                .as_str()
                .ok_or("the identified saved turn has no message text")?;
            if returned != prompt && format!("{returned}\n") != prompt {
                return Err("the identified saved turn carries a different prompt".into());
            }
            Ok(Resolution::Match(Mapping {
                recorded_terminal: recorded_terminal(action, &accepted["terminalEvidence"])?,
                accepted_turn: accepted.clone(),
                replay_turn: turn.clone(),
                saved_chat: json!({"identity":saved["identity"],"provider":saved["provider"],"workspace":saved["workspace"]}),
            }))
        }
        _ => Err("unsupported accepted-turn status".into()),
    }
}

/// The same validators used by live reconciliation, without publishing any
/// mapping or changing the terminal slot. Trust in an offline decoder is the
/// external coordinator's decision; this does not attest to an old host's RPC
/// capabilities or authorize adoption.
pub(super) fn validate_literal(action: &ActionRecord, saved: &Value) -> Result<Value> {
    let chat = action
        .progress
        .chat()
        .ok_or("action has no recorded chat to validate")?;
    let identity = recovery_identity(saved)?;
    let resolution = resolve(action, chat, saved)?;
    let (status, evidence, terminal) = match &resolution {
        Resolution::Unresolved => ("unresolved", None, None),
        Resolution::Ambiguous => ("ambiguous", None, None),
        Resolution::Match(mapping) => (
            "match",
            Some(&mapping.accepted_turn["terminalEvidence"]["kind"]),
            mapping.recorded_terminal.as_ref(),
        ),
    };
    let (comparison, raw_snapshots_differ) = compare_terminals(action, terminal)?;
    Ok(
        json!({"validated":true,"session":action.session,"chat":chat,
        "acceptedTurnId":action.turn_id,"recoveryIdentity":{"version":1,"digest":identity},
        "acceptedTurnStatus":status,"terminalEvidence":evidence,
        "nativeTerminalRetained":action.terminal.is_some(),"hostRecordedTerminal":terminal.is_some(),
        "terminalComparison":comparison,"rawSnapshotsDiffer":raw_snapshots_differ,
        "terminalConflict":comparison == "conflict","writesPerformed":false,"terminalSynthesized":false}),
    )
}

/// Compare snapshots without changing either result's authority or bytes.
/// Copilot projects the model spelling for non-editor clients. Reuse the same
/// narrowly scoped matcher as exact-turn validation, then require every other
/// field to compare exactly. In particular, this adds no numeric tolerance or
/// normalization of outcomes, response parts, tools, usage, or history identity.
fn compare_terminals(
    action: &ActionRecord,
    recorded: Option<&Value>,
) -> Result<(&'static str, Option<bool>)> {
    let (Some(retained), Some(recorded)) = (&action.terminal, recorded) else {
        return Ok(("not-compared", None));
    };
    if retained == recorded {
        return Ok(("exact", Some(false)));
    }
    let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
    let provider = config.target.provider.as_deref();
    if provider == Some("copilotcli")
        && config
            .target
            .model
            .matches_observed(&retained["message"]["model"], provider)
        && config
            .target
            .model
            .matches_observed(&recorded["message"]["model"], provider)
    {
        let mut comparable = recorded.clone();
        comparable["message"]["model"] = retained["message"]["model"].clone();
        if &comparable == retained {
            return Ok(("copilot-model-projection", Some(true)));
        }
    }
    Ok(("conflict", Some(true)))
}

/// The companion record. It ties the host's answer and the unmodified
/// returned turn to one action's exact identity, and to the binding the
/// answer was read through.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct MappingRecord {
    version: u32,
    kind: String,
    action: ActionRef,
    session: String,
    chat: String,
    request_digest: String,
    route_digest: String,
    accepted_turn_id: String,
    saved_chat: Value,
    accepted_turn: Value,
    replay_turn: Value,
    binding: Value,
    observed_at: String,
}
impl MappingRecord {
    fn relation(&self) -> Value {
        json!({"replayTurnId":self.accepted_turn["replayTurnId"],"provenance":self.accepted_turn["provenance"],"terminalEvidence":self.accepted_turn["terminalEvidence"]["kind"],"replayState":self.replay_turn["state"]})
    }
    /// What inspection shows: the relation and what the host says about the
    /// turn's end. Never the replayed content.
    pub fn summary(&self) -> Value {
        let mut summary = self.relation();
        summary["source"] = json!("saved-chat");
        summary["status"] = json!("match");
        summary
    }
    /// The saved replay as an observation, with any partial output it holds.
    /// It has its own ID and is not a result.
    pub fn replay(&self) -> Value {
        let mut replay = self.relation();
        replay["turn"] = self.replay_turn.clone();
        replay
    }
    /// How a retained terminal turn relates to this evidence: present only
    /// when that turn is the one the host recorded here.
    pub fn recorded(&self, terminal: &Value) -> Option<Value> {
        let evidence = &self.accepted_turn["terminalEvidence"];
        (evidence["kind"] == "recorded-accepted-terminal" && evidence["turn"] == *terminal).then(
            || {
                let mut recorded = self.relation();
                recorded["source"] = json!("recorded-accepted-terminal");
                recorded["digest"] = evidence["digest"].clone();
                recorded
            },
        )
    }
    fn belongs_to(&self, reference: &ActionRef, action: &ActionRecord) -> bool {
        self.version == 1
            && self.kind == KIND
            && self.action == *reference
            && self.session == action.session
            && Some(self.chat.as_str()) == action.progress.chat()
            && self.request_digest == action.request_digest
            && self.route_digest == action.route_digest
            && self.accepted_turn_id == action.turn_id
            && self.accepted_turn["status"] == "match"
            && self.accepted_turn["acceptedTurnId"] == action.turn_id
            && self.replay_turn["id"].is_string()
            && self.replay_turn["id"] == self.accepted_turn["replayTurnId"]
    }
}

/// A retained mapping, only if it still belongs to exactly this action. The
/// record is validated on every use; a mismatch is an error, not an absence.
pub(super) fn load(
    store: &Store,
    reference: &ActionRef,
    action: &ActionRecord,
) -> Result<Option<MappingRecord>> {
    let path = store.evidence_path(reference);
    let bytes = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            std::fs::read(&path).map_err(|_| "mapping evidence unavailable")?
        }
        Ok(_) => return Err("mapping evidence must be a regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("mapping evidence unavailable".into()),
    };
    let record: MappingRecord =
        serde_json::from_slice(&bytes).map_err(|_| "invalid mapping evidence")?;
    if !record.belongs_to(reference, action) {
        return Err("retained mapping evidence belongs to a different action".into());
    }
    Ok(Some(record))
}

/// Keep a validated match and commit what it establishes, under one journal
/// lock. The companion record is written first, so a terminal turn retained
/// from the host's evidence always has its provenance beside it.
///
/// A match settles acceptance. A recorded terminal turn fills the journal's
/// terminal slot only when it is empty: a result retained earlier, from
/// direct observation, stays. The relation itself never changes: a later
/// answer naming a different turn is a conflict to review.
pub(super) fn retain(
    store: &Store,
    reference: &ActionRef,
    mapping: Mapping,
    resolved: &Resolved,
) -> Result<()> {
    let mut locked = store.lock_ref(reference)?;
    let action = locked
        .record
        .actions
        .get(&reference.key)
        .ok_or("rejected action cannot receive turn evidence")?
        .clone();
    let chat = match &action.progress {
        Stage::Sending { chat } | Stage::Accepted { chat } => chat.clone(),
        _ => return Err("turn evidence precedes committed send intent".into()),
    };
    if load(store, reference, &action)?.is_some_and(|existing| {
        existing.accepted_turn["replayTurnId"] != mapping.accepted_turn["replayTurnId"]
            || existing.accepted_turn["provenance"] != mapping.accepted_turn["provenance"]
    }) {
        return Err("a different mapping is already retained for this action".into());
    }
    // A passive read may have resolved before another reader retained the
    // terminal. Diagnose conflicting relations above, but never replace its
    // provenance or attach a stale mapping to a directly retained result.
    if action.terminal.is_some() {
        return Ok(());
    }
    store::save(
        &store.evidence_path(reference),
        &MappingRecord {
            version: 1,
            kind: KIND.into(),
            action: reference.clone(),
            session: action.session.clone(),
            chat: chat.clone(),
            request_digest: action.request_digest.clone(),
            route_digest: action.route_digest.clone(),
            accepted_turn_id: action.turn_id.clone(),
            saved_chat: mapping.saved_chat,
            accepted_turn: mapping.accepted_turn,
            replay_turn: mapping.replay_turn,
            binding: json!({"generation":resolved.generation,"transport":resolved.transport,"evidence":resolved.evidence}),
            observed_at: chrono::Utc::now().to_rfc3339(),
        },
    )?;
    let recorded = locked
        .record
        .actions
        .get_mut(&reference.key)
        .ok_or("rejected action cannot receive turn evidence")?;
    recorded.progress = Stage::Accepted { chat };
    if recorded.terminal.is_none() {
        recorded.terminal = mapping.recorded_terminal;
    }
    locked.save()
}

/// Ask the host which saved turn the accepted ID became and how it ended,
/// then keep a validated answer. This only reads: it never serves, adopts or
/// sends. The returned word is the provenance reconciliation reports.
pub(super) async fn lookup(
    store: &Store,
    reference: &ActionRef,
    action: &ActionRecord,
    chat: &str,
    backend: &mut Ahp,
    resolved: &Resolved,
) -> Option<&'static str> {
    let saved = match backend.saved_accepted_turn(action, chat).await {
        Ok(Some(saved)) => saved,
        // Without the capability nothing is known, and nothing is inferred.
        Ok(None) => return Some("unsupported"),
        Err(_) => return Some("unavailable"),
    };
    Some(match resolve(action, chat, &saved) {
        Ok(Resolution::Match(mapping)) => {
            let terminal = mapping.recorded_terminal.is_some();
            match retain(store, reference, mapping, resolved) {
                Ok(()) if terminal => "recorded-terminal",
                Ok(()) => "match",
                Err(_) => "unretained",
            }
        }
        Ok(Resolution::Unresolved) => "unresolved",
        Ok(Resolution::Ambiguous) => "ambiguous",
        // Malformed or off-scope producer data is not an answer.
        Err(_) => "invalid",
    })
}
