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
fn setup() -> (TempDir, Store, Start) {
    let root = TempDir::new().unwrap();
    let store = Store::new(&root.path().join("store"));
    let config = root.path().join("route.json");
    let route = json!({"cli":root.path().join("code"),"profile":root.path().join("profile"),"workspace":root.path(),"instanceId":"editor","provider":"fixture","model":{"id":"fixture-model","thinkingLevel":"High"},"sessionPolicy":{"isolation":"folder","mode":"interactive","autoApprove":"default"}});
    std::fs::write(&config, route.to_string()).unwrap();
    let req = Start {
        original: original(),
        key: "fable".into(),
        kind: "start".into(),
        target: "work-fable".into(),
        config,
        prompt: "Review Fable".into(),
    };
    store
        .prepare(&req.original, ["fable".into(), "neon".into()].into())
        .unwrap();
    (root, store, req)
}
fn terminal(a: &ActionRecord) -> Value {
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
        permit.check(a, "create")?;
        self.creates += 1;
        if self.fail_create {
            return Err("connection lost after session creation".into());
        }
        Ok("ahp-chat:/created".into())
    }
    async fn start(&mut self, a: &ActionRecord, _chat: &String, permit: SendPermit) -> Result<()> {
        permit.check(a, "turn")?;
        self.turns += 1;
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
    std::fs::remove_file(&req.config).unwrap();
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
fn only_original_owner_can_close_before_effects_and_permits_are_one_way() {
    let (_root, store, req) = setup();
    let (_, owned) = claim(&store, &req).unwrap();
    let (owner, _) = owned.unwrap();
    let forged = Owner {
        reference: owner.reference.clone(),
        token: "wrong".into(),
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
fn plugin_routes_fail_before_claim_or_remote_effect() {
    let (_root, store, req) = setup();
    let mut route: Value = read(&req.config).unwrap();
    route["pluginRoot"] = json!(req.config.parent().unwrap());
    route["pluginRevision"] = json!("recorded-revision");
    route["requiredSkills"] = json!(["skill"]);
    std::fs::write(&req.config, route.to_string()).unwrap();
    assert!(
        claim(&store, &req)
            .err()
            .unwrap()
            .contains("plugin routes are unsupported")
    );
    assert_eq!(
        recover(&store, &req.original).unwrap()["fable"]["status"],
        "not-recorded"
    );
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
