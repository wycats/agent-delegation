//! Read a pinned journal and literal saved-chat reply without locks or writes.
use super::{evidence, types::*};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pinned {
    path: PathBuf,
    sha256: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    version: u32,
    action: ActionRef,
    record_sha256: String,
    reply: Pinned,
}

pub(super) fn saved(root: &Path, request: &Path) -> Result<Value> {
    let request_bytes = fs::read(request).map_err(|_| "saved validation request unavailable")?;
    let req: Request =
        serde_json::from_slice(&request_bytes).map_err(|_| "invalid saved validation request")?;
    let reference = &req.action;
    if req.version != 1
        || reference.version != 1
        || !matches!(reference.kind.as_str(), "start" | "continue")
        || reference.key.is_empty()
        || reference.operation.len() != 64
        || !reference.operation.bytes().all(|b| b.is_ascii_hexdigit())
        || !root.is_absolute()
        || !req.reply.path.is_absolute()
    {
        return Err("invalid saved validation identity or paths".into());
    }
    let journal_path = root.join(&reference.operation).join("record.json");
    let journal = fs::read(&journal_path).map_err(|_| "saved validation journal unavailable")?;
    if hash(&journal) != req.record_sha256 {
        return Err("saved validation journal digest differs".into());
    }
    let record: Record = serde_json::from_slice(&journal).map_err(|_| "invalid action journal")?;
    record.validate(&record.original)?;
    if record.original.id()? != reference.operation || !record.keys.contains(&reference.key) {
        return Err("saved validation reference differs from journal".into());
    }
    let action = record
        .actions
        .get(&reference.key)
        .ok_or("saved validation requires a recorded dispatch action")?;
    if record.reference(&reference.key) != *reference {
        return Err("saved validation action kind differs from journal".into());
    }
    let reply = fs::read(&req.reply.path).map_err(|_| "saved validation reply unavailable")?;
    if hash(&reply) != req.reply.sha256 {
        return Err("saved validation reply digest differs".into());
    }
    let saved: Value =
        serde_json::from_slice(&reply).map_err(|_| "invalid saved validation reply")?;
    let mut result = evidence::validate_literal(action, &saved)?;
    result["action"] = serde_json::to_value(reference).unwrap();
    result["inputs"] = json!({"request":{"path":request,"sha256":hash(&request_bytes)},
        "journal":{"path":journal_path,"sha256":req.record_sha256},
        "reply":{"path":req.reply.path,"sha256":req.reply.sha256}});
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::types::{Reference, Request as ActionRequest};
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        request: PathBuf,
        journal: PathBuf,
        reply: PathBuf,
    }
    impl Fixture {
        fn new(retained: bool) -> Self {
            let temp = tempfile::TempDir::new().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            let root = base.join("store");
            let original = Original {
                reference: Reference {
                    run_id: "run".into(),
                    step_id: "step".into(),
                },
                submission_id: "submission".into(),
                call_id: "call".into(),
                recorded_input: json!({"target":"review","prompt":"private fixture prompt"}),
            };
            let action_request = ActionRequest {
                kind: "start".into(),
                predecessor: None,
                target: "review".into(),
                prompt: "private fixture prompt".into(),
            };
            let route = json!({"cli":base.join("code"),"profile":base,"instanceId":"saved","workspace":base,"provider":"copilotcli","model":{"id":"test/model","thinkingLevel":"high"}});
            let terminal = json!({"id":"accepted","state":"complete","message":{"text":"private fixture prompt","model":{"id":"test/model","config":{"thinkingLevel":"high"}}},"responseParts":[{"kind":"markdown","content":"retained original"}]});
            let action = ActionRecord {
                request_digest: action_request.digest().unwrap(),
                request: action_request,
                route_digest: digest(&route).unwrap(),
                route,
                owner: "original-owner".into(),
                session: "ahp-session:/session".into(),
                turn_id: "accepted".into(),
                client_id: "client".into(),
                client_seq: 1,
                progress: Stage::Accepted {
                    chat: "ahp-chat:/chat".into(),
                },
                terminal: retained.then(|| terminal.clone()),
                delivery: None,
            };
            let record = Record {
                version: 1,
                input_digest: original.input_digest().unwrap(),
                original: original.clone(),
                keys: BTreeSet::from(["review".into()]),
                actions: BTreeMap::from([("review".into(), action)]),
                rejections: Default::default(),
            };
            let operation = original.id().unwrap();
            let directory = root.join(&operation);
            fs::create_dir_all(&directory).unwrap();
            let journal = directory.join("record.json");
            fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();
            let reply = base.join("reply.json");
            let literal = json!({"session":"ahp-session:/session","chat":"ahp-chat:/chat","provider":"copilotcli","identity":"saved-identity","workspace":{"kind":"folder","workingDirectories":[url::Url::from_directory_path(&base).unwrap().as_str()]},"recoveryIdentity":{"version":1,"digest":"a".repeat(64)},"turns":[terminal.clone()],"acceptedTurn":{"version":1,"acceptedTurnId":"accepted","status":"match","replayTurnId":"accepted","provenance":{"kind":"direct"},"terminalEvidence":{"kind":"recorded-accepted-terminal","digest":"b".repeat(64),"turn":terminal}}});
            fs::write(&reply, serde_json::to_vec(&literal).unwrap()).unwrap();
            let request = base.join("request.json");
            let f = Self {
                _temp: temp,
                root,
                request,
                journal,
                reply,
            };
            f.pin();
            f
        }
        fn pin(&self) {
            fs::write(&self.request,json!({"version":1,"action":{"version":1,"operation":self.journal.parent().unwrap().file_name().unwrap().to_str().unwrap(),"key":"review","kind":"start"},"recordSha256":hash(&fs::read(&self.journal).unwrap()),"reply":{"path":self.reply,"sha256":hash(&fs::read(&self.reply).unwrap())}}).to_string()).unwrap();
        }
        fn alter(&self, edit: impl FnOnce(&mut Value)) {
            let mut value: Value = serde_json::from_slice(&fs::read(&self.reply).unwrap()).unwrap();
            edit(&mut value);
            fs::write(&self.reply, value.to_string()).unwrap();
            self.pin();
        }
        fn unchanged_after(&self, invoke: impl FnOnce() -> Result<Value>) -> Result<Value> {
            let before = [&self.journal, &self.reply, &self.request].map(|p| fs::read(p).unwrap());
            let result = invoke();
            assert_eq!(
                [&self.journal, &self.reply, &self.request].map(|p| fs::read(p).unwrap()),
                before
            );
            assert_eq!(
                fs::read_dir(self.journal.parent().unwrap())
                    .unwrap()
                    .count(),
                1,
                "validator must not create a lock or sidecar"
            );
            result
        }
    }
    #[test]
    fn literal_validation_reuses_exact_scope_and_terminal_rules_without_writes() {
        let f = Fixture::new(true);
        let value = f.unchanged_after(|| saved(&f.root, &f.request)).unwrap();
        assert_eq!(value["acceptedTurnStatus"], "match");
        assert_eq!(value["terminalConflict"], false);
        assert_eq!(value["terminalComparison"], "exact");
        assert_eq!(value["rawSnapshotsDiffer"], false);
        assert_eq!(
            value["inputs"]["journal"]["sha256"],
            hash(&fs::read(&f.journal).unwrap())
        );
        assert!(!value.to_string().contains("private fixture prompt"));
        assert!(!value.to_string().contains("retained original"));
    }
    #[test]
    fn wrong_scope_unsupported_identity_and_digest_drift_refuse_without_writes() {
        let f = Fixture::new(false);
        f.alter(|v| v["session"] = json!("ahp-session:/other"));
        assert!(f.unchanged_after(|| saved(&f.root, &f.request)).is_err());
        let f = Fixture::new(false);
        f.alter(|v| v["recoveryIdentity"]["version"] = json!(2));
        assert!(
            f.unchanged_after(|| saved(&f.root, &f.request))
                .unwrap_err()
                .contains("unsupported")
        );
        let f = Fixture::new(false);
        fs::write(&f.reply, b"changed after pinning").unwrap();
        assert!(
            f.unchanged_after(|| saved(&f.root, &f.request))
                .unwrap_err()
                .contains("digest differs")
        );
    }
    #[test]
    fn unconfirmed_replay_does_not_become_a_result_and_conflict_keeps_original() {
        let f = Fixture::new(false);
        f.alter(|v| v["acceptedTurn"]["terminalEvidence"] = json!({"kind":"unconfirmed"}));
        let value = f.unchanged_after(|| saved(&f.root, &f.request)).unwrap();
        assert_eq!(value["hostRecordedTerminal"], false);
        assert_eq!(value["nativeTerminalRetained"], false);
        assert_eq!(value["terminalComparison"], "not-compared");
        assert_eq!(value["rawSnapshotsDiffer"], Value::Null);
        let f = Fixture::new(true);
        f.alter(|v| {
            v["acceptedTurn"]["terminalEvidence"]["turn"]["responseParts"][0]["content"] =
                json!("conflicting host value")
        });
        let value = f.unchanged_after(|| saved(&f.root, &f.request)).unwrap();
        assert_eq!(value["terminalConflict"], true);
        assert_eq!(value["terminalComparison"], "conflict");
        assert_eq!(value["rawSnapshotsDiffer"], true);
        assert_eq!(value["terminalSynthesized"], false);
    }

    #[test]
    fn supported_model_projection_is_visible_without_replacing_the_retained_result() {
        let f = Fixture::new(true);
        f.alter(|v| {
            v["acceptedTurn"]["terminalEvidence"]["turn"]["message"]["model"]["config"] =
                json!({"reasoningEffort":"high"});
        });
        let value = f.unchanged_after(|| saved(&f.root, &f.request)).unwrap();
        assert_eq!(value["terminalComparison"], "copilot-model-projection");
        assert_eq!(value["rawSnapshotsDiffer"], true);
        assert_eq!(value["terminalConflict"], false);
        assert_eq!(value["nativeTerminalRetained"], true);
        assert_eq!(value["hostRecordedTerminal"], true);
        assert_eq!(value["terminalSynthesized"], false);
    }

    #[test]
    fn model_projection_cannot_hide_an_outcome_response_tool_or_metadata_difference() {
        for (pointer, value) in [
            ("/state", json!("cancelled")),
            ("/responseParts/0/content", json!("changed result")),
            ("/error", json!({"message":"new error"})),
            ("/toolCalls", json!([{"id":"new-tool","result":"changed"}])),
            ("/usage", json!({"outputTokens":12})),
        ] {
            let f = Fixture::new(true);
            f.alter(|v| {
                let turn = &mut v["acceptedTurn"]["terminalEvidence"]["turn"];
                turn["message"]["model"]["config"] = json!({"reasoningEffort":"high"});
                if let Some(existing) = turn.pointer_mut(pointer) {
                    *existing = value;
                } else {
                    turn[pointer.strip_prefix('/').unwrap()] = value;
                }
            });
            let value = f.unchanged_after(|| saved(&f.root, &f.request)).unwrap();
            assert_eq!(value["terminalComparison"], "conflict", "{pointer}");
            assert_eq!(value["rawSnapshotsDiffer"], true);
            assert_eq!(value["terminalConflict"], true);
        }
        for config in [
            json!({"reasoningEffort":"low"}),
            json!({"reasoningEffort":"high","thinkingLevel":"low"}),
            json!({"reasoningEffort":"high","contextSize":200000}),
        ] {
            let f = Fixture::new(true);
            f.alter(|v| {
                v["acceptedTurn"]["terminalEvidence"]["turn"]["message"]["model"]["config"] =
                    config;
            });
            assert!(f.unchanged_after(|| saved(&f.root, &f.request)).is_err());
        }
    }
}
