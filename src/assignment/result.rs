use super::profile::{read_json, sidecar};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::{fs::File, io::BufReader, path::Path};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Archive {
    session: String,
    chat: String,
    turn_id: String,
    prompt_sha256: String,
    event_id: Option<String>,
    turn: Box<RawValue>,
}

#[derive(Deserialize)]
struct Snapshot {
    resource: String,
    turns: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct TurnId {
    id: String,
}

#[derive(Deserialize)]
struct Turn {
    id: String,
    state: String,
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SavedResult<'a> {
    session: &'a str,
    chat: &'a str,
    turn_id: &'a str,
    receipt_outcome: &'a Value,
    transcript: &'a Path,
    turn: &'a RawValue,
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T, &'static str> {
    let file = File::open(path).map_err(|_| "cannot open saved result")?;
    serde_json::from_reader(BufReader::new(file)).map_err(|_| "invalid saved result")
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

impl Snapshot {
    fn exact_turn(self, chat: &str, id: &str) -> Result<Box<RawValue>, &'static str> {
        if self.resource != chat {
            return Err("saved transcript belongs to a different chat");
        }
        let mut matched = None;
        for raw in self.turns {
            let entry: TurnId =
                serde_json::from_str(raw.get()).map_err(|_| "missing saved turn ID")?;
            if entry.id == id && matched.replace(raw).is_some() {
                return Err("duplicate turn ID in saved transcript");
            }
        }
        matched.ok_or("recorded turn absent from saved transcript")
    }
}

/// Read the recorded turn without claiming the operator or discovering an editor.
pub(crate) fn saved_result(receipt_path: &Path) -> Result<String, &'static str> {
    let receipt_path = receipt_path
        .canonicalize()
        .map_err(|_| "receipt unavailable")?;
    let receipt = read_json(&receipt_path)?;
    let string = |pointer| {
        receipt
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let session = string("/session").ok_or("missing receipt session")?;
    let chat = string("/chat").ok_or("missing receipt chat")?;
    let turn_id = string("/attempt/turnId").ok_or("missing receipt turn ID")?;
    let prompt_hash = string("/attempt/promptSha256").ok_or("missing receipt prompt hash")?;
    let archive = receipt_path
        .with_file_name("results")
        .join(format!("{}.json", digest(turn_id)));
    let (path, raw, event_id) = if archive
        .try_exists()
        .map_err(|_| "cannot inspect result archive")?
    {
        let record: Archive = read(&archive)?;
        if record.session != session
            || record.chat != chat
            || record.turn_id != turn_id
            || record.prompt_sha256 != prompt_hash
        {
            return Err("archived result belongs to a different assignment");
        }
        (archive, record.turn, record.event_id)
    } else {
        let path = sidecar(&receipt_path, ".chat.json");
        let snapshot: Snapshot = read(&path)?;
        (path, snapshot.exact_turn(chat, turn_id)?, None)
    };
    verify_terminal_turn(&raw, turn_id, prompt_hash, event_id.as_deref())?;
    // Forward the archived entry verbatim, including provider-specific numeric fields.
    serde_json::to_string(&SavedResult {
        session,
        chat,
        turn_id,
        receipt_outcome: &receipt["attempt"]["outcome"],
        transcript: &path,
        turn: &raw,
    })
    .map_err(|_| "cannot serialize saved result")
}

/// Shared exact-turn validation for historical receipts and durable actions.
pub(crate) fn verify_terminal_turn(
    raw: &RawValue,
    turn_id: &str,
    prompt_hash: &str,
    event_id: Option<&str>,
) -> Result<(), &'static str> {
    let turn: Turn = serde_json::from_str(raw.get()).map_err(|_| "invalid saved turn")?;
    let mapped = turn.id != turn_id;
    if turn.id.is_empty() || (mapped && event_id != Some(&turn.id)) {
        return Err("missing recorded turn-to-event mapping");
    }
    if !matches!(turn.state.as_str(), "complete" | "error" | "cancelled") {
        return Err("saved turn is not terminal");
    }
    // Copilot can omit the submitted file's final newline when restoring a message.
    let text = turn.message.text;
    if digest(&text) != prompt_hash && !(mapped && digest(&format!("{text}\n")) == prompt_hash) {
        return Err("saved turn prompt differs from receipt");
    }
    Ok(())
}
