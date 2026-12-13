use super::*;
use futures_util::{SinkExt, StreamExt};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
use tokio::{net::UnixListener, task::JoinHandle};
use tokio_tungstenite::tungstenite::Message;

struct Peer {
    profile: PathBuf,
    cli: PathBuf,
    state: Arc<Mutex<Value>>,
    messages: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn write(path: impl AsRef<Path>, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}
impl Peer {
    async fn new(root: &Path, name: &str) -> Self {
        let profile = root.join(name);
        fs::create_dir(&profile).unwrap();
        let socket = profile.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let cli = profile.join("code");
        fs::write(
            &cli,
            r#"#!/bin/sh
for arg do profile="$arg"; done
case "$2" in
ps) exec /bin/cat "$profile/hosts" ;;
endpoints) exec /bin/cat "$profile/endpoints" ;;
*) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        write(
            profile.join("hosts"),
            &json!([{"host":{"pid":12},"sessions":[{"resource":"ahp-session:/fable"},{"resource":"ahp-session:/neon"}]}]),
        );
        write(
            profile.join("endpoints"),
            &json!({"endpoints":[{"type":"editor","pid":12,"instanceId":name,"connectionToken":"fixture-only","endpoint":{"type":"socket","path":socket}}]}),
        );
        let mut states = json!({"ahp-root://":{"agents":[{"provider":"fixture","models":[]}]}});
        for key in ["fable", "neon"] {
            states["ahp-root://"]["agents"][0]["models"].as_array_mut().unwrap().push(json!({"id":format!("fixture-{key}"),"configSchema":{"properties":{"thinkingLevel":{"enum":["High"]}}}}));
            states[format!("ahp-session:/{key}")] = json!({"provider":"fixture","workingDirectories":[url::Url::from_file_path(root).unwrap().to_string()],"defaultChat":format!("ahp-chat:/{key}")});
            states[format!("ahp-chat:/{key}")] = json!({"status":"idle","activeTurn":null,"queuedMessages":[],"turns":[{"id":format!("turn-{key}"),"state":"complete","message":{"model":{"id":format!("fixture-{key}"),"config":{"thinkingLevel":"High"}}},"responseParts":[{"kind":"markdown","content":"existing retained review"}]}]});
        }
        let state = Arc::new(Mutex::new(states));
        let messages = Arc::new(Mutex::new(Vec::new()));
        let s = state.clone();
        let m = messages.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = s.clone();
                let m = m.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(message)) = ws.next().await {
                        let Ok(text) = message.to_text() else {
                            continue;
                        };
                        let Ok(value) = serde_json::from_str::<Value>(text) else {
                            continue;
                        };
                        m.lock().unwrap().push(value.clone());
                        let result = match value["method"].as_str() {
                            Some("initialize") => json!({"protocolVersion":"1.1.0","serverSeq":9}),
                            Some("subscribe") => {
                                let channel = value["params"]["channel"].as_str().unwrap();
                                json!({"snapshot":{"resource":channel,"state":s.lock().unwrap()[channel].clone()}})
                            }
                            _ => panic!("migration must only observe: {value}"),
                        };
                        if ws
                            .send(Message::text(
                                json!({"jsonrpc":"2.0","id":value["id"],"result":result})
                                    .to_string(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        Self {
            profile,
            cli,
            state,
            messages,
            task,
        }
    }
    fn instance(&self, instance: &str) {
        let path = self.profile.join("endpoints");
        let mut value = read_json(&path).unwrap();
        value["endpoints"][0]["instanceId"] = json!(instance);
        write(path, &value);
    }
    fn assert_observer_only(&self) {
        for message in self.messages.lock().unwrap().iter() {
            assert!(matches!(
                message["method"].as_str(),
                Some("initialize" | "subscribe")
            ));
            if message["method"] == "initialize" {
                assert_ne!(message["params"]["clientId"], "saved-fable");
                assert_ne!(message["params"]["clientId"], "saved-neon");
            }
        }
    }
}
struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    source: Peer,
    candidate: Peer,
    request: PathBuf,
    directory: PathBuf,
    store: PathBuf,
}
impl Fixture {
    async fn new() -> Self {
        let temp = TempDir::new_in("/tmp").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = Peer::new(&root, "source").await;
        let candidate = Peer::new(&root, "candidate").await;
        let skill = root.join("plugin/skills/rule");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "A distinctive local rule.").unwrap();
        let store = root.join("store");
        fs::create_dir(&store).unwrap();
        let mut pairs = Vec::new();
        let mut routes = Vec::new();
        for key in ["fable", "neon"] {
            let route = json!({"cli":source.cli,"profile":source.profile,"instanceId":"source","workspace":root,"provider":"fixture","model":{"id":format!("fixture-{key}"),"thinkingLevel":"High"},"pluginRoot":root.join("plugin"),"requiredSkills":["rule"],"pluginRevision":"test","sessionPolicy":{"isolation":"folder","mode":"interactive","autoApprove":"default"}});
            let config = root.join(format!("{key}-config.json"));
            let receipt = root.join(format!("{key}-receipt.json"));
            write(&config, &route);
            write(
                &receipt,
                &json!({"target":route,"session":format!("ahp-session:/{key}"),"chat":format!("ahp-chat:/{key}"),"clientId":format!("saved-{key}"),"attempt":{"turnId":format!("turn-{key}"),"outcome":"complete"},"clientSeq":8,"serverSeq":9}),
            );
            let binding = Binding::verified(
                &read_json(&receipt).unwrap(),
                "source".into(),
                "fixture".into(),
            )
            .unwrap();
            binding.publish_new(&receipt).unwrap();
            let from = root.join(format!("{key}-route.json"));
            let to = root.join(format!("{key}-candidate-route.json"));
            write(&from, &route);
            let mut route = route;
            route["cli"] = json!(candidate.cli);
            route["profile"] = json!(candidate.profile);
            route["instanceId"] = json!("candidate");
            write(&to, &route);
            pairs.push(json!({"config":config,"receipt":receipt}));
            routes.push(json!({"name":key,"fromConfig":from,"toConfig":to}));
        }
        let request = root.join("request.json");
        let directory = root.join("migration");
        write(
            &request,
            &json!({"version":1,"candidate":{"cli":candidate.cli,"profile":candidate.profile,"instanceId":"candidate"},"pairs":pairs,"freshRoutes":routes,"actionStores":[store],"sourceSnapshot":root.join("source-capture.json")}),
        );
        Self {
            _temp: temp,
            root,
            source,
            candidate,
            request,
            directory,
            store,
        }
    }
    fn route(&self, key: &str) -> Value {
        fresh_route(&self.root.join(format!("{key}-route.json")), &self.store).unwrap()
    }
    fn receipt(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}-receipt.json"))
    }
    fn edit_request(&self, f: impl FnOnce(&mut Value)) {
        let mut value = read_json(&self.request).unwrap();
        f(&mut value);
        write(&self.request, &value);
    }
    async fn run(&self, command: MigrationCommand) -> Result<Value> {
        run(command, &self.directory).await
    }
    async fn plan(&self) -> Value {
        let snapshot = self.root.join("source-capture.json");
        if !snapshot.exists() {
            run(MigrationCommand::Capture(self.request.clone()), &snapshot)
                .await
                .unwrap();
        }
        self.run(MigrationCommand::Plan(self.request.clone()))
            .await
            .unwrap()
    }
    fn unchanged(&self) {
        let plan = Plan::read(&self.directory).unwrap();
        assert_eq!(plan.current_files().unwrap(), plan.manifest.files);
        self.source.assert_observer_only();
        self.candidate.assert_observer_only();
    }
}

#[tokio::test]
async fn cohort_apply_reconnect_and_retry_keep_originals_and_one_central_binding() {
    let f = Fixture::new().await;
    f.plan().await;
    let check = f.run(MigrationCommand::Verify).await.unwrap();
    assert_eq!(check["ready"], true);
    assert_eq!(check["checks"].as_array().unwrap().len(), 2);
    assert_eq!(f.route("fable")["instanceId"], "source");
    let committed = f.run(MigrationCommand::Apply).await.unwrap();
    assert_eq!(committed["generation"], 1);
    for key in ["fable", "neon"] {
        assert_eq!(f.route(key)["instanceId"], "candidate");
        let receipt = read_json(&f.receipt(key)).unwrap();
        let path = f.root.join(format!("{key}-config.json"));
        let mut config = Config::read(&path, &receipt).unwrap();
        assert_eq!(
            saved_override(&path, &f.receipt(key), &mut config, &receipt).unwrap(),
            Some("fixture".into())
        );
        assert_eq!(config.target.cli, f.candidate.cli);
    }
    let outside = f.root.join("unregistered");
    fs::create_dir(&outside).unwrap();
    assert!(
        fresh_route(&f.root.join("fable-route.json"), &outside)
            .unwrap_err()
            .contains("action store included")
    );
    f.candidate.instance("candidate2");
    let changed = f
        .run(MigrationCommand::Reconnect("candidate2".into()))
        .await
        .unwrap();
    assert_eq!(changed["generation"], 2);
    let before = f.candidate.messages.lock().unwrap().len();
    let retried = f.run(MigrationCommand::Apply).await.unwrap();
    assert_eq!(retried["generation"], 2);
    assert_eq!(retried["candidate"]["instanceId"], "candidate2");
    assert_eq!(before, f.candidate.messages.lock().unwrap().len());
    assert_eq!(f.route("neon")["instanceId"], "candidate2");
    f.unchanged();
}

#[tokio::test]
async fn staging_faults_never_partially_activate_and_retry_is_idempotent() {
    for stop in [1, 5, 6] {
        let f = Fixture::new().await;
        f.plan().await;
        let mut plan = Plan::read(&f.directory).unwrap();
        let (report, guards, actions) = verify(&plan, "candidate", true).await.unwrap();
        assert!(
            commit(&mut plan, &report, "candidate".into(), "committed", |n| {
                if n == stop {
                    Err("injected checkpoint interruption")
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        drop(guards);
        drop(actions);
        let expected = if stop == 6 { "candidate" } else { "source" };
        for key in ["fable", "neon"] {
            assert_eq!(f.route(key)["instanceId"], expected);
        }
        let committed = f.run(MigrationCommand::Apply).await.unwrap();
        assert_eq!(committed["generation"], 1);
        assert_eq!(f.route("fable")["instanceId"], "candidate");
        f.unchanged();
    }
}

#[tokio::test]
async fn rollback_records_history_and_acknowledged_unknown_queue_and_closes_plan() {
    let f = Fixture::new().await;
    f.edit_request(|r| {
        for pair in r["pairs"].as_array_mut().unwrap() {
            pair["acknowledgeUnknownQueue"] = json!(true);
        }
    });
    for peer in [&f.source, &f.candidate] {
        for key in ["fable", "neon"] {
            peer.state.lock().unwrap()[format!("ahp-chat:/{key}")]
                .as_object_mut()
                .unwrap()
                .remove("queuedMessages");
        }
    }
    f.plan().await;
    f.run(MigrationCommand::Apply).await.unwrap();
    let result = f.run(MigrationCommand::Rollback).await.unwrap();
    assert_eq!(result["phase"], "rolled-back");
    assert_eq!(result["generation"], 2);
    assert_eq!(
        result["validation"]["checks"][0]["source"]["queuedMessages"],
        Value::Null
    );
    assert_eq!(
        result["validation"]["checks"][0]["source"]["queueUnknownAcknowledged"],
        true
    );
    assert_eq!(f.route("fable")["instanceId"], "source");
    f.source.state.lock().unwrap()["ahp-chat:/fable"]["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"later-source-only"}));
    assert!(
        f.run(MigrationCommand::Apply)
            .await
            .unwrap_err()
            .contains("closed")
    );
    f.unchanged();
}

#[tokio::test]
async fn rollback_refuses_candidate_only_context_and_saved_artifact_drift() {
    for drift in [false, true] {
        let f = Fixture::new().await;
        f.plan().await;
        f.run(MigrationCommand::Apply).await.unwrap();
        if drift {
            write(
                sidecar(&f.receipt("fable"), ".chat.json"),
                &json!({"later":"saved transcript"}),
            );
        } else {
            let mut state = f.candidate.state.lock().unwrap();
            let mut turn = state["ahp-chat:/fable"]["turns"][0].clone();
            turn["id"] = json!("candidate-only");
            state["ahp-chat:/fable"]["turns"]
                .as_array_mut()
                .unwrap()
                .push(turn);
        }
        assert!(
            f.run(MigrationCommand::Rollback)
                .await
                .unwrap_err()
                .contains("continuity")
        );
        assert_eq!(
            f.run(MigrationCommand::Status).await.unwrap()["phase"],
            "committed"
        );
        assert_eq!(f.route("fable")["instanceId"], "candidate");
    }
}

#[tokio::test]
async fn bad_scope_busy_queue_and_missing_skill_fail_before_activation() {
    for fault in [
        "provider",
        "model",
        "reasoning",
        "active",
        "queue",
        "unknown",
        "skill",
        "instance",
        "artifact",
    ] {
        let f = Fixture::new().await;
        f.plan().await;
        {
            let mut state = f.candidate.state.lock().unwrap();
            match fault {
                "provider" => state["ahp-session:/neon"]["provider"] = json!("other"),
                "model" => state["ahp-root://"]["agents"][0]["models"] = json!([]),
                "reasoning" => {
                    state["ahp-chat:/neon"]["turns"][0]["message"]["model"]["config"]["thinkingLevel"] =
                        json!("Low")
                }
                "active" => state["ahp-chat:/neon"]["activeTurn"] = json!({"id":"running"}),
                "queue" => state["ahp-chat:/neon"]["queuedMessages"] = json!([{"id":"queued"}]),
                "unknown" => {
                    state["ahp-chat:/neon"]
                        .as_object_mut()
                        .unwrap()
                        .remove("queuedMessages");
                }
                _ => {}
            }
        }
        match fault {
            "skill" => fs::remove_file(f.root.join("plugin/skills/rule/SKILL.md")).unwrap(),
            "instance" => f.candidate.instance("unexpected"),
            "artifact" => write(sidecar(&f.receipt("neon"), ".inspect.json"), &json!({})),
            _ => {}
        }
        assert!(f.run(MigrationCommand::Apply).await.is_err(), "{fault}");
        assert_eq!(f.route("fable")["instanceId"], "source");
        f.candidate.assert_observer_only();
    }
}

#[tokio::test]
async fn gates_and_unresolved_receipt_acknowledgment_are_explicit() {
    let f = Fixture::new().await;
    let mut receipt = read_json(&f.receipt("neon")).unwrap();
    receipt["attempt"]["outcome"] = json!("uncertain");
    write(f.receipt("neon"), &receipt);
    assert!(
        run(
            MigrationCommand::Capture(f.request.clone()),
            &f.root.join("source-capture.json")
        )
        .await
        .is_err()
    );
    let f = Fixture::new().await;
    f.plan().await;
    let gate = receipt_guard(&f.receipt("fable")).unwrap();
    assert!(f.run(MigrationCommand::Apply).await.is_err());
    drop(gate);
    let lockfile = sidecar(&f.receipt("fable"), ".lock");
    fs::write(&lockfile, b"operator").unwrap();
    assert!(f.run(MigrationCommand::Verify).await.is_err());
    fs::remove_file(lockfile).unwrap();
    let f = Fixture::new().await;
    let mut receipt = read_json(&f.receipt("neon")).unwrap();
    receipt["attempt"]["outcome"] = json!("uncertain");
    write(f.receipt("neon"), &receipt);
    f.edit_request(|r| r["pairs"][1]["retainUnresolved"] = json!(true));
    f.plan().await;
    assert_eq!(
        f.run(MigrationCommand::Apply).await.unwrap()["validation"]["checks"][1]["retainedUnresolved"],
        true
    );
    f.unchanged();
}

#[tokio::test]
async fn plan_retry_recovers_missing_prepared_state_and_rejects_changed_request() {
    let f = Fixture::new().await;
    let original = f.plan().await;
    fs::remove_file(f.directory.join("state.json")).unwrap();
    assert_eq!(f.plan().await["planSha256"], original["planSha256"]);
    f.edit_request(|r| r["candidate"]["instanceId"] = json!("different"));
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .is_err()
    );
    let f = Fixture::new().await;
    run(
        MigrationCommand::Capture(f.request.clone()),
        &f.root.join("source-capture.json"),
    )
    .await
    .unwrap();
    let path = f.root.join("neon-candidate-route.json");
    let mut route = read_json(&path).unwrap();
    route["model"]["id"] = json!("different");
    write(path, &route);
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .unwrap_err()
            .contains("changes more")
    );
    assert!(!f.directory.exists());
}

#[tokio::test]
async fn migrated_successor_is_refused_before_writes_or_host_observation() {
    let f = Fixture::new().await;
    f.plan().await;
    f.run(MigrationCommand::Apply).await.unwrap();
    let before = f.candidate.messages.lock().unwrap().len();
    let destination = f.root.join("successor.json");
    let result = super::super::run(
        &f.root.join("fable-config.json"),
        &f.receipt("fable"),
        crate::invocation::AssignmentCommand::NewReceipt(destination.clone()),
    )
    .await;
    assert!(
        result
            .unwrap_err()
            .contains("successor receipts are not yet supported")
    );
    assert!(!destination.exists());
    assert!(!sidecar(&destination, ".connection.json").exists());
    assert_eq!(before, f.candidate.messages.lock().unwrap().len());
    f.unchanged();
}

#[tokio::test]
async fn initial_apply_requires_captured_context_and_reports_field_hashes() {
    let f = Fixture::new().await;
    f.plan().await;
    f.candidate.state.lock().unwrap()["ahp-chat:/fable"]["turns"][0]["responseParts"][0]["content"] =
        json!("different context");
    let report = f.run(MigrationCommand::Verify).await.unwrap();
    assert_eq!(report["ready"], false);
    assert_eq!(
        report["checks"][0]["historyDifferenceFields"],
        json!(["responseParts"])
    );
    assert!(f.run(MigrationCommand::Apply).await.is_err());
    assert_eq!(f.route("fable")["instanceId"], "source");
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("different context")
    );
    f.unchanged();
}

#[tokio::test]
async fn capture_is_source_only_and_rejects_stale_or_misbound_proof() {
    let f = Fixture::new().await;
    f.candidate.instance("not-started-yet");
    let snapshot = f.root.join("source-capture.json");
    run(MigrationCommand::Capture(f.request.clone()), &snapshot)
        .await
        .unwrap();
    assert!(f.candidate.messages.lock().unwrap().is_empty());
    let mut receipt = read_json(&f.receipt("fable")).unwrap();
    receipt["newLocalState"] = json!(true);
    write(f.receipt("fable"), &receipt);
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .unwrap_err()
            .contains("stale")
    );
    assert!(!f.directory.exists());
}

#[tokio::test]
async fn capture_and_plan_outputs_cannot_occupy_reserved_absent_artifacts() {
    for suffix in [".chat.json", ".inspect.json", ".lock", ".migration.json"] {
        let f = Fixture::new().await;
        let bad = sidecar(&f.receipt("fable"), suffix);
        f.edit_request(|r| r["sourceSnapshot"] = json!(bad));
        assert!(
            run(MigrationCommand::Capture(f.request.clone()), &bad)
                .await
                .unwrap_err()
                .contains("reserved")
        );
        assert!(!bad.exists());
        f.edit_request(|r| r["sourceSnapshot"] = json!(f.root.join("source-capture.json")));
        run(
            MigrationCommand::Capture(f.request.clone()),
            &f.root.join("source-capture.json"),
        )
        .await
        .unwrap();
        assert!(
            run(MigrationCommand::Plan(f.request.clone()), &bad)
                .await
                .unwrap_err()
                .contains("reserved")
        );
        assert!(!bad.exists());
    }
}

#[tokio::test]
async fn missing_and_corrupt_source_proofs_cannot_prepare_a_plan() {
    let f = Fixture::new().await;
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .is_err()
    );
    assert!(!f.directory.exists());
    run(
        MigrationCommand::Capture(f.request.clone()),
        &f.root.join("source-capture.json"),
    )
    .await
    .unwrap();
    fs::write(f.root.join("source-capture.json"), b"not valid json").unwrap();
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .is_err()
    );
    assert!(!f.directory.exists());
}

#[tokio::test]
async fn unknown_queue_acknowledgment_does_not_accept_malformed_queue() {
    let f = Fixture::new().await;
    f.edit_request(|r| {
        for pair in r["pairs"].as_array_mut().unwrap() {
            pair["acknowledgeUnknownQueue"] = json!(true);
        }
    });
    f.source.state.lock().unwrap()["ahp-chat:/neon"]["queuedMessages"] = json!({"unexpected":true});
    assert!(
        run(
            MigrationCommand::Capture(f.request.clone()),
            &f.root.join("source-capture.json")
        )
        .await
        .unwrap_err()
        .contains("invalid reported queue")
    );
    f.source.state.lock().unwrap()["ahp-chat:/neon"]["queuedMessages"] = json!([]);
    f.plan().await;
    f.candidate.state.lock().unwrap()["ahp-chat:/neon"]["queuedMessages"] = json!("invalid");
    assert_eq!(
        f.run(MigrationCommand::Verify).await.unwrap()["ready"],
        false
    );
    assert!(f.run(MigrationCommand::Apply).await.is_err());
}

#[tokio::test]
async fn observed_provider_is_preserved_when_legacy_target_did_not_pin_it() {
    let f = Fixture::new().await;
    f.edit_request(|r| r["freshRoutes"] = json!([]));
    for key in ["fable", "neon"] {
        for suffix in ["config"] {
            let path = f.root.join(format!("{key}-{suffix}.json"));
            let mut route = read_json(&path).unwrap();
            route.as_object_mut().unwrap().remove("provider");
            write(path, &route);
        }
        let path = f.receipt(key);
        let mut receipt = read_json(&path).unwrap();
        receipt["target"]
            .as_object_mut()
            .unwrap()
            .remove("provider");
        write(&path, &receipt);
        fs::remove_file(sidecar(&path, ".connection.json")).unwrap();
    }
    f.plan().await;
    let change = |provider: &str| {
        let mut state = f.candidate.state.lock().unwrap();
        for key in ["fable", "neon"] {
            state[format!("ahp-session:/{key}")]["provider"] = json!(provider);
        }
        state["ahp-root://"]["agents"][0]["provider"] = json!(provider);
    };
    change("different-provider");
    assert_eq!(
        f.run(MigrationCommand::Verify).await.unwrap()["ready"],
        false
    );
    assert!(f.run(MigrationCommand::Apply).await.is_err());
    change("fixture");
    f.run(MigrationCommand::Apply).await.unwrap();
    f.candidate.instance("candidate2");
    change("different-provider");
    assert!(
        f.run(MigrationCommand::Reconnect("candidate2".into()))
            .await
            .is_err()
    );
    assert_eq!(
        f.run(MigrationCommand::Status).await.unwrap()["candidate"]["instanceId"],
        "candidate"
    );
    let receipt = read_json(&f.receipt("fable")).unwrap();
    let path = f.root.join("fable-config.json");
    let mut config = Config::read(&path, &receipt).unwrap();
    assert_eq!(
        saved_override(&path, &f.receipt("fable"), &mut config, &receipt).unwrap(),
        Some("fixture".into())
    );
    assert_eq!(config.target.instance_id, "candidate");
    f.unchanged();
}

#[tokio::test]
async fn approval_policy_changes_block_apply_and_reconnect_without_assuming_missing_is_granted() {
    let f = Fixture::new().await;
    for peer in [&f.source, &f.candidate] {
        peer.state.lock().unwrap()["ahp-session:/fable"]["config"] =
            json!({"values":{"autoApprove":"autoApprove","effectiveApprovalMode":"autoApprove"}});
    }
    f.plan().await;
    f.candidate.state.lock().unwrap()["ahp-session:/fable"]["config"]["values"]["effectiveApprovalMode"] =
        json!("default");
    assert!(f.run(MigrationCommand::Apply).await.is_err());
    f.candidate.state.lock().unwrap()["ahp-session:/fable"]["config"]["values"]["effectiveApprovalMode"] =
        json!("autoApprove");
    let applied = f.run(MigrationCommand::Apply).await.unwrap();
    assert_eq!(
        applied["validation"]["checks"][1]["sessionPolicy"]["autoApprove"]["reported"],
        false
    );
    f.candidate.instance("candidate2");
    f.candidate.state.lock().unwrap()["ahp-session:/fable"]
        .as_object_mut()
        .unwrap()
        .remove("config");
    assert!(
        f.run(MigrationCommand::Reconnect("candidate2".into()))
            .await
            .is_err()
    );
    assert_eq!(f.route("fable")["instanceId"], "candidate");
}

#[tokio::test]
async fn missing_committed_state_cannot_be_reconstructed_as_prepared() {
    let f = Fixture::new().await;
    f.plan().await;
    f.run(MigrationCommand::Apply).await.unwrap();
    fs::remove_file(f.directory.join("state.json")).unwrap();
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .unwrap_err()
            .contains("refusing to reset")
    );
    assert!(!f.directory.join("state.json").exists());
    assert!(fresh_route(&f.root.join("fable-route.json"), &f.store).is_err());
}

#[tokio::test]
async fn fresh_routes_cannot_commit_without_any_registered_consumer_store() {
    let f = Fixture::new().await;
    f.edit_request(|r| r["actionStores"] = json!([]));
    assert!(
        run(
            MigrationCommand::Capture(f.request.clone()),
            &f.root.join("source-capture.json")
        )
        .await
        .unwrap_err()
        .contains("registered action store")
    );
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .unwrap_err()
            .contains("registered action store")
    );
    assert!(!f.directory.exists());
}

fn declare_full_approval(f: &Fixture, key: &str) {
    for suffix in ["config", "route", "candidate-route"] {
        let path = f.root.join(format!("{key}-{suffix}.json"));
        let mut value = read_json(&path).unwrap();
        value["sessionPolicy"]["autoApprove"] = json!("autoApprove");
        write(path, &value);
    }
    let path = f.receipt(key);
    let mut receipt = read_json(&path).unwrap();
    receipt["target"]["sessionPolicy"]["autoApprove"] = json!("autoApprove");
    write(&path, &receipt);
    Binding::verified(&receipt, "source".into(), "fixture".into())
        .unwrap()
        .publish(&path)
        .unwrap();
}
fn reported_full_approval(peer: &Peer, key: &str) {
    peer.state.lock().unwrap()[format!("ahp-session:/{key}")]["config"] =
        json!({"values":{"autoApprove":"autoApprove","effectiveApprovalMode":"autoApprove"}});
}

#[tokio::test]
async fn a_different_saved_session_policy_cannot_cover_a_fresh_route() {
    let f = Fixture::new().await;
    // Both sides of the fresh route preserve full approval; only its alleged
    // covering pair still declares the default policy.
    for suffix in ["route", "candidate-route"] {
        let path = f.root.join(format!("fable-{suffix}.json"));
        let mut route = read_json(&path).unwrap();
        route["sessionPolicy"]["autoApprove"] = json!("autoApprove");
        write(path, &route);
    }
    reported_full_approval(&f.source, "fable");
    reported_full_approval(&f.candidate, "fable");
    run(
        MigrationCommand::Capture(f.request.clone()),
        &f.root.join("source-capture.json"),
    )
    .await
    .unwrap();
    assert!(
        f.run(MigrationCommand::Plan(f.request.clone()))
            .await
            .unwrap_err()
            .contains("same workspace, provider, model, skills and session policy")
    );
    assert!(!f.directory.exists());
    assert!(!sidecar(&f.receipt("fable"), ".migration.json").exists());
}

#[tokio::test]
async fn declared_full_approval_needs_configured_and_effective_observation() {
    for observed in [
        json!({}),
        json!({"autoApprove":"autoApprove"}),
        json!({"autoApprove":"default","effectiveApprovalMode":"autoApprove"}),
        json!({"autoApprove":"autoApprove","effectiveApprovalMode":"default"}),
    ] {
        let f = Fixture::new().await;
        declare_full_approval(&f, "fable");
        f.source.state.lock().unwrap()["ahp-session:/fable"]["config"] = json!({"values":observed});
        run(
            MigrationCommand::Capture(f.request.clone()),
            &f.root.join("source-capture.json"),
        )
        .await
        .unwrap();
        assert!(
            f.run(MigrationCommand::Plan(f.request.clone()))
                .await
                .unwrap_err()
                .contains("reported autoApprove and effectiveApprovalMode")
        );
        assert!(!f.directory.exists());
    }
}

#[tokio::test]
async fn full_approval_coverage_requires_the_candidate_to_retain_observed_policy() {
    let f = Fixture::new().await;
    declare_full_approval(&f, "fable");
    reported_full_approval(&f.source, "fable");
    f.plan().await;
    assert_eq!(
        f.run(MigrationCommand::Verify).await.unwrap()["ready"],
        false
    );
    assert!(f.run(MigrationCommand::Apply).await.is_err());
    assert_eq!(f.route("fable")["instanceId"], "source");
    reported_full_approval(&f.candidate, "fable");
    assert_eq!(
        f.run(MigrationCommand::Apply).await.unwrap()["phase"],
        "committed"
    );
    f.unchanged();
}

#[tokio::test]
async fn reconnect_refuses_missing_altered_and_legitimately_extended_history() {
    for fault in ["missing", "response", "tool", "legitimate-new-turn"] {
        let f = Fixture::new().await;
        f.plan().await;
        f.run(MigrationCommand::Apply).await.unwrap();
        let state_before = fs::read(f.directory.join("state.json")).unwrap();
        f.candidate.instance("candidate2");
        {
            let mut state = f.candidate.state.lock().unwrap();
            let turns = state["ahp-chat:/fable"]["turns"].as_array_mut().unwrap();
            match fault {
                "missing"=>turns.clear(),
                "response"=>turns[0]["responseParts"][0]["content"]=json!("changed retained response"),
                "tool"=>turns[0]["responseParts"].as_array_mut().unwrap().push(json!({"kind":"toolCall","toolCallId":"later-tool","result":"changed tool evidence"})),
                "legitimate-new-turn"=>{let mut next=turns[0].clone();next["id"]=json!("legitimate-followup");turns.push(next);},
                _=>unreachable!(),
            }
        }
        let plan = Plan::read(&f.directory).unwrap();
        let (report, guards, actions) = verify(&plan, "candidate2", false).await.unwrap();
        assert_eq!(report["ready"], false, "{fault}");
        assert_eq!(report["checks"][0]["historyMatchesLastValidation"], false);
        assert_eq!(report["checks"][1]["historyMatchesLastValidation"], true);
        assert_eq!(report["checks"][0]["historyBaselineGeneration"], 1);
        assert!(
            report["checks"][0]["diagnostic"]
                .as_str()
                .unwrap()
                .contains("legitimate new same-chat turns")
        );
        drop(guards);
        drop(actions);
        assert!(
            f.run(MigrationCommand::Reconnect("candidate2".into()))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(f.directory.join("state.json")).unwrap(),
            state_before
        );
        assert_eq!(f.route("fable")["instanceId"], "candidate");
        assert_eq!(f.route("neon")["instanceId"], "candidate");
        f.unchanged();
    }
}

#[tokio::test]
async fn unchanged_reconnect_records_its_last_qualified_generation_without_resending() {
    let f = Fixture::new().await;
    f.plan().await;
    f.run(MigrationCommand::Apply).await.unwrap();
    for (instance, generation) in [("candidate2", 2), ("candidate3", 3)] {
        f.candidate.instance(instance);
        let result = f
            .run(MigrationCommand::Reconnect(instance.into()))
            .await
            .unwrap();
        assert_eq!(result["generation"], generation);
        for check in result["validation"]["checks"].as_array().unwrap() {
            assert_eq!(check["historyMatchesLastValidation"], true);
            assert_eq!(check["historyBaselineGeneration"], generation - 1);
            assert_eq!(check["historySha256"], check["lastQualifiedHistorySha256"]);
        }
    }
    f.unchanged();
}

async fn capture_legacy_plugin_proof(f: &Fixture) {
    let snapshot = f.root.join("source-capture.json");
    run(MigrationCommand::Capture(f.request.clone()), &snapshot)
        .await
        .unwrap();
    let mut proof = read_json(&snapshot).unwrap();
    for check in proof["checks"].as_array_mut().unwrap() {
        check.as_object_mut().unwrap().remove("pluginContent");
    }
    // v3 captured optional plugin.json only when present. Keep that historical
    // file set and omit the new source-capture selection metadata.
    write(&snapshot, &proof);
}

#[tokio::test]
async fn reconnect_pins_declared_plugin_bytes_and_optional_manifest_presence() {
    for legacy in [false, true] {
        for fault in [
            "skill-changed",
            "manifest-changed",
            "manifest-removed",
            "manifest-added",
        ] {
            let f = Fixture::new().await;
            let skill = f.root.join("plugin/skills/rule/SKILL.md");
            let manifest = f.root.join("plugin/plugin.json");
            if matches!(fault, "manifest-changed" | "manifest-removed") {
                write(&manifest, &json!({"name":"qualified-plugin"}));
            }
            let original_skill = fs::read(&skill).unwrap();
            let original_manifest = fs::read(&manifest).ok();
            if legacy {
                capture_legacy_plugin_proof(&f).await;
            }
            f.plan().await;
            f.run(MigrationCommand::Apply).await.unwrap();
            f.candidate.instance("candidate2");
            let state_before = fs::read(f.directory.join("state.json")).unwrap();
            let messages_before = f.candidate.messages.lock().unwrap().len();
            match fault {
                "skill-changed" => {
                    fs::write(&skill, b"Different instructions under the same revision.").unwrap()
                }
                "manifest-changed" | "manifest-added" => {
                    write(&manifest, &json!({"name":"different-plugin"}))
                }
                "manifest-removed" => fs::remove_file(&manifest).unwrap(),
                _ => unreachable!(),
            }
            assert!(
                f.run(MigrationCommand::Reconnect("candidate2".into()))
                    .await
                    .is_err(),
                "{fault}, legacy={legacy}"
            );
            assert_eq!(
                f.candidate.messages.lock().unwrap().len(),
                messages_before,
                "drift must fail before host observation"
            );
            assert_eq!(
                fs::read(f.directory.join("state.json")).unwrap(),
                state_before
            );
            assert_eq!(f.route("fable")["instanceId"], "candidate");
            assert_eq!(f.route("neon")["instanceId"], "candidate");
            fs::write(&skill, &original_skill).unwrap();
            match original_manifest {
                Some(bytes) => fs::write(&manifest, bytes).unwrap(),
                None => {
                    if manifest.exists() {
                        fs::remove_file(&manifest).unwrap();
                    }
                }
            }
            assert_eq!(
                f.run(MigrationCommand::Reconnect("candidate2".into()))
                    .await
                    .unwrap()["generation"],
                2
            );
            f.unchanged();
        }
    }
}

#[tokio::test]
async fn reconnect_pins_primary_or_fallback_required_skill_selection() {
    for legacy in [false, true] {
        for primary_before in [false, true] {
            let f = Fixture::new().await;
            let primary = f.root.join("plugin/skills/rule/SKILL.md");
            let fallback = f.root.join("plugin/rule/SKILL.md");
            let bytes = fs::read(&primary).unwrap();
            fs::create_dir_all(fallback.parent().unwrap()).unwrap();
            if !primary_before {
                fs::rename(&primary, &fallback).unwrap();
            }
            if legacy {
                capture_legacy_plugin_proof(&f).await;
            }
            f.plan().await;
            f.run(MigrationCommand::Apply).await.unwrap();
            f.candidate.instance("candidate2");
            let state_before = fs::read(f.directory.join("state.json")).unwrap();
            if primary_before {
                fs::rename(&primary, &fallback).unwrap();
            } else {
                fs::write(&primary, &bytes).unwrap();
            }
            assert!(
                f.run(MigrationCommand::Reconnect("candidate2".into()))
                    .await
                    .is_err()
            );
            assert_eq!(
                fs::read(f.directory.join("state.json")).unwrap(),
                state_before
            );
            assert_eq!(f.route("fable")["instanceId"], "candidate");
            if primary_before {
                fs::rename(&fallback, &primary).unwrap();
            } else {
                fs::remove_file(&primary).unwrap();
            }
            assert_eq!(
                f.run(MigrationCommand::Reconnect("candidate2".into()))
                    .await
                    .unwrap()["generation"],
                2
            );
            f.unchanged();
        }
    }
}

#[tokio::test]
async fn plugin_guard_allows_new_receipt_evidence_results_and_drained_action_inventory() {
    let f = Fixture::new().await;
    f.plan().await;
    f.run(MigrationCommand::Apply).await.unwrap();
    let path = f.receipt("fable");
    let mut receipt = read_json(&path).unwrap();
    receipt["clientSeq"] = json!(99);
    write(&path, &receipt);
    let status = sidecar(&path, ".status.json");
    write(&status, &json!({"status":"refreshed-local-evidence"}));
    fs::create_dir(f.root.join("results")).unwrap();
    let result = f.root.join("results/later.json");
    write(&result, &json!({"retained":"exact-independent-result"}));
    let request = f.root.join("prepare-action.json");
    write(
        &request,
        &json!({"original":{"reference":{"runId":"new-run","stepId":"review"},"submissionId":"new-submission","callId":"new-call","recordedInput":{"prompt":"independent"}},"keys":["review"]}),
    );
    crate::action::run(
        crate::invocation::ActionCommand::Prepare,
        &f.store,
        &request,
    )
    .await
    .unwrap();
    let before = [&path, &status, &result].map(|p| fs::read(p).unwrap());
    f.candidate.instance("candidate2");
    let migrated = f
        .run(MigrationCommand::Reconnect("candidate2".into()))
        .await
        .unwrap();
    assert_eq!(migrated["generation"], 2);
    assert_eq!(
        migrated["validation"]["actionInventory"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        [&path, &status, &result].map(|p| fs::read(p).unwrap()),
        before
    );
    f.candidate.assert_observer_only();
}

#[tokio::test]
async fn source_capture_pins_canonical_plugin_and_selected_file_identity() {
    use std::os::unix::fs::symlink;
    for alias_kind in ["root", "skill-directory"] {
        let f = Fixture::new().await;
        let plugin = f.root.join("plugin");
        let bytes = fs::read(plugin.join("skills/rule/SKILL.md")).unwrap();
        let (alias, original, replacement) = if alias_kind == "root" {
            let alias = f.root.join("plugin-alias");
            symlink(&plugin, &alias).unwrap();
            for key in ["fable", "neon"] {
                for suffix in ["config", "route", "candidate-route"] {
                    let path = f.root.join(format!("{key}-{suffix}.json"));
                    let mut value = read_json(&path).unwrap();
                    value["pluginRoot"] = json!(alias);
                    write(path, &value);
                }
                let path = f.receipt(key);
                let mut receipt = read_json(&path).unwrap();
                receipt["target"]["pluginRoot"] = json!(alias);
                write(&path, &receipt);
                Binding::verified(&receipt, "source".into(), "fixture".into())
                    .unwrap()
                    .publish(&path)
                    .unwrap();
            }
            let replacement = f.root.join("other-plugin");
            fs::create_dir_all(replacement.join("skills/rule")).unwrap();
            fs::write(replacement.join("skills/rule/SKILL.md"), &bytes).unwrap();
            (alias, plugin.clone(), replacement)
        } else {
            let alias = plugin.join("skills/rule");
            let original = plugin.join("content-original");
            fs::rename(&alias, &original).unwrap();
            symlink(&original, &alias).unwrap();
            let replacement = plugin.join("content-other");
            fs::create_dir(&replacement).unwrap();
            fs::write(replacement.join("SKILL.md"), &bytes).unwrap();
            (alias, original, replacement)
        };
        f.plan().await;
        f.run(MigrationCommand::Apply).await.unwrap();
        f.candidate.instance("candidate2");
        let before = fs::read(f.directory.join("state.json")).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&replacement, &alias).unwrap();
        assert!(
            f.run(MigrationCommand::Reconnect("candidate2".into()))
                .await
                .unwrap_err()
                .contains("content/selection changed")
        );
        assert_eq!(fs::read(f.directory.join("state.json")).unwrap(), before);
        fs::remove_file(&alias).unwrap();
        symlink(&original, &alias).unwrap();
        assert_eq!(
            f.run(MigrationCommand::Reconnect("candidate2".into()))
                .await
                .unwrap()["generation"],
            2
        );
        f.unchanged();
    }
}
