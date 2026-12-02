//! Separately versioned evidence that an accepted turn is one particular turn
//! of a saved chat.
//!
//! The journal records the turn ID this client sent. A host replaying a saved
//! chat can return that turn under a different public ID. Only the host knows
//! the relation, and it reports it through a capability-gated accepted-turn
//! lookup on `vscode/readSavedChat`. This module validates that answer for
//! exactly one action and keeps it beside the journal, never in it. The
//! returned turn keeps its own ID and every field; the accepted ID stays what
//! was captured.
//!
//! A match is identity. It shows the host accepted this turn, so it can settle
//! uncertain acceptance. It does not show the turn finished: a passive replay
//! can present an interrupted turn as cancelled, failed or complete. Retaining
//! a terminal result from a mapping therefore needs the host's own terminal
//! evidence, which is not yet a qualified part of this contract. Until it is,
//! a mapping never produces a result, and the direct terminal turn retained by
//! the original observation remains the only one.
use super::{
    backend::Ahp,
    binding::Resolved,
    commit_mapped_acceptance,
    store::{self, Store},
    types::*,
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
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| String::from("accepted-turn evidence needs nonempty strings"))
}

/// The object has every required field and nothing outside the two lists.
fn closed(value: &Value, required: &[&str], optional: &[&str]) -> Result<()> {
    let object = value
        .as_object()
        .ok_or("accepted-turn evidence must be an object")?;
    if required.iter().any(|key| !object.contains_key(*key))
        || object
            .keys()
            .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err("accepted-turn evidence has missing or unsupported fields".into());
    }
    Ok(())
}

/// Provenance for an action recorded on its own session's root chat. `direct`
/// says whether the returned turn carries the accepted ID itself.
fn provenance(value: &Value, direct: bool) -> Result<()> {
    match value["kind"].as_str() {
        Some("direct") => {
            closed(value, &["kind"], &[])?;
            if !direct {
                return Err("direct provenance requires the accepted ID itself".into());
            }
        }
        Some("root-event") => {
            closed(value, &["kind", "eventId"], &[])?;
            text(&value["eventId"])?;
            if direct {
                return Err("an event mapping was returned for the accepted ID itself".into());
            }
        }
        Some("child-event") => {
            closed(
                value,
                &["kind", "eventId", "parentChat", "spawnToolCallId"],
                &[],
            )?;
            for field in ["eventId", "parentChat", "spawnToolCallId"] {
                text(&value[field])?;
            }
            // A managed action is recorded on the root chat its own session
            // created. It has no recorded parent or spawn relation to check a
            // child mapping against, so a child mapping is never its scope.
            return Err(
                "a child relation was returned for an action recorded on a root chat".into(),
            );
        }
        _ => return Err("unsupported accepted-turn provenance".into()),
    }
    Ok(())
}

/// Validate the host's answer for exactly this action. Anything malformed,
/// outside the nominated session and chat, or self-contradictory is an error
/// and leaves the action as it was. Identity comes only from the host's
/// mapping; the prompt and model checks are safeguards applied afterward.
pub(super) fn resolve(action: &ActionRecord, chat: &str, saved: &Value) -> Result<Resolution> {
    let config = Config::from_route(action.route.clone()).map_err(str::to_owned)?;
    let provider = config
        .target
        .provider
        .as_deref()
        .ok_or("action route requires a provider")?;
    // The enclosing saved chat must be the nominated scope before anything it
    // says about a turn can mean this action.
    if saved["session"] != action.session || saved["chat"] != chat || saved["provider"] != provider
    {
        return Err("saved chat belongs to a different session, chat or provider".into());
    }
    text(&saved["identity"])?;
    if !matches!(
        saved["workspace"]["kind"].as_str(),
        Some("folder" | "managed")
    ) {
        return Err("saved chat has no workspace to compare".into());
    }
    config
        .verify_workspace(&saved["workspace"]["workingDirectories"])
        .map_err(str::to_owned)?;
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
        // Neither of these statuses carries a replay ID or provenance.
        Some("unresolved") => {
            closed(accepted, &["version", "acceptedTurnId", "status"], &[])?;
            Ok(Resolution::Unresolved)
        }
        Some("ambiguous") => {
            closed(accepted, &["version", "acceptedTurnId", "status"], &[])?;
            Ok(Resolution::Ambiguous)
        }
        Some("match") => {
            // The identity schema is closed. `terminalEvidence` is the one
            // member still being defined by the host owner: it is carried
            // verbatim with the answer and deliberately not interpreted.
            closed(
                accepted,
                &[
                    "version",
                    "acceptedTurnId",
                    "status",
                    "replayTurnId",
                    "provenance",
                ],
                &["terminalEvidence"],
            )?;
            let replay = text(&accepted["replayTurnId"])?;
            let direct = replay == action.turn_id;
            provenance(&accepted["provenance"], direct)?;
            let mut matching = turns.iter().filter(|turn| turn["id"] == replay);
            let (Some(turn), None) = (matching.next(), matching.next()) else {
                return Err("a match must identify exactly one returned turn".into());
            };
            let prompt = action.request.prompt.as_str();
            let returned = turn["message"]["text"]
                .as_str()
                .ok_or("the identified saved turn has no message text")?;
            // A replayed message can lose the submitted file's final newline.
            if returned != prompt && !(!direct && format!("{returned}\n") == prompt) {
                return Err("the identified saved turn carries a different prompt".into());
            }
            if !config
                .target
                .model
                .matches_observed(&turn["message"]["model"], Some(provider))
            {
                return Err("the identified saved turn carries a different model".into());
            }
            Ok(Resolution::Match(Mapping {
                accepted_turn: accepted.clone(),
                replay_turn: turn.clone(),
                saved_chat: json!({"identity":saved["identity"],"provider":saved["provider"],"workspace":saved["workspace"]}),
            }))
        }
        _ => Err("unsupported accepted-turn status".into()),
    }
}

/// The companion record. It ties the host's relation and the unmodified
/// returned turn to one action's exact identity, and to the binding the answer
/// was read through.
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
    /// What inspection shows: the relation, not the replayed content.
    pub fn summary(&self) -> Value {
        json!({"source":"saved-chat","status":"match","replayTurnId":self.accepted_turn["replayTurnId"],"provenance":self.accepted_turn["provenance"],"terminalEvidence":"not-qualified"})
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

/// Keep a validated mapping beside the journal. The journal is not rewritten.
/// The first retained relation stands: a later read naming a different turn is
/// a conflict to review, never a replacement.
pub(super) fn retain(
    store: &Store,
    reference: &ActionRef,
    mapping: Mapping,
    resolved: &Resolved,
) -> Result<()> {
    // The journal lock orders concurrent readers that reach the same answer.
    let locked = store.lock_ref(reference)?;
    let action = locked
        .record
        .actions
        .get(&reference.key)
        .ok_or("rejected action cannot receive turn evidence")?;
    let chat = action
        .progress
        .chat()
        .ok_or("turn evidence precedes committed send intent")?;
    if let Some(existing) = load(store, reference, action)? {
        return if existing.accepted_turn["replayTurnId"] == mapping.accepted_turn["replayTurnId"]
            && existing.accepted_turn["provenance"] == mapping.accepted_turn["provenance"]
        {
            Ok(())
        } else {
            Err("a different mapping is already retained for this action".into())
        };
    }
    store::save(
        &store.evidence_path(reference),
        &MappingRecord {
            version: 1,
            kind: KIND.into(),
            action: reference.clone(),
            session: action.session.clone(),
            chat: chat.to_owned(),
            request_digest: action.request_digest.clone(),
            route_digest: action.route_digest.clone(),
            accepted_turn_id: action.turn_id.clone(),
            saved_chat: mapping.saved_chat,
            accepted_turn: mapping.accepted_turn,
            replay_turn: mapping.replay_turn,
            binding: json!({"generation":resolved.generation,"transport":resolved.transport,"evidence":resolved.evidence}),
            observed_at: chrono::Utc::now().to_rfc3339(),
        },
    )
}

/// Ask the host which saved turn the accepted ID became, and keep a validated
/// match beside the journal. This only reads: it never serves, adopts or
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
            match retain(store, reference, mapping, resolved)
                .and_then(|()| commit_mapped_acceptance(store, reference))
            {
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
