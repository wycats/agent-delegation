//! Real observer processes over local fixture journals. No editor or model runs.
#![cfg(unix)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const BOUND: Duration = Duration::from_secs(5);

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn save(path: &Path, value: &Value) {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    serde_json::to_writer(&mut temporary, value).unwrap();
    temporary.flush().unwrap();
    temporary.persist(path).unwrap();
}

fn until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !predicate() {
        assert!(Instant::now() < deadline, "fixture exceeded bounded wait");
        thread::sleep(Duration::from_millis(10));
    }
}

struct Process(Option<Child>);
impl Process {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
    fn output(mut self) -> Output {
        until(|| self.child().try_wait().unwrap().is_some());
        self.0.take().unwrap().wait_with_output().unwrap()
    }
    fn json(self) -> Value {
        let output = self.output();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn quiet(&mut self) {
        thread::sleep(Duration::from_millis(150));
        assert!(self.child().try_wait().unwrap().is_none());
    }
    fn terminate(&mut self) {
        assert_eq!(
            unsafe { libc::kill(self.child().id() as i32, libc::SIGTERM) },
            0
        );
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    store: PathBuf,
    operation: String,
    record: PathBuf,
    owners: Vec<Process>,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let original = json!({"reference":{"runId":"wait-process","stepId":"reviews"},
            "submissionId":"one-submission","callId":"one-call","recordedInput":{"review":"local fixture"}});
        let prepare = temp.path().join("prepare.json");
        save(
            &prepare,
            &json!({"original":original,"keys":["fable","neon"]}),
        );
        let prepared = Self::spawn(&store, &prepare, "prepare").json();
        let operation = prepared["operation"].as_str().unwrap().to_owned();
        let record = store.join(&operation).join("record.json");
        let mut journal: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        for key in ["fable", "neon"] {
            let request = json!({"kind":"start","target":key,"prompt":format!("Review {key}")});
            let route = json!({"cli":temp.path().join("no-editor"),"profile":temp.path().join("profile"),
                "workspace":temp.path(),"instanceId":"fixture","provider":"fixture",
                "pluginRoot":temp.path().join("guidance"),"pluginRevision":"local-fixture-v1",
                "model":{"id":"fixture-model","thinkingLevel":"high"}});
            journal["actions"][key] = json!({"request":request,"requestDigest":hash(&serde_json::to_vec(&request).unwrap()),
                "route":route,"routeDigest":hash(&serde_json::to_vec(&route).unwrap()),"owner":format!("owner-{key}"),
                "session":format!("ahp-session:/{key}"),"turnId":format!("turn-{key}"),"clientId":format!("client-{key}"),
                "clientSeq":1,"progress":{"stage":"accepted","chat":format!("ahp-chat:/{key}")},"terminal":null});
        }
        save(&record, &journal);
        let mut fixture = Self {
            temp,
            store,
            operation,
            record,
            owners: vec![],
        };
        for key in ["fable", "neon"] {
            let prefix = fixture.owner_prefix(key);
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "fixture_owner", "--ignored", "--nocapture"])
                .env("WAIT_PROCESS_FIXTURE_OWNER", &prefix)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut process = Process(Some(child));
            until(|| {
                assert!(
                    process.child().try_wait().unwrap().is_none(),
                    "fixture owner exited"
                );
                prefix.with_extension("ready").exists()
            });
            fixture.owners.push(process);
            assert_eq!(
                fixture.call("status", json!({"action":fixture.reference(key)}))["owner"]["state"],
                "running"
            );
        }
        assert_ne!(
            fixture.owners[0].child().id(),
            fixture.owners[1].child().id()
        );
        fixture
    }
    fn spawn(store: &Path, request: &Path, verb: &str) -> Process {
        Process(Some(
            Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
                .args(["action", verb])
                .arg(store)
                .arg(request)
                .env("AGENT_DELEGATION_WAIT_PARENT", "1")
                .env("AGENT_DELEGATION_CODE", store.join("no-editor"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }
    fn reference(&self, key: &str) -> Value {
        json!({"version":1,"operation":self.operation,"key":key,"kind":"start"})
    }
    fn request(&self, key: &str, after: Option<&str>) -> Value {
        json!({"action":self.reference(key),"subscription":"process-review","afterCursor":after})
    }
    fn start(&self, verb: &str, request: Value) -> Process {
        let file = self
            .temp
            .path()
            .join(format!("request-{}.json", uuid::Uuid::new_v4()));
        save(&file, &request);
        Self::spawn(&self.store, &file, verb)
    }
    fn call(&self, verb: &str, request: Value) -> Value {
        self.start(verb, request).json()
    }
    fn wait(&self, key: &str, after: Option<&str>) -> Process {
        self.start("wait", self.request(key, after))
    }
    fn observer_locked(&self, key: &str) {
        let suffix = hash(&serde_json::to_vec(&(key, "process-review")).unwrap());
        let file = self
            .store
            .join(&self.operation)
            .join(format!("wait-{suffix}.lock"));
        until(|| {
            File::open(&file).ok().is_some_and(|lock| {
                matches!(
                    lock.try_lock_shared(),
                    Err(std::fs::TryLockError::WouldBlock)
                )
            })
        });
    }
    fn owner_prefix(&self, key: &str) -> PathBuf {
        self.store
            .join(&self.operation)
            .join(format!("owner-{}", hash(key.as_bytes())))
    }
    fn assert_owners_alive(&mut self) {
        for owner in &mut self.owners {
            assert!(owner.child().try_wait().unwrap().is_none());
        }
        let status = self.call("status", json!({"action":self.reference("neon")}));
        assert_eq!(status["owner"]["state"], "running");
        assert_eq!(status["owner"]["skills"], "serving");
    }
    fn attention(&self, digest: &str) {
        let file = self.owner_prefix("neon").with_extension("json");
        let mut health: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        health["inputNeeded"] = json!(true);
        health["pendingApprovals"] = json!(1);
        health["attentionDigest"] = json!(digest);
        save(&file, &health);
    }
    fn complete_fable(&self) -> Value {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.record.parent().unwrap().join(".lock"))
            .unwrap();
        lock.lock().unwrap();
        let mut journal: Value = serde_json::from_slice(&fs::read(&self.record).unwrap()).unwrap();
        let terminal = json!({"id":"turn-fable","state":"complete",
            "message":{"text":"Review fable","model":{"id":"fixture-model","config":{"thinkingLevel":"high"}}},
            "responseParts":[{"kind":"markdown","content":"Exact retained Fable answer"}]});
        journal["actions"]["fable"]["terminal"] = terminal.clone();
        save(&self.record, &journal);
        terminal
    }
}

/// Invoked only as a separate fixture process, never an assignment/model owner.
#[test]
#[ignore]
fn fixture_owner() {
    let Some(prefix) = std::env::var_os("WAIT_PROCESS_FIXTURE_OWNER") else {
        return;
    };
    let prefix = PathBuf::from(prefix);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(prefix.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    save(
        &prefix.with_extension("json"),
        &json!({"pid":std::process::id(),"connected":true,"skills":true,
        "observed":true,"resourceReads":0,"lastResourceReadAt":null,"pendingApprovals":0,"inputNeeded":false,
        "attentionDigest":null,"updatedAt":"2026-12-03T00:00:00Z","detail":null}),
    );
    fs::write(prefix.with_extension("ready"), b"ready").unwrap();
    let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
}

#[test]
fn cancellation_eof_and_cursor_replay_leave_independent_owners_and_results_intact() {
    let mut f = Fixture::new();
    let mut neon = f.wait("neon", None);
    f.observer_locked("neon");
    neon.quiet();

    // A pending sibling observer cannot hide a ready result at the native layer.
    let terminal = f.complete_fable();
    let journal = fs::read(&f.record).unwrap();
    let fable = f.wait("fable", None).json();
    assert_eq!(fable["notifications"][0]["kind"], "terminal");
    assert_eq!(
        f.call("result", json!({"assignment":f.reference("fable")}))["turn"],
        terminal
    );
    neon.quiet();
    neon.terminate();
    assert!(!neon.output().status.success());
    f.assert_owners_alive();
    assert_eq!(fs::read(&f.record).unwrap(), journal);

    let mut eof = f.wait("neon", None);
    f.observer_locked("neon");
    eof.quiet();
    drop(eof.child().stdin.take());
    let stopped = eof.output();
    assert_eq!(stopped.status.code(), Some(1));
    assert!(stopped.stdout.is_empty());
    f.assert_owners_alive();
    assert_eq!(fs::read(&f.record).unwrap(), journal);

    let first_observer = f.wait("neon", None);
    f.observer_locked("neon");
    f.attention("question-a");
    let first = first_observer.json();
    assert_eq!(first["notifications"][0]["kind"], "attention");
    // Treat the response as lost: retry the exact original input, without ack.
    let replay = f.wait("neon", None).json();
    assert_eq!(replay["cursor"], first["cursor"]);
    assert_eq!(replay["notifications"], first["notifications"]);
    let cursor = first["cursor"].as_str().unwrap();
    let mut acknowledged = f.wait("neon", Some(cursor));
    f.observer_locked("neon");
    acknowledged.quiet();
    acknowledged.terminate();
    assert!(!acknowledged.output().status.success());
    let mut recovered = f.wait("neon", Some(cursor));
    f.observer_locked("neon");
    recovered.quiet();
    f.attention("question-b");
    let changed = recovered.json();
    assert_ne!(changed["cursor"], first["cursor"]);
    assert_eq!(
        changed["notifications"][0]["data"]["attentionDigest"],
        "question-b"
    );
    f.assert_owners_alive();
    assert_eq!(fs::read(&f.record).unwrap(), journal);
}
