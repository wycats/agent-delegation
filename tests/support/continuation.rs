//! Real managed owners against the shared controlled AHP peer. The fixture
//! does not establish a host predecessor-CAS promise; it exercises the native
//! journal's exact queue-event correlation and never-resend boundary.
use super::*;

fn request(prior: &Work, key: &str) -> Value {
    json!({"original":{"reference":{"runId":"continuation-process","stepId":"follow-up"},
        "submissionId":key,"callId":"continue_assignment","recordedInput":{"prompt":"Revise the review"}},
        "key":"review","kind":"continue","target":"work","prompt":"Revise the review",
        "predecessor":prior.reference})
}

async fn prepare(f: &Fixture, store: &Path, request: &Value) -> Value {
    let prepared = f
        .action(
            "prepare",
            store,
            json!({"original":request["original"],"keys":["review"]}),
        )
        .await;
    json!({"version":1,"operation":prepared["operation"],"key":"review","kind":"continue"})
}

fn work(store: &Path, reference: &Value) -> Work {
    let record = store
        .join(reference["operation"].as_str().unwrap())
        .join("record.json");
    Work {
        store: store.into(),
        reference: reference.clone(),
        action: journal(&record)["actions"]["review"].clone(),
        record,
    }
}

async fn predecessor(f: &Fixture, host: &Host, store: &Path) -> (Work, PathBuf, Value) {
    let route = f.route("original", Some(&host.instance), true);
    let prior = f.start(store, "initial", &route, false).await;
    host.finish(prior.session(), true);
    let result = collected(f, &prior).await;
    owner_state(f, &prior, "stopped").await;
    (prior, route, result)
}

#[tokio::test]
async fn continuation_has_a_distinct_result_and_replay_preserves_original_route_and_terminal() {
    let f = Fixture::new();
    let host = f.host("live", Saved::default());
    f.publish(&[&host]);
    let store = f.dir.join("actions");
    let (prior, route, first_result) = predecessor(&f, &host, &store).await;
    let prior_bytes = fs::read(&prior.record).unwrap();
    // A real host briefly retains the departed predecessor client. The new
    // native owner must wait for that exact client's ordinary cleanup without
    // replacing it or requiring another call from the coordinator.
    let state = host.state.clone();
    let session = prior.session().to_owned();
    let prior_client = prior.action["clientId"].as_str().unwrap().to_owned();
    host.with(|s| s.session_observations.clear());
    let expiry = tokio::spawn(async move {
        eventually(
            "successor observes predecessor through a cleanup retry",
            || async {
                let state = state.lock().unwrap();
                let observations = state
                    .session_observations
                    .iter()
                    .filter(|(client, seen_session, owner)| {
                        client != &prior_client
                            && seen_session == &session
                            && owner == &prior_client
                    })
                    .count();
                (observations >= 2)
                    .then_some(())
                    .ok_or_else(|| format!("only {observations} stale-owner snapshots"))
            },
        )
        .await;
        let mut state = state.lock().unwrap();
        assert!(state.queue_submissions.is_empty());
        assert!(
            state.publications.is_empty(),
            "successor published before predecessor cleanup"
        );
        let saved = state.saved.sessions.get_mut(&session).unwrap();
        assert_eq!(saved.owner, prior_client);
        assert_eq!(saved.plugin.as_ref().unwrap()["clientId"], prior_client);
        saved.owner.clear();
        saved.plugin = None;
    });
    // No continuation may consult this changed collaborator definition.
    fs::write(route, "not the captured route").unwrap();
    let req = request(&prior, "follow-up-one");
    let reference = prepare(&f, &store, &req).await;
    let accepted = f.action("launch", &store, req.clone()).await;
    expiry.await.unwrap();
    assert_eq!(accepted["status"], "accepted", "{accepted}");
    assert_eq!(accepted["action"], reference);
    assert_eq!(accepted["delivery"]["state"], "consumed", "{accepted}");
    let next = work(&store, &reference);
    assert_eq!(next.action["session"], prior.action["session"]);
    assert_eq!(
        next.action["progress"]["chat"],
        prior.action["progress"]["chat"]
    );
    assert_eq!(next.action["route"], prior.action["route"]);
    assert_ne!(next.action["turnId"], prior.action["turnId"]);
    assert!(next.action["turnId"].as_str().unwrap().starts_with("host-"));
    assert_eq!(
        host.with(|s| (s.creates, s.sends, s.queue_submissions.len())),
        (1, 2, 1)
    );
    let replay = f.action("launch", &store, req.clone()).await;
    assert_eq!(replay, accepted);
    let mut conflict = req.clone();
    conflict["prompt"] = json!("Conflicting contribution");
    assert!(
        f.native(
            &["action", "launch", store.to_str().unwrap()],
            Some(&conflict)
        )
        .await
        .is_err()
    );
    host.with(|s| s.read(next.session(), "follow-up-skill", "skills/rule/SKILL.md"));
    eventually("continuation skill service", || async {
        host.with(|s| {
            s.reads.iter().any(|r| {
                r["purpose"] == "follow-up-skill"
                    && r["body"] == SKILL
                    && r["clientId"] == next.action["clientId"]
            })
        })
        .then_some(())
        .ok_or_else(|| "skill not served".into())
    })
    .await;
    host.finish(next.session(), true);
    let result = collected(&f, &next).await;
    assert_ne!(result["turn"]["id"], first_result["turn"]["id"]);
    owner_state(&f, &next, "stopped").await;
    assert_eq!(fs::read(&prior.record).unwrap(), prior_bytes);
    assert_eq!(
        f.action("result", &store, json!({"assignment":prior.reference}))
            .await,
        first_result
    );
    assert_eq!(host.with(|s| s.queue_submissions.len()), 1);
}

#[tokio::test]
async fn interrupted_launcher_and_missing_consumption_mapping_never_resend_a_continuation() {
    for lose_mapping in [false, true] {
        let f = Fixture::new();
        let host = f.host("live", Saved::default());
        f.publish(&[&host]);
        let store = f.dir.join("actions");
        let (prior, _, first_result) = predecessor(&f, &host, &store).await;
        host.expire(prior.session());
        let prior_bytes = fs::read(&prior.record).unwrap();
        host.with(|s| s.hold_continuations = true);
        let req = request(&prior, "interrupted-follow-up");
        let reference = prepare(&f, &store, &req).await;
        let path = f.dir.join("launch.json");
        fs::write(&path, req.to_string()).unwrap();
        let mut launcher = Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
            .args(["action", "launch"])
            .arg(&store)
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pending_id = eventually("queued continuation", || async {
            host.with(|s| s.queued.keys().next().cloned())
                .ok_or_else(|| "queue empty".into())
        })
        .await;
        // Stop only the caller; its native owner has separate lifetime.
        launcher.kill().await.unwrap();
        launcher.wait().await.unwrap();
        let next = work(&store, &reference);
        let running = owner_state(&f, &next, "running").await;
        assert_eq!(running["submission"]["status"], "uncertain");
        assert_eq!(journal(&next.record)["actions"]["review"]["turnId"], "");
        if lose_mapping {
            kill(&running["owner"]["pid"]);
            owner_state(&f, &next, "needs-recovery").await;
            host.expire(next.session());
            host.with(|s| {
                s.drop_consumption = true;
                s.consume_queued(&pending_id);
            });
        } else {
            host.with(|s| s.consume_queued(&pending_id));
            eventually("correlated acceptance", || async {
                let value = f.status(&store, &reference).await;
                (value["submission"]["status"] == "accepted")
                    .then_some(())
                    .ok_or_else(|| value.to_string())
            })
            .await;
        }
        host.finish(next.session(), true);
        let recovered = f.action("recover", &store, json!({"original":req["original"],"expectedStart":{"key":"review","request":{"kind":"continue","target":"work","prompt":req["prompt"],"predecessor":prior.reference}}})).await;
        if lose_mapping {
            assert_eq!(recovered["review"]["status"], "uncertain");
            f.action("reconcile", &store, json!({"action":reference}))
                .await;
            assert_eq!(f.action("launch", &store, req).await["status"], "uncertain");
            assert!(journal(&next.record)["actions"]["review"]["terminal"].is_null());
        } else {
            assert_eq!(recovered["review"]["status"], "accepted");
            collected(&f, &next).await;
            owner_state(&f, &next, "stopped").await;
            assert_eq!(f.action("launch", &store, req).await["status"], "accepted");
        }
        assert_eq!(
            host.with(|s| (s.creates, s.sends, s.queue_submissions.len())),
            (1, 2, 1)
        );
        assert_eq!(fs::read(&prior.record).unwrap(), prior_bytes);
        assert_eq!(
            f.action("result", &store, json!({"assignment":prior.reference}))
                .await,
            first_result
        );
    }
}

#[tokio::test]
async fn outside_turn_winning_after_preflight_is_not_replaced_by_our_submission() {
    let f = Fixture::new();
    let host = f.host("live", Saved::default());
    f.publish(&[&host]);
    let store = f.dir.join("actions");
    let (prior, _, first_result) = predecessor(&f, &host, &store).await;
    host.expire(prior.session());
    host.with(|s| s.race_external_on_queue = true);
    let req = request(&prior, "racing-follow-up");
    let reference = prepare(&f, &store, &req).await;
    let path = f.dir.join("race-launch.json");
    fs::write(&path, req.to_string()).unwrap();
    let launcher = Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
        .args(["action", "launch"])
        .arg(&store)
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let queued = eventually("queue behind outside turn", || async {
        host.with(|s| s.queued.keys().next().cloned())
            .ok_or_else(|| "queue empty".into())
    })
    .await;
    let next = work(&store, &reference);
    let status = f.status(&store, &reference).await;
    assert_eq!(status["submission"]["status"], "uncertain");
    host.with(|s| {
        let session = &s.saved.sessions[prior.session()];
        assert_eq!(session.turn.as_ref().unwrap()["id"], "outside-racing-turn");
        assert_eq!(session.others, ["outside-service"]);
        assert_eq!(s.sends, 1, "our continuation has not become a turn");
    });
    host.finish(prior.session(), true);
    host.with(|s| s.consume_queued(&queued));
    let output = launcher.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let outcome: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["status"], "accepted");
    host.finish(next.session(), true);
    collected(&f, &next).await;
    owner_state(&f, &next, "stopped").await;
    host.with(|s| {
        let session = &s.saved.sessions[prior.session()];
        assert_eq!(
            session.others,
            ["outside-service"],
            "native did not remove outside service"
        );
        assert!(
            session
                .earlier
                .iter()
                .any(|t| t["id"] == "outside-racing-turn" && t["state"] == "complete")
        );
        assert_eq!(s.queue_submissions.len(), 1);
    });
    assert_eq!(
        f.action("result", &store, json!({"assignment":prior.reference}))
            .await,
        first_result
    );
}
