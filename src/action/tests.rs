use super::*;
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

fn original() -> Original {
    Original {
        reference: Reference {
            run_id: "run".into(),
            step_id: "review".into(),
        },
        submission_id: "submission".into(),
        call_id: "call".into(),
        recorded_input: json!({"fable":"Review Fable","neon":"Review Neon","note":null}),
    }
}
pub(super) fn setup() -> (TempDir, Store, Start) {
    let root = TempDir::new().unwrap();
    let store = Store::new(&root.path().join("store"));
    let config = root.path().join("route.json");
    let route = json!({"cli":root.path().join("code"),"profile":root.path().join("profile"),"workspace":root.path(),"instanceId":"editor","provider":"fixture","model":{"id":"fixture-model","thinkingLevel":"High"},"sessionPolicy":{"isolation":"folder","mode":"interactive","autoApprove":"default"}});
    std::fs::write(&config, route.to_string()).unwrap();
    let req = Start {
        original: original(),
        key: "fable".into(),
        kind: "start".into(),
        predecessor: None,
        target: "work-fable".into(),
        config: Some(config),
        prompt: "Review Fable".into(),
    };
    store
        .prepare(&req.original, ["fable".into(), "neon".into()].into())
        .unwrap();
    (root, store, req)
}
pub(super) fn terminal(a: &ActionRecord) -> Value {
    json!({"id":a.turn_id,"state":"complete","message":{"text":a.request.prompt,"model":{"id":"fixture-model","config":{"thinkingLevel":"High"}}},"responseParts":[{"kind":"markdown","content":"retained review"}]})
}
#[derive(Default)]
struct Remote {
    creates: usize,
    turns: usize,
    hidden: bool,
    fail_create: bool,
    fail_send: bool,
    last: Option<Value>,
}
impl AssignmentBackend for Remote {
    type Intent = ActionRecord;
    type Locator = String;
    async fn create(&mut self, a: &ActionRecord, permit: SendPermit) -> Result<String> {
        let admission = permit.check(a, "create")?;
        self.creates += 1;
        drop(admission);
        if self.fail_create {
            return Err("connection lost after session creation".into());
        }
        Ok("ahp-chat:/created".into())
    }
    async fn start(&mut self, a: &ActionRecord, _chat: &String, permit: SendPermit) -> Result<()> {
        let admission = permit.check(a, "turn")?;
        self.turns += 1;
        drop(admission);
        self.last = Some(terminal(a));
        if self.fail_send {
            return Err("connection lost after turn creation".into());
        }
        Ok(())
    }
    async fn observe(&mut self, _a: &ActionRecord, _chat: &String) -> Result<Option<Value>> {
        if self.hidden {
            Ok(None)
        } else {
            Ok(self.last.clone())
        }
    }
}

#[test]
fn identity_conflicts_in_place_and_json_has_one_supported_representation() {
    let (_root, store, mut req) = setup();
    let before = req.original.id().unwrap();
    req.original.recorded_input = json!({"note":null,"neon":"Review Neon","fable":"Review Fable"});
    assert!(recover(&store, &req.original).is_ok());
    req.original.recorded_input = json!({"neon":"Review Neon","fable":"Review Fable"});
    assert_eq!(before, req.original.id().unwrap());
    assert!(recover(&store, &req.original).is_err());
    assert_ne!(
        digest(&json!({"x":null})).unwrap(),
        digest(&json!({})).unwrap()
    );
    for value in [
        json!(1.0),
        json!(-0.0),
        json!(9_007_199_254_740_992_i64),
        json!(u64::MAX),
    ] {
        assert!(digest(&value).is_err());
    }
    for value in [
        json!(9_007_199_254_740_991_i64),
        json!(-9_007_199_254_740_991_i64),
        json!(0),
        json!([null,{"a":[true,"é"]}]),
    ] {
        assert!(digest(&value).is_ok());
    }
}

#[tokio::test]
async fn interrupted_start_recovery_validates_the_exact_request_without_changing_the_journal() {
    for state in ["not-recorded", "claimed", "accepted", "rejected"] {
        let (root, store, mut req) = setup();
        let expected = ExpectedStart {
            key: req.key.clone(),
            request: Request {
                kind: req.kind.clone(),
                predecessor: req.predecessor.clone(),
                target: req.target.clone(),
                prompt: req.prompt.clone(),
            },
        };
        if state == "rejected" {
            req.config = None;
            claim(&store, &req).unwrap();
        } else if state != "not-recorded" {
            let (_, owner) = claim(&store, &req).unwrap();
            if state == "accepted" {
                execute_owner(&store, &owner.unwrap().0, &mut Remote::default())
                    .await
                    .unwrap();
            }
        }
        let journal = root
            .path()
            .join("store")
            .join(req.original.id().unwrap())
            .join("record.json");
        let before = std::fs::read(&journal).unwrap();
        let saved = recover(&store, &req.original).unwrap();
        assert_eq!(
            recover_expected(&store, &req.original, Some(&expected)).unwrap(),
            saved
        );
        // Reading the captured request must not depend on the mutable route file.
        if let Some(config) = req.config {
            std::fs::remove_file(config).unwrap();
        }
        assert_eq!(
            recover_expected(&store, &req.original, Some(&expected)).unwrap(),
            saved
        );
        for (field, value) in [("kind", "follow-up"), ("target", ""), ("prompt", " ")] {
            let mut request = expected.request.clone();
            match field {
                "kind" => request.kind = value.into(),
                "target" => request.target = value.into(),
                _ => request.prompt = value.into(),
            }
            assert!(
                recover_expected(
                    &store,
                    &req.original,
                    Some(&ExpectedStart {
                        key: req.key.clone(),
                        request
                    })
                )
                .is_err()
            );
        }
        for field in ["target", "prompt"] {
            let mut request = expected.request.clone();
            if field == "target" {
                request.target = "another-target".into();
            } else {
                request.prompt = "different prompt".into();
            }
            let changed = recover_expected(
                &store,
                &req.original,
                Some(&ExpectedStart {
                    key: req.key.clone(),
                    request,
                }),
            );
            if state == "not-recorded" {
                assert_eq!(changed.unwrap()[&req.key]["status"], "not-recorded");
            } else {
                assert_eq!(
                    changed.unwrap_err(),
                    "action request differs at this address"
                );
            }
        }
        assert!(
            recover_expected(
                &store,
                &req.original,
                Some(&ExpectedStart {
                    key: "absent".into(),
                    request: expected.request
                })
            )
            .is_err()
        );
        assert_eq!(std::fs::read(journal).unwrap(), before);
    }
}

#[test]
fn manifest_is_authoritative_and_missing_or_corrupt_storage_fails_closed() {
    let (root, store, req) = setup();
    assert_eq!(
        recover(&store, &req.original).unwrap()["fable"]["status"],
        "not-recorded"
    );
    assert!(
        store
            .prepare(&req.original, ["fable".into()].into())
            .is_err()
    );
    let mut extra = Start {
        key: "absent".into(),
        ..req
    };
    assert!(claim(&store, &extra).is_err());
    let path = root
        .path()
        .join("store")
        .join(extra.original.id().unwrap())
        .join("record.json");
    std::fs::write(&path, "broken").unwrap();
    assert!(recover(&store, &extra.original).is_err());
    assert!(
        store
            .prepare(&extra.original, ["fable".into(), "neon".into()].into())
            .is_err()
    );
    std::fs::remove_file(path).unwrap();
    assert!(recover(&store, &extra.original).is_err());
    extra.original.reference.run_id = "other".into();
    assert!(recover(&store, &extra.original).is_err());
}

#[tokio::test]
async fn preclaim_reference_stays_observable_while_only_the_original_owner_can_dispatch() {
    let (root, store, req) = setup();
    let mut remote = Remote::default();
    let recovered = recover(&store, &req.original).unwrap();
    let reference: ActionRef = serde_json::from_value(recovered[&req.key]["action"].clone())
        .expect("an unclaimed manifest key retains its observation address");
    assert_eq!(recovered[&req.key]["status"], "not-recorded");
    let journal = root
        .path()
        .join("store")
        .join(req.original.id().unwrap())
        .join("record.json");
    let before = std::fs::read(&journal).unwrap();
    for _ in 0..3 {
        assert_eq!(
            reconcile(&store, &reference).await.unwrap(),
            recovered[&req.key]
        );
        let status = runtime::status(&store, &reference).unwrap();
        assert_eq!(status["submission"], recovered[&req.key]);
        assert_eq!(status["owner"]["state"], "not-managed");
        assert_eq!(status["observation"]["state"], "unknown");
        assert_eq!(result(&store, &reference).unwrap()["status"], "unknown");
    }
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(!store.owner_path(&reference, "json").exists());
    assert!(!store.owner_path(&reference, "lock").exists());
    assert_eq!((remote.creates, remote.turns), (0, 0));

    // The detached original owner can claim this same address later. The
    // earlier observation grants no owner token and consumes no dispatch.
    let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
    assert_eq!(owner.reference, reference);
    assert_eq!(
        reconcile(&store, &reference).await.unwrap()["status"],
        "uncertain"
    );
    assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
    execute_owner(&store, &owner, &mut remote).await.unwrap();
    for _ in 0..3 {
        assert_eq!(
            reconcile(&store, &reference).await.unwrap()["status"],
            "accepted"
        );
        assert_eq!(
            runtime::status(&store, &reference).unwrap()["submission"]["status"],
            "accepted"
        );
        assert_eq!(result(&store, &reference).unwrap()["status"], "terminal");
    }
    assert_eq!((remote.creates, remote.turns), (1, 1));

    for field in ["version", "kind", "key", "operation"] {
        let mut invalid = reference.clone();
        match field {
            "version" => invalid.version = 2,
            "kind" => invalid.kind = "follow-up".into(),
            "key" => invalid.key = "not-in-manifest".into(),
            _ => invalid.operation = "../outside-store".into(),
        }
        assert!(reconcile(&store, &invalid).await.is_err());
        assert!(runtime::status(&store, &invalid).is_err());
        assert!(result(&store, &invalid).is_err());
    }
}

#[test]
fn interrupted_manifest_publication_cannot_be_recreated_as_empty() {
    let root = TempDir::new().unwrap();
    let store = Store::new(root.path());
    store.failure.at(1, false);
    assert!(store.prepare(&original(), ["fable".into()].into()).is_err());
    assert!(recover(&store, &original()).is_err());
    assert!(store.prepare(&original(), ["fable".into()].into()).is_err());
}

#[test]
fn repeated_start_keeps_captured_route_and_rejects_changed_request() {
    let (_root, store, mut req) = setup();
    let (_, owned) = claim(&store, &req).unwrap();
    let (owner, first) = owned.unwrap();
    std::fs::remove_file(req.config.as_ref().unwrap()).unwrap();
    let (outcome, next) = claim(&store, &req).unwrap();
    assert!(next.is_none());
    assert_eq!(outcome["status"], "uncertain");
    assert_eq!(
        store.lock_ref(&owner.reference).unwrap().record.actions["fable"].route,
        first.route
    );
    req.prompt = "different".into();
    assert!(claim(&store, &req).is_err());
    req.prompt = "Review Fable".into();
    req.target = "work-neon".into();
    assert!(claim(&store, &req).is_err());
    req.kind = "follow-up".into();
    assert!(claim(&store, &req).is_err());
    let mut wrong = owner.reference.clone();
    wrong.kind = "follow-up".into();
    assert!(store.lock_ref(&wrong).is_err());
    wrong = owner.reference.clone();
    wrong.operation = "../escape".into();
    assert!(store.lock_ref(&wrong).is_err());
}

#[test]
fn racing_claims_grant_exactly_one_dispatch_owner() {
    let (root, _, req) = setup();
    let barrier = Arc::new(Barrier::new(8));
    let shared = Arc::new(req);
    let threads = (0..8)
        .map(|_| {
            let barrier = barrier.clone();
            let req = shared.clone();
            let path = root.path().join("store");
            std::thread::spawn(move || {
                barrier.wait();
                let store = Store::new(&path);
                claim(&store, &req).unwrap().1.is_some()
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        threads
            .into_iter()
            .map(|thread| usize::from(thread.join().unwrap()))
            .sum::<usize>(),
        1
    );
}

#[test]
fn only_original_owner_can_close_before_turn_dispatch_and_permits_are_one_way() {
    let (_root, store, req) = setup();
    let (_, owned) = claim(&store, &req).unwrap();
    let (owner, _) = owned.unwrap();
    let forged = Owner {
        reference: owner.reference.clone(),
        token: "wrong".into(),
        _conversation: None,
    };
    assert!(
        forged
            .advance(
                &store,
                Stage::Closed {
                    reason: "no".into()
                }
            )
            .is_err()
    );
    owner
        .advance(
            &store,
            Stage::Closed {
                reason: "original owner proved it never dispatched".into(),
            },
        )
        .unwrap();
    assert_eq!(
        outcome(&store, &owner.reference).unwrap()["status"],
        "not-dispatched"
    );
    assert!(owner.begin(&store, Stage::Creating).is_err());
    assert!(claim(&store, &req).unwrap().1.is_none());

    let (_root, store, req) = setup();
    let (_, owned) = claim(&store, &req).unwrap();
    let (owner, _) = owned.unwrap();
    let (a, permit) = owner.begin(&store, Stage::Creating).unwrap();
    assert!(owner.begin(&store, Stage::Creating).is_err());
    assert!(permit.check(&a, "turn").is_err());
    assert!(
        owner
            .advance(
                &store,
                Stage::Closed {
                    reason: "session creation happened, but no prompt was sent".into()
                }
            )
            .is_ok()
    );
    assert!(claim(&store, &req).unwrap().1.is_none());

    let (_root, store, req) = setup();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    owner.begin(&store, Stage::Creating).unwrap();
    owner
        .advance(
            &store,
            Stage::Located {
                chat: "ahp-chat:/created".into(),
            },
        )
        .unwrap();
    owner
        .begin(
            &store,
            Stage::Sending {
                chat: "ahp-chat:/created".into(),
            },
        )
        .unwrap();
    assert!(
        owner
            .advance(
                &store,
                Stage::Closed {
                    reason: "too late".into()
                }
            )
            .is_err()
    );
}

#[tokio::test]
async fn accepted_sibling_is_collectable_while_other_submission_is_uncertain() {
    let (_root, store, mut req) = setup();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let mut fable = Remote::default();
    let accepted = execute_owner(&store, &owner, &mut fable).await.unwrap();
    assert_eq!(accepted["status"], "accepted");
    req.key = "neon".into();
    req.target = "work-neon".into();
    req.prompt = "Review Neon".into();
    let (neon_owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let mut neon = Remote {
        fail_send: true,
        ..Default::default()
    };
    assert_eq!(
        execute_owner(&store, &neon_owner, &mut neon).await.unwrap()["status"],
        "uncertain"
    );
    let recovered = recover(&store, &req.original).unwrap();
    assert_eq!(recovered["fable"]["status"], "accepted");
    assert_eq!(recovered["neon"]["status"], "uncertain");
    let retained = result(&store, &owner.reference).unwrap();
    assert_eq!(retained["turn"], fable.last.unwrap());
    assert_eq!(retained["status"], "terminal");
    // Later contradictory replay cannot replace the original exact result.
    let mut replay = retained["turn"].clone();
    replay["state"] = json!("cancelled");
    commit_evidence(&store, &owner.reference, &replay).unwrap();
    assert_eq!(result(&store, &owner.reference).unwrap(), retained);
    commit_evidence(&store, &neon_owner.reference, neon.last.as_ref().unwrap()).unwrap();
    assert_eq!(
        outcome(&store, &neon_owner.reference).unwrap()["status"],
        "accepted"
    );
    assert_eq!(
        (fable.creates, fable.turns, neon.creates, neon.turns),
        (1, 1, 1, 1)
    );
}

#[tokio::test]
async fn checkpoint_fault_matrix_never_returns_uncommitted_acceptance_or_regrants_claim() {
    // Independent mock counters record remote effects; they do not derive counts
    // from the journal. Exercise failure both before and after publication at
    // claim, create intent, locator, turn intent, and acceptance checkpoints.
    for after in [false, true] {
        for cut in 1..=5 {
            let (root, store, req) = setup();
            store.failure.at(cut, after);
            let mut remote = Remote::default();
            let response = match claim(&store, &req) {
                Ok((_, Some((owner, _)))) => Some(execute_owner(&store, &owner, &mut remote).await),
                Err(_) => None,
                other => panic!("unexpected claim outcome: {}", other.is_ok()),
            };
            assert_eq!(remote.creates, usize::from(cut >= 3));
            assert_eq!(remote.turns, usize::from(cut == 5));
            if let Some(Ok(value)) = response {
                assert_ne!(value["status"], "accepted");
            }
            let reopened = Store::new(&root.path().join("store"));
            let before = (remote.creates, remote.turns);
            let (seen, reclaimed) = claim(&reopened, &req).unwrap();
            if cut == 1 && !after {
                // The failed pre-claim write had no remote effect, and no
                // recorded claim ever existed. This remains a fresh action.
                assert!(reclaimed.is_some());
            } else {
                assert!(reclaimed.is_none());
            }
            let expected = if cut == 5 && after {
                "accepted"
            } else {
                "uncertain"
            };
            assert_eq!(seen["status"], expected, "cut {cut}, after {after}");
            let _ = recover(&reopened, &req.original).unwrap();
            assert_eq!(before, (remote.creates, remote.turns));
        }
    }
}

#[tokio::test]
async fn negative_or_mismatched_evidence_never_establishes_acceptance() {
    let (_root, store, req) = setup();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let mut remote = Remote {
        hidden: true,
        ..Default::default()
    };
    assert_eq!(
        execute_owner(&store, &owner, &mut remote).await.unwrap()["status"],
        "uncertain"
    );
    let exact = remote.last.unwrap();
    for (pointer, value) in [
        ("/id", json!("other")),
        ("/message/text", json!("different")),
        ("/message/model/id", json!("other-model")),
        ("/message/model/config/thinkingLevel", json!("Low")),
        ("/state", json!("invented")),
    ] {
        let mut wrong = exact.clone();
        *wrong.pointer_mut(pointer).unwrap() = value;
        assert!(commit_evidence(&store, &owner.reference, &wrong).is_err());
        assert_eq!(
            outcome(&store, &owner.reference).unwrap()["status"],
            "uncertain"
        );
    }
    let mut active = exact.clone();
    active.as_object_mut().unwrap().remove("state");
    commit_evidence(&store, &owner.reference, &active).unwrap();
    assert_eq!(
        outcome(&store, &owner.reference).unwrap()["status"],
        "accepted"
    );
    assert_eq!(
        result(&store, &owner.reference).unwrap()["status"],
        "unknown"
    );
    commit_evidence(&store, &owner.reference, &exact).unwrap();
    assert_eq!(result(&store, &owner.reference).unwrap()["turn"], exact);
}

#[tokio::test]
async fn normalized_copilot_reasoning_recovers_exact_original_turn_without_another_send() {
    let (_root, store, req) = setup();
    let config = req.config.as_ref().unwrap();
    let mut route: Value = serde_json::from_reader(File::open(config).unwrap()).unwrap();
    route["provider"] = json!("copilotcli");
    route["model"]["thinkingLevel"] = json!("high");
    std::fs::write(config, route.to_string()).unwrap();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let reference = owner.reference.clone();
    let mut remote = Remote {
        hidden: true,
        ..Default::default()
    };
    assert_eq!(
        execute_owner(&store, &owner, &mut remote).await.unwrap()["status"],
        "uncertain"
    );
    drop(owner);
    let mut observed = remote.last.clone().unwrap();
    observed["message"]["model"]["config"] = json!({"reasoningEffort":"high"});
    let mut contradictory = observed.clone();
    contradictory["message"]["model"]["config"]["thinkingLevel"] = json!("low");
    assert!(commit_evidence(&store, &reference, &contradictory).is_err());
    assert_eq!(outcome(&store, &reference).unwrap()["status"], "uncertain");
    let mut active = observed.clone();
    active.as_object_mut().unwrap().remove("state");
    commit_evidence(&store, &reference, &active).unwrap();
    assert_eq!(outcome(&store, &reference).unwrap()["status"], "accepted");
    assert!(claim(&store, &req).unwrap().1.is_none());
    commit_evidence(&store, &reference, &observed).unwrap();
    let retained = result(&store, &reference).unwrap();
    assert_eq!(retained["turn"], observed);
    assert_eq!(retained["turnId"], remote.last.unwrap()["id"]);
    assert_eq!((remote.creates, remote.turns), (1, 1));
    assert_eq!(
        store.lock_ref(&reference).unwrap().record.actions[&reference.key].route,
        route
    );
}

#[tokio::test]
async fn bounded_restart_observe_retry_traces_preserve_independent_remote_counts() {
    // An independent reference model tracks whether each side was submitted
    // and whether positive evidence was committed. Enumerate every length-four
    // trace of start Fable / start Neon / observe Fable / observe Neon / reopen.
    // Reopen drops all local owners; every later start must use persisted state.
    for mut trace in 0..5_usize.pow(4) {
        let (root, mut store, mut req) = setup();
        let mut submitted = [false; 2];
        let mut accepted = [false; 2];
        let mut remotes = [
            Remote {
                hidden: true,
                ..Default::default()
            },
            Remote {
                hidden: true,
                ..Default::default()
            },
        ];
        for _ in 0..4 {
            let event = trace % 5;
            trace /= 5;
            if event == 4 {
                store = Store::new(&root.path().join("store"));
            } else {
                let index = event % 2;
                req.key = if index == 0 { "fable" } else { "neon" }.into();
                req.target = format!("work-{}", req.key);
                req.prompt = format!("Review {}", req.key);
                let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
                if event < 2 {
                    let (_, claimed) = claim(&store, &req).unwrap();
                    assert_eq!(claimed.is_some(), !submitted[index]);
                    if let Some((owner, _)) = claimed {
                        execute_owner(&store, &owner, &mut remotes[index])
                            .await
                            .unwrap();
                    }
                    submitted[index] = true;
                } else if submitted[index] {
                    commit_evidence(&store, &reference, remotes[index].last.as_ref().unwrap())
                        .unwrap();
                    accepted[index] = true;
                }
            }
            let recovered = recover(&store, &req.original).unwrap();
            for (index, key) in ["fable", "neon"].iter().enumerate() {
                let expected = if accepted[index] {
                    "accepted"
                } else if submitted[index] {
                    "uncertain"
                } else {
                    "not-recorded"
                };
                assert_eq!(recovered[key]["status"], expected);
                assert_eq!(remotes[index].creates, usize::from(submitted[index]));
                assert_eq!(remotes[index].turns, usize::from(submitted[index]));
                if accepted[index] {
                    let reference = ActionRef::new(req.original.id().unwrap(), (*key).into());
                    assert_eq!(
                        result(&store, &reference).unwrap()["turn"],
                        *remotes[index].last.as_ref().unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn plugin_routes_are_durably_rejected_without_a_dispatch_owner() {
    let (_root, store, req) = setup();
    let config = req.config.as_ref().unwrap();
    let mut route: Value = read(config).unwrap();
    route["pluginRoot"] = json!(config.parent().unwrap());
    route["pluginRevision"] = json!("recorded-revision");
    route["requiredSkills"] = json!(["skill"]);
    std::fs::write(config, route.to_string()).unwrap();
    let (rejected, owner) = claim(&store, &req).unwrap();
    assert!(owner.is_none());
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["code"], "unsupported-capability");
    assert_eq!(recover(&store, &req.original).unwrap()["fable"], rejected);
    assert!(store.lock(&req.original).unwrap().record.actions.is_empty());
}

// Run only as a child of the following test. Keeping this in the test binary
// exercises a real process death without adding production crash switches.
#[test]
fn journal_lock_child() {
    let Some(root) = std::env::var_os("AGENT_ACTION_TEST_LOCK_ROOT") else {
        return;
    };
    let store = Store::new(Path::new(&root));
    let _locked = store.lock(&original()).unwrap();
    std::fs::write(Path::new(&root).join("child-locked"), b"ready").unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn process_death_releases_storage_lock_without_regranting_dispatch() {
    let (root, store, req) = setup();
    let (_, claimed) = claim(&store, &req).unwrap();
    drop(claimed); // Simulate losing the only dispatch owner.
    let store_path = root.path().join("store");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "action::tests::journal_lock_child",
            "--nocapture",
        ])
        .env("AGENT_ACTION_TEST_LOCK_ROOT", &store_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = store_path.join("child-locked");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !ready.exists() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("lock child failed to initialize");
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store_path.join(req.original.id().unwrap()).join(".lock"))
        .unwrap();
    assert!(lock.try_lock().is_err());
    child.kill().unwrap();
    child.wait().unwrap();
    lock.try_lock()
        .expect("kernel releases lock after owner death");
    drop(lock);
    let reopened = Store::new(&store_path);
    assert_eq!(
        recover(&reopened, &req.original).unwrap()["fable"]["status"],
        "uncertain"
    );
    assert!(claim(&reopened, &req).unwrap().1.is_none());
}

fn plugin_route(req: &Start) {
    let path = req.config.as_ref().unwrap();
    let mut route: Value = read(path).unwrap();
    route["pluginRoot"] = json!(path.parent().unwrap());
    route["pluginRevision"] = json!("recorded-revision");
    route["requiredSkills"] = json!(["skill"]);
    std::fs::write(path, route.to_string()).unwrap();
}

#[tokio::test]
async fn normal_route_rejection_preserves_accepted_sibling_and_all_original_identities() {
    let (_root, store, mut req) = setup();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let mut fable = Remote::default();
    let accepted = execute_owner(&store, &owner, &mut fable).await.unwrap();
    let retained = result(&store, &owner.reference).unwrap();
    req.key = "neon".into();
    req.target = "work-neon".into();
    req.prompt = "Review Neon".into();
    plugin_route(&req);
    let rejected = start(
        &store,
        Start {
            original: req.original.clone(),
            key: req.key.clone(),
            kind: req.kind.clone(),
            predecessor: req.predecessor.clone(),
            target: req.target.clone(),
            config: req.config.clone(),
            prompt: req.prompt.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["code"], "unsupported-capability");
    assert!(rejected.get("assignment").is_none());
    assert_eq!(
        recover(&store, &req.original).unwrap(),
        json!({"fable":accepted,"neon":rejected})
    );
    assert_eq!(result(&store, &owner.reference).unwrap(), retained);
    let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
    std::fs::remove_file(req.config.as_ref().unwrap()).unwrap();
    req.config = None;
    assert_eq!(claim(&store, &req).unwrap().0, rejected);
    assert_eq!(reconcile(&store, &reference).await.unwrap(), rejected);
    assert_eq!(result(&store, &reference).unwrap()["status"], "unknown");
    assert_eq!((fable.creates, fable.turns), (1, 1));
    {
        let locked = store.lock(&req.original).unwrap();
        assert_eq!(locked.record.actions.len(), 1);
        assert_eq!(locked.record.rejections.len(), 1);
    }
    req.prompt = "Changed prompt".into();
    assert!(claim(&store, &req).is_err());
    req.prompt = "Review Neon".into();
    req.target = "other-target".into();
    assert!(claim(&store, &req).is_err());
    req.target = "work-neon".into();
    req.kind = "follow-up".into();
    assert!(claim(&store, &req).is_err());
    req.kind = "start".into();
    req.original.recorded_input["note"] = json!("changed");
    assert!(claim(&store, &req).is_err());
    assert!(recover(&store, &req.original).is_err());
}

#[test]
fn invalid_route_forms_are_per_action_outcomes_and_stay_rejected_after_repair() {
    for case in 0..6 {
        let (_root, store, mut req) = setup();
        let config = req.config.clone().unwrap();
        let valid = std::fs::read(&config).unwrap();
        match case {
            0 => req.config = None,
            1 => req.config = Some("relative.json".into()),
            2 => std::fs::remove_file(&config).unwrap(),
            3 => std::fs::write(&config, "{broken").unwrap(),
            4 => std::fs::write(&config, "{}").unwrap(),
            5 => {
                let mut route: Value = serde_json::from_slice(&valid).unwrap();
                route["unsupportedNumber"] = json!(1.5);
                std::fs::write(&config, route.to_string()).unwrap();
            }
            _ => unreachable!(),
        }
        let (rejected, owner) = claim(&store, &req).unwrap();
        assert!(owner.is_none());
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["code"], "invalid-route");
        std::fs::write(&config, &valid).unwrap();
        req.config = Some(config);
        let (repeated, owner) = claim(&store, &req).unwrap();
        assert_eq!(repeated, rejected);
        assert!(owner.is_none());
        assert_eq!(recover(&store, &req.original).unwrap()["fable"], rejected);
    }
}

#[tokio::test]
async fn failed_rejection_checkpoint_is_not_reported_as_a_committed_outcome() {
    for after in [false, true] {
        let (_root, store, mut req) = setup();
        let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
        let accepted = execute_owner(&store, &owner, &mut Remote::default())
            .await
            .unwrap();
        req.key = "neon".into();
        req.target = "work-neon".into();
        req.prompt = "Review Neon".into();
        plugin_route(&req);
        store.failure.at(1, after);
        assert!(claim(&store, &req).is_err());
        let recovered = recover(&store, &req.original).unwrap();
        assert_eq!(recovered["fable"], accepted);
        assert_eq!(
            recovered["neon"]["status"],
            if after { "rejected" } else { "not-recorded" }
        );
        assert_eq!(store.lock(&req.original).unwrap().record.actions.len(), 1);
    }
}

#[test]
fn rejection_and_dispatch_cannot_both_occupy_an_address() {
    let (_root, store, mut req) = setup();
    let (_, owner) = claim(&store, &req).unwrap();
    assert!(owner.is_some());
    req.key = "neon".into();
    plugin_route(&req);
    claim(&store, &req).unwrap();
    let mut record = store.lock(&req.original).unwrap().record.clone();
    let rejected = record.rejections.remove("neon").unwrap();
    record.rejections.insert("fable".into(), rejected);
    assert!(record.validate(&req.original).is_err());
}

#[test]
fn local_settlement_preserves_the_exact_accepted_result_and_partial_output() {
    for acknowledgement in ["received", "timed-out", "failed", "unsupported"] {
        let (_temp, store, req) = setup();
        let (_, claimed) = claim(&store, &req).unwrap();
        let (owner, _) = claimed.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/original".into(),
                },
            )
            .unwrap();
        let (action, permit) = owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/original".into(),
                },
            )
            .unwrap();
        drop(permit.check(&action, "turn").unwrap());
        let metadata = json!({"version":1,"reason":"configuration-failure","abortAcknowledgement":acknowledgement,"remoteOutcome":"unconfirmed","sessionReuse":"quarantined"});
        let mut exact = terminal(&action);
        exact["state"] = json!("error");
        exact["responseParts"].as_array_mut().unwrap().push(json!({"kind":"error","resumable":false,"error":{"errorType":"original-type","message":"original failure","_meta":{"vscode.copilot.localSettlement":metadata}}}));
        exact["extraOriginalField"] = json!("preserved");
        commit_evidence(&store, &owner.reference, &exact).unwrap();
        let retained = result(&store, &owner.reference).unwrap();
        let inspected = runtime::status(&store, &owner.reference).unwrap();
        assert_eq!(retained["turn"], exact);
        assert_eq!(retained["turnId"], action.turn_id);
        assert_eq!(
            retained["assignment"],
            serde_json::to_value(&owner.reference).unwrap()
        );
        assert_eq!(inspected["submission"]["status"], "accepted");
        assert_eq!(inspected["provider"]["state"], "unknown");
        assert_eq!(inspected["observation"]["terminalState"], "error");
        let expected = if acknowledgement == "unsupported" {
            Value::Null
        } else {
            metadata
        };
        assert_eq!(retained["localSettlement"], expected);
        assert_eq!(inspected["observation"]["localSettlement"], expected);
        // A later replay cannot replace the original local settlement or turn.
        commit_evidence(&store, &owner.reference, &terminal(&action)).unwrap();
        assert_eq!(result(&store, &owner.reference).unwrap(), retained);
    }
}

#[test]
fn interrupted_completion_is_visible_without_rewriting_the_retained_turn() {
    let (_temp, store, req) = setup();
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    owner.begin(&store, Stage::Creating).unwrap();
    owner
        .advance(
            &store,
            Stage::Located {
                chat: "ahp-chat:/original".into(),
            },
        )
        .unwrap();
    let (action, permit) = owner
        .begin(
            &store,
            Stage::Sending {
                chat: "ahp-chat:/original".into(),
            },
        )
        .unwrap();
    drop(permit.check(&action, "turn").unwrap());
    let mut exact = terminal(&action);
    exact["responseParts"] = json!([
        {"kind":"toolCall","toolCall":{"toolName":"view","status":"completed","success":true}},
        {"kind":"markdown","content":"\n\n_Response interrupted: the model stopped before finishing. Try again._"}
    ]);
    exact["originalExtra"] = json!({"preserve":true});
    commit_evidence(&store, &owner.reference, &exact).unwrap();
    let journal = store
        .root()
        .join(&owner.reference.operation)
        .join("record.json");
    let before = std::fs::read(&journal).unwrap();
    let collected = result(&store, &owner.reference).unwrap();
    let inspected = runtime::status(&store, &owner.reference).unwrap();
    assert_eq!(collected["completion"]["status"], "interrupted");
    assert_eq!(
        collected["completion"]["evidence"],
        json!({"source":"legacy-bridge-diagnostic","code":"byok-stream-interrupted","partIndex":1})
    );
    assert_eq!(
        inspected["observation"]["completion"],
        collected["completion"]
    );
    assert_eq!(collected["turn"], exact);
    assert_eq!(collected["turn"]["state"], "complete");
    assert_eq!(inspected["observation"]["terminalState"], "complete");
    assert_eq!(inspected["submission"]["status"], "accepted");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}

#[test]
fn unretained_completion_is_unknown_before_and_after_dispatch_claim() {
    let (_temp, store, req) = setup();
    let reference = req.reference().unwrap();
    let expected = json!({"status":"unknown","evidence":{"source":"unavailable"}});
    let unrecorded = result(&store, &reference).unwrap();
    assert_eq!(unrecorded["status"], "unknown");
    assert_eq!(unrecorded["completion"], expected);
    let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
    let unretained = result(&store, &owner.reference).unwrap();
    assert_eq!(unretained["status"], "unknown");
    assert_eq!(unretained["completion"], expected);
    assert_eq!(
        runtime::status(&store, &owner.reference).unwrap()["observation"]["completion"],
        expected
    );
}
