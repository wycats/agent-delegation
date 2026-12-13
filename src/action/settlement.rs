//! A host can settle a local turn without confirming remote cancellation.
//! This is a projection of exact terminal evidence, never a health signal.
use serde_json::Value;

const NAMESPACE: &str = "vscode.copilot.localSettlement";

pub(super) fn local_settlement(turn: &Value) -> Option<Value> {
    if turn["state"] != "error" {
        return None;
    }
    let mut agreed: Option<&Value> = None;
    for part in turn["responseParts"].as_array()? {
        if part["kind"] != "error" {
            continue;
        }
        let Some(value) = part["error"]["_meta"].get(NAMESPACE) else {
            continue;
        };
        let object = value.as_object()?;
        // The host's createErrorResponsePart(error, false) omits resumable.
        // An explicit null or other nonboolean is not that protocol default.
        if part
            .get("resumable")
            .is_some_and(|value| value.as_bool() != Some(false))
            || object.len() != 5
            || value["version"].as_u64() != Some(1)
            || value["reason"] != "configuration-failure"
            || !matches!(
                value["abortAcknowledgement"].as_str(),
                Some("received" | "timed-out" | "failed")
            )
            || value["remoteOutcome"] != "unconfirmed"
            || value["sessionReuse"] != "quarantined"
            || agreed.is_some_and(|previous| previous != value)
        {
            return None;
        }
        agreed = Some(value);
    }
    agreed.cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn evidence() -> Value {
        json!({"version":1,"reason":"configuration-failure","abortAcknowledgement":"timed-out","remoteOutcome":"unconfirmed","sessionReuse":"quarantined"})
    }
    fn turn(value: Value) -> Value {
        json!({"state":"error","responseParts":[{"kind":"markdown","content":"partial"},{"kind":"error","resumable":false,"error":{"errorType":"original","message":"original failure","_meta":{NAMESPACE:value}}}]})
    }
    #[test]
    fn only_closed_exact_terminal_error_metadata_is_projected() {
        let value = evidence();
        assert_eq!(local_settlement(&turn(value.clone())), Some(value.clone()));
        for field in [
            "version",
            "reason",
            "abortAcknowledgement",
            "remoteOutcome",
            "sessionReuse",
        ] {
            for replacement in [Value::Null, json!(false), json!("unknown"), json!(2)] {
                let mut changed = value.clone();
                changed[field] = replacement;
                assert_eq!(local_settlement(&turn(changed)), None);
            }
        }
        let mut extra = value.clone();
        extra["unexpected"] = json!(true);
        assert_eq!(local_settlement(&turn(extra)), None);
        for state in ["complete", "cancelled", "active"] {
            let mut other = turn(value.clone());
            other["state"] = json!(state);
            assert_eq!(local_settlement(&other), None);
        }
        let mut resumable = turn(value.clone());
        resumable["responseParts"][1]["resumable"] = json!(true);
        assert_eq!(local_settlement(&resumable), None);
        let mut nested = turn(value);
        nested["responseParts"][1]["kind"] = json!("toolCall");
        assert_eq!(local_settlement(&nested), None);
        assert_eq!(
            local_settlement(&json!({"state":"error","responseParts":[]})),
            None
        );
    }
    #[test]
    fn every_recognized_occurrence_must_agree() {
        let mut same = turn(evidence());
        let part = same["responseParts"][1].clone();
        same["responseParts"].as_array_mut().unwrap().push(part);
        assert_eq!(local_settlement(&same), Some(evidence()));
        same["responseParts"][2]["error"]["_meta"][NAMESPACE]["abortAcknowledgement"] =
            json!("received");
        assert_eq!(local_settlement(&same), None);
        same["responseParts"][2]["error"]["_meta"][NAMESPACE] = Value::Null;
        assert_eq!(local_settlement(&same), None);
    }
    #[test]
    fn producer_omitted_resumable_means_false_but_null_and_other_values_do_not() {
        let mut produced = turn(evidence());
        produced["responseParts"][1]
            .as_object_mut()
            .unwrap()
            .remove("resumable");
        assert_eq!(local_settlement(&produced), Some(evidence()));
        for malformed in [
            Value::Null,
            json!(true),
            json!("false"),
            json!(0),
            json!({}),
            json!([]),
        ] {
            produced["responseParts"][1]["resumable"] = malformed;
            assert_eq!(local_settlement(&produced), None);
        }
        produced["responseParts"][1]["resumable"] = json!(false);
        assert_eq!(local_settlement(&produced), Some(evidence()));
    }
}
