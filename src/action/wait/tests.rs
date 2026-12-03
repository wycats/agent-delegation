use super::*;
use tempfile::TempDir;
use tokio::time::advance;

struct Fixture {
    _temp: TempDir,
    store: Store,
    reference: ActionRef,
    action: ActionRecord,
    owner_lock: Option<File>,
    health: Value,
}
impl Fixture {
    fn new() -> Self {
        let (temp, store, req) = super::super::tests::setup();
        let (owner, _) = claim(&store, &req).unwrap().1.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/review".into(),
                },
            )
            .unwrap();
        let (action, _) = owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/review".into(),
                },
            )
            .unwrap();
        let mut active = super::super::tests::terminal(&action);
        active.as_object_mut().unwrap().remove("state");
        commit_evidence(&store, &owner.reference, &active).unwrap();
        let owner_lock = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        owner_lock.lock().unwrap();
        let health = json!({"pid":std::process::id(),"connected":true,"skills":true,
            "observed":true,"resourceReads":0,"lastResourceReadAt":null,
            "pendingApprovals":0,"inputNeeded":false,"attentionDigest":null,
            "updatedAt":"2026-12-03T00:00:00Z","detail":null,
            "observedAt":"2026-12-03T00:00:00Z","lastChangedAt":"2026-12-03T00:00:00Z",
            "observedTurnDigest":hash(serde_json::to_string(&active).unwrap().as_bytes())});
        let f = Self {
            _temp: temp,
            store,
            reference: owner.reference,
            action,
            owner_lock: Some(owner_lock),
            health,
        };
        f.save_health();
        f
    }
    fn save_health(&self) {
        store::save(
            &self.store.owner_path(&self.reference, "json"),
            &self.health,
        )
        .unwrap()
    }
    fn request(&self, after: Option<&str>) -> Wait {
        Wait {
            action: self.reference.clone(),
            subscription: "review".into(),
            after_cursor: after.map(str::to_owned),
            signals: vec![],
            checkpoint_at: None,
        }
    }
    fn spawn(&self, request: Wait) -> tokio::task::JoinHandle<Result<Value>> {
        let store = Store::new(self.store.root());
        tokio::spawn(async move { run(&store, request).await })
    }
    fn journal(&self) -> Vec<u8> {
        fs::read(
            self.store
                .root()
                .join(&self.reference.operation)
                .join("record.json"),
        )
        .unwrap()
    }
}
async fn tick() {
    advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn thirty_minutes_of_heartbeats_do_not_return_to_the_model_but_completion_does() {
    let mut f = Fixture::new();
    let original = f.journal();
    let observer = f.spawn(f.request(None));
    tokio::task::yield_now().await;
    for second in 1..=1800 {
        let minute = second / 60;
        // These changed on every old polling loop. They convey activity, not
        // a question or a result requiring another model turn.
        f.health["updatedAt"] = json!(format!("heartbeat-{minute}"));
        f.health["observedAt"] = json!(format!("observation-{minute}"));
        f.health["lastChangedAt"] = json!(format!("output-{minute}"));
        f.health["resourceReads"] = json!(minute);
        if second % 60 == 0 {
            f.save_health();
        }
        advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!observer.is_finished(), "model woke at second {second}");
    }
    assert_eq!(f.journal(), original);
    let result = super::super::tests::terminal(&f.action);
    commit_evidence(&f.store, &f.reference, &result).unwrap();
    tick().await;
    let delivered = observer.await.unwrap().unwrap();
    assert_eq!(delivered["notifications"][0]["kind"], "terminal");
    assert_eq!(delivered["notifications"].as_array().unwrap().len(), 1);
    assert_eq!(delivered["action"], json!(f.reference));
    assert_eq!(
        super::super::result(&f.store, &f.reference).unwrap()["turn"],
        result
    );
}

#[tokio::test(start_paused = true)]
async fn interrupted_delivery_replays_until_ack_and_replacement_question_wakes_at_same_count() {
    let mut f = Fixture::new();
    f.health["inputNeeded"] = json!(true);
    f.health["pendingApprovals"] = json!(1);
    f.health["attentionDigest"] = json!("question-a");
    f.save_health();
    let first = run(&f.store, f.request(None)).await.unwrap();
    assert_eq!(first["notifications"][0]["kind"], "attention");
    // New observer, original request: unacknowledged delivery is durable.
    let replay = f.spawn(f.request(None)).await.unwrap().unwrap();
    assert_eq!(first["cursor"], replay["cursor"]);
    assert_eq!(first["notifications"], replay["notifications"]);
    let wait = f.spawn(f.request(first["cursor"].as_str()));
    tick().await;
    assert!(!wait.is_finished());
    f.health["attentionDigest"] = json!("question-b");
    f.save_health();
    tick().await;
    let second = wait.await.unwrap().unwrap();
    assert_ne!(first["cursor"], second["cursor"]);
    assert_eq!(second["notifications"].as_array().unwrap().len(), 1);
    assert_eq!(
        second["notifications"][0]["data"]["attentionDigest"],
        "question-b"
    );
    let original = f.journal();
    let wait = f.spawn(f.request(second["cursor"].as_str()));
    tick().await;
    wait.abort();
    assert!(wait.await.unwrap_err().is_cancelled());
    assert_eq!(f.journal(), original);
    assert_eq!(
        runtime::status(&f.store, &f.reference).unwrap()["owner"]["state"],
        "running"
    );
    let resumed = f.spawn(f.request(second["cursor"].as_str()));
    tick().await;
    assert!(!resumed.is_finished());
    resumed.abort();
    let _ = resumed.await;
}

#[tokio::test(start_paused = true)]
async fn single_observer_and_owner_loss_are_distinct_from_quiet_work() {
    let mut f = Fixture::new();
    let wait = f.spawn(f.request(None));
    tick().await;
    assert!(
        run(&f.store, f.request(None))
            .await
            .unwrap_err()
            .contains("already has an observer")
    );
    drop(f.owner_lock.take());
    tick().await;
    let delivered = wait.await.unwrap().unwrap();
    assert!(
        delivered["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "owner-unavailable")
    );
    let quiet = f.spawn(f.request(delivered["cursor"].as_str()));
    tick().await;
    assert!(
        !quiet.is_finished(),
        "same failed owner repeatedly woke model"
    );
    quiet.abort();
    let _ = quiet.await;
}

#[tokio::test(start_paused = true)]
async fn declared_handoffs_are_content_based_and_deadlines_are_one_shot() {
    let f = Fixture::new();
    let file = f._temp.path().join("QUESTIONS.md");
    let request = |after: Option<&str>| {
        let mut r = f.request(after);
        r.signals.push(Signal {
            name: "blocking-question".into(),
            path: file.clone(),
        });
        r
    };
    let wait = f.spawn(request(None));
    tick().await;
    assert!(!wait.is_finished());
    fs::write(&file, "Need the exact host contract before integration.").unwrap();
    tick().await;
    let first = wait.await.unwrap().unwrap();
    assert_eq!(first["notifications"][0]["kind"], "signal");
    let wait = f.spawn(request(first["cursor"].as_str()));
    tick().await;
    // Rewriting the same bytes changes mtime but is not another handoff.
    fs::write(&file, "Need the exact host contract before integration.").unwrap();
    tick().await;
    assert!(!wait.is_finished());
    wait.abort();
    let _ = wait.await;
    let mut r = request(first["cursor"].as_str());
    r.checkpoint_at = Some("2026-01-01T00:00:00Z".into());
    let checkpoint = run(&f.store, r).await.unwrap();
    assert_eq!(checkpoint["notifications"][0]["kind"], "checkpoint");
    let mut r = request(checkpoint["cursor"].as_str());
    r.checkpoint_at = Some("2026-01-01T00:00:00Z".into());
    let wait = f.spawn(r);
    tick().await;
    assert!(!wait.is_finished());
    wait.abort();
    let _ = wait.await;
}

#[tokio::test(start_paused = true)]
async fn missing_evidence_is_an_exception_and_foreign_cursors_cannot_acknowledge_it() {
    let f = Fixture::new();
    fs::write(f.store.owner_path(&f.reference, "json"), "invalid").unwrap();
    let first = run(&f.store, f.request(None)).await.unwrap();
    assert_eq!(first["notifications"][0]["kind"], "observation-unavailable");
    assert!(first["snapshot"].is_null());
    let bad = format!("{}:99", "0".repeat(64));
    assert!(run(&f.store, f.request(Some(&bad))).await.is_err());
    assert_eq!(
        run(&f.store, f.request(None)).await.unwrap()["cursor"],
        first["cursor"]
    );
    let wait = f.spawn(f.request(first["cursor"].as_str()));
    tick().await;
    assert!(!wait.is_finished());
    // Broken diagnostic metadata cannot hide an authoritative retained result.
    let result = super::super::tests::terminal(&f.action);
    commit_evidence(&f.store, &f.reference, &result).unwrap();
    tick().await;
    let completed = wait.await.unwrap().unwrap();
    assert_eq!(completed["notifications"][0]["kind"], "terminal");
    assert!(completed["snapshot"].is_null());
}

#[tokio::test(start_paused = true)]
async fn interrupted_completion_survives_wait_replay_and_broken_owner_health() {
    for broken_health in [false, true] {
        let f = Fixture::new();
        let mut turn = super::super::tests::terminal(&f.action);
        turn["responseParts"][0]["content"] = json!(
            "Partial review\n\n_Response interrupted: the model stopped before finishing. Try again._"
        );
        commit_evidence(&f.store, &f.reference, &turn).unwrap();
        if broken_health {
            fs::write(f.store.owner_path(&f.reference, "json"), "invalid").unwrap();
        }
        let journal = f.journal();
        let first = run(&f.store, f.request(None)).await.unwrap();
        assert_eq!(
            first["notifications"][0]["data"]["completion"]["status"],
            "interrupted"
        );
        assert_eq!(first["notifications"][0]["data"]["state"], "complete");
        let reopened = run(&f.store, f.request(None)).await.unwrap();
        assert_eq!(reopened["notifications"], first["notifications"]);
        assert_eq!(reopened["cursor"], first["cursor"]);
        assert_eq!(f.journal(), journal);
    }
}

#[tokio::test(start_paused = true)]
async fn uncertain_dispatch_still_reports_owner_loss() {
    let mut f = Fixture::new();
    {
        let mut locked = f.store.lock_ref(&f.reference).unwrap();
        locked
            .record
            .actions
            .get_mut(&f.reference.key)
            .unwrap()
            .progress = Stage::Sending {
            chat: "ahp-chat:/review".into(),
        };
        locked.save().unwrap();
    }
    let first = run(&f.store, f.request(None)).await.unwrap();
    assert_eq!(first["notifications"][0]["kind"], "submission");
    let wait = f.spawn(f.request(first["cursor"].as_str()));
    tick().await;
    assert!(!wait.is_finished());
    drop(f.owner_lock.take());
    tick().await;
    let lost = wait.await.unwrap().unwrap();
    assert!(
        lost["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "owner-unavailable")
    );
}

#[tokio::test(start_paused = true)]
async fn acknowledged_deadline_does_not_refire_after_omission_or_equivalent_timezone() {
    let f = Fixture::new();
    let mut request = f.request(None);
    request.checkpoint_at = Some("2026-01-01T00:00:00Z".into());
    let first = run(&f.store, request).await.unwrap();
    let omitted = f.spawn(f.request(first["cursor"].as_str()));
    tick().await;
    assert!(!omitted.is_finished());
    omitted.abort();
    let _ = omitted.await;
    let mut request = f.request(first["cursor"].as_str());
    request.checkpoint_at = Some("2025-12-31T16:00:00-08:00".into());
    let repeated = f.spawn(request);
    tick().await;
    assert!(!repeated.is_finished());
    repeated.abort();
    let _ = repeated.await;
}

#[tokio::test(start_paused = true)]
async fn broken_signals_do_not_hide_a_terminal_result() {
    let f = Fixture::new();
    let oversized = f._temp.path().join("oversized");
    File::create(&oversized)
        .unwrap()
        .set_len(1_048_577)
        .unwrap();
    let mut request = f.request(None);
    request.signals = vec![
        Signal {
            name: "directory".into(),
            path: f._temp.path().to_path_buf(),
        },
        Signal {
            name: "oversized".into(),
            path: oversized,
        },
    ];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let fifo = f._temp.path().join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        request.signals.push(Signal {
            name: "fifo".into(),
            path: fifo,
        });
    }
    commit_evidence(
        &f.store,
        &f.reference,
        &super::super::tests::terminal(&f.action),
    )
    .unwrap();
    let delivery = run(&f.store, request).await.unwrap();
    let events = delivery["notifications"].as_array().unwrap();
    assert!(events.iter().any(|n| n["kind"] == "terminal"));
    assert!(
        events
            .iter()
            .any(|n| n["key"] == "signal:directory" && n["data"]["state"] == "not-regular")
    );
    assert!(
        events
            .iter()
            .any(|n| n["key"] == "signal:oversized" && n["data"]["state"] == "too-large")
    );
}
