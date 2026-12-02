//! Enrollment, the shared binding, checkpoints, service leases and saved
//! mapping evidence, exercised at their local boundaries. The process-level
//! behavior against a controlled host is in `tests/shared_recovery.rs`.
use super::{
    binding::Transport,
    evidence::Resolution,
    tests::{setup, terminal},
    *,
};
use std::fs;

fn write(dir: &Path, name: &str, value: Value) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, value.to_string()).unwrap();
    path
}

/// The editor binding the fixture route names: the source existing work is on.
fn source(req: &Start) -> Value {
    let route: Value =
        serde_json::from_slice(&fs::read(req.config.as_ref().unwrap()).unwrap()).unwrap();
    json!({"cli":route["cli"],"profile":route["profile"],"instanceId":route["instanceId"]})
}

fn enroll(
    dir: &Path,
    control: &Path,
    stores: &[&Path],
    expected: Option<u64>,
    runtime: &Value,
    retained: &[Value],
) -> Result<Value> {
    let request = write(
        dir,
        "enroll.json",
        json!({"version":1,"scopeId":"shared","expectedRevision":expected,"stores":stores,"runtime":runtime,"retainedActions":retained}),
    );
    admission::run(AdmissionCommand::Enroll(request), control)
}

fn resume(dir: &Path, control: &Path, state: &Value) -> Value {
    let request = write(
        dir,
        "resume.json",
        json!({"expectedRevision":state["revision"],"pauseId":state["pause"]["id"]}),
    );
    admission::run(AdmissionCommand::Resume(request), control).unwrap()
}

fn pause(dir: &Path, control: &Path, revision: u64) -> Value {
    let request = write(
        dir,
        "pause.json",
        json!({"expectedRevision":revision,"pauseId":format!("pause-{revision}"),"reason":"coordinator checkpoint"}),
    );
    admission::run(AdmissionCommand::Pause(request), control).unwrap()
}

/// An action whose original owner recorded its send intent and then stopped.
fn sending(store: &Store, req: &Start, chat: &str) -> (Owner, ActionRecord) {
    let (owner, _) = claim_with_runtime(store, req, true).unwrap().1.unwrap();
    owner.begin(store, Stage::Creating).unwrap();
    owner
        .advance(store, Stage::Located { chat: chat.into() })
        .unwrap();
    let (action, _) = owner
        .begin(store, Stage::Sending { chat: chat.into() })
        .unwrap();
    (owner, action)
}

fn journal(store: &Store, reference: &ActionRef) -> PathBuf {
    store.root().join(&reference.operation).join("record.json")
}

fn sibling(req: &Start, key: &str, prompt: &str) -> Start {
    Start {
        original: req.original.clone(),
        key: key.into(),
        kind: "start".into(),
        target: format!("work-{key}"),
        config: req.config.clone(),
        prompt: prompt.into(),
    }
}

/// Publish a new generation through the single commit point. Destination
/// verification is exercised against a controlled host in the process tests.
fn commit(control: &Path, revision: u64, change: impl FnOnce(&mut Transport)) -> Value {
    let scope = admission::Coordinated::open(control, revision).unwrap();
    let evidence =
        admission::record_evidence(scope.control(), "switch", &json!({"fixture":true})).unwrap();
    let mut transport = scope.runtime().transport.clone();
    change(&mut transport);
    scope.commit(transport, evidence).unwrap()
}

#[test]
fn populated_enrollment_changes_no_journal_byte_reference_or_result() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    commit_evidence(&store, &owner.reference, &terminal(&action)).unwrap();
    let journal = journal(&store, &owner.reference);
    let bytes = fs::read(&journal).unwrap();
    let observe = || {
        (
            recover(&store, &req.original).unwrap(),
            result(&store, &owner.reference).unwrap(),
            runtime::status(&store, &owner.reference).unwrap()["submission"].clone(),
        )
    };
    let before = observe();
    assert_eq!(before.1["status"], "terminal");

    let control = temp.path().join("control");
    let enrolled = enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    assert_eq!(enrolled["state"], "paused");
    assert_eq!(enrolled["revision"], 0);
    assert_eq!(enrolled["runtime"]["generation"], 1);
    assert_eq!(enrolled["recordsUnchanged"], true);
    // Processes that predate the gate are reported, not claimed stopped.
    assert_eq!(enrolled["legacyProcessesRespectGate"], false);

    assert_eq!(fs::read(&journal).unwrap(), bytes);
    assert_eq!(observe(), before);
    let recorded = store.lock_ref(&owner.reference).unwrap().record.actions[&req.key].clone();
    assert_eq!(recorded.turn_id, action.turn_id);
    assert_eq!(recorded.client_id, action.client_id);
    assert_eq!(recorded.route_digest, action.route_digest);
    assert_eq!(recorded.request_digest, action.request_digest);
    let shared = admission::shared_runtime(store.root()).unwrap().unwrap();
    assert_eq!(shared.generation, 1);
    assert_eq!(
        shared.transport,
        Transport::captured(&action.route).unwrap()
    );

    // The same request, acknowledged again after a lost reply, changes nothing.
    let again = enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    assert_eq!(again["revision"], 0);
    assert_eq!(again["runtime"], enrolled["runtime"]);
    assert_eq!(fs::read(&journal).unwrap(), bytes);

    // A retained exact terminal result needs neither a host nor the binding.
    fs::write(control.join("control.json"), "damaged").unwrap();
    assert_eq!(result(&store, &owner.reference).unwrap(), before.1);
}

#[test]
fn interrupted_enrollment_fails_closed_and_completes_without_rewriting() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let journal = journal(&store, &owner.reference);
    let bytes = fs::read(&journal).unwrap();
    let control = temp.path().join("control");
    enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    // Declarations are written before the control state that names their
    // store. Removing that state reproduces an enrollment stopped in between.
    fs::remove_file(control.join("control.json")).unwrap();
    assert!(admission::shared_runtime(store.root()).is_err());
    assert!(binding::resolve(store.root(), &action.route).is_err());
    assert_eq!(
        admission::enter(store.root()).err(),
        Some(admission::Refusal::Unavailable)
    );
    assert_eq!(fs::read(&journal).unwrap(), bytes);
    assert_eq!(
        outcome(&store, &owner.reference).unwrap()["status"],
        "uncertain"
    );

    let completed = enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    assert_eq!(completed["runtime"]["generation"], 1);
    assert!(admission::shared_runtime(store.root()).unwrap().is_some());
    assert_eq!(fs::read(&journal).unwrap(), bytes);
}

#[test]
fn enrollment_is_additive_revision_checked_and_never_reverts_to_legacy() {
    let (temp, store, req) = setup();
    let control = temp.path().join("control");
    let source = source(&req);
    let first = enroll(temp.path(), &control, &[store.root()], None, &source, &[]).unwrap();
    let second = temp.path().join("second");
    let add = |expected, runtime: &Value| {
        enroll(
            temp.path(),
            &control,
            &[second.as_path()],
            Some(expected),
            runtime,
            &[],
        )
    };

    // Scope expansion needs the coordinator's explicit pause.
    let opened = resume(temp.path(), &control, &first);
    assert_eq!(opened["revision"], 1);
    assert!(add(1, &source).is_err());
    let paused = pause(temp.path(), &control, 1);
    assert_eq!(paused["revision"], 2);
    // A stale revision and a runtime other than the committed one both fail.
    assert!(add(1, &source).is_err());
    let mut other = source.clone();
    other["instanceId"] = json!("another-instance");
    assert!(add(2, &other).is_err());
    // An overlapping store is refused before anything is created inside it.
    let nested = store.root().join("nested");
    assert!(
        enroll(
            temp.path(),
            &control,
            &[nested.as_path()],
            Some(2),
            &source,
            &[]
        )
        .is_err()
    );
    assert!(!nested.exists());
    assert!(!second.exists());

    let extended = add(2, &source).unwrap();
    assert_eq!(extended["revision"], 3);
    assert_eq!(extended["state"], "paused");
    assert_eq!(extended["runtime"]["generation"], 1);
    assert_eq!(extended["stores"].as_array().unwrap().len(), 2);
    assert_eq!(add(2, &source).unwrap()["revision"], 3);
    // A member cannot also join a different scope.
    assert!(
        enroll(
            temp.path(),
            &temp.path().join("other-control"),
            &[second.as_path()],
            None,
            &source,
            &[]
        )
        .is_err()
    );

    let reopened = resume(temp.path(), &control, &extended);
    assert_eq!(reopened["state"], "open");
    for name in [
        ".runtime-required.json",
        ".admission-required.json",
        ".admission.json",
    ] {
        let path = second.join(name);
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(admission::shared_runtime(&second).is_err(), "{name}");
        // One damaged member denies new admission across the scope.
        for root in [second.as_path(), store.root()] {
            assert_eq!(
                admission::enter(root).err(),
                Some(admission::Refusal::Unavailable),
                "{name}"
            );
        }
        #[cfg(unix)]
        {
            // A link is not this store's own declaration.
            let elsewhere = temp.path().join("moved-declaration");
            fs::write(&elsewhere, &saved).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
            assert!(admission::shared_runtime(&second).is_err(), "{name}");
            fs::remove_file(&path).unwrap();
        }
        fs::write(&path, saved).unwrap();
        assert!(admission::shared_runtime(&second).unwrap().is_some());
        assert!(admission::enter(store.root()).unwrap().is_some());
    }

    #[cfg(unix)]
    {
        let paused = pause(temp.path(), &control, 4);
        let target = temp.path().join("third");
        fs::create_dir(&target).unwrap();
        let link = temp.path().join("third-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            enroll(
                temp.path(),
                &control,
                &[link.as_path()],
                paused["revision"].as_u64(),
                &source,
                &[]
            )
            .is_err()
        );
        assert!(!target.join(".runtime-required.json").exists());
    }
}

#[test]
fn unfinished_work_enrolls_only_against_the_runtime_it_lives_on() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let journal = journal(&store, &owner.reference);
    let bytes = fs::read(&journal).unwrap();
    let control = temp.path().join("control");
    let mut other = source(&req);
    other["instanceId"] = json!("replacement");

    assert!(enroll(temp.path(), &control, &[store.root()], None, &other, &[]).is_err());
    assert!(!store.root().join(".runtime-required.json").exists());
    assert!(admission::shared_runtime(store.root()).unwrap().is_none());

    // While its original owner is still preparing dispatch, a store waits.
    let neon = sibling(&req, "neon", "Review Neon");
    let (preparing, _) = claim_with_runtime(&store, &neon, true).unwrap().1.unwrap();
    let lifetime = store::open_lock(&store.owner_path(&preparing.reference, "lock")).unwrap();
    lifetime.try_lock().unwrap();
    assert!(
        enroll(
            temp.path(),
            &control,
            &[store.root()],
            None,
            &source(&req),
            &[]
        )
        .is_err()
    );
    lifetime.unlock().unwrap();
    preparing
        .advance(
            &store,
            Stage::Closed {
                reason: "closed before dispatch".into(),
            },
        )
        .unwrap();

    // A reviewed historical uncertainty is named by its exact record.
    let bytes_now = fs::read(&journal).unwrap();
    assert_ne!(bytes_now, bytes);
    let retained = json!({"store":store.root(),"operation":owner.reference.operation,"key":owner.reference.key,"recordSha256":hash(&bytes_now),"reason":"Reviewed uncertainty from an earlier editor instance"});
    let mut stale = retained.clone();
    stale["recordSha256"] = json!(hash(&bytes));
    assert!(
        enroll(
            temp.path(),
            &control,
            &[store.root()],
            None,
            &other,
            &[stale]
        )
        .is_err()
    );
    enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &other,
        &[retained],
    )
    .unwrap();
    assert_eq!(fs::read(&journal).unwrap(), bytes_now);
    // The captured instance is history now; it is never a fallback.
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    assert_eq!(resolved.generation, Some(1));
    assert_eq!(resolved.transport.instance_id, "replacement");
    assert_eq!(
        outcome(&store, &owner.reference).unwrap()["status"],
        "uncertain"
    );
    assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
}

#[test]
fn old_references_and_future_routes_share_one_committed_generation() {
    let (temp, store, req) = setup();
    let (owner, old) = sending(&store, &req, "ahp-chat:/original");
    let legacy = binding::resolve(store.root(), &old.route).unwrap();
    assert_eq!(legacy.generation, None);
    assert_eq!(legacy.transport.instance_id, "editor");

    let control = temp.path().join("control");
    let enrolled = enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    let committed = commit(&control, 0, |transport| {
        transport.instance_id = "replacement".into()
    });
    assert_eq!(committed["runtime"]["generation"], 2);
    assert_eq!(committed["revision"], 1);

    let resolved = binding::resolve(store.root(), &old.route).unwrap();
    assert_eq!(resolved.generation, Some(2));
    assert_eq!(resolved.transport.instance_id, "replacement");
    // The journal still says where the action was captured.
    assert_eq!(
        store.lock_ref(&owner.reference).unwrap().record.actions[&req.key].route["instanceId"],
        "editor"
    );

    // Future configuration names the shared runtime, not a per-chat instance.
    let config = req.config.as_ref().unwrap();
    let mut route: Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
    for field in ["cli", "profile", "instanceId"] {
        route.as_object_mut().unwrap().remove(field);
    }
    route["runtime"] = json!("shared");
    fs::write(config, route.to_string()).unwrap();
    let mut state = enrolled.clone();
    state["revision"] = committed["revision"].clone();
    resume(temp.path(), &control, &state);
    let neon = sibling(&req, "neon", "Review Neon");
    let (_, fresh) = claim_with_runtime(&store, &neon, true).unwrap().1.unwrap();
    assert_eq!(fresh.route["instanceId"], "replacement");
    assert_eq!(fresh.route["cli"], old.route["cli"]);
    for field in ["workspace", "provider", "model", "sessionPolicy"] {
        assert_eq!(fresh.route[field], old.route[field], "{field}");
    }
    assert_eq!(
        binding::resolve(store.root(), &fresh.route)
            .unwrap()
            .generation,
        Some(2)
    );

    // A damaged binding is unavailable storage: no captured instance is used,
    // and a new start fails without occupying its address.
    let state_path = control.join("control.json");
    let saved = fs::read(&state_path).unwrap();
    fs::write(&state_path, "damaged").unwrap();
    assert!(binding::resolve(store.root(), &old.route).is_err());
    let mut original = req.original.clone();
    original.call_id = "second-call".into();
    store.prepare(&original, ["fable".into()].into()).unwrap();
    let mut second = sibling(&req, "fable", "Review Fable");
    second.original = original.clone();
    assert!(claim_with_runtime(&store, &second, true).is_err());
    assert_eq!(
        recover(&store, &original).unwrap()["fable"]["status"],
        "not-recorded"
    );
    fs::write(&state_path, saved).unwrap();
    assert!(
        claim_with_runtime(&store, &second, true)
            .unwrap()
            .1
            .is_some()
    );

    // Outside any shared runtime the declaration is a durable route rejection.
    let (_other, unenrolled, plain) = setup();
    fs::write(plain.config.as_ref().unwrap(), route.to_string()).unwrap();
    let (refused, claimed) = claim_with_runtime(&unenrolled, &plain, true).unwrap();
    assert!(claimed.is_none());
    assert_eq!(refused["status"], "rejected");
    assert_eq!(refused["code"], "invalid-route");
}

#[cfg(unix)]
#[tokio::test]
async fn an_enrolled_action_never_contacts_its_captured_editor() {
    use std::os::unix::fs::PermissionsExt;
    let (temp, store, req) = setup();
    // The captured route names a working CLI that records being asked.
    let captured = temp.path().join("captured-editor");
    fs::write(
        &captured,
        "#!/bin/sh\nprintf contacted > \"$0.called\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&captured, fs::Permissions::from_mode(0o700)).unwrap();
    let config = req.config.as_ref().unwrap();
    let mut route: Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
    route["cli"] = json!(captured);
    fs::write(config, route.to_string()).unwrap();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");

    let control = temp.path().join("control");
    enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    // The committed generation names an editor and profile that are not there.
    commit(&control, 0, |transport| {
        transport.cli = temp.path().join("absent-editor");
        transport.profile = temp.path().join("wrong-profile");
    });
    assert!(connect(&store, &action, Role::Observer).await.is_err());
    assert_eq!(
        reconcile(&store, &owner.reference).await.unwrap()["status"],
        "uncertain"
    );
    assert!(!temp.path().join("captured-editor.called").exists());
}

#[tokio::test]
async fn a_checkpoint_describes_one_paused_generation_and_nothing_older() {
    let (temp, store, req) = setup();
    // A population without any saved chat: one durable route rejection.
    let mut unrouted = sibling(&req, "fable", "Review Fable");
    unrouted.config = None;
    assert!(
        claim_with_runtime(&store, &unrouted, true)
            .unwrap()
            .1
            .is_none()
    );
    let control = temp.path().join("control");
    enroll(
        temp.path(),
        &control,
        &[store.root()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    let capture = async |revision: u64| {
        checkpoint::capture(
            &control,
            &write(
                temp.path(),
                "checkpoint.json",
                json!({"version":1,"expectedRevision":revision}),
            ),
        )
        .await
    };
    let switch = async |revision: u64, generation: u64, checkpoint: &Value| {
        checkpoint::switch(
            &control,
            &write(
                temp.path(),
                "switch.json",
                json!({"version":1,"expectedRevision":revision,"expectedGeneration":generation,"checkpoint":checkpoint,"destination":{"cli":temp.path().join("absent-editor"),"profile":temp.path().join("profile"),"instanceId":"next"}}),
            ),
        )
        .await
    };

    let first = capture(0).await.unwrap();
    assert_eq!(first["ready"], true);
    assert_eq!(first["chats"], 0);
    let file = control.join(first["checkpoint"]["file"].as_str().unwrap());
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["runtime"]["generation"], 1);
    assert_eq!(saved["revision"], 0);
    assert_eq!(saved["remoteWritersFrozen"], false);

    // A live owner means the population is not drained; nothing is written.
    let neon = ActionRef::new(req.original.id().unwrap(), "neon".into());
    let lifetime = store::open_lock(&store.owner_path(&neon, "lock")).unwrap();
    lifetime.try_lock().unwrap();
    let blocked = capture(0).await.unwrap();
    assert_eq!(blocked["ready"], false);
    assert!(blocked["checkpoint"].is_null());
    assert_eq!(blocked["blockers"][0]["reason"], "pending-owner-running");
    lifetime.unlock().unwrap();
    drop(lifetime);

    // The compare-and-swap names the exact revision and generation.
    assert!(switch(1, 1, &first["checkpoint"]).await.is_err());
    assert!(switch(0, 2, &first["checkpoint"]).await.is_err());
    // Evidence that no longer matches its recorded digest is not evidence.
    let mut forged = first["checkpoint"].clone();
    forged["sha256"] = json!("0".repeat(64));
    assert!(switch(0, 1, &forged).await.is_err());
    // An unverified destination commits nothing.
    assert!(switch(0, 1, &first["checkpoint"]).await.is_err());

    // Admission reopened, so the first checkpoint no longer describes the
    // source: work may have been accepted since. It is refused before any
    // destination is contacted, and prior evidence is preserved.
    let state = admission::run(AdmissionCommand::Status, &control).unwrap();
    resume(temp.path(), &control, &state);
    let paused = pause(temp.path(), &control, 1);
    assert_eq!(paused["revision"], 2);
    let stale = switch(2, 1, &first["checkpoint"]).await.unwrap_err();
    assert!(stale.contains("fresh checkpoint"), "{stale}");
    let second = capture(2).await.unwrap();
    assert_ne!(second["checkpoint"], first["checkpoint"]);
    assert!(file.exists());
    let state = admission::run(AdmissionCommand::Status, &control).unwrap();
    assert_eq!(state["runtime"]["generation"], 1);
    assert_eq!(state["revision"], 2);
}

/// The host's saved-chat reply for one accepted-turn query.
fn saved_chat(action: &ActionRecord, workspace: &Path, accepted: Value, turns: Value) -> Value {
    json!({
        "session":action.session,"chat":"ahp-chat:/original","provider":"fixture",
        "identity":"saved-identity","availability":{"kind":"available"},"title":"Review",
        "turns":turns,"acceptedTurn":accepted,
        "workspace":{"kind":"folder","workingDirectories":[url::Url::from_file_path(workspace).unwrap().as_str()]}
    })
}

fn matched(action: &ActionRecord, replay: &str, provenance: Value) -> Value {
    json!({"version":1,"acceptedTurnId":action.turn_id,"status":"match","replayTurnId":replay,"provenance":provenance})
}

/// The accepted turn as a saved replay returns it: a different public ID, and
/// fields this client does not know.
fn replayed(action: &ActionRecord, id: &str) -> Value {
    let mut turn = terminal(action);
    turn["id"] = json!(id);
    turn["providerOwned"] = json!({"synthetic":[1, 2, 3]});
    turn
}

#[test]
fn a_saved_mapping_is_identity_kept_beside_the_journal_and_never_a_result() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    let replay = replayed(&action, "replay-7");
    // A different turn with the same prompt is present and proves nothing.
    let distractor = replayed(&action, "replay-3");
    let saved = saved_chat(
        &action,
        temp.path(),
        matched(
            &action,
            "replay-7",
            json!({"kind":"root-event","eventId":"event-7"}),
        ),
        json!([distractor, replay]),
    );
    let Resolution::Match(mapping) =
        evidence::resolve(&action, "ahp-chat:/original", &saved).unwrap()
    else {
        panic!("an exact root-event mapping in the nominated chat must match")
    };
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    evidence::retain(&store, reference, mapping, &resolved).unwrap();
    commit_mapped_acceptance(&store, reference).unwrap();

    // Acceptance is settled; the captured identity is exactly as it was.
    assert_eq!(outcome(&store, reference).unwrap()["status"], "accepted");
    let recorded = store.lock_ref(reference).unwrap().record.actions[&req.key].clone();
    assert_eq!(recorded.turn_id, action.turn_id);
    assert_eq!(recorded.client_seq, 1);
    assert!(recorded.terminal.is_none());

    // The returned turn keeps its own ID and every field.
    let kept: Value =
        serde_json::from_slice(&fs::read(store.evidence_path(reference)).unwrap()).unwrap();
    assert_eq!(kept["replayTurn"], replay);
    assert_ne!(kept["replayTurn"]["id"], kept["acceptedTurnId"]);
    assert_eq!(kept["acceptedTurnId"], action.turn_id);
    assert_eq!(kept["savedChat"]["identity"], "saved-identity");
    assert_eq!(kept["routeDigest"], action.route_digest);

    // Replay state is not terminal evidence: nothing is collectable yet.
    let unknown = result(&store, reference).unwrap();
    assert_eq!(unknown["status"], "unknown");
    assert!(unknown["reason"].as_str().unwrap().contains("identified"));
    let status = runtime::status(&store, reference).unwrap();
    assert_eq!(status["observation"]["state"], "unknown");
    assert_eq!(
        status["observation"]["acceptedTurn"]["replayTurnId"],
        "replay-7"
    );
    assert_eq!(
        status["observation"]["acceptedTurn"]["terminalEvidence"],
        "not-qualified"
    );

    // The first relation stands; a different one is a conflict, not an update.
    let again = |replay_id: &str| {
        let saved = saved_chat(
            &action,
            temp.path(),
            matched(
                &action,
                replay_id,
                json!({"kind":"root-event","eventId":"event-7"}),
            ),
            json!([replayed(&action, replay_id)]),
        );
        let Resolution::Match(mapping) =
            evidence::resolve(&action, "ahp-chat:/original", &saved).unwrap()
        else {
            panic!("fixture mapping must match")
        };
        evidence::retain(&store, reference, mapping, &resolved)
    };
    assert!(again("replay-7").is_ok());
    assert!(again("replay-9").is_err());

    // Evidence that no longer belongs to this action is refused on use.
    let path = store.evidence_path(reference);
    let original = fs::read(&path).unwrap();
    let mut moved = kept.clone();
    moved["session"] = json!("ahp-session:/another");
    fs::write(&path, moved.to_string()).unwrap();
    assert!(evidence::load(&store, reference, &recorded).is_err());
    assert_eq!(
        result(&store, reference).unwrap()["reason"],
        "No retained terminal result."
    );
    fs::write(&path, original).unwrap();

    // The original direct terminal turn remains authoritative, in its shape.
    commit_evidence(&store, reference, &terminal(&action)).unwrap();
    let direct = result(&store, reference).unwrap();
    assert_eq!(direct["status"], "terminal");
    assert_eq!(direct["turn"]["id"], action.turn_id);
    assert_eq!(direct["turnId"], action.turn_id);
    assert!(direct.get("mapping").is_none());
}

#[test]
fn only_the_nominated_scope_and_a_coherent_mapping_resolve() {
    let (temp, store, req) = setup();
    let (_owner, action) = sending(&store, &req, "ahp-chat:/original");
    let chat = "ahp-chat:/original";
    let root_event = json!({"kind":"root-event","eventId":"event-7"});
    let exact = saved_chat(
        &action,
        temp.path(),
        matched(&action, "replay-7", root_event.clone()),
        json!([replayed(&action, "replay-7")]),
    );
    assert!(matches!(
        evidence::resolve(&action, chat, &exact),
        Ok(Resolution::Match(_))
    ));
    // Exact ID equality is the only direct mapping.
    let direct = saved_chat(
        &action,
        temp.path(),
        matched(&action, &action.turn_id, json!({"kind":"direct"})),
        json!([terminal(&action)]),
    );
    assert!(matches!(
        evidence::resolve(&action, chat, &direct),
        Ok(Resolution::Match(_))
    ));
    // The undefined terminal member rides along without being interpreted.
    let mut with_terminal = exact.clone();
    with_terminal["acceptedTurn"]["terminalEvidence"] = json!({"kind":"unconfirmed"});
    assert!(matches!(
        evidence::resolve(&action, chat, &with_terminal),
        Ok(Resolution::Match(_))
    ));

    // An identical prompt in the chat never stands in for a missing mapping.
    for status in ["unresolved", "ambiguous"] {
        let saved = saved_chat(
            &action,
            temp.path(),
            json!({"version":1,"acceptedTurnId":action.turn_id,"status":status}),
            json!([replayed(&action, "replay-7")]),
        );
        assert!(!matches!(
            evidence::resolve(&action, chat, &saved),
            Ok(Resolution::Match(_)) | Err(_)
        ));
        let mut leaking = saved;
        leaking["acceptedTurn"]["replayTurnId"] = json!("replay-7");
        assert!(evidence::resolve(&action, chat, &leaking).is_err());
    }

    let rejected = |change: &dyn Fn(&mut Value), why: &str| {
        let mut saved = exact.clone();
        change(&mut saved);
        assert!(evidence::resolve(&action, chat, &saved).is_err(), "{why}");
    };
    rejected(
        &|saved| saved["session"] = json!("ahp-session:/other"),
        "session",
    );
    rejected(&|saved| saved["chat"] = json!("ahp-chat:/other"), "chat");
    rejected(&|saved| saved["provider"] = json!("other"), "provider");
    rejected(&|saved| saved["identity"] = json!(""), "saved identity");
    rejected(
        &|saved| saved["workspace"] = json!({"kind":"none"}),
        "no workspace",
    );
    rejected(
        &|saved| saved["workspace"]["workingDirectories"] = json!(["file:///elsewhere"]),
        "workspace",
    );
    rejected(
        &|saved| {
            saved.as_object_mut().unwrap().remove("acceptedTurn");
        },
        "a plain saved-chat read answers no accepted-turn query",
    );
    rejected(
        &|saved| saved["acceptedTurn"]["acceptedTurnId"] = json!("another-accepted-turn"),
        "different query",
    );
    for version in [json!(2), json!("1"), json!(1.5), json!(true), Value::Null] {
        rejected(
            &|saved| saved["acceptedTurn"]["version"] = version.clone(),
            "version",
        );
    }
    rejected(
        &|saved| saved["acceptedTurn"]["status"] = json!("resolved"),
        "status",
    );
    rejected(
        &|saved| saved["acceptedTurn"]["inferredFrom"] = json!("prompt"),
        "unsupported field",
    );
    for provenance in [
        json!({"kind":"root-event"}),
        json!({"kind":"root-event","eventId":""}),
        json!({"kind":"root-event","eventId":"event-7","ordinal":4}),
        json!({"kind":"prompt-equality"}),
        // A direct claim for a different public ID contradicts itself.
        json!({"kind":"direct"}),
        // This action was recorded on its session's root chat. A child
        // relation, however complete, is a different scope.
        json!({"kind":"child-event","eventId":"event-7","parentChat":"ahp-chat:/parent","spawnToolCallId":"call-1"}),
        json!({"kind":"child-event","eventId":"event-7","parentChat":chat,"spawnToolCallId":"call-1"}),
        json!({"kind":"child-event","eventId":"event-7"}),
    ] {
        rejected(
            &|saved| saved["acceptedTurn"]["provenance"] = provenance.clone(),
            "provenance",
        );
    }
    rejected(
        &|saved| {
            saved["acceptedTurn"]["replayTurnId"] = json!(action.turn_id);
            saved["turns"] = json!([terminal(&action)]);
        },
        "an event mapping for the accepted ID itself",
    );
    rejected(
        &|saved| saved["acceptedTurn"]["replayTurnId"] = json!("absent"),
        "no returned turn",
    );
    rejected(
        &|saved| {
            saved["turns"] = json!([replayed(&action, "replay-7"), replayed(&action, "replay-7")])
        },
        "two returned turns",
    );
    rejected(
        &|saved| saved["turns"][0]["message"]["text"] = json!("A different prompt"),
        "prompt safeguard",
    );
    rejected(
        &|saved| saved["turns"][0]["message"]["model"]["id"] = json!("another-model"),
        "model safeguard",
    );
    rejected(&|saved| saved["turns"] = Value::Null, "no history");

    // Nothing rejected above left evidence or changed the action.
    let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
    assert!(!store.evidence_path(&reference).exists());
    assert_eq!(outcome(&store, &reference).unwrap()["status"], "uncertain");
}

#[tokio::test]
async fn recovery_takes_only_a_free_lease_for_accepted_unfinished_work() {
    let (temp, _legacy, req) = setup();
    let root = temp.path().join("registered");
    let control = temp.path().join("control");
    let enrolled = enroll(
        temp.path(),
        &control,
        &[root.as_path()],
        None,
        &source(&req),
        &[],
    )
    .unwrap();
    resume(temp.path(), &control, &enrolled);
    let store = Store::new(&root);
    store
        .prepare(&req.original, ["fable".into(), "neon".into()].into())
        .unwrap();
    let (owner, _) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    runtime::Health::default().save(&store, reference).unwrap();
    let journal = journal(&store, reference);
    let health = store.owner_path(reference, "json");
    let bytes = (fs::read(&journal).unwrap(), fs::read(&health).unwrap());

    // A live owner is reported and left alone.
    let lifetime = store::open_lock(&store.owner_path(reference, "lock")).unwrap();
    lifetime.try_lock().unwrap();
    assert_eq!(
        service::serve_recovered(&store, reference).await.unwrap()["service"],
        "owner-alive"
    );
    assert_eq!(
        (fs::read(&journal).unwrap(), fs::read(&health).unwrap()),
        bytes
    );
    lifetime.unlock().unwrap();
    drop(lifetime);

    // An uncertain send has no exact evidence here, because its bound runtime
    // cannot be reached. It stays uncertain, unserved and undispatchable.
    let refused = service::serve_recovered(&store, reference).await.unwrap();
    assert_eq!(refused["service"], "refused");
    assert_eq!(refused["outcome"], "host-unavailable");
    assert_eq!(fs::read(&journal).unwrap(), bytes.0);
    assert_eq!(outcome(&store, reference).unwrap()["status"], "uncertain");
    assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
    let status = runtime::status(&store, reference).unwrap();
    assert_eq!(status["owner"]["state"], "needs-recovery");
    assert_eq!(status["owner"]["recovery"]["outcome"], "host-unavailable");
    assert!(status["owner"].get("service").is_none());
    // The lease was released: a later attempt can take it again.
    assert_eq!(
        service::serve_recovered(&store, reference).await.unwrap()["service"],
        "refused"
    );

    // A claim that never reached its send intent is not evidence of anything.
    let neon = sibling(&req, "neon", "Review Neon");
    let (unsent, _) = claim_with_runtime(&store, &neon, true).unwrap().1.unwrap();
    runtime::Health::default()
        .save(&store, &unsent.reference)
        .unwrap();
    let before = fs::read(journal.as_path()).unwrap();
    let uncertain = service::serve_recovered(&store, &unsent.reference)
        .await
        .unwrap();
    assert_eq!(uncertain["outcome"], "uncertain");
    assert_eq!(fs::read(&journal).unwrap(), before);
    assert!(claim_with_runtime(&store, &neon, true).unwrap().1.is_none());

    // Settled work gets no service worker and no health change.
    unsent
        .advance(
            &store,
            Stage::Closed {
                reason: "closed before dispatch".into(),
            },
        )
        .unwrap();
    let health = fs::read(store.owner_path(&unsent.reference, "json")).unwrap();
    assert_eq!(
        service::serve_recovered(&store, &unsent.reference)
            .await
            .unwrap()["service"],
        "not-needed"
    );
    assert_eq!(
        fs::read(store.owner_path(&unsent.reference, "json")).unwrap(),
        health
    );

    // Recovery is a coordinator operation over registered stores only.
    let (_other, unregistered, plain) = setup();
    let (stranded, _) = sending(&unregistered, &plain, "ahp-chat:/original");
    assert!(
        service::serve_recovered(&unregistered, &stranded.reference)
            .await
            .is_err()
    );
}
