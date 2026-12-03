//! An explicit, reversible ingress for already-loaded hosts and pinned binaries.
//! Nothing discovers a deployment from a home directory or an arbitrary store.
//! A shared lease spans mutations; local waits release it after validation.
//! Publishing a hold drains invocations that could join or write a journal.
//! Detached owners and coordinator operations still need their own drain proof.

use crate::{
    action,
    invocation::{ActionCommand, AssignmentCommand, Invocation},
    lease::FileLease,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Passthrough,
    Hold,
    Active,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Compatibility {
    Current,
    F1,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binary {
    path: PathBuf,
    sha256: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Ingress {
    /// The exact path being redirected, retained for installation review.
    path: PathBuf,
    original: Binary,
    compatibility: Compatibility,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FutureStores {
    root: PathBuf,
    /// The old prepare wire has the original target but no config path. Bind
    /// it here, then require the same route on launch before any dispatch.
    targets: BTreeMap<String, Route>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Route {
    file: Binary,
    affinity: Affinity,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Affinity {
    /// Both absent means the pinned route must explicitly use runtime: shared.
    cli: Option<String>,
    profile: Option<String>,
    provider: String,
    model: Value,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    revision: u64,
    mode: Mode,
    /// Once shared routing has been activated, returning to an old binary is
    /// not a history-preserving rollback. Keep the new binding and switch it.
    activated: bool,
    candidate: Binary,
    entries: BTreeMap<String, Ingress>,
    control: PathBuf,
    stores: Vec<PathBuf>,
    future_stores: Vec<FutureStores>,
    /// Saved operations are either local-result-only or explicitly scoped.
    /// A shared pair must also belong to this deployment's central control.
    saved_receipts: SavedReceipts,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
enum SavedReceipts {
    LocalResultOnly,
    Declared { pairs: Vec<SavedPair> },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPair {
    config: PathBuf,
    receipt: PathBuf,
    identity: crate::assignment::DeploymentIdentity,
    #[serde(default, rename = "sharedRuntime")]
    shared_runtime: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Update {
    expected_revision: u64,
    next: Manifest,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn clean_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(
            "deployment paths must be explicit absolute paths without dot components".into(),
        );
    }
    Ok(())
}

/// Reject symlink traversal, including in the existing parents of a new store.
fn physical_path(path: &Path) -> Result<()> {
    clean_path(path)?;
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("deployment paths must not traverse symlinks".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("deployment path cannot be inspected".into()),
        }
    }
    Ok(())
}

fn validate_binary(binary: &Binary) -> Result<()> {
    clean_path(&binary.path)?;
    if binary.sha256.len() != 64 || !binary.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid deployment binary digest".into());
    }
    Ok(())
}
fn verify_binary(binary: &Binary) -> Result<()> {
    validate_binary(binary)?;
    physical_path(&binary.path)?;
    let bytes = fs::read(&binary.path).map_err(|_| "deployment pinned file unavailable")?;
    if digest(&bytes) != binary.sha256 {
        return Err("deployment binary digest differs".into());
    }
    Ok(())
}

impl Manifest {
    fn validate(&self) -> Result<()> {
        if self.version != 1
            || self.entries.is_empty()
            || self.entries.keys().any(|s| s.trim().is_empty())
            || (self.mode == Mode::Active && !self.activated)
            || (self.mode == Mode::Passthrough && self.activated)
        {
            return Err("invalid deployment manifest".into());
        }
        validate_binary(&self.candidate)?;
        clean_path(&self.control)?;
        for entry in self.entries.values() {
            clean_path(&entry.path)?;
            validate_binary(&entry.original)?;
            if entry.original.path == self.candidate.path || entry.original.path == entry.path {
                return Err(
                    "deployment passthrough must name a separate preserved original".into(),
                );
            }
        }
        for store in &self.stores {
            clean_path(store)?;
        }
        for future in &self.future_stores {
            clean_path(&future.root)?;
            if future.targets.is_empty() || future.targets.keys().any(|key| key.trim().is_empty()) {
                return Err("future store scope requires an explicit target registry".into());
            }
            for route in future.targets.values() {
                validate_binary(&route.file)?;
            }
        }
        for mut sorted in [
            self.stores.clone(),
            self.future_stores.iter().map(|s| s.root.clone()).collect(),
        ] {
            sorted.sort();
            if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err("duplicate deployment store declaration".into());
            }
        }
        if let SavedReceipts::Declared { pairs } = &self.saved_receipts {
            for pair in pairs {
                clean_path(&pair.config)?;
                clean_path(&pair.receipt)?;
                clean_path(&pair.identity.cli)?;
                clean_path(&pair.identity.profile)?;
                clean_path(&pair.identity.workspace)?;
                if pair.identity.session.is_empty()
                    || pair.identity.chat.is_empty()
                    || !pair.identity.model.is_object()
                    || pair.identity.provider.as_deref().is_none_or(str::is_empty)
                {
                    return Err("invalid declared saved identity".into());
                }
            }
            if pairs.is_empty() {
                return Err("declared saved receipt policy requires explicit pairs".into());
            }
        }
        Ok(())
    }
    fn scope(&self, root: &Path) -> Result<Option<&FutureStores>> {
        physical_path(root)?;
        let exact = self.stores.iter().any(|s| s == root);
        let matches: Vec<_> = self
            .future_stores
            .iter()
            .filter(|scope| root != scope.root && root.starts_with(&scope.root))
            .collect();
        if matches.len() > 1 {
            return Err("future store scopes overlap at this store".into());
        }
        if !exact && matches.is_empty() {
            return Err("store is not declared by this deployment".into());
        }
        // A specifically inventoried store always needs explicit enrollment.
        Ok(if exact {
            None
        } else {
            matches.first().copied()
        })
    }
}

impl Route {
    fn verify(&self) -> Result<()> {
        verify_binary(&self.file)?;
        let route: Value = serde_json::from_slice(
            &fs::read(&self.file.path).map_err(|_| "deployment route unavailable")?,
        )
        .map_err(|_| "invalid deployment route")?;
        if route["provider"].as_str() != Some(&self.affinity.provider)
            || route["model"] != self.affinity.model
        {
            return Err("deployment route provider or model differs from approved affinity".into());
        }
        match (&self.affinity.cli, &self.affinity.profile) {
            (Some(cli), Some(profile))
                if route["cli"].as_str() == Some(cli)
                    && route["profile"].as_str() == Some(profile) => {}
            (None, None)
                if route["runtime"] == "shared"
                    && route.get("cli").is_none()
                    && route.get("profile").is_none() => {}
            _ => return Err("deployment route transport differs from approved affinity".into()),
        }
        Ok(())
    }
}

impl FutureStores {
    fn request(&self, command: &ActionCommand, file: &Path) -> Result<()> {
        if !matches!(
            command,
            ActionCommand::Prepare | ActionCommand::Start | ActionCommand::Launch
        ) {
            return Ok(());
        }
        let request: Value =
            serde_json::from_slice(&fs::read(file).map_err(|_| "deployment request unavailable")?)
                .map_err(|_| "invalid deployment request")?;
        let target = if *command == ActionCommand::Prepare {
            &request["original"]["recordedInput"]["target"]
        } else {
            &request["target"]
        };
        let target = target
            .as_str()
            .ok_or("future store preparation requires the original named target")?;
        let route = self
            .targets
            .get(target)
            .ok_or("future store target is not approved")?;
        route.verify()?;
        if *command != ActionCommand::Prepare
            && request["config"].as_str() != route.file.path.to_str()
        {
            return Err("future store launch route differs from its declared target".into());
        }
        Ok(())
    }
}

fn load(path: &Path) -> Result<Manifest> {
    physical_path(path)?;
    let value: Manifest =
        serde_json::from_slice(&fs::read(path).map_err(|_| "deployment manifest unavailable")?)
            .map_err(|_| "invalid deployment manifest")?;
    value.validate()?;
    Ok(value)
}

fn gate(path: &Path, exclusive: bool) -> Result<FileLease> {
    physical_path(path)?;
    let lock_path = path.with_extension("lock");
    physical_path(&lock_path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|_| "deployment gate unavailable")?;
    if exclusive {
        file.try_lock()
            .map_err(|_| "deployment invocations are still running")?;
    } else {
        file.try_lock_shared()
            .map_err(|_| "deployment is being coordinated; no operation started")?;
    }
    Ok(FileLease::acquired(file))
}

fn update(path: &Path, request: &Path) -> Result<Value> {
    let update: Update =
        serde_json::from_slice(&fs::read(request).map_err(|_| "deployment update unavailable")?)
            .map_err(|_| "invalid deployment update")?;
    let _lease = gate(path, true)?;
    let current = load(path)?;
    update.next.validate()?;
    verify_binary(&update.next.candidate)?;
    for ingress in update.next.entries.values() {
        verify_binary(&ingress.original)?;
    }
    if current.revision != update.expected_revision
        || current.revision.checked_add(1) != Some(update.next.revision)
    {
        return Err("deployment revision differs".into());
    }
    if current.candidate != update.next.candidate
        || current.entries != update.next.entries
        || current.control != update.next.control
    {
        return Err(
            "deployment entry identities and control cannot change during activation".into(),
        );
    }
    if (current.activated && !update.next.activated)
        || (current.mode == Mode::Passthrough
            && (update.next.mode == Mode::Active || update.next.activated))
    {
        return Err("deployment activation requires an explicit hold; old-binary rollback is unavailable after activation".into());
    }
    if current.mode != Mode::Hold
        && (current.stores != update.next.stores
            || current.future_stores != update.next.future_stores
            || current.saved_receipts != update.next.saved_receipts)
    {
        return Err("deployment population changes require an ingress hold".into());
    }
    let parent = path.parent().ok_or("deployment manifest has no parent")?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|_| "cannot stage deployment update")?;
    serde_json::to_writer(&mut temporary, &update.next)
        .map_err(|_| "cannot encode deployment update")?;
    temporary
        .write_all(b"\n")
        .map_err(|_| "cannot finish deployment update")?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|_| "cannot sync deployment update")?;
    temporary
        .persist(path)
        .map_err(|_| "cannot publish deployment update")?;
    fs::File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(|_| "cannot sync deployment directory")?;
    Ok(
        serde_json::json!({"version":1,"revision":update.next.revision,"mode":update.next.mode,"activated":update.next.activated}),
    )
}

fn author_command(verb: &str) -> Option<ActionCommand> {
    Some(match verb {
        "prepare" => ActionCommand::Prepare,
        "start" => ActionCommand::Start,
        "launch" => ActionCommand::Launch,
        "status" => ActionCommand::Status,
        "wait" => ActionCommand::Wait,
        "recover" => ActionCommand::Recover,
        "reconcile" => ActionCommand::Reconcile,
        "result" => ActionCommand::Result,
        _ => return None,
    })
}
fn local_command(command: &ActionCommand) -> bool {
    matches!(
        command,
        ActionCommand::Status
            | ActionCommand::Recover
            | ActionCommand::Result
            | ActionCommand::Wait
    )
}

/// f1 checks the optional setupFailure enum but predates admission diagnostics.
/// Keep the refusal and reason; remove only that unsupported optional detail.
fn compatible(value: &mut Value, compatibility: &Compatibility) {
    if *compatibility == Compatibility::F1 && value["owner"]["setupFailure"]["phase"] == "admission"
    {
        if let Some(owner) = value["owner"].as_object_mut() {
            if let Some(detail) = owner.remove("setupFailure") {
                owner.insert("deploymentSetupFailure".into(), detail);
                owner.insert(
                    "deploymentCompatibility".into(),
                    Value::String("f1-admission-detail".into()),
                );
            }
        }
    }
}

async fn invoke(path: &Path, entry: &str, args: &[String]) -> Result<i32> {
    let mut lease = Some(gate(path, false)?);
    let manifest = load(path)?;
    let actual =
        fs::read(std::env::current_exe().map_err(|_| "cannot identify deployment executable")?)
            .map_err(|_| "cannot verify deployment executable")?;
    if digest(&actual) != manifest.candidate.sha256 {
        return Err("running deployment executable differs from pinned candidate".into());
    }
    let ingress = manifest
        .entries
        .get(entry)
        .ok_or("deployment entry is not declared")?;
    if manifest.mode == Mode::Passthrough {
        verify_binary(&ingress.original)?;
        let status = tokio::process::Command::new(&ingress.original.path)
            .args(args)
            .status()
            .await
            .map_err(|_| "preserved original executable could not start")?;
        return Ok(status.code().unwrap_or(2));
    }
    if args.first().is_none_or(|arg| arg != "action") {
        return saved_or_help(&manifest, args).await;
    }
    if args.len() != 4 {
        return Err("invalid managed action arguments".into());
    }
    let command = author_command(&args[1])
        .ok_or("deployment entry does not expose internal or coordinator operations")?;
    // Check before reading a request or touching a store. In particular, a late
    // launch following a successful prepare cannot write a refusal after hold.
    if manifest.mode == Mode::Hold && !local_command(&command) {
        return Err(
            "deployment ingress is held; no store, journal, or membership was changed".into(),
        );
    }
    let root = Path::new(&args[2]);
    let future = manifest.scope(root)?;
    if let Some(future) = future {
        future.request(&command, Path::new(&args[3]))?;
    }
    // The wait has already passed executable, entry and store-scope checks.
    // Its local observation cannot dispatch and must not hold deployment drain
    // open for an indefinite period. An existing wait retains this read scope.
    if command == ActionCommand::Wait {
        drop(lease.take());
    }
    let mut value = if local_command(&command) {
        action::run(command, root, Path::new(&args[3])).await?
    } else {
        action::deployed(
            command,
            root,
            Path::new(&args[3]),
            &manifest.control,
            future.is_some(),
        )
        .await?
    };
    compatible(&mut value, &ingress.compatibility);
    println!("{value}");
    Ok(0)
}

async fn saved_or_help(manifest: &Manifest, args: &[String]) -> Result<i32> {
    let call = crate::targets::invocation(args.to_vec())
        .map_err(|_| "unsupported deployment command or target")?;
    match call {
        None => Ok(0), // The local target registry listing has already printed.
        Some(Invocation::Help(topic)) => { crate::print_help(topic); Ok(0) },
        Some(Invocation::SavedResult { receipt }) => {
            let value = crate::assignment::saved_result(&receipt).map_err(str::to_owned)?;
            println!("{value}"); Ok(0)
        },
        Some(Invocation::Assignment { config, receipt, command }) => {
            if manifest.mode == Mode::Hold { return Err("deployment ingress is held; saved-receipt transport was not opened".into()); }
            let permitted = match &manifest.saved_receipts {
                SavedReceipts::Declared { pairs } => pairs.iter().find(|pair| pair.config == config && pair.receipt == receipt),
                SavedReceipts::LocalResultOnly => None,
            };
            if permitted.is_none() || matches!(command, AssignmentCommand::NewReceipt(_)) {
                return Err("saved pair or new receipt is not declared by this deployment".into());
            }
            physical_path(&config)?; physical_path(&receipt)?;
            let pair = permitted.unwrap();
            crate::assignment::run_deployed(&config, &receipt, command, &pair.identity, pair.shared_runtime.then_some(manifest.control.as_path())).await.map_err(str::to_owned)?;
            Ok(0)
        },
        _ => Err("deployment does not expose low-level sends, internal owners, coordinator or migration commands; use the separately coordinated operator".into()),
    }
}

pub(crate) async fn entry(args: &[String]) -> Option<Result<i32>> {
    if args.first().is_some_and(|x| x == "--deployment") {
        if args.len() < 5 || args[2] != "--entry" {
            return Some(Err(
                "usage: agent-delegation --deployment MANIFEST --entry ID <command...>".into(),
            ));
        }
        return Some(invoke(Path::new(&args[1]), &args[3], &args[4..]).await);
    }
    if args.first().is_some_and(|x| x == "deployment") {
        return Some(if args.len() == 4 && args[1] == "update" {
            update(Path::new(&args[2]), Path::new(&args[3])).map(|value| {
                println!("{value}");
                0
            })
        } else {
            Err("usage: agent-delegation deployment update MANIFEST REQUEST".into())
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invocation::AdmissionCommand;
    use serde_json::json;

    struct Fixture {
        _temp: tempfile::TempDir,
        base: PathBuf,
        file: PathBuf,
        manifest: Manifest,
    }
    fn write(path: &Path, value: &Value) {
        fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }
    fn pinned(path: PathBuf) -> Binary {
        Binary {
            sha256: digest(&fs::read(&path).unwrap()),
            path,
        }
    }
    impl Fixture {
        fn new(mode: Mode) -> Self {
            let temp = tempfile::TempDir::new().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            let original = base.join("original");
            fs::write(&original, b"preserved original bytes").unwrap();
            let route = base.join("route.json");
            write(
                &route,
                &json!({"runtime":"shared","provider":"copilotcli","model":{"id":"test/model","thinkingLevel":"high"}}),
            );
            let manifest = Manifest {
                version: 1,
                revision: 0,
                activated: mode == Mode::Active,
                mode,
                candidate: pinned(std::env::current_exe().unwrap()),
                entries: BTreeMap::from([(
                    "f1".into(),
                    Ingress {
                        path: base.join("old-entry"),
                        original: pinned(original),
                        compatibility: Compatibility::F1,
                    },
                )]),
                control: base.join("control"),
                stores: vec![base.join("existing")],
                future_stores: vec![FutureStores {
                    root: base.join("future"),
                    targets: BTreeMap::from([(
                        "work-fable".into(),
                        Route {
                            file: pinned(route),
                            affinity: Affinity {
                                cli: None,
                                profile: None,
                                provider: "copilotcli".into(),
                                model: json!({"id":"test/model","thinkingLevel":"high"}),
                            },
                        },
                    )]),
                }],
                saved_receipts: SavedReceipts::LocalResultOnly,
            };
            let file = base.join("deployment.json");
            write(&file, &serde_json::to_value(&manifest).unwrap());
            Self {
                _temp: temp,
                base,
                file,
                manifest,
            }
        }
        async fn enroll(&self) {
            let request = self.base.join("enroll.json");
            write(
                &request,
                &json!({"version":1,"scopeId":"test","expectedRevision":null,
                "stores":self.manifest.stores,"runtime":{"cli":"/test/code","profile":"/test/profile","instanceId":"test-instance"},"retainedActions":[]}),
            );
            action::coordinate(AdmissionCommand::Enroll(request), &self.manifest.control)
                .await
                .unwrap();
        }
        fn prepare(&self, name: &str) -> PathBuf {
            let file = self.base.join(format!("{name}.json"));
            write(
                &file,
                &json!({"original":{"reference":{"runId":"run","stepId":name},"submissionId":"submission","callId":"call","recordedInput":{"target":"work-fable","prompt":"test only"}},"keys":["review"]}),
            );
            file
        }
        fn change(&self, expected: u64, mode: Mode) -> Result<Value> {
            let mut next = load(&self.file)?;
            next.revision = expected + 1;
            next.activated |= mode == Mode::Active;
            next.mode = mode;
            let request = self.base.join("update.json");
            write(&request, &json!({"expectedRevision":expected,"next":next}));
            update(&self.file, &request)
        }
        async fn call(&self, verb: &str, store: &Path, request: &Path) -> Result<i32> {
            invoke(
                &self.file,
                "f1",
                &[
                    "action".into(),
                    verb.into(),
                    store.to_str().unwrap().into(),
                    request.to_str().unwrap().into(),
                ],
            )
            .await
        }
    }
    fn records(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut result = BTreeMap::new();
        if !root.exists() {
            return result;
        }
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                result.extend(records(&path));
            } else if path.file_name().unwrap() == "record.json" {
                result.insert(path.clone(), fs::read(path).unwrap());
            }
        }
        result
    }
    #[tokio::test]
    async fn opt_in_is_explicit_and_internal_commands_are_not_exposed() {
        assert!(entry(&["action".into(), "prepare".into()]).await.is_none());
        let f = Fixture::new(Mode::Hold);
        for verb in ["owner", "service"] {
            assert!(
                f.call(verb, &f.manifest.stores[0], Path::new("-"))
                    .await
                    .is_err()
            );
        }
    }
    #[test]
    fn revisioned_hold_serializes_against_existing_ingress() {
        let f = Fixture::new(Mode::Passthrough);
        let lease = gate(&f.file, false).unwrap();
        let before = fs::read(&f.file).unwrap();
        assert!(
            f.change(0, Mode::Hold)
                .unwrap_err()
                .contains("still running")
        );
        assert_eq!(fs::read(&f.file).unwrap(), before);
        drop(lease);
        f.change(0, Mode::Hold).unwrap();
        let held = fs::read(&f.file).unwrap();
        assert!(f.change(0, Mode::Active).unwrap_err().contains("revision"));
        assert_eq!(fs::read(&f.file).unwrap(), held);
        f.change(1, Mode::Active).unwrap();
        f.change(2, Mode::Hold).unwrap();
        assert!(f.change(3, Mode::Passthrough).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn authorized_local_wait_does_not_block_a_deployment_hold() {
        let f = Fixture::new(Mode::Active);
        let root = f.manifest.stores[0].clone();
        let prepared = action::run(ActionCommand::Prepare, &root, &f.prepare("waiting"))
            .await
            .unwrap();
        let request = f.base.join("wait.json");
        let action =
            json!({"version":1,"operation":prepared["operation"],"key":"review","kind":"start"});
        write(&request, &json!({"action":action}));
        // A prepared, not-yet-dispatched action first reports that fact. Once
        // acknowledged, the observer stays quiet until something changes.
        let initial = action::run(ActionCommand::Wait, &root, &request)
            .await
            .unwrap();
        write(
            &request,
            &json!({"action":action,"afterCursor":initial["cursor"]}),
        );
        let manifest = f.file.clone();
        let args = vec![
            "action".into(),
            "wait".into(),
            root.to_str().unwrap().into(),
            request.to_str().unwrap().into(),
        ];
        let waiting = tokio::spawn(async move { invoke(&manifest, "f1", &args).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        assert!(f.change(0, Mode::Hold).is_ok());
        waiting.abort();
        let _ = waiting.await;
    }
    #[test]
    fn irreversible_binding_latch_can_be_set_without_reopening_ingress() {
        let f = Fixture::new(Mode::Hold);
        let mut next = f.manifest.clone();
        next.revision = 1;
        next.activated = true;
        let request = f.base.join("latch.json");
        write(&request, &json!({"expectedRevision":0,"next":next}));
        update(&f.file, &request).unwrap();
        assert_eq!(load(&f.file).unwrap().mode, Mode::Hold);
        assert!(f.change(1, Mode::Passthrough).is_err());
    }
    #[tokio::test]
    async fn hold_between_prepare_and_launch_preserves_every_journal() {
        let f = Fixture::new(Mode::Active);
        f.enroll().await;
        let request = f.prepare("prepared-before-hold");
        let store = &f.manifest.stores[0];
        f.call("prepare", store, &request).await.unwrap();
        let before = records(store);
        assert_eq!(before.len(), 1);
        let control = fs::read(f.manifest.control.join("control.json")).unwrap();
        f.change(0, Mode::Hold).unwrap();
        // A missing request proves hold precedes reading it, not just dispatch.
        for verb in ["launch", "start", "prepare", "reconcile"] {
            assert!(
                f.call(verb, store, &f.base.join("missing-request"))
                    .await
                    .unwrap_err()
                    .contains("held")
            );
        }
        assert_eq!(records(store), before);
        assert_eq!(
            fs::read(f.manifest.control.join("control.json")).unwrap(),
            control
        );
    }
    #[tokio::test]
    async fn hold_blocks_future_join_and_every_saved_transport_command() {
        let f = Fixture::new(Mode::Hold);
        f.enroll().await;
        let store = f.base.join("future/new-store");
        let request = f.prepare("new");
        let before = fs::read(f.manifest.control.join("control.json")).unwrap();
        assert!(
            f.call("prepare", &store, &request)
                .await
                .unwrap_err()
                .contains("held")
        );
        assert!(!store.exists());
        assert_eq!(
            fs::read(f.manifest.control.join("control.json")).unwrap(),
            before
        );
        let targets = f.base.join("targets.toml");
        fs::write(&targets, format!("[targets.saved]\nbackend = \"ahp\"\n[targets.saved.assignment]\nconfig = {:?}\nreceipt = {:?}\n", f.base.join("absent-config").display().to_string(), f.base.join("absent-receipt").display().to_string())).unwrap();
        for verb in [
            "check",
            "reconnect",
            "inspect",
            "watch",
            "submit",
            "new-receipt",
        ] {
            let mut args = vec![
                "ahp".into(),
                verb.into(),
                f.base.join("absent-config").display().to_string(),
                f.base.join("absent-receipt").display().to_string(),
            ];
            if matches!(verb, "submit" | "new-receipt") {
                args.push(f.base.join("absent-extra").display().to_string());
            }
            assert!(
                invoke(&f.file, "f1", &args)
                    .await
                    .unwrap_err()
                    .contains("held"),
                "{verb}"
            );
            let mut named = vec![
                "--config".into(),
                targets.display().to_string(),
                "--target".into(),
                "saved".into(),
                verb.into(),
            ];
            if matches!(verb, "submit" | "new-receipt") {
                named.push(f.base.join("absent-extra").display().to_string());
            }
            assert!(
                invoke(&f.file, "f1", &named)
                    .await
                    .unwrap_err()
                    .contains("held"),
                "named {verb}"
            );
        }
        assert!(!f.base.join("absent-receipt").exists());
    }
    #[tokio::test]
    async fn future_join_requires_named_route_affinity_and_an_empty_store() {
        let f = Fixture::new(Mode::Active);
        f.enroll().await;
        let request = f.prepare("future");
        let store = f.base.join("future/permitted");
        f.call("prepare", &store, &request).await.unwrap();
        assert!(store.join(".runtime-required.json").exists());
        assert_eq!(records(&store).len(), 1);
        let before = records(&store);
        f.call("prepare", &store, &request).await.unwrap();
        assert_eq!(records(&store), before);
        let populated = f.base.join("future/unregistered-populated");
        fs::create_dir_all(&populated).unwrap();
        fs::write(populated.join("preserved"), b"prior uncertain data").unwrap();
        assert!(
            f.call("prepare", &populated, &request)
                .await
                .unwrap_err()
                .contains("populated")
        );
        assert_eq!(
            fs::read(populated.join("preserved")).unwrap(),
            b"prior uncertain data"
        );
        assert!(!populated.join(".runtime-required.json").exists());
        let bad = f.base.join("future/wrong-target");
        let mut body: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
        body["original"]["recordedInput"]["target"] = json!("synthetic");
        write(&request, &body);
        assert!(
            f.call("prepare", &bad, &request)
                .await
                .unwrap_err()
                .contains("target is not approved")
        );
        assert!(!bad.exists());
    }
    #[tokio::test]
    async fn declared_unenrolled_and_damaged_stores_never_fall_back() {
        let f = Fixture::new(Mode::Active);
        let request = f.prepare("existing");
        let store = &f.manifest.stores[0];
        assert!(
            f.call("prepare", store, &request)
                .await
                .unwrap_err()
                .contains("coordinator enrollment")
        );
        assert!(!store.exists());
        f.enroll().await;
        f.call("prepare", store, &request).await.unwrap();
        let before = records(store);
        fs::remove_file(store.join(".runtime-required.json")).unwrap();
        assert!(
            f.call("prepare", store, &f.prepare("after-damage"))
                .await
                .is_err()
        );
        assert_eq!(records(store), before);
    }
    #[test]
    fn f1_projection_preserves_refusal_and_full_terminal_objects() {
        let failure = json!({"phase":"admission","code":"admission-paused","rpcCode":null});
        let mut status = json!({"submission":{"status":"not-dispatched","reason":"original reason"},"owner":{"detail":"original detail","setupFailure":failure,"recovery":{"outcome":"checking"}}});
        compatible(&mut status, &Compatibility::F1);
        assert!(status["owner"].get("setupFailure").is_none());
        assert_eq!(status["owner"]["deploymentSetupFailure"], failure);
        assert_eq!(status["owner"]["detail"], "original detail");
        assert_eq!(status["submission"]["reason"], "original reason");
        assert_eq!(status["owner"]["recovery"]["outcome"], "checking");
        let original = json!({"status":"terminal","turn":{"id":"same","state":"error","responseParts":[{"kind":"markdown","content":"partial"}]}});
        let mut result = original.clone();
        compatible(&mut result, &Compatibility::F1);
        assert_eq!(result, original);
    }
    #[tokio::test]
    async fn changed_route_and_unlisted_path_do_not_create_membership() {
        let f = Fixture::new(Mode::Active);
        f.enroll().await;
        let request = f.prepare("changed-route");
        let store = f.base.join("future/changed");
        fs::write(
            &f.manifest.future_stores[0].targets["work-fable"].file.path,
            b"changed",
        )
        .unwrap();
        assert!(
            f.call("prepare", &store, &request)
                .await
                .unwrap_err()
                .contains("digest differs")
        );
        assert!(!store.exists());
        let unlisted = f.base.join("unlisted");
        assert!(
            f.call("prepare", &unlisted, &request)
                .await
                .unwrap_err()
                .contains("not declared")
        );
        assert!(!unlisted.exists());
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn declared_shared_saved_pair_refuses_missing_markers_and_wrong_control_without_dispatch()
    {
        use std::os::unix::fs::PermissionsExt;
        let mut f = Fixture::new(Mode::Active);
        let config = f.base.join("shared-config.json");
        let receipt = f.base.join("shared-receipt.json");
        let cli = f.base.join("must-not-run");
        let dispatched = f.base.join("unexpected-dispatch");
        fs::write(
            &cli,
            format!("#!/bin/sh\ntouch '{}'\nexit 91\n", dispatched.display()),
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let target = json!({"cli":cli,"profile":f.base.join("old-profile"),"workspace":f.base,"instanceId":"old-instance","provider":"fixture","model":{"id":"fixture-model","thinkingLevel":"high"}});
        write(&config, &target);
        let value = json!({"target":target,"session":"ahp-session:/shared","chat":"ahp-chat:/shared","clientId":"original-client","attempt":{"turnId":"original-turn","outcome":"complete","promptSha256":digest(b"original prompt")}});
        write(&receipt, &value);
        write(
            &f.base.join("shared-receipt.json.chat.json"),
            &json!({"resource":value["chat"],"turns":[{"id":"original-turn","state":"complete","message":{"text":"original prompt"},"responseParts":[{"kind":"markdown","content":"retained exact result"}]}]}),
        );
        let result = crate::assignment::saved_result(&receipt).unwrap();
        f.manifest.saved_receipts = SavedReceipts::Declared {
            pairs: vec![SavedPair {
                config: config.clone(),
                receipt: receipt.clone(),
                shared_runtime: true,
                identity: crate::assignment::DeploymentIdentity {
                    session: "ahp-session:/shared".into(),
                    chat: "ahp-chat:/shared".into(),
                    cli: cli.clone(),
                    profile: f.base.join("old-profile"),
                    workspace: f.base.clone(),
                    provider: Some("fixture".into()),
                    model: json!({"id":"fixture-model","config":{"thinkingLevel":"high"}}),
                },
            }],
        };
        let enroll = f.base.join("saved-enroll.json");
        write(
            &enroll,
            &json!({"version":1,"scopeId":"shared-saved","stores":f.manifest.stores,"runtime":{"cli":cli,"profile":f.base.join("new-profile"),"instanceId":"new-instance"},"savedPairs":[{"config":config,"receipt":receipt,"configSha256":digest(&fs::read(&config).unwrap()),"receiptSha256":digest(&fs::read(&receipt).unwrap()),"provider":"fixture"}]}),
        );
        let enrolled = action::coordinate(AdmissionCommand::Enroll(enroll), &f.manifest.control)
            .await
            .unwrap();
        let resume = f.base.join("resume.json");
        write(
            &resume,
            &json!({"expectedRevision":enrolled["revision"],"pauseId":enrolled["pause"]["id"]}),
        );
        action::coordinate(AdmissionCommand::Resume(resume), &f.manifest.control)
            .await
            .unwrap();
        let store_files = || {
            let mut files: Vec<_> = fs::read_dir(&f.manifest.stores[0])
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (path.clone(), fs::read(path).unwrap())
                })
                .collect();
            files.sort();
            files
        };
        let original_store = store_files();
        let original_receipt = fs::read(&receipt).unwrap();
        let original_config = fs::read(&config).unwrap();
        let original_control = f.manifest.control.clone();
        let control_bytes = fs::read(original_control.join("control.json")).unwrap();
        let args = vec![
            "ahp".into(),
            "check".into(),
            config.display().to_string(),
            receipt.display().to_string(),
        ];
        // A fully declared pair in a different valid scope is still refused.
        f.manifest.control = f.base.join("wrong-control");
        write(&f.file, &serde_json::to_value(&f.manifest).unwrap());
        assert!(
            invoke(&f.file, "f1", &args)
                .await
                .unwrap_err()
                .contains("declared shared runtime")
        );
        assert!(!dispatched.exists());
        // Losing both sidecars must not turn an installed shared pair into legacy.
        f.manifest.control = original_control.clone();
        write(&f.file, &serde_json::to_value(&f.manifest).unwrap());
        fs::remove_file(f.base.join("shared-receipt.json.shared-runtime.json")).unwrap();
        fs::remove_file(
            f.base
                .join("shared-receipt.json.shared-runtime-required.json"),
        )
        .unwrap();
        assert!(
            invoke(&f.file, "f1", &args)
                .await
                .unwrap_err()
                .contains("declared shared runtime")
        );
        assert!(!dispatched.exists());
        assert_eq!(fs::read(&receipt).unwrap(), original_receipt);
        assert_eq!(fs::read(&config).unwrap(), original_config);
        assert_eq!(
            fs::read(original_control.join("control.json")).unwrap(),
            control_bytes
        );
        assert_eq!(store_files(), original_store);
        assert_eq!(crate::assignment::saved_result(&receipt).unwrap(), result);
        invoke(
            &f.file,
            "f1",
            &["ahp".into(), "result".into(), receipt.display().to_string()],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn declared_saved_identity_preserves_future_attempt_updates_but_refuses_other_chats() {
        let mut f = Fixture::new(Mode::Active);
        let config = f.base.join("saved-config.json");
        let receipt = f.base.join("saved-receipt.json");
        // The legacy shape implies copilotcli through wsModule, with no provider field.
        let target = json!({"cli":"/test/never-run","profile":"/test/profile","workspace":"/test/workspace","instanceId":"old-instance","wsModule":"/test/unused.mjs","model":{"id":"test/model","thinkingLevel":"high"}});
        write(&config, &target);
        let mut value = json!({"target":target,"session":"ahp-session:/saved","chat":"ahp-chat:/saved","clientId":"client","attempt":{"turnId":"first","outcome":"rejected"}});
        write(&receipt, &value);
        f.manifest.saved_receipts = SavedReceipts::Declared {
            pairs: vec![SavedPair {
                config: config.clone(),
                receipt: receipt.clone(),
                shared_runtime: false,
                identity: crate::assignment::DeploymentIdentity {
                    session: "ahp-session:/saved".into(),
                    chat: "ahp-chat:/saved".into(),
                    cli: "/test/never-run".into(),
                    profile: "/test/profile".into(),
                    workspace: "/test/workspace".into(),
                    provider: Some("copilotcli".into()),
                    model: json!({"id":"test/model","config":{"thinkingLevel":"high"}}),
                },
            }],
        };
        write(&f.file, &serde_json::to_value(&f.manifest).unwrap());
        let args = vec![
            "ahp".into(),
            "watch".into(),
            config.display().to_string(),
            receipt.display().to_string(),
        ];
        // Watching a retained rejection is entirely local; the CLI must never run.
        invoke(&f.file, "f1", &args).await.unwrap();
        value["attempt"]["turnId"] = json!("legitimate-later-attempt");
        write(&receipt, &value);
        invoke(&f.file, "f1", &args).await.unwrap();
        value["chat"] = json!("ahp-chat:/other");
        write(&receipt, &value);
        let before = fs::read(&receipt).unwrap();
        assert!(
            invoke(&f.file, "f1", &args)
                .await
                .unwrap_err()
                .contains("deployment conversation")
        );
        assert_eq!(fs::read(&receipt).unwrap(), before);
        value["chat"] = json!("ahp-chat:/saved");
        write(&receipt, &value);
        let binding = receipt.with_file_name("saved-receipt.json.connection.json");
        write(
            &binding,
            &json!({"version":1,"targetSha256":digest(&serde_json::to_vec(&value["target"]).unwrap()),"session":"ahp-session:/saved","chat":"ahp-chat:/saved","instanceId":"new-instance","provider":"unrelated-provider","verifiedAt":"2026-12-02T00:00:00Z"}),
        );
        assert!(
            invoke(&f.file, "f1", &args)
                .await
                .unwrap_err()
                .contains("contradictory deployment provider")
        );
    }
}
