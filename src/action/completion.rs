//! Response-ending evidence beside the original terminal turn. This is not
//! acceptance of an assignment's work, a health signal, or authority to retry.
use serde_json::{Value, json};

const INTERRUPTED_NOTE: &str =
    "\n\n_Response interrupted: the model stopped before finishing. Try again._";

pub(super) fn describe(turn: Option<&Value>) -> Value {
    let Some(turn) = turn else {
        return unknown();
    };
    let Some(state @ ("complete" | "error" | "cancelled")) = turn["state"].as_str() else {
        return unknown();
    };
    // Older BYOK bridges deliberately close a failed, already-streaming
    // response as complete to prevent automatic replay. They append this
    // exact diagnostic; no structured error survives in the terminal turn.
    // Label its text-derived basis rather than claiming provider provenance.
    // Never scan prompts, tools, nested values, or an earlier response part.
    if state == "complete"
        && let Some(parts) = turn["responseParts"].as_array()
        && let Some(part) = parts.last()
        && part["kind"] == "markdown"
        && part["content"]
            .as_str()
            .is_some_and(|text| text.ends_with(INTERRUPTED_NOTE))
    {
        return json!({"status":"interrupted","evidence":{
            "source":"legacy-bridge-diagnostic",
            "code":"byok-stream-interrupted",
            "partIndex":parts.len()-1,
        }});
    }
    json!({"status":state,"evidence":{"source":"host-state","state":state}})
}

fn unknown() -> Value {
    json!({"status":"unknown","evidence":{"source":"unavailable"}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_and_adapter_share_the_legacy_completion_contract() {
        let corpus: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/completion-v1.json")).unwrap();
        for case in corpus["cases"].as_array().unwrap() {
            let before = serde_json::to_vec(&case["turn"]).unwrap();
            assert_eq!(
                describe(Some(&case["turn"])),
                case["expected"]["completion"],
                "{}",
                case["name"]
            );
            assert_eq!(serde_json::to_vec(&case["turn"]).unwrap(), before);
        }
        assert_eq!(describe(None), unknown());
    }
}
