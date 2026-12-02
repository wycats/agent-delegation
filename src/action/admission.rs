//! Explicit coordinator admission, independent of provider health and migration.
//! Registration precedes callers. Only registered stores are covered; legacy
//! stores remain compatible. A pause fences socket writes, not remote queues.
use super::{read, store, types::Result};
use crate::{invocation::AdmissionCommand, lease::FileLease};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const BINDING: &str = ".admission.json";
// An independent immutable declaration that this store requires admission.
// Losing either file must not turn a registered store into a legacy store.
const REQUIRED: &str = ".admission-required.json";
const STATE: &str = "control.json";
const GATE: &str = ".admission.lock";
const SHARED_WAIT: Duration = Duration::from_millis(250);
const SHARED_RETRY: Duration = Duration::from_millis(10);

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scope {
    version: u32,
    scope_id: String,
    stores: Vec<PathBuf>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Binding {
    version: u32,
    control: PathBuf,
    scope_id: String,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pause {
    id: String,
    reason: String,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Control {
    scope: Scope,
    revision: u64,
    pause: Option<Pause>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PauseRequest {
    expected_revision: u64,
    pause_id: String,
    reason: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResumeRequest {
    expected_revision: u64,
    pause_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Refusal {
    Paused,
    Unavailable,
}
impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Paused => {
                "Admission is explicitly paused by its coordinator. No prompt was sent."
            }
            Self::Unavailable => "Admission control could not be verified. No prompt was sent.",
        }
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err("admission paths must be absolute".into());
    }
    fs::canonicalize(path).map_err(|_| "admission path unavailable".into())
}
fn load(control: &Path) -> Result<Control> {
    let state: Control = read(&control.join(STATE))?;
    let scope = &state.scope;
    if scope.version != 1
        || scope.scope_id.trim().is_empty()
        || scope.stores.is_empty()
        || scope.stores.iter().any(|path| !path.is_absolute())
        || scope.stores.windows(2).any(|pair| pair[0] >= pair[1])
        || state
            .pause
            .as_ref()
            .is_some_and(|p| p.id.trim().is_empty() || p.reason.trim().is_empty())
    {
        return Err("invalid admission control".into());
    }
    Ok(state)
}
fn summary(state: &Control) -> Value {
    json!({"version":1,"scopeId":state.scope.scope_id,"state":if state.pause.is_some(){"paused"}else{"open"},"revision":state.revision,"pause":state.pause})
}
fn expected_binding(control: &Path, state: &Control) -> Binding {
    Binding {
        version: 1,
        control: control.into(),
        scope_id: state.scope.scope_id.clone(),
    }
}
fn coverage(control: &Path, state: &Control) -> Result<()> {
    let expected = expected_binding(control, state);
    for root in &state.scope.stores {
        if canonical(root)? != *root
            || read::<Binding>(&root.join(BINDING))? != expected
            || read::<Binding>(&root.join(REQUIRED))? != expected
        {
            return Err("admission registration coverage is incomplete".into());
        }
    }
    Ok(())
}
fn lock_existing(control: &Path, exclusive: bool) -> Result<FileLease> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(control.join(GATE))
        .map_err(|_| "admission gate unavailable")?;
    if exclusive {
        file.try_lock()
            .map_err(|_| "admission gate is busy; no control change was acknowledged")?;
    } else {
        // A stale coordinator request or a successful resume can briefly hold
        // this gate without closing admission. Give that local critical section
        // bounded time to finish, then read its resulting state under the lease.
        let deadline = Instant::now() + SHARED_WAIT;
        loop {
            match file.try_lock_shared() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(
                        SHARED_RETRY.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(_) => return Err("admission gate unavailable after bounded wait".into()),
            }
        }
    }
    Ok(FileLease::acquired(file))
}

/// The caller retains this lease only until the actual bounded socket write.
/// Holding it while waiting for a reply would turn pause into a remote drain.
pub(super) fn enter(root: &Path) -> std::result::Result<Option<FileLease>, Refusal> {
    let binding = fs::File::open(root.join(BINDING));
    let required = fs::File::open(root.join(REQUIRED));
    let (file, required) = match (binding, required) {
        (Ok(binding), Ok(required)) => (binding, required),
        (Err(a), Err(b))
            if a.kind() == std::io::ErrorKind::NotFound
                && b.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None);
        }
        _ => return Err(Refusal::Unavailable),
    };
    let attempt = || -> Result<Option<FileLease>> {
        let binding: Binding =
            serde_json::from_reader(file).map_err(|_| "invalid admission binding")?;
        let required: Binding = serde_json::from_reader(required)
            .map_err(|_| "invalid required admission declaration")?;
        if required != binding {
            return Err("admission binding and required declaration differ".into());
        }
        let control = canonical(&binding.control)?;
        if control != binding.control {
            return Err("admission binding path differs".into());
        }
        let lease = lock_existing(&control, false)?;
        let state = load(&control)?;
        if binding != expected_binding(&control, &state)
            || !state.scope.stores.contains(&canonical(root)?)
        {
            return Err("admission binding differs from configured scope".into());
        }
        if state.pause.is_some() {
            return Ok(None);
        }
        // A damaged registration cannot silently admit the other stores.
        coverage(&control, &state)?;
        Ok(Some(lease))
    };
    match attempt() {
        Ok(Some(lease)) => Ok(Some(lease)),
        Ok(None) => Err(Refusal::Paused),
        Err(_) => Err(Refusal::Unavailable),
    }
}

fn configure(control: &Path, request: &Path) -> Result<Value> {
    let mut scope: Scope = read(request)?;
    if scope.version != 1 || scope.scope_id.trim().is_empty() || scope.stores.is_empty() {
        return Err("invalid admission scope".into());
    }
    if !control.is_absolute() || scope.stores.iter().any(|p| !p.is_absolute()) {
        return Err("admission paths must be absolute".into());
    }
    fs::create_dir_all(control).map_err(|_| "cannot create admission control")?;
    let control = canonical(control)?;
    let gate = store::open_lock(&control.join(GATE))?;
    gate.try_lock()
        .map_err(|_| "admission configuration is busy")?;
    let _gate = FileLease::acquired(gate);
    for root in &mut scope.stores {
        fs::create_dir_all(&*root).map_err(|_| "cannot create registered action store")?;
        *root = canonical(root)?;
        if root.starts_with(&control) || control.starts_with(&*root) {
            return Err("admission control and stores must be separate directories".into());
        }
    }
    scope.stores.sort();
    if scope
        .stores
        .windows(2)
        .any(|p| p[0] == p[1] || p[1].starts_with(&p[0]))
    {
        return Err("admission stores must be distinct and nonoverlapping".into());
    }
    let existing = match fs::metadata(control.join(STATE)) {
        Ok(_) => Some(load(&control)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("admission control unavailable".into()),
    };
    if let Some(state) = &existing {
        if state.scope != scope {
            return Err("admission scope cannot be rebound".into());
        }
        if coverage(&control, state).is_ok() {
            return Ok(summary(state));
        }
        if state.pause.is_none() {
            return Err(
                "open admission has damaged registration; active-store repair is unsupported"
                    .into(),
            );
        }
    }
    // No callers may launch until configure completes. Multi-directory binding
    // is not atomic; bound stores remain paused after interruption, and resume
    // verifies all registrations. Unbound legacy stores cannot infer intent.
    let mut stores = Vec::new();
    for root in &scope.stores {
        let lock = store::open_lock(&root.join(".migration.lock"))?;
        lock.try_lock()
            .map_err(|_| "action store has active admission or migration")?;
        stores.push(FileLease::acquired(lock));
        for entry in fs::read_dir(root).map_err(|_| "cannot inspect registration store")? {
            let name = entry
                .map_err(|_| "cannot inspect registration store")?
                .file_name();
            if name != ".migration.lock" && name != BINDING && name != REQUIRED {
                return Err("admission registration requires new empty stores".into());
            }
        }
    }
    let state = existing.unwrap_or(Control {
        scope,
        revision: 0,
        pause: Some(Pause {
            id: uuid::Uuid::new_v4().to_string(),
            reason: "Initial registration requires coordinator resume.".into(),
        }),
    });
    // Publish paused state before any binding can grant access to it.
    store::save(&control.join(STATE), &state)?;
    let binding = expected_binding(&control, &state);
    for root in &state.scope.stores {
        // Publish the required marker before the locator. Either half of an
        // interrupted registration denies admission until configuration ends.
        for artifact in [REQUIRED, BINDING] {
            match fs::metadata(root.join(artifact)) {
                Ok(_) => {
                    if read::<Binding>(&root.join(artifact))? != binding {
                        return Err(
                            "action store already belongs to another admission scope".into()
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    store::save(&root.join(artifact), &binding)?
                }
                Err(_) => return Err("admission binding unavailable".into()),
            }
        }
    }
    coverage(&control, &state)?;
    Ok(summary(&state))
}

pub(crate) fn run(command: AdmissionCommand, control: &Path) -> Result<Value> {
    if let AdmissionCommand::Configure(request) = &command {
        return configure(control, request);
    }
    let control = canonical(control)?;
    if matches!(command, AdmissionCommand::Status) {
        return Ok(summary(&load(&control)?));
    }
    enum Change {
        Pause(PauseRequest),
        Resume(ResumeRequest),
    }
    // Invalid requests need no exclusive lease and must not delay admission.
    let change = match command {
        AdmissionCommand::Pause(request) => {
            let request: PauseRequest = read(&request)?;
            if request.pause_id.trim().is_empty() || request.reason.trim().is_empty() {
                return Err("pause identity and reason must be nonempty".into());
            }
            Change::Pause(request)
        }
        AdmissionCommand::Resume(request) => {
            let request: ResumeRequest = read(&request)?;
            if request.pause_id.trim().is_empty() {
                return Err("pause identity must be nonempty".into());
            }
            Change::Resume(request)
        }
        _ => unreachable!(),
    };
    let _gate = lock_existing(&control, true)?;
    let mut state = load(&control)?;
    match change {
        Change::Pause(request) => {
            let pause = Pause {
                id: request.pause_id,
                reason: request.reason,
            };
            if state.pause.as_ref() == Some(&pause)
                && request.expected_revision.checked_add(1) == Some(state.revision)
            {
                return Ok(summary(&state));
            }
            if request.expected_revision != state.revision || state.pause.is_some() {
                return Err("admission revision or current pause differs".into());
            }
            state.pause = Some(pause);
        }
        Change::Resume(request) => {
            if request.expected_revision != state.revision
                || state
                    .pause
                    .as_ref()
                    .is_none_or(|p| p.id != request.pause_id)
            {
                return Err("admission revision or current pause differs".into());
            }
            coverage(&control, &state)?;
            state.pause = None;
        }
    }
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or("admission revision exhausted")?;
    store::save(&control.join(STATE), &state)?;
    Ok(summary(&state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{self, Begin, Stage, store::Store};
    use tempfile::TempDir;

    fn write(root: &Path, name: &str, value: Value) -> PathBuf {
        let path = root.join(name);
        fs::write(&path, value.to_string()).unwrap();
        path
    }
    fn setup() -> (TempDir, PathBuf, Vec<PathBuf>, Value) {
        let temp = TempDir::new().unwrap();
        let control = temp.path().join("control");
        let roots = vec![temp.path().join("fable"), temp.path().join("neon")];
        let request = write(
            temp.path(),
            "scope.json",
            json!({"version":1,"scopeId":"shared","stores":roots}),
        );
        let initial = run(AdmissionCommand::Configure(request), &control).unwrap();
        (temp, control, roots, initial)
    }
    fn resume(temp: &Path, control: &Path, state: &Value) -> Result<Value> {
        let request = write(
            temp,
            "resume.json",
            json!({"expectedRevision":state["revision"],"pauseId":state["pause"]["id"]}),
        );
        run(AdmissionCommand::Resume(request), control)
    }
    fn pause(temp: &Path, control: &Path, revision: u64) -> Result<Value> {
        let request = write(
            temp,
            "pause.json",
            json!({"expectedRevision":revision,"pauseId":"reviewed-pause","reason":"explicit containment"}),
        );
        run(AdmissionCommand::Pause(request), control)
    }
    #[test]
    fn shared_pause_requires_exact_release_and_survives_controller_exit() {
        let (temp, control, roots, initial) = setup();
        assert_eq!(initial["state"], "paused");
        for root in &roots {
            assert_eq!(enter(root).err(), Some(Refusal::Paused));
        }
        let opened = resume(temp.path(), &control, &initial).unwrap();
        assert_eq!(opened["revision"], 1);
        for root in &roots {
            assert!(enter(root).unwrap().is_some());
        }
        let paused = pause(temp.path(), &control, 1).unwrap();
        assert_eq!(pause(temp.path(), &control, 1).unwrap(), paused);
        assert_eq!(paused["revision"], 2);
        assert!(resume(temp.path(), &control, &initial).is_err());
        assert_eq!(run(AdmissionCommand::Status, &control).unwrap(), paused);
        for root in &roots {
            assert_eq!(enter(root).err(), Some(Refusal::Paused));
        }
        assert!(enter(&temp.path().join("legacy")).unwrap().is_none());
        assert_eq!(
            resume(temp.path(), &control, &paused).unwrap()["revision"],
            3
        );
        assert!(pause(temp.path(), &control, 1).is_err());
    }
    #[test]
    fn pause_acknowledges_only_after_the_write_lease_releases() {
        let (temp, control, roots, initial) = setup();
        resume(temp.path(), &control, &initial).unwrap();
        let writing = enter(&roots[0]).unwrap();
        assert!(pause(temp.path(), &control, 1).is_err());
        assert_eq!(
            run(AdmissionCommand::Status, &control).unwrap()["state"],
            "open"
        );
        drop(writing);
        pause(temp.path(), &control, 1).unwrap();
        assert_eq!(enter(&roots[1]).err(), Some(Refusal::Paused));
    }
    #[test]
    fn brief_coordinator_contention_observes_the_eventual_open_or_paused_state() {
        for paused in [false, true] {
            let (temp, control, roots, initial) = setup();
            resume(temp.path(), &control, &initial).unwrap();
            let coordinator = lock_existing(&control, true).unwrap();
            let root = roots[0].clone();
            let (started, ready) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                started.send(()).unwrap();
                enter(&root).map(|lease| drop(lease))
            });
            ready.recv().unwrap();
            std::thread::sleep(SHARED_RETRY * 3);
            if paused {
                let mut state = load(&control).unwrap();
                state.pause = Some(Pause {
                    id: "committed-while-waiting".into(),
                    reason: "explicit pause".into(),
                });
                state.revision += 1;
                store::save(&control.join(STATE), &state).unwrap();
            }
            drop(coordinator);
            assert_eq!(
                waiter.join().unwrap(),
                if paused { Err(Refusal::Paused) } else { Ok(()) }
            );
        }
    }
    #[test]
    fn persistent_coordinator_hold_is_bounded_and_bad_requests_do_not_take_the_gate() {
        let (temp, control, roots, initial) = setup();
        resume(temp.path(), &control, &initial).unwrap();
        let _coordinator = lock_existing(&control, true).unwrap();
        let before = Instant::now();
        assert_eq!(enter(&roots[0]).err(), Some(Refusal::Unavailable));
        assert!(before.elapsed() >= SHARED_WAIT);
        assert!(before.elapsed() < Duration::from_secs(2));
        let malformed = write(
            temp.path(),
            "invalid-pause.json",
            json!({"unexpected":"field"}),
        );
        assert_eq!(
            run(AdmissionCommand::Pause(malformed), &control).unwrap_err(),
            "invalid action request"
        );
    }
    #[test]
    fn damaged_or_incomplete_coverage_cannot_be_resumed_or_used() {
        let (temp, control, roots, initial) = setup();
        fs::remove_file(roots[1].join(BINDING)).unwrap();
        assert!(resume(temp.path(), &control, &initial).is_err());
        assert_eq!(enter(&roots[0]).err(), Some(Refusal::Paused));
        let request = write(
            temp.path(),
            "scope.json",
            json!({"version":1,"scopeId":"shared","stores":roots}),
        );
        assert_eq!(
            run(AdmissionCommand::Configure(request), &control).unwrap(),
            initial
        );
        resume(temp.path(), &control, &initial).unwrap();
        fs::write(roots[1].join(BINDING), "malformed").unwrap();
        assert_eq!(enter(&roots[0]).err(), Some(Refusal::Unavailable));
        assert_eq!(enter(&roots[1]).err(), Some(Refusal::Unavailable));
        fs::remove_file(control.join(STATE)).unwrap();
        assert_eq!(enter(&roots[0]).err(), Some(Refusal::Unavailable));
    }
    #[test]
    fn losing_either_registration_artifact_never_falls_back_to_legacy() {
        for artifact in [BINDING, REQUIRED] {
            for open in [false, true] {
                let (temp, control, roots, initial) = setup();
                if open {
                    resume(temp.path(), &control, &initial).unwrap();
                }
                fs::remove_file(roots[0].join(artifact)).unwrap();
                assert_eq!(enter(&roots[0]).err(), Some(Refusal::Unavailable));
                let state = load(&control).unwrap();
                assert!(coverage(&control, &state).is_err());
                if open {
                    assert_eq!(enter(&roots[1]).err(), Some(Refusal::Unavailable));
                    let paused = pause(temp.path(), &control, 1).unwrap();
                    assert!(resume(temp.path(), &control, &paused).is_err());
                } else {
                    assert!(resume(temp.path(), &control, &initial).is_err());
                }
            }
        }
    }
    #[test]
    fn registration_never_rebinds_or_retrofits_an_existing_journal() {
        let (temp, control, roots, initial) = setup();
        let changed = write(
            temp.path(),
            "different.json",
            json!({"version":1,"scopeId":"different","stores":roots}),
        );
        assert!(run(AdmissionCommand::Configure(changed), &control).is_err());
        assert_eq!(run(AdmissionCommand::Status, &control).unwrap(), initial);
        let used = temp.path().join("used");
        fs::create_dir(&used).unwrap();
        fs::write(used.join("old-operation"), "preserve").unwrap();
        let request = write(
            temp.path(),
            "used.json",
            json!({"version":1,"scopeId":"used","stores":[used]}),
        );
        assert!(
            run(
                AdmissionCommand::Configure(request),
                &temp.path().join("second-control")
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(used.join("old-operation")).unwrap(),
            "preserve"
        );
    }
    #[test]
    fn original_owner_closes_before_create_or_send_without_reopening() {
        for before_send in [false, true] {
            let (temp, control, roots, initial) = setup();
            let (_route_temp, _unused_store, req) = action::tests::setup();
            let store = Store::new(&roots[0]);
            store
                .prepare(&req.original, [req.key.clone()].into())
                .unwrap();
            resume(temp.path(), &control, &initial).unwrap();
            let (_, claimed) = action::claim(&store, &req).unwrap();
            let (owner, _) = claimed.unwrap();
            if before_send {
                let Begin::Admitted(action, permit) = owner
                    .begin_checked(&store, Stage::Creating, |_| Ok(()))
                    .unwrap()
                else {
                    panic!("creation refused")
                };
                drop(permit.check(&action, "create").unwrap());
                owner
                    .advance(
                        &store,
                        Stage::Located {
                            chat: "ahp-chat:/created".into(),
                        },
                    )
                    .unwrap();
            }
            let paused = pause(temp.path(), &control, 1).unwrap();
            let next = if before_send {
                Stage::Sending {
                    chat: "ahp-chat:/created".into(),
                }
            } else {
                Stage::Creating
            };
            assert!(matches!(
                owner.begin_checked(&store, next, |_| Ok(())).unwrap(),
                Begin::Refused(Refusal::Paused)
            ));
            let closed = action::outcome(&store, &owner.reference).unwrap();
            assert_eq!(closed["status"], "not-dispatched");
            let journal = store
                .root()
                .join(req.original.id().unwrap())
                .join("record.json");
            let bytes = fs::read(&journal).unwrap();
            resume(temp.path(), &control, &paused).unwrap();
            assert!(action::claim(&store, &req).unwrap().1.is_none());
            assert_eq!(
                action::recover(&store, &req.original).unwrap()[&req.key],
                closed
            );
            assert_eq!(fs::read(&journal).unwrap(), bytes);
        }
    }
}
