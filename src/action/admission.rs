//! Explicit coordinator admission, independent of provider health and migration.
//! Registration precedes callers. Only registered stores are covered; legacy
//! stores remain compatible. A pause fences socket writes, not remote queues.
//!
//! The same registration can also carry a shared runtime: one committed editor
//! binding for every member store. Populated stores join by explicit
//! enrollment, which writes sidecars and never a journal.
use super::{
    binding::Transport,
    read, store,
    types::{Result, Stage, hash},
};
use crate::assignment::shared as saved;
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
// Declares that this store's connections resolve through the shared runtime.
// It is separate from both admission artifacts so that losing any one of the
// three cannot restore an action's captured editor instance.
const RUNTIME: &str = ".runtime-required.json";
const STATE: &str = "control.json";
const GATE: &str = ".admission.lock";
const SHARED_WAIT: Duration = Duration::from_millis(250);
const SHARED_RETRY: Duration = Duration::from_millis(10);
const JOIN_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scope {
    version: u32,
    scope_id: String,
    stores: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    saved_pairs: Vec<saved::Member>,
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
    // Absent for an admission-only scope, whose stores keep captured editors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<Runtime>,
}
/// The one editor binding every enrolled store connects through.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Runtime {
    pub generation: u64,
    pub transport: Transport,
    /// The immutable record that justified this generation.
    pub evidence: Evidence,
}
/// An immutable, uniquely named file in the control directory.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    pub file: String,
    pub sha256: String,
}
impl Evidence {
    fn valid(&self) -> bool {
        Path::new(&self.file).components().count() == 1
            && self.file.ends_with(".json")
            && !self.file.starts_with('.')
            && self.sha256.len() == 64
            && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
}
/// A store's committed shared runtime, as the binding resolver consumes it.
pub(super) struct SharedRuntime {
    pub generation: u64,
    pub transport: Transport,
    pub evidence: Evidence,
}

/// Ordinary saved operations keep one committed transport for their entire
/// invocation. Coordination must wait for those operators to close; an
/// observer never acquires permission to create or replay an assignment.
pub(crate) struct SavedLease {
    pub control: PathBuf,
    pub transport: Transport,
    pub generation: u64,
    pub provider: String,
    _gate: FileLease,
    session: String,
    _conversation: Option<FileLease>,
}
impl SavedLease {
    pub fn apply(&self, config: &mut crate::assignment::profile::Config) {
        config.target.cli = self.transport.cli.clone();
        config.target.profile = self.transport.profile.clone();
        config.target.instance_id = self.transport.instance_id.clone();
    }

    /// Service-bearing operations and sends reserve the captured session.
    /// Fresh observers only retain the shared transport/admission lease.
    pub fn reserve_conversation(&mut self) -> Result<()> {
        if self._conversation.is_none() {
            self._conversation = Some(super::continuation::lease(&self.control, &self.session)?);
        }
        Ok(())
    }
}
pub(crate) fn saved_operation(config: &Path, receipt: &Path) -> Result<Option<SavedLease>> {
    let Some(declaration) = saved::declaration(receipt)? else {
        return Ok(None);
    };
    let control = declaration.control.clone();
    let gate = lock_existing(&control, false)?;
    let state = load(&control)?;
    coverage(&control, &state)?;
    let member = state
        .scope
        .saved_pairs
        .iter()
        .find(|member| member.receipt == receipt && member.config == config)
        .ok_or("saved pair is not in its declared shared scope")?;
    if declaration != member.declaration(&control, &state.scope.scope_id)? {
        return Err("saved-pair declaration differs from its shared scope".into());
    }
    if state.pause.is_some() {
        return Err("shared saved-pair admission is paused".into());
    }
    let runtime = state.runtime.ok_or("saved pair has no shared runtime")?;
    Ok(Some(SavedLease {
        control,
        session: member.session().to_owned(),
        _conversation: None,
        transport: runtime.transport,
        generation: runtime.generation,
        provider: member.provider.clone(),
        _gate: gate,
    }))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnrollRequest {
    version: u32,
    scope_id: String,
    // Null creates the control; otherwise the paused revision being extended.
    expected_revision: Option<u64>,
    stores: Vec<PathBuf>,
    runtime: Transport,
    #[serde(default)]
    retained_actions: Vec<Value>,
    #[serde(default)]
    saved_pairs: Vec<saved::Request>,
    #[serde(default)]
    retained_saved_pairs: Vec<saved::Retained>,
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
/// Resolve a store before creating anything. Existing ancestor aliases keep
/// their filesystem meaning; only missing normal path components are appended.
/// In particular, never lexically erase an unresolved `..` across a symlink.
fn canonical_store(root: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        return Err("admission paths must be absolute".into());
    }
    let mut ancestor = root;
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if missing.is_empty() && (meta.file_type().is_symlink() || !meta.is_dir()) {
                    return Err("registered stores must be directories, not links".into());
                }
                let mut resolved = canonical(ancestor)?;
                if !fs::metadata(&resolved).is_ok_and(|meta| meta.is_dir()) {
                    return Err("registered store ancestor must be a directory".into());
                }
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(std::path::Component::Normal(name)) = ancestor.components().next_back()
                else {
                    return Err("invalid unresolved registered store path".into());
                };
                missing.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or("invalid registered store path")?;
            }
            Err(_) => return Err("registered store unavailable".into()),
        }
    }
}
fn load(control: &Path) -> Result<Control> {
    let state: Control = read(&control.join(STATE))?;
    let scope = &state.scope;
    if scope.version != 1
        || scope.scope_id.trim().is_empty()
        || scope.stores.is_empty()
        || scope.stores.iter().any(|path| !path.is_absolute())
        || scope.stores.windows(2).any(|pair| pair[0] >= pair[1])
        || scope
            .saved_pairs
            .windows(2)
            .any(|pair| pair[0].receipt >= pair[1].receipt)
        || state
            .pause
            .as_ref()
            .is_some_and(|p| p.id.trim().is_empty() || p.reason.trim().is_empty())
        || state.runtime.as_ref().is_some_and(|runtime| {
            runtime.generation == 0
                || runtime.transport.validate().is_err()
                || !runtime.evidence.valid()
        })
    {
        return Err("invalid admission control".into());
    }
    Ok(state)
}
fn summary(state: &Control) -> Value {
    let mut value = json!({"version":1,"scopeId":state.scope.scope_id,"state":if state.pause.is_some(){"paused"}else{"open"},"revision":state.revision,"pause":state.pause});
    if let Some(runtime) = &state.runtime {
        // A shared scope also reports its membership and single committed
        // generation. Admission-only scopes keep their original summary.
        value["stores"] = json!(state.scope.stores);
        value["savedPairs"] = json!(state.scope.saved_pairs);
        value["runtime"] = json!({"generation":runtime.generation,"cli":runtime.transport.cli,"profile":runtime.transport.profile,"instanceId":runtime.transport.instance_id,"evidence":runtime.evidence});
    }
    value
}
/// A registration artifact is a regular file owned by its store. A link could
/// make two stores share, or silently lose, one declaration.
fn artifact(root: &Path, name: &str) -> Result<Option<Binding>> {
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => read::<Binding>(&path)
            .map(Some)
            .map_err(|_| "invalid registration artifact".into()),
        Ok(_) => Err("registration artifact must be a regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("registration artifact unavailable".into()),
    }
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
            // A shared runtime and each member's declaration exist together.
            || artifact(root, RUNTIME)?.map(|declared| declared == expected)
                != state.runtime.as_ref().map(|_| true)
        {
            return Err("admission registration coverage is incomplete".into());
        }
    }
    saved::coverage(&state.scope.saved_pairs, control, &state.scope.scope_id)?;
    committed_saved_population(control, state)
}

/// Enrollment may repair declarations from an interrupted publication, but it
/// cannot legitimize a population that differs from the last committed record.
/// Keep this check separate from declaration coverage so first enrollment and
/// an interrupted extension can finish publishing their matching declarations.
fn committed_saved_population(control: &Path, state: &Control) -> Result<()> {
    if !state.scope.saved_pairs.is_empty() && state.runtime.is_none() {
        return Err("saved-pair membership requires a shared runtime".into());
    }
    if let Some(runtime) = &state.runtime {
        let evidence: Value = serde_json::from_slice(&verify_evidence(control, &runtime.evidence)?)
            .map_err(|_| "invalid shared runtime evidence")?;
        if evidence.get("savedPairs").cloned().unwrap_or(json!([]))
            != json!(state.scope.saved_pairs)
        {
            return Err(
                "saved-pair population differs from its committed generation evidence".into(),
            );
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
            // The runtime declaration alone still marks a registered store.
            return match fs::symlink_metadata(root.join(RUNTIME)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(Refusal::Unavailable),
            };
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
        // A pause does not certify damaged registration or generation evidence.
        // Verify availability before classifying the coordinator's intent.
        coverage(&control, &state)?;
        if state.pause.is_some() {
            return Ok(None);
        }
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
    if !scope.saved_pairs.is_empty() {
        return Err("saved pairs require explicit shared-runtime enrollment".into());
    }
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
            if name != ".migration.lock" && name != BINDING && name != REQUIRED && name != RUNTIME {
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
        runtime: None,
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

/// The store's committed shared runtime: `None` for a legacy store and for an
/// admission-only scope. A partial, damaged or contradictory registration is
/// an error, so an enrolled store never reverts to a captured editor instance.
pub(super) fn shared_runtime(root: &Path) -> Result<Option<SharedRuntime>> {
    let binding = artifact(root, BINDING)?;
    let required = artifact(root, REQUIRED)?;
    let declared = artifact(root, RUNTIME)?;
    let (binding, required) = match (binding, required) {
        (None, None) if declared.is_none() => return Ok(None),
        (Some(binding), Some(required)) => (binding, required),
        _ => return Err("store registration is incomplete".into()),
    };
    if required != binding {
        return Err("admission binding and required declaration differ".into());
    }
    let control = canonical(&binding.control)?;
    if control != binding.control {
        return Err("admission binding path differs".into());
    }
    let state = load(&control)?;
    if binding != expected_binding(&control, &state)
        || !state.scope.stores.contains(&canonical(root)?)
    {
        return Err("store registration differs from its configured scope".into());
    }
    match (&state.runtime, declared) {
        (None, None) => Ok(None),
        (Some(runtime), Some(declared)) if declared == binding => {
            // The record that justified this generation must still be the
            // one that was committed. Without it the binding is unavailable.
            coverage(&control, &state)?;
            Ok(Some(SharedRuntime {
                generation: runtime.generation,
                transport: runtime.transport.clone(),
                evidence: runtime.evidence.clone(),
            }))
        }
        _ => Err("shared runtime enrollment is incomplete".into()),
    }
}

/// Whether both admission artifacts mark this store as registered.
pub(super) fn is_registered(root: &Path) -> Result<bool> {
    Ok(artifact(root, BINDING)?.is_some() && artifact(root, REQUIRED)?.is_some())
}

/// A fully covered registration, read without changing or pausing it.
pub(super) struct Registered {
    pub scope_id: String,
    pub stores: Vec<PathBuf>,
}
/// Continuations share one conversation reservation across every declared
/// caller and saved-pair operator. The admission lease protects this membership
/// while a new claim is recorded; an existing action remains an ordinary
/// member of migration and checkpoint inventories.
pub(super) fn conversation_scope(
    root: &Path,
) -> Result<(PathBuf, Vec<PathBuf>, Vec<saved::Member>)> {
    shared_runtime(root)?;
    match artifact(root, BINDING)? {
        None => {
            let root = canonical(root)?;
            Ok((root.clone(), vec![root], vec![]))
        }
        Some(binding) => {
            let state = load(&binding.control)?;
            coverage(&binding.control, &state)?;
            Ok((binding.control, state.scope.stores, state.scope.saved_pairs))
        }
    }
}
pub(super) fn registered(control: &Path) -> Result<Registered> {
    let control = canonical(control)?;
    let state = load(&control)?;
    coverage(&control, &state)?;
    Ok(Registered {
        scope_id: state.scope.scope_id,
        stores: state.scope.stores,
    })
}

/// Coordinator evidence is written once under a unique name. The control state
/// is the only file a coordinator operation ever replaces.
pub(super) fn record_evidence(control: &Path, kind: &str, value: &Value) -> Result<Evidence> {
    let file = format!("{kind}-{}.json", uuid::Uuid::new_v4());
    let path = control.join(&file);
    store::save(&path, value)?;
    let bytes = fs::read(&path).map_err(|_| "coordinator evidence unavailable")?;
    Ok(Evidence {
        file,
        sha256: hash(&bytes),
    })
}
/// The named evidence file still has the digest that was recorded for it.
fn verify_evidence(control: &Path, evidence: &Evidence) -> Result<Vec<u8>> {
    if !evidence.valid() {
        return Err("invalid coordinator evidence address".into());
    }
    let bytes =
        fs::read(control.join(&evidence.file)).map_err(|_| "coordinator evidence unavailable")?;
    if hash(&bytes) != evidence.sha256 {
        return Err("coordinator evidence differs from its recorded digest".into());
    }
    Ok(bytes)
}
pub(super) fn read_evidence(control: &Path, evidence: &Evidence, kind: &str) -> Result<Value> {
    if !evidence.file.starts_with(&format!("{kind}-")) {
        return Err("invalid coordinator evidence address".into());
    }
    serde_json::from_slice(&verify_evidence(control, evidence)?)
        .map_err(|_| "invalid coordinator evidence".into())
}

/// Exclusive coordinator access to a paused, fully registered shared scope.
/// Checkpoint and switch read and replace the runtime only through this.
pub(super) struct Coordinated {
    control: PathBuf,
    state: Control,
    runtime: Runtime,
    pause_id: String,
    _gate: FileLease,
}
impl Coordinated {
    pub fn open(control: &Path, expected_revision: u64) -> Result<Self> {
        let control = canonical(control)?;
        let gate = lock_existing(&control, true)?;
        let state = load(&control)?;
        if state.revision != expected_revision {
            return Err("admission revision differs".into());
        }
        let pause_id = state
            .pause
            .as_ref()
            .map(|pause| pause.id.clone())
            .ok_or("this operation requires an explicit admission pause")?;
        let runtime = state
            .runtime
            .clone()
            .ok_or("this scope has no shared runtime; enroll its stores first")?;
        verify_evidence(&control, &runtime.evidence)?;
        // A missing member or lost declaration is not a smaller scope.
        coverage(&control, &state)?;
        Ok(Self {
            control,
            state,
            runtime,
            pause_id,
            _gate: gate,
        })
    }
    pub fn control(&self) -> &Path {
        &self.control
    }
    pub fn saved_pairs(&self) -> &[saved::Member] {
        &self.state.scope.saved_pairs
    }
    pub fn scope_id(&self) -> &str {
        &self.state.scope.scope_id
    }
    pub fn revision(&self) -> u64 {
        self.state.revision
    }
    pub fn pause_id(&self) -> &str {
        &self.pause_id
    }
    pub fn stores(&self) -> &[PathBuf] {
        &self.state.scope.stores
    }
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }
    /// The single commit point. One atomic replacement of the control state
    /// publishes the verified generation to every enrolled store at once; no
    /// reader can observe some stores on the old endpoint and some on the new.
    pub fn commit(mut self, transport: Transport, evidence: Evidence) -> Result<Value> {
        self.state.runtime = Some(Runtime {
            generation: self
                .runtime
                .generation
                .checked_add(1)
                .ok_or("runtime generation exhausted")?,
            transport,
            evidence,
        });
        self.state.revision = self
            .state
            .revision
            .checked_add(1)
            .ok_or("admission revision exhausted")?;
        store::save(&self.control.join(STATE), &self.state)?;
        Ok(summary(&self.state))
    }
}

/// A configured caller's first use brings its new, empty store into the
/// shared runtime. This is the only enrollment that is not a coordinator
/// request, and it is deliberately narrow: an empty store has no work to
/// validate or drain, so joining cannot change what any reference means.
/// A populated store is refused here and needs explicit enrollment.
///
/// The gate is taken before any store lock, in the coordinator's own order.
/// Declarations are written before the scope that names the store, so an
/// interruption leaves this store refusing admission while every existing
/// member keeps working. Joining is allowed during a pause: the store becomes
/// a member, and its first start is then refused like any member's. The
/// revision advances, so a checkpoint taken before the join no longer
/// describes the scope.
pub(super) fn join(root: &Path, control: &Path) -> Result<()> {
    if !control.is_absolute() || !root.is_absolute() {
        return Err("admission paths must be absolute".into());
    }
    let declarations = [
        artifact(root, BINDING)?,
        artifact(root, REQUIRED)?,
        artifact(root, RUNTIME)?,
    ];
    let declared = declarations.iter().flatten().next();
    if let Some(binding) = declared {
        if binding.version != 1
            || binding.scope_id.trim().is_empty()
            || !binding.control.is_absolute()
            || declarations.iter().flatten().any(|other| other != binding)
        {
            return Err("store admission declarations are invalid or contradictory".into());
        }
        let meta = fs::symlink_metadata(root).map_err(|_| "registered store unavailable")?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("registered stores must be directories, not links".into());
        }
    }
    // A missing control cannot be canonicalized. Only the exact stored path
    // can identify it then; never guess another control or a captured editor.
    let control = match canonical(control) {
        Ok(path) => path,
        Err(error) => {
            if declarations.iter().all(Option::is_some)
                && declared.is_some_and(|binding| binding.control == control)
            {
                return Ok(());
            }
            return Err(error);
        }
    };
    if let Some(binding) = declared {
        if binding.control != control {
            return Err("store is registered with a different admission control".into());
        }
        match load(&control) {
            Ok(state) => {
                if binding != &expected_binding(&control, &state) {
                    return Err("store admission declarations differ from configured scope".into());
                }
                if state.runtime.is_some() && state.scope.stores.contains(&canonical(root)?) {
                    // Preparation does not grant admission. Preserve the action
                    // address so launch can durably refuse missing declarations,
                    // generation evidence or other unavailable coverage.
                    return Ok(());
                }
            }
            Err(_) if declarations.iter().all(Option::is_some) => {
                // Complete, agreeing declarations preserve refusal even if a
                // first join may have been interrupted before membership commit.
                // This neither asserts membership nor repairs any declaration.
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }
    // Owners hold this gate only for a bounded socket write, and another
    // first use of the same store may be joining it right now.
    let deadline = Instant::now() + JOIN_WAIT;
    let _gate = loop {
        match lock_existing(&control, true) {
            Ok(lease) => break lease,
            Err(_) if Instant::now() < deadline => std::thread::sleep(SHARED_RETRY),
            Err(error) => return Err(error),
        }
    };
    let mut state = load(&control)?;
    if state.runtime.is_none() {
        return Err("this scope has no shared runtime; enroll its stores first".into());
    }
    // A damaged existing member is not repaired by adding another.
    coverage(&control, &state)?;
    let root = canonical_store(root)?;
    if state.scope.stores.contains(&root) {
        // Another first use of this store finished while this one waited.
        return Ok(());
    }
    if root.starts_with(&control)
        || control.starts_with(&root)
        || state
            .scope
            .stores
            .iter()
            .any(|member| root.starts_with(member) || member.starts_with(&root))
    {
        return Err("admission stores must be distinct and nonoverlapping".into());
    }
    fs::create_dir_all(&root).map_err(|_| "cannot create registered action store")?;
    let lock = store::open_lock(&root.join(".migration.lock"))?;
    lock.try_lock()
        .map_err(|_| "action store has active admission or migration")?;
    let _store = FileLease::acquired(lock);
    for entry in fs::read_dir(&root).map_err(|_| "cannot inspect registration store")? {
        let name = entry
            .map_err(|_| "cannot inspect registration store")?
            .file_name();
        // A never-used store holds only lock files, and perhaps the
        // declarations of an earlier join that was interrupted.
        if name != ".migration.lock"
            && name != ".prepare.lock"
            && name != RUNTIME
            && name != REQUIRED
            && name != BINDING
        {
            return Err(
                "only a new, empty store joins on first use; a populated store needs coordinator enrollment"
                    .into(),
            );
        }
    }
    let binding = expected_binding(&control, &state);
    for name in [RUNTIME, REQUIRED, BINDING] {
        match artifact(&root, name)? {
            Some(found) if found != binding => {
                return Err("action store already belongs to another admission scope".into());
            }
            Some(_) => {}
            None => store::save(&root.join(name), &binding)?,
        }
    }
    state.scope.stores.push(root);
    state.scope.stores.sort();
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or("admission revision exhausted")?;
    store::save(&control.join(STATE), &state)?;
    coverage(&control, &state)
}

/// Bring populated or new stores into one shared runtime. Only sidecars at
/// each store root and files in the control directory are written; every
/// journal, reference and retained result keeps its exact bytes.
///
/// Enrollment cannot stop a process that predates these gates. Such a process
/// keeps using the editor its route captured, which is why the result reports
/// `legacyProcessesRespectGate: false` instead of claiming a fence.
fn enroll(control: &Path, request: &Path) -> Result<Value> {
    let request_sha256 = hash(&fs::read(request).map_err(|_| "cannot open action request")?);
    let mut request: EnrollRequest = read(request)?;
    if request.version != 1 || request.scope_id.trim().is_empty() || request.stores.is_empty() {
        return Err("invalid enrollment request".into());
    }
    if !control.is_absolute() || request.stores.iter().any(|p| !p.is_absolute()) {
        return Err("admission paths must be absolute".into());
    }
    request.runtime.validate()?;
    fs::create_dir_all(control).map_err(|_| "cannot create admission control")?;
    let control = canonical(control)?;
    let gate = store::open_lock(&control.join(GATE))?;
    gate.try_lock()
        .map_err(|_| "admission enrollment is busy")?;
    let _gate = FileLease::acquired(gate);
    let existing = match fs::metadata(control.join(STATE)) {
        Ok(_) => Some(load(&control)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("admission control unavailable".into()),
    };
    if let Some(state) = &existing {
        committed_saved_population(&control, state)?;
    }
    for root in &mut request.stores {
        *root = canonical_store(root)?;
        if root.starts_with(&control) || control.starts_with(&*root) {
            return Err("admission control and stores must be separate directories".into());
        }
    }
    let mut requested = request.stores.clone();
    requested.sort();
    if requested.windows(2).any(|p| p[0] == p[1]) {
        return Err("admission stores must be distinct and nonoverlapping".into());
    }
    // Membership only grows: every existing member stays, in the same scope.
    let mut stores: Vec<PathBuf> = existing
        .iter()
        .flat_map(|state| state.scope.stores.iter().cloned())
        .chain(requested)
        .collect();
    stores.sort();
    stores.dedup();
    if stores.windows(2).any(|p| p[1].starts_with(&p[0])) {
        return Err("admission stores must be distinct and nonoverlapping".into());
    }
    let mut saved_pairs = existing
        .as_ref()
        .map(|state| state.scope.saved_pairs.clone())
        .unwrap_or_default();
    let mut requested_pairs = Vec::new();
    for input in &request.saved_pairs {
        let member = saved::Member::prepare(input)?;
        if member.config.starts_with(&control) || member.receipt.starts_with(&control) {
            return Err("shared control and saved-pair files must be separate".into());
        }
        if requested_pairs
            .iter()
            .any(|known: &saved::Member| known.receipt == member.receipt)
        {
            return Err("saved pair appears more than once in enrollment".into());
        }
        if let Some(known) = saved_pairs
            .iter()
            .find(|known| known.receipt == member.receipt)
        {
            if known != &member {
                return Err("registered saved pair cannot be rebound".into());
            }
        } else {
            saved_pairs.push(member.clone());
        }
        requested_pairs.push(member);
    }
    saved_pairs.sort_by(|a, b| a.receipt.cmp(&b.receipt));
    if let Some(state) = &existing {
        if state.scope.scope_id != request.scope_id {
            return Err("admission scope cannot be rebound".into());
        }
        if state
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.transport != request.runtime)
        {
            return Err(
                "stores enroll against the committed shared runtime; the requested runtime differs"
                    .into(),
            );
        }
        // The same enrollment, acknowledged again after a lost reply, finds
        // its own result already committed and complete.
        let committed = state.runtime.is_some()
            && state.scope.stores == stores
            && state.scope.saved_pairs == saved_pairs
            && coverage(&control, state).is_ok();
        match request.expected_revision {
            Some(expected) if expected == state.revision => {}
            Some(expected) if committed && expected.checked_add(1) == Some(state.revision) => {
                return Ok(summary(state));
            }
            None if committed && state.revision == 0 => return Ok(summary(state)),
            None => {
                return Err(
                    "admission control already exists; supply its expected revision".into(),
                );
            }
            Some(_) => return Err("admission revision differs".into()),
        }
        if state.pause.is_none() {
            return Err("enrollment requires an explicit admission pause".into());
        }
    } else if request.expected_revision.is_some() {
        return Err("admission control does not exist at the expected revision".into());
    }
    let scope = Scope {
        version: 1,
        scope_id: request.scope_id.clone(),
        stores,
        saved_pairs,
    };
    // Pair operators take their original receipt guard before opening any
    // transport. No sidecar is published until all pairs are locked/validated.
    let _saved_guards = saved::guards(&scope.saved_pairs)?;
    for (input, member) in request.saved_pairs.iter().zip(&requested_pairs) {
        if &saved::Member::prepare(input)? != member {
            return Err("saved pair changed during enrollment".into());
        }
    }
    let saved_inventory = saved::inventory(&scope.saved_pairs, &request.retained_saved_pairs)?;
    for member in &scope.saved_pairs {
        saved::check_existing(member, &member.declaration(&control, &scope.scope_id)?)?;
    }
    let binding = Binding {
        version: 1,
        control: control.clone(),
        scope_id: scope.scope_id.clone(),
    };
    for root in &scope.stores {
        for name in [RUNTIME, REQUIRED, BINDING] {
            if artifact(root, name)?.is_some_and(|found| found != binding) {
                return Err("action store already belongs to another admission scope".into());
            }
        }
    }
    super::migration::canonical_retained(&mut request.retained_actions)?;
    for root in &scope.stores {
        fs::create_dir_all(root).map_err(|_| "cannot create registered action store")?;
    }
    // Validates every journal and owner lifetime in every member store, and
    // holds their gates so nothing is claimed or rewritten while sidecars land.
    let guard = super::migration_guard(&scope.stores, &request.retained_actions)?;
    let records = super::migration::record_digests(&scope.stores)?;
    for member in &guard.members {
        let Some(action) = &member.action else {
            continue;
        };
        if member.terminal {
            continue;
        }
        if member.owner_running
            && matches!(
                action.progress,
                Stage::Claimed | Stage::Creating | Stage::Located { .. }
            )
        {
            return Err(
                "an original owner is still preparing dispatch; enroll after it settles".into(),
            );
        }
        // Unfinished work must already live on the runtime being declared.
        // A reviewed historical exception is named by its exact record.
        if Transport::captured(&action.route)? != request.runtime && !member.retained {
            return Err(
                "an unresolved action was captured against a different editor binding; retain its reviewed record exactly or enroll against its source"
                    .into(),
            );
        }
    }
    let generation = existing
        .as_ref()
        .and_then(|state| state.runtime.as_ref())
        .map_or(1, |runtime| runtime.generation);
    let evidence = record_evidence(
        &control,
        "enrollment",
        &json!({
            "version":1,"kind":"shared-runtime-enrollment",
            "recordedAt":chrono::Utc::now().to_rfc3339(),
            "requestSha256":request_sha256,"scopeId":scope.scope_id,
            "previousRevision":existing.as_ref().map(|state| state.revision),
            "stores":scope.stores,"enrolled":request.stores,
            "runtime":{"generation":generation,"transport":request.runtime},
            "previous":existing.as_ref().and_then(|state| state.runtime.as_ref()).map(|runtime| &runtime.evidence),
            "inventory":guard.inventory,"retainedActions":request.retained_actions,
            "savedPairs":scope.saved_pairs,"savedPairInventory":saved_inventory,
            "retainedSavedPairs":request.retained_saved_pairs,
            "blockers":guard.blockers,"records":records,
            "legacyProcessesRespectGate":false,
        }),
    )?;
    // Declarations precede the control state that names their stores. An
    // interruption leaves a marked store refusing admission and transport
    // until this same enrollment completes; it never reverts to legacy.
    for root in &scope.stores {
        for name in [RUNTIME, REQUIRED, BINDING] {
            if artifact(root, name)?.is_none() {
                store::save(&root.join(name), &binding)?;
            }
        }
    }
    for member in &scope.saved_pairs {
        saved::publish(member, &member.declaration(&control, &scope.scope_id)?)?;
    }
    if saved::inventory(&scope.saved_pairs, &request.retained_saved_pairs)? != saved_inventory {
        return Err("registered saved artifacts changed during enrollment".into());
    }
    if super::migration::record_digests(&scope.stores)? != records {
        return Err("a registered journal changed during enrollment".into());
    }
    let state = Control {
        scope,
        revision: match &existing {
            Some(state) => state
                .revision
                .checked_add(1)
                .ok_or("admission revision exhausted")?,
            None => 0,
        },
        pause: existing
            .as_ref()
            .and_then(|state| state.pause.clone())
            .or_else(|| {
                Some(Pause {
                    id: uuid::Uuid::new_v4().to_string(),
                    reason: "Initial registration requires coordinator resume.".into(),
                })
            }),
        runtime: Some(Runtime {
            generation,
            transport: request.runtime.clone(),
            evidence,
        }),
    };
    store::save(&control.join(STATE), &state)?;
    coverage(&control, &state)?;
    let mut result = summary(&state);
    result["enrolled"] = json!(request.stores);
    result["inventory"] = guard.inventory.clone();
    result["blockers"] = json!(guard.blockers);
    result["recordsUnchanged"] = json!(true);
    result["legacyProcessesRespectGate"] = json!(false);
    Ok(result)
}

pub(crate) fn run(command: AdmissionCommand, control: &Path) -> Result<Value> {
    if let AdmissionCommand::Configure(request) = &command {
        return configure(control, request);
    }
    if let AdmissionCommand::Enroll(request) = &command {
        return enroll(control, request);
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
        // Checkpoint, switch and recovery contact a host; `coordinate` runs them.
        _ => return Err("unsupported admission command".into()),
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

    #[cfg(unix)]
    #[test]
    fn missing_store_resolution_is_read_only_and_preserves_ancestor_meaning() {
        let temp = TempDir::new().unwrap();
        let base = canonical(temp.path()).unwrap();
        let nested = base.join("missing/deep/store");
        assert_eq!(canonical_store(&nested).unwrap(), nested);
        assert!(!base.join("missing").exists());
        std::os::unix::fs::symlink(&base, base.join("alias")).unwrap();
        assert_eq!(
            canonical_store(&base.join("alias/missing/deep/store")).unwrap(),
            nested
        );
        assert!(canonical_store(&base.join("alias")).is_err());
        std::os::unix::fs::symlink(base.join("absent"), base.join("broken")).unwrap();
        assert!(canonical_store(&base.join("broken/child/store")).is_err());
        fs::write(base.join("file"), b"preserve").unwrap();
        assert!(canonical_store(&base.join("file/child/store")).is_err());
        assert!(canonical_store(&base.join("missing/../other/store")).is_err());
        assert!(!base.join("absent").exists());
        assert!(!base.join("missing").exists());
        assert!(!base.join("other").exists());
        assert_eq!(fs::read(base.join("file")).unwrap(), b"preserve");
    }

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
        // Even a valid pause cannot make this damaged scope available.
        assert_eq!(enter(&roots[0]).err(), Some(Refusal::Unavailable));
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
