use super::*;

fn settled() -> (tempfile::TempDir, Store, Start, ActionRef) {
    let (root, store, req) = crate::action::tests::setup();
    let reference = settle(&store, &req);
    (root, store, req, reference)
}

fn settle(store: &Store, req: &Start) -> ActionRef {
    let (_, claimed) = claim_with_runtime(store, req, true).unwrap();
    let (owner, _) = claimed.unwrap();
    let (_, permit) = owner.begin(store, Stage::Creating).unwrap();
    drop(permit);
    owner
        .advance(
            store,
            Stage::Located {
                chat: "ahp-chat:/original".into(),
            },
        )
        .unwrap();
    let (action, permit) = owner
        .begin(
            store,
            Stage::Sending {
                chat: "ahp-chat:/original".into(),
            },
        )
        .unwrap();
    drop(permit);
    commit_evidence(
        store,
        &owner.reference,
        &crate::action::tests::terminal(&action),
    )
    .unwrap();
    owner.reference.clone()
}

fn other_start(prior: &Start) -> Start {
    Start {
        original: prior.original.clone(),
        key: "neon".into(),
        kind: "start".into(),
        target: "work-neon".into(),
        config: prior.config.clone(),
        prompt: "Review Neon".into(),
        predecessor: None,
    }
}

fn next(store: &Store, prior: &Start, predecessor: &ActionRef, key: &str) -> Start {
    let mut original = prior.original.clone();
    original.call_id = key.into();
    original.recorded_input = json!({"requestKey":key,"prompt":"Revise the review"});
    store.prepare(&original, [key.to_owned()].into()).unwrap();
    Start {
        original,
        key: key.into(),
        kind: "continue".into(),
        target: prior.target.clone(),
        config: None,
        prompt: "Revise the review".into(),
        predecessor: Some(predecessor.clone()),
    }
}

#[test]
fn a_prepared_key_claimed_during_another_session_scan_has_no_stale_kind() {
    let (_root, store, fable, fable_ref) = settled();
    let neon = other_start(&fable);
    let neon_ref = settle(&store, &neon);
    let fable_next = next(&store, &fable, &fable_ref, "fable-follow-up");
    let neon_next = next(&store, &neon, &neon_ref, "neon-follow-up");
    let operations = store.operation_ids().unwrap();
    let stale = store
        .references()
        .unwrap()
        .into_iter()
        .find(|r| r.operation == fable_next.original.id().unwrap())
        .unwrap();
    assert_eq!(stale.kind, "start");
    // Deterministically reproduce the interleaving: the inventory saw an
    // unclaimed key, then Fable captured its kind before Neon inspects it.
    let (_fable_owner, _) = claim_with_runtime(&store, &fable_next, true)
        .unwrap()
        .1
        .unwrap();
    assert_eq!(
        store.lock_manifest_ref(&stale).err().unwrap(),
        "action reference kind differs from journal"
    );
    let neon_prior = store.lock_ref(&neon_ref).unwrap().record.actions[&neon.key].clone();
    let mut leases = Vec::new();
    for operation in operations {
        reserve_operation_actions(&store, &operation, &neon_prior, &neon_ref, &mut leases).unwrap();
    }
    drop(leases);
    let (_, neon_claim) = claim_with_runtime(&store, &neon_next, true).unwrap();
    assert!(neon_claim.is_some());
    // Public caller references retain their strict supplied-kind validation.
    assert!(
        store
            .lock_ref(&fable_ref.clone().with_kind("continue"))
            .is_err()
    );
}

#[test]
fn different_conversations_can_claim_continuations_concurrently_in_one_store() {
    use std::sync::Barrier;
    let (_root, store, fable, fable_ref) = settled();
    let neon = other_start(&fable);
    let neon_ref = settle(&store, &neon);
    let original =
        std::fs::read(store.root().join(&fable_ref.operation).join("record.json")).unwrap();
    let requests = [
        next(&store, &fable, &fable_ref, "fable-concurrent"),
        next(&store, &neon, &neon_ref, "neon-concurrent"),
    ];
    let barrier = Barrier::new(2);
    let claims = std::thread::scope(|scope| {
        let jobs: Vec<_> = requests
            .iter()
            .map(|req| {
                let root = store.root();
                let barrier = &barrier;
                scope.spawn(move || {
                    let store = Store::new(root);
                    barrier.wait();
                    claim_with_runtime(&store, req, true).unwrap()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut sessions = std::collections::BTreeSet::new();
    for (outcome, claim) in &claims {
        let (_, action) = claim.as_ref().unwrap_or_else(|| panic!("{outcome}"));
        assert_eq!(action.request.kind, "continue");
        assert!(sessions.insert(action.session.clone()));
    }
    assert_eq!(
        std::fs::read(store.root().join(&fable_ref.operation).join("record.json")).unwrap(),
        original
    );
}

#[test]
fn new_identity_pins_route_and_replay_preserves_both_contributions() {
    let (_root, store, prior, predecessor) = settled();
    let original_record = store
        .root()
        .join(&predecessor.operation)
        .join("record.json");
    let before = std::fs::read(&original_record).unwrap();
    let original_result = result(&store, &predecessor).unwrap();
    let req = next(&store, &prior, &predecessor, "revision-one");
    std::fs::write(prior.config.as_ref().unwrap(), "broken mutable route").unwrap();
    let (_, claim) = claim_with_runtime(&store, &req, true).unwrap();
    let (owner, a) = claim.unwrap();
    let original = store.lock_ref(&predecessor).unwrap().record.actions[&predecessor.key].clone();
    assert_eq!(owner.reference.kind, "continue");
    assert_eq!(a.route, original.route);
    assert_eq!(a.session, original.session);
    assert_eq!(a.progress.chat(), original.progress.chat());
    assert_ne!(a.client_id, original.client_id);
    assert!(a.turn_id.is_empty());
    let (_, permit) = owner
        .begin(
            &store,
            Stage::Sending {
                chat: a.progress.chat().unwrap().into(),
            },
        )
        .unwrap();
    drop(permit);
    let mut delivery = a.delivery.clone().unwrap();
    delivery.queued = true;
    retain_delivery(&store, &owner.reference, &delivery).unwrap();
    let queued = outcome(&store, &owner.reference).unwrap();
    assert_eq!(queued["status"], "uncertain");
    assert_eq!(queued["delivery"]["state"], "queued");
    assert!(queued["delivery"]["turnId"].is_null());
    delivery.consumed = Some(Consumed {
        turn_id: "host-assigned-turn".into(),
        server_seq: 20,
    });
    retain_delivery(&store, &owner.reference, &delivery).unwrap();
    let continued = store.lock_ref(&owner.reference).unwrap().record.actions[&req.key].clone();
    commit_evidence(
        &store,
        &owner.reference,
        &crate::action::tests::terminal(&continued),
    )
    .unwrap();
    assert_eq!(
        result(&store, &owner.reference).unwrap()["turnId"],
        "host-assigned-turn"
    );
    assert_eq!(std::fs::read(&original_record).unwrap(), before);
    assert_eq!(result(&store, &predecessor).unwrap(), original_result);
    drop(owner);
    let replay = claim_with_runtime(&store, &req, true).unwrap();
    assert!(replay.1.is_none());
    assert_eq!(replay.0["status"], "accepted");
    let mut conflict = req;
    conflict.prompt = "different request at the same key".into();
    assert!(claim_with_runtime(&store, &conflict, true).is_err());
}

#[test]
fn prepared_continuation_keeps_its_kind_before_any_owner_claims() {
    let (_root, store, prior, predecessor) = settled();
    let req = next(&store, &prior, &predecessor, "prepared");
    let expected = ExpectedStart {
        key: req.key.clone(),
        request: req.request(),
    };
    assert_eq!(
        recover_expected(&store, &req.original, Some(&expected)).unwrap()[&req.key]["action"]["kind"],
        "continue"
    );
    assert_eq!(
        runtime::status(&store, &req.reference().unwrap()).unwrap()["submission"]["action"]["kind"],
        "continue"
    );
}

#[test]
fn old_owner_lifetime_blocks_even_after_its_terminal_is_retained() {
    let (_root, store, prior, predecessor) = settled();
    let owner = store::open_lock(&store.owner_path(&predecessor, "lock")).unwrap();
    owner.try_lock().unwrap();
    let req = next(&store, &prior, &predecessor, "too-soon");
    let (outcome, claimed) = claim_with_runtime(&store, &req, true).unwrap();
    assert!(claimed.is_none());
    assert_eq!(outcome["status"], "rejected");
    drop(owner);
    // A request rejected before dispatch stays rejected; a new explicit key
    // can continue once the prior owner has actually exited.
    assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
    let retry = next(&store, &prior, &predecessor, "after-exit");
    assert!(
        claim_with_runtime(&store, &retry, true)
            .unwrap()
            .1
            .is_some()
    );
}

#[test]
fn definite_no_send_releases_chain_but_uncertain_successor_does_not() {
    let (_root, store, prior, predecessor) = settled();
    let refused = next(&store, &prior, &predecessor, "closed-before-send");
    let (owner, _) = claim_with_runtime(&store, &refused, true)
        .unwrap()
        .1
        .unwrap();
    owner
        .advance(
            &store,
            Stage::Closed {
                reason: "setup unavailable, no prompt sent".into(),
            },
        )
        .unwrap();
    drop(owner);
    let uncertain = next(&store, &prior, &predecessor, "new-explicit-key");
    let (owner, _) = claim_with_runtime(&store, &uncertain, true)
        .unwrap()
        .1
        .unwrap();
    drop(owner); // Missing owner never makes an occupied claim reusable.
    let sibling = next(&store, &prior, &predecessor, "cannot-branch");
    assert_eq!(
        claim_with_runtime(&store, &sibling, true).unwrap().0["status"],
        "rejected"
    );
    assert_eq!(
        claim_with_runtime(&store, &uncertain, true).unwrap().0["status"],
        "uncertain"
    );
}

#[test]
fn consumption_conflicts_never_change_the_retained_host_turn() {
    let (_root, store, prior, predecessor) = settled();
    let req = next(&store, &prior, &predecessor, "mapping");
    let (owner, a) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
    drop(
        owner
            .begin(
                &store,
                Stage::Sending {
                    chat: a.progress.chat().unwrap().into(),
                },
            )
            .unwrap()
            .1,
    );
    let mut delivery = a.delivery.unwrap();
    delivery.consumed = Some(Consumed {
        turn_id: "first".into(),
        server_seq: 10,
    });
    retain_delivery(&store, &owner.reference, &delivery).unwrap();
    delivery.consumed = Some(Consumed {
        turn_id: "second".into(),
        server_seq: 11,
    });
    assert!(retain_delivery(&store, &owner.reference, &delivery).is_err());
    assert_eq!(
        store.lock_ref(&owner.reference).unwrap().record.actions[&req.key].turn_id,
        "first"
    );
}
