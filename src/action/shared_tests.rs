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

fn handoff(reference: &ActionRef) -> service::Handoff {
    service::Handoff {
        action: reference.clone(),
    }
}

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
        predecessor: None,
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

    // The record that justified this generation is part of the binding. With
    // it altered or gone the binding is unavailable, not the captured editor.
    let evidence = control.join(committed["runtime"]["evidence"]["file"].as_str().unwrap());
    let recorded = fs::read(&evidence).unwrap();
    fs::write(&evidence, "{}").unwrap();
    assert!(binding::resolve(store.root(), &old.route).is_err());
    assert!(admission::shared_runtime(store.root()).is_err());
    fs::remove_file(&evidence).unwrap();
    assert!(binding::resolve(store.root(), &fresh.route).is_err());
    fs::write(&evidence, recorded).unwrap();
    assert_eq!(
        binding::resolve(store.root(), &old.route)
            .unwrap()
            .generation,
        Some(2)
    );

    // Unavailable admission closes this original request before resolving a
    // route. Its durable refusal survives repair; no captured instance is used.
    let state_path = control.join("control.json");
    let saved = fs::read(&state_path).unwrap();
    fs::write(&state_path, "damaged").unwrap();
    assert!(binding::resolve(store.root(), &old.route).is_err());
    let mut original = req.original.clone();
    original.call_id = "second-call".into();
    store.prepare(&original, ["fable".into()].into()).unwrap();
    let mut second = sibling(&req, "fable", "Review Fable");
    second.original = original.clone();
    let (refused, claimed) = claim_with_runtime(&store, &second, true).unwrap();
    assert!(claimed.is_none());
    assert_eq!(refused["status"], "not-dispatched");
    assert_eq!(
        recover(&store, &original).unwrap()["fable"]["status"],
        "not-dispatched"
    );
    fs::write(&state_path, saved).unwrap();
    assert!(
        claim_with_runtime(&store, &second, true)
            .unwrap()
            .1
            .is_none()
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
    assert_eq!(saved["comparison"], "host-recovery-identity-v1");
    // Drained journals are not a claim about the host's live activity.
    assert_eq!(saved["remoteActivity"]["observed"], false);
    assert_eq!(first["remoteActivity"]["observed"], false);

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

/// A match whose terminal evidence the host could not confirm.
fn matched(action: &ActionRecord, replay: &str, provenance: Value) -> Value {
    json!({"version":1,"acceptedTurnId":action.turn_id,"status":"match","replayTurnId":replay,"provenance":provenance,"terminalEvidence":{"kind":"unconfirmed"}})
}

/// A match carrying the original accepted turn the host recorded at its end.
fn recorded(action: &ActionRecord, replay: &str, provenance: Value, turn: Value) -> Value {
    let mut accepted = matched(action, replay, provenance);
    accepted["terminalEvidence"] =
        json!({"kind":"recorded-accepted-terminal","digest":"a".repeat(64),"turn":turn});
    accepted
}

/// The accepted turn as a saved replay returns it: a different public ID, a
/// state the replay chose, and fields this client does not know.
fn replayed(action: &ActionRecord, id: &str, state: &str) -> Value {
    let mut turn = terminal(action);
    turn["id"] = json!(id);
    turn["state"] = json!(state);
    turn["providerOwned"] = json!({"synthetic":[1, 2, 3]});
    turn
}

/// The persisted user event a returned root turn carries as its public ID.
fn root_event(replay: &str) -> Value {
    json!({"kind":"root-event","eventId":replay})
}

#[test]
fn a_replayed_terminal_state_settles_acceptance_but_never_a_result() {
    let (_temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    // The exact turn, terminal-looking, seen by a process that did not watch
    // it run on a host that records terminal evidence.
    commit_observed(&store, reference, &terminal(&action), Trust::Identity).unwrap();
    assert_eq!(outcome(&store, reference).unwrap()["status"], "accepted");
    assert_eq!(result(&store, reference).unwrap()["status"], "unknown");
    assert!(
        store.lock_ref(reference).unwrap().record.actions[&req.key]
            .terminal
            .is_none()
    );
    // A mismatched turn is still not evidence at either level of trust.
    let mut other = terminal(&action);
    other["id"] = json!("another-turn");
    assert!(commit_observed(&store, reference, &other, Trust::Identity).is_err());
    // The process that dispatched or watched the turn may retain its end.
    commit_observed(&store, reference, &terminal(&action), Trust::Terminal).unwrap();
    assert_eq!(result(&store, reference).unwrap()["status"], "terminal");
}

#[test]
fn a_saved_match_is_identity_and_only_recorded_evidence_is_a_result() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    let chat = "ahp-chat:/original";
    // The replay presents the interrupted turn as cancelled.
    let replay = replayed(&action, "replay-7", "cancelled");
    // A different turn with the same prompt is present and proves nothing.
    let distractor = replayed(&action, "replay-3", "complete");
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    let retain = |accepted: Value, turns: Value| {
        let saved = saved_chat(&action, temp.path(), accepted, turns);
        match evidence::resolve(&action, chat, &saved)? {
            Resolution::Match(mapping) => evidence::retain(&store, reference, mapping, &resolved),
            _ => Err("fixture mapping must match".into()),
        }
    };

    retain(
        matched(&action, "replay-7", root_event("replay-7")),
        json!([distractor, replay]),
    )
    .unwrap();
    // Acceptance is settled; the captured identity is exactly as it was.
    assert_eq!(outcome(&store, reference).unwrap()["status"], "accepted");
    let accepted = store.lock_ref(reference).unwrap().record.actions[&req.key].clone();
    assert_eq!(accepted.turn_id, action.turn_id);
    assert_eq!(accepted.client_seq, 1);
    assert!(accepted.terminal.is_none());
    // The returned turn keeps its own ID and every field, beside the journal.
    let kept: Value =
        serde_json::from_slice(&fs::read(store.evidence_path(reference)).unwrap()).unwrap();
    assert_eq!(kept["replayTurn"], replay);
    assert_ne!(kept["replayTurn"]["id"], kept["acceptedTurnId"]);
    assert_eq!(kept["acceptedTurnId"], action.turn_id);
    assert_eq!(kept["savedChat"]["identity"], "saved-identity");
    assert_eq!(kept["routeDigest"], action.route_digest);

    // Unconfirmed: the replay is an observation with its partial output.
    let unknown = result(&store, reference).unwrap();
    assert_eq!(unknown["status"], "unknown");
    assert_eq!(
        unknown["completion"],
        json!({"status":"unknown","evidence":{"source":"unavailable"}})
    );
    assert_eq!(unknown["savedReplay"]["turn"], replay);
    assert_eq!(unknown["savedReplay"]["terminalEvidence"], "unconfirmed");
    assert_eq!(unknown["savedReplay"]["replayState"], "cancelled");
    let status = runtime::status(&store, reference).unwrap();
    assert_eq!(status["observation"]["state"], "unknown");
    assert!(status["observation"]["terminalState"].is_null());
    assert_eq!(
        status["observation"]["acceptedTurn"]["replayTurnId"],
        "replay-7"
    );
    assert_eq!(
        status["observation"]["acceptedTurn"]["terminalEvidence"],
        "unconfirmed"
    );

    // The relation never changes; a different one is a conflict.
    assert!(
        retain(
            matched(&action, "replay-9", root_event("replay-9")),
            json!([replayed(&action, "replay-9", "complete")]),
        )
        .is_err()
    );
    // Evidence that no longer belongs to this action is refused on use.
    let path = store.evidence_path(reference);
    let original = fs::read(&path).unwrap();
    let mut moved = kept.clone();
    moved["session"] = json!("ahp-session:/another");
    fs::write(&path, moved.to_string()).unwrap();
    assert!(evidence::load(&store, reference, &accepted).is_err());
    assert_eq!(
        result(&store, reference).unwrap(),
        json!({"status":"unknown","reason":"No retained terminal result.","completion":{"status":"unknown","evidence":{"source":"unavailable"}}})
    );
    fs::write(&path, original).unwrap();

    // The host recorded the original accepted turn when it ended: complete,
    // under the accepted ID. That is the result. The replay stays cancelled,
    // separate and untouched, and the difference is explicit.
    retain(
        recorded(
            &action,
            "replay-7",
            root_event("replay-7"),
            terminal(&action),
        ),
        json!([replay]),
    )
    .unwrap();
    let collected = result(&store, reference).unwrap();
    assert_eq!(collected["status"], "terminal");
    assert_eq!(collected["turn"], terminal(&action));
    assert_eq!(collected["turnId"], action.turn_id);
    assert_eq!(
        collected["evidence"]["source"],
        "recorded-accepted-terminal"
    );
    assert_eq!(collected["evidence"]["replayTurnId"], "replay-7");
    assert_eq!(collected["evidence"]["replayState"], "cancelled");
    assert_eq!(collected["evidence"]["digest"], "a".repeat(64));
    let kept: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(kept["replayTurn"], replay);
    let status = runtime::status(&store, reference).unwrap();
    assert_eq!(status["observation"]["state"], "terminal");
    assert_eq!(status["observation"]["terminalState"], "complete");
    // The journal's one terminal slot holds the accepted ID, as always.
    assert_eq!(
        store.lock_ref(reference).unwrap().record.actions[&req.key]
            .terminal
            .as_ref()
            .unwrap()["id"],
        action.turn_id
    );
}

#[test]
fn a_directly_retained_result_stays_first() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    commit_evidence(&store, reference, &terminal(&action)).unwrap();
    let direct = result(&store, reference).unwrap();
    assert!(direct.get("evidence").is_none());

    // A later host record that disagrees does not replace what was retained.
    let mut later = terminal(&action);
    later["state"] = json!("error");
    let saved = saved_chat(
        &action,
        temp.path(),
        recorded(&action, "replay-7", root_event("replay-7"), later),
        json!([replayed(&action, "replay-7", "error")]),
    );
    let Resolution::Match(mapping) =
        evidence::resolve(&action, "ahp-chat:/original", &saved).unwrap()
    else {
        panic!("fixture mapping must match")
    };
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    evidence::retain(&store, reference, mapping, &resolved).unwrap();
    assert_eq!(result(&store, reference).unwrap(), direct);
}

#[test]
fn a_direct_saved_match_allows_one_replayed_newline_but_keeps_terminal_exact() {
    let (temp, store, mut req) = setup();
    req.prompt.push_str("\n\n");
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    let chat = "ahp-chat:/original";
    let mut replay = replayed(&action, &action.turn_id, "cancelled");
    replay["message"]["text"] = json!(action.request.prompt.strip_suffix('\n').unwrap());
    let mut saved = saved_chat(
        &action,
        temp.path(),
        matched(&action, &action.turn_id, json!({"kind":"direct"})),
        json!([replay]),
    );
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    let Resolution::Match(mapping) = evidence::resolve(&action, chat, &saved).unwrap() else {
        panic!("the exact direct match must survive replay's one omitted newline")
    };
    evidence::retain(&store, reference, mapping, &resolved).unwrap();
    let observed = result(&store, reference).unwrap();
    assert_eq!(observed["status"], "unknown");
    assert_eq!(observed["savedReplay"]["turn"], replay);

    // This is a replay safeguard after identity, not whitespace normalization
    // or a substitute for the producer's exact direct-ID relation.
    let mut more_missing = saved.clone();
    more_missing["turns"][0]["message"]["text"] =
        json!(action.request.prompt.trim_end_matches('\n'));
    assert!(evidence::resolve(&action, chat, &more_missing).is_err());
    let mut other_id = saved.clone();
    other_id["acceptedTurn"]["replayTurnId"] = json!("another-turn");
    other_id["turns"][0]["id"] = json!("another-turn");
    assert!(evidence::resolve(&action, chat, &other_id).is_err());

    // The original accepted terminal is not a replay and still needs the
    // submitted prompt's exact bytes, including both newlines.
    saved["acceptedTurn"] = recorded(
        &action,
        &action.turn_id,
        json!({"kind":"direct"}),
        terminal(&action),
    );
    let mut truncated_terminal = saved.clone();
    truncated_terminal["acceptedTurn"]["terminalEvidence"]["turn"]["message"]["text"] =
        replay["message"]["text"].clone();
    assert!(evidence::resolve(&action, chat, &truncated_terminal).is_err());
    let Resolution::Match(mapping) = evidence::resolve(&action, chat, &saved).unwrap() else {
        panic!("the recorded original terminal must match")
    };
    evidence::retain(&store, reference, mapping, &resolved).unwrap();
    let collected = result(&store, reference).unwrap();
    assert_eq!(collected["turn"], terminal(&action));
    assert_eq!(
        collected["evidence"]["source"],
        "recorded-accepted-terminal"
    );
}

#[test]
fn a_saved_terminal_mapping_survives_a_racing_unconfirmed_match() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    let chat = "ahp-chat:/original";
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    let resolve = |accepted: Value, replay: Value| {
        let saved = saved_chat(&action, temp.path(), accepted, json!([replay]));
        let Resolution::Match(mapping) = evidence::resolve(&action, chat, &saved).unwrap() else {
            panic!("fixture mapping must match")
        };
        mapping
    };
    // The passive reader resolved its answer before another reader retained
    // the original terminal. Its delayed write must not downgrade that result.
    let stale = resolve(
        matched(&action, &action.turn_id, root_event(&action.turn_id)),
        replayed(&action, &action.turn_id, "error"),
    );
    let completed = resolve(
        recorded(
            &action,
            &action.turn_id,
            root_event(&action.turn_id),
            terminal(&action),
        ),
        replayed(&action, &action.turn_id, "cancelled"),
    );
    evidence::retain(&store, reference, completed, &resolved).unwrap();
    let before = result(&store, reference).unwrap();
    let observation = runtime::status(&store, reference).unwrap()["observation"].clone();
    let mapping_bytes = fs::read(store.evidence_path(reference)).unwrap();
    let journal_bytes = fs::read(journal(&store, reference)).unwrap();
    evidence::retain(&store, reference, stale, &resolved).unwrap();
    assert_eq!(result(&store, reference).unwrap(), before);
    assert_eq!(
        runtime::status(&store, reference).unwrap()["observation"],
        observation
    );
    assert_eq!(
        fs::read(store.evidence_path(reference)).unwrap(),
        mapping_bytes
    );
    assert_eq!(fs::read(journal(&store, reference)).unwrap(), journal_bytes);

    // Settled work still diagnoses contradictory identity evidence. The
    // terminal guard must follow the existing mapping-conflict check.
    for (replay_id, provenance) in [
        ("another-replay", root_event("another-replay")),
        (action.turn_id.as_str(), json!({"kind":"direct"})),
    ] {
        let conflicting = resolve(
            matched(&action, replay_id, provenance),
            replayed(&action, replay_id, "cancelled"),
        );
        assert_eq!(
            evidence::retain(&store, reference, conflicting, &resolved).unwrap_err(),
            "a different mapping is already retained for this action"
        );
        assert_eq!(
            fs::read(store.evidence_path(reference)).unwrap(),
            mapping_bytes
        );
        assert_eq!(result(&store, reference).unwrap(), before);
    }
}

#[test]
fn a_live_terminal_prevents_a_racing_saved_mapping_from_attaching() {
    let (temp, store, req) = setup();
    let (owner, action) = sending(&store, &req, "ahp-chat:/original");
    let reference = &owner.reference;
    let saved = saved_chat(
        &action,
        temp.path(),
        matched(&action, "replay-7", root_event("replay-7")),
        json!([replayed(&action, "replay-7", "cancelled")]),
    );
    let Resolution::Match(stale) =
        evidence::resolve(&action, "ahp-chat:/original", &saved).unwrap()
    else {
        panic!("fixture mapping must match")
    };
    let resolved = binding::resolve(store.root(), &action.route).unwrap();
    commit_evidence(&store, reference, &terminal(&action)).unwrap();
    let before = result(&store, reference).unwrap();
    let observation = runtime::status(&store, reference).unwrap()["observation"].clone();
    let journal_bytes = fs::read(journal(&store, reference)).unwrap();
    assert!(!store.evidence_path(reference).exists());
    evidence::retain(&store, reference, stale, &resolved).unwrap();
    assert!(!store.evidence_path(reference).exists());
    assert_eq!(result(&store, reference).unwrap(), before);
    assert_eq!(
        runtime::status(&store, reference).unwrap()["observation"],
        observation
    );
    assert_eq!(fs::read(journal(&store, reference)).unwrap(), journal_bytes);
}

#[test]
fn only_the_nominated_scope_and_a_coherent_answer_resolve() {
    let (temp, store, req) = setup();
    let (_owner, action) = sending(&store, &req, "ahp-chat:/original");
    let chat = "ahp-chat:/original";
    let exact = saved_chat(
        &action,
        temp.path(),
        recorded(
            &action,
            "replay-7",
            root_event("replay-7"),
            terminal(&action),
        ),
        json!([replayed(&action, "replay-7", "complete")]),
    );
    assert!(matches!(
        evidence::resolve(&action, chat, &exact),
        Ok(Resolution::Match(_))
    ));
    // Exact ID equality is the only direct mapping, and even then a replayed
    // terminal state needs the host's evidence.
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

    // An identical prompt in the chat never stands in for a missing mapping.
    for status in ["unresolved", "ambiguous"] {
        let saved = saved_chat(
            &action,
            temp.path(),
            json!({"version":1,"acceptedTurnId":action.turn_id,"status":status}),
            json!([replayed(&action, "replay-7", "complete")]),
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
        json!({"kind":"root-event","eventId":"replay-7","ordinal":4}),
        // The event must be the one the returned turn carries.
        json!({"kind":"root-event","eventId":"another-event"}),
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
        "an event relation naming a turn other than the one returned",
    );
    // The host may hold a real event relation whose ID coincides with the
    // accepted ID. That is the host's relation to state, not a contradiction.
    let mut coinciding = exact.clone();
    coinciding["acceptedTurn"]["replayTurnId"] = json!(action.turn_id);
    coinciding["acceptedTurn"]["provenance"] = root_event(&action.turn_id);
    coinciding["turns"] = json!([terminal(&action)]);
    assert!(matches!(
        evidence::resolve(&action, chat, &coinciding),
        Ok(Resolution::Match(_))
    ));
    rejected(
        &|saved| saved["acceptedTurn"]["replayTurnId"] = json!("absent"),
        "no returned turn",
    );
    rejected(
        &|saved| {
            saved["turns"] = json!([
                replayed(&action, "replay-7", "complete"),
                replayed(&action, "replay-7", "complete")
            ])
        },
        "two returned turns",
    );
    rejected(
        &|saved| saved["turns"][0]["message"]["text"] = json!("A different prompt"),
        "prompt safeguard",
    );
    rejected(&|saved| saved["turns"] = Value::Null, "no history");

    // Every match states its terminal evidence, in one of two closed forms.
    rejected(
        &|saved| {
            saved["acceptedTurn"]
                .as_object_mut()
                .unwrap()
                .remove("terminalEvidence");
        },
        "missing terminal evidence",
    );
    let mut replay_as_result = replayed(&action, "replay-7", "complete");
    replay_as_result["providerOwned"] = Value::Null;
    let mut active = terminal(&action);
    active.as_object_mut().unwrap().remove("state");
    let mut other_prompt = terminal(&action);
    other_prompt["message"]["text"] = json!("A different prompt");
    let mut other_model = terminal(&action);
    other_model["message"]["model"]["id"] = json!("another-model");
    let digest = "a".repeat(64);
    for evidence in [
        json!({"kind":"provider-event"}),
        json!({"kind":"unconfirmed","turn":terminal(&action)}),
        json!({"kind":"recorded-accepted-terminal","turn":terminal(&action)}),
        // The fingerprint is opaque, but it has a SHA-256 fingerprint's form.
        json!({"kind":"recorded-accepted-terminal","digest":"","turn":terminal(&action)}),
        json!({"kind":"recorded-accepted-terminal","digest":"a","turn":terminal(&action)}),
        json!({"kind":"recorded-accepted-terminal","digest":"z".repeat(64),"turn":terminal(&action)}),
        json!({"kind":"recorded-accepted-terminal","digest":digest,"turn":terminal(&action),"replay":true}),
        // The recorded turn is the original: it carries the accepted ID, is
        // terminal, and is this action's exact prompt and model. A replayed
        // turn offered in its place is not that.
        json!({"kind":"recorded-accepted-terminal","digest":digest,"turn":replay_as_result}),
        json!({"kind":"recorded-accepted-terminal","digest":digest,"turn":active}),
        json!({"kind":"recorded-accepted-terminal","digest":digest,"turn":other_prompt}),
        json!({"kind":"recorded-accepted-terminal","digest":digest,"turn":other_model}),
        Value::Null,
    ] {
        rejected(
            &|saved| saved["acceptedTurn"]["terminalEvidence"] = evidence.clone(),
            "terminal evidence",
        );
    }

    // Nothing rejected above left evidence or changed the action.
    let reference = ActionRef::new(req.original.id().unwrap(), req.key.clone());
    assert!(!store.evidence_path(&reference).exists());
    assert_eq!(outcome(&store, &reference).unwrap()["status"], "uncertain");

    // The host's comparison of a chat is used only as a complete, closed
    // version 1 answer about the nominated chat.
    let config = crate::assignment::profile::Config::from_route(action.route.clone()).unwrap();
    let mut compared = exact.clone();
    assert!(evidence::recovery_identity(&compared).is_err());
    compared["recoveryIdentity"] = json!({"version":1,"digest":"b".repeat(64)});
    assert_eq!(
        evidence::recovery_identity(&compared).unwrap(),
        "b".repeat(64)
    );
    assert!(
        evidence::nominated(&compared, &action.session, chat, Some("fixture"), &config).is_ok()
    );
    assert!(
        evidence::nominated(&compared, &action.session, "ahp-chat:/other", None, &config).is_err()
    );
    for identity in [
        json!({"version":2,"digest":"durable-digest"}),
        json!({"version":1,"digest":""}),
        json!({"version":1,"digest":"durable-digest"}),
        json!({"version":1,"digest":"a".repeat(63)}),
        json!({"version":1,"digest":"a".repeat(65)}),
        json!({"version":1,"digest":"z".repeat(64)}),
        json!({"version":1}),
        json!({"version":1,"digest":"durable-digest","turns":3}),
        json!("durable-digest"),
    ] {
        compared["recoveryIdentity"] = identity;
        assert!(evidence::recovery_identity(&compared).is_err());
    }
}

#[test]
fn a_new_empty_store_joins_on_first_use_and_a_populated_one_never_does() {
    let (temp, store, req) = setup();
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
    let opened = resume(temp.path(), &control, &enrolled);
    assert_eq!(opened["revision"], 1);

    // A populated store is never brought in by a caller's first use.
    let (_other, populated, _) = setup();
    assert!(admission::join(populated.root(), &control).is_err());
    assert!(
        admission::shared_runtime(populated.root())
            .unwrap()
            .is_none()
    );

    // An interrupted join leaves only this store refusing; members work.
    let fresh = temp.path().join("fresh");
    fs::create_dir(&fresh).unwrap();
    fs::copy(
        store.root().join(".runtime-required.json"),
        fresh.join(".runtime-required.json"),
    )
    .unwrap();
    assert!(admission::shared_runtime(&fresh).is_err());
    assert_eq!(
        admission::enter(&fresh).err(),
        Some(admission::Refusal::Unavailable)
    );
    assert!(admission::enter(store.root()).unwrap().is_some());

    // The same first use completes it, additively, and advances the revision.
    admission::join(&fresh, &control).unwrap();
    let state = admission::run(AdmissionCommand::Status, &control).unwrap();
    assert_eq!(state["revision"], 2);
    assert_eq!(state["state"], "open");
    assert_eq!(state["stores"].as_array().unwrap().len(), 2);
    assert_eq!(state["runtime"]["generation"], 1);
    assert_eq!(
        admission::shared_runtime(&fresh)
            .unwrap()
            .unwrap()
            .generation,
        1
    );
    assert!(admission::enter(store.root()).unwrap().is_some());
    // Repeating it, as every later prepare does, changes nothing.
    admission::join(&fresh, &control).unwrap();
    assert_eq!(
        admission::run(AdmissionCommand::Status, &control).unwrap(),
        state
    );
    // A store cannot be claimed by a second control.
    let other_control = temp.path().join("other-control");
    let (_third, unrelated, other_req) = setup();
    enroll(
        temp.path(),
        &other_control,
        &[unrelated.root()],
        None,
        &source(&other_req),
        &[],
    )
    .unwrap();
    assert!(admission::join(&fresh, &other_control).is_err());

    // During a pause a new store still becomes a member, so its first start
    // is refused like any member's. The join makes an earlier checkpoint
    // stale instead of leaving the store outside it.
    let paused = pause(temp.path(), &control, 2);
    let late = temp.path().join("late");
    admission::join(&late, &control).unwrap();
    let state = admission::run(AdmissionCommand::Status, &control).unwrap();
    assert_eq!(state["revision"], 4);
    assert_eq!(state["state"], "paused");
    assert_eq!(state["pause"], paused["pause"]);
    assert_eq!(
        admission::enter(&late).err(),
        Some(admission::Refusal::Paused)
    );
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
        service::serve_recovered(&store, &handoff(reference))
            .await
            .unwrap()["service"],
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
    let refused = service::serve_recovered(&store, &handoff(reference))
        .await
        .unwrap();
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
        service::serve_recovered(&store, &handoff(reference))
            .await
            .unwrap()["service"],
        "refused"
    );

    // A claim that never reached its send intent is not evidence of anything.
    let neon = sibling(&req, "neon", "Review Neon");
    let (unsent, _) = claim_with_runtime(&store, &neon, true).unwrap().1.unwrap();
    runtime::Health::default()
        .save(&store, &unsent.reference)
        .unwrap();
    let before = fs::read(journal.as_path()).unwrap();
    let uncertain = service::serve_recovered(&store, &handoff(&unsent.reference))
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
        service::serve_recovered(&store, &handoff(&unsent.reference))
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
        service::serve_recovered(&unregistered, &handoff(&stranded.reference))
            .await
            .is_err()
    );
}
