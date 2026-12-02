//! Explicit cohort migration. Private pointers are inert until one central
//! checkpoint commits; no operation here dispatches or adopts an AHP client.
use super::{
    Binding, Config, Connection, InstanceBinding, Result, observe_scope,
    profile::{read_json, save, save_new, sidecar},
};
use crate::invocation::MigrationCommand;
use crate::lease::FileLease;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};
use tokio::time::{Duration, timeout};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Candidate {
    cli: PathBuf,
    profile: PathBuf,
    instance_id: String,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairRequest {
    config: PathBuf,
    receipt: PathBuf,
    #[serde(default)]
    retain_unresolved: bool,
    #[serde(default)]
    acknowledge_unknown_queue: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RouteRequest {
    name: String,
    from_config: PathBuf,
    to_config: PathBuf,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    version: u32,
    candidate: Candidate,
    source_snapshot: PathBuf,
    pairs: Vec<PairRequest>,
    #[serde(default)]
    fresh_routes: Vec<RouteRequest>,
    action_stores: Vec<PathBuf>,
    #[serde(default)]
    retained_actions: Vec<Value>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pair {
    input: PairRequest,
    scope: Value,
    config_sha256: String,
    provider: Option<String>,
    original_attempt: Value,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Route {
    input: RouteRequest,
    from_sha256: String,
    to_sha256: String,
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PluginContent {
    root: PathBuf,
    canonical_root: PathBuf,
    files: BTreeMap<PathBuf, Option<String>>,
    resolved_files: BTreeMap<PathBuf, Option<PathBuf>>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    request_sha256: String,
    directory: PathBuf,
    created_at: String,
    candidate: Candidate,
    source_snapshot: PathBuf,
    pairs: Vec<Pair>,
    fresh_routes: Vec<Route>,
    action_stores: Vec<PathBuf>,
    retained_actions: Vec<Value>,
    files: BTreeMap<PathBuf, Option<String>>,
    initial_actions: Value,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct State {
    version: u32,
    plan_sha256: String,
    phase: String,
    generation: u64,
    instance_id: String,
    validation: Option<String>,
    validation_sha256: Option<String>,
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pointer {
    version: u32,
    plan: PathBuf,
    plan_sha256: String,
    kind: String,
    index: usize,
}
struct Plan {
    manifest: Manifest,
    hash: String,
    state: State,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn file_hash(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(Some(hash(
            &fs::read(path).map_err(|_| "migration file unavailable")?,
        ))),
        Ok(_) => Err("migration files must be regular files, not links"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("cannot inspect migration file"),
    }
}
fn existing(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err("migration paths must be absolute");
    }
    path.canonicalize()
        .map_err(|_| "migration input path unavailable")
}
fn destination_namespace(request: &Request, destination: &Path) -> Result<()> {
    if !request.fresh_routes.is_empty() && request.action_stores.is_empty() {
        return Err("fresh routes require at least one registered action store");
    }
    if !destination.is_absolute() {
        return Err("migration output must be absolute");
    }
    let destination = existing(
        destination
            .parent()
            .ok_or("migration output needs a parent")?,
    )?
    .join(destination.file_name().ok_or("invalid migration output")?);
    let output_conflict = |path: &Path| -> Result<bool> {
        let path = if path.exists() {
            existing(path)?
        } else {
            existing(path.parent().ok_or("invalid protected path")?)?
                .join(path.file_name().ok_or("invalid protected path")?)
        };
        Ok(destination == path)
    };
    for pair in &request.pairs {
        let receipt = existing(&pair.receipt)?;
        if output_conflict(&pair.config)? {
            return Err("migration output overlaps a protected config");
        }
        for suffix in [
            "",
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
            ".lock",
            ".migration.json",
            ".migration-guard.lock",
        ] {
            if destination == sidecar(&receipt, suffix) {
                return Err("migration output overlaps a reserved receipt artifact");
            }
        }
        let results = receipt
            .parent()
            .ok_or("invalid receipt directory")?
            .join("results");
        let results = if results.exists() {
            existing(&results)?
        } else {
            results
        };
        if destination.starts_with(results) {
            return Err("migration output overlaps saved results");
        }
        let config = Config::read(&pair.config, &read_json(&receipt)?)?;
        if output_conflict(&config.target.cli)?
            || destination.starts_with(existing(&config.target.profile)?)
            || config
                .target
                .plugin_root
                .as_ref()
                .map(|p| existing(p).map(|p| destination.starts_with(p)))
                .transpose()?
                .unwrap_or(false)
        {
            return Err("migration output overlaps the saved editor or plugin");
        }
    }
    for route in &request.fresh_routes {
        if output_conflict(&route.from_config)?
            || output_conflict(&route.to_config)?
            || output_conflict(&sidecar(&route.from_config, ".migration-route.json"))?
        {
            return Err("migration output overlaps a protected fresh route");
        }
    }
    for root in &request.action_stores {
        if destination.starts_with(existing(root)?) {
            return Err("migration output overlaps an action store");
        }
    }
    if request.candidate.profile.exists()
        && destination.starts_with(existing(&request.candidate.profile)?)
    {
        return Err("migration output overlaps the candidate profile");
    }
    if request.candidate.cli.exists() && output_conflict(&request.candidate.cli)? {
        return Err("migration output overlaps candidate executable");
    }
    Ok(())
}
fn scope(receipt: &Value) -> Value {
    json!({"target":receipt["target"],"session":receipt["session"],"chat":receipt["chat"],"clientId":receipt["clientId"]})
}
fn lock(path: &Path, exclusive: bool) -> Result<FileLease> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|_| "cannot open migration gate")?;
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .map_err(|_| "migration or an owner is using this scope")?;
    Ok(FileLease::acquired(file))
}
pub(super) fn receipt_guard(path: &Path) -> Result<FileLease> {
    lock(&sidecar(path, ".migration-guard.lock"), false)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|_| "cannot flush migration directory")?;
    }
    Ok(())
}
fn publish(path: &Path, value: &impl Serialize, new: bool) -> Result<()> {
    let value = serde_json::to_value(value).map_err(|_| "invalid migration checkpoint")?;
    if new {
        save_new(path, &value)?;
    } else {
        save(path, &value)?;
    }
    sync_dir(path.parent().ok_or("invalid migration path")?)
}
fn capture(files: &mut BTreeMap<PathBuf, Option<String>>, path: PathBuf) -> Result<()> {
    files.insert(path.clone(), file_hash(&path)?);
    Ok(())
}
fn capture_results(files: &mut BTreeMap<PathBuf, Option<String>>, directory: &Path) -> Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(directory).map_err(|_| "cannot inspect saved results")? {
        let path = entry.map_err(|_| "cannot inspect saved results")?.path();
        if path.is_dir() {
            return Err("unexpected saved-result directory");
        }
        capture(files, path)?;
    }
    Ok(())
}
fn skill_files(config: &Config) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if let Some(root) = &config.target.plugin_root {
        let root = existing(root)?;
        if root.join("plugin.json").exists() {
            files.push(root.join("plugin.json"));
        }
        for skill in &config.required_skills {
            if Path::new(skill).components().count() != 1 || skill == "." || skill == ".." {
                return Err("required skill name is not a local skill name");
            }
            let candidates = [
                root.join("skills").join(skill).join("SKILL.md"),
                root.join(skill).join("SKILL.md"),
            ];
            let path = candidates
                .into_iter()
                .find(|p| p.is_file())
                .ok_or("required skill content is unavailable")?;
            if existing(&path)?.strip_prefix(&root).is_err()
                || fs::read(&path)
                    .map_err(|_| "required skill unavailable")?
                    .is_empty()
            {
                return Err("required skill content is unavailable");
            }
            files.push(path);
        }
    }
    Ok(files)
}
fn plugin_content(config: &Config) -> Result<Option<PluginContent>> {
    let Some(root) = &config.target.plugin_root else {
        return Ok(None);
    };
    let canonical_root = existing(root)?;
    let mut files = BTreeMap::new();
    // Absence is part of the qualification too: introducing a manifest may
    // change what the same plugin revision serves.
    capture(&mut files, canonical_root.join("plugin.json"))?;
    for path in skill_files(config)? {
        capture(&mut files, path)?;
    }
    let mut resolved_files = BTreeMap::new();
    for (path, digest) in &files {
        let resolved = if digest.is_some() {
            Some(existing(path)?)
        } else {
            None
        };
        if resolved
            .as_ref()
            .is_some_and(|p| !p.starts_with(&canonical_root))
        {
            return Err("qualified plugin content resolves outside its root");
        }
        resolved_files.insert(path.clone(), resolved);
    }
    Ok(Some(PluginContent {
        root: root.clone(),
        canonical_root,
        files,
        resolved_files,
    }))
}
fn legacy_plugin_content(
    config: &Config,
    files: &BTreeMap<PathBuf, Option<String>>,
) -> Result<Option<PluginContent>> {
    let Some(root) = &config.target.plugin_root else {
        return Ok(None);
    };
    if existing(root)? != *root {
        return Err(
            "legacy plugin qualification has no unambiguous canonical root; separate requalification is required",
        );
    }
    let manifest = root.join("plugin.json");
    // Older captures recorded the optional manifest only when it existed.
    // Missing evidence for this one path therefore means qualified absence.
    let mut qualified = BTreeMap::from([(
        manifest.clone(),
        files.get(&manifest).cloned().unwrap_or(None),
    )]);
    for skill in &config.required_skills {
        let candidates = [
            root.join("skills").join(skill).join("SKILL.md"),
            root.join(skill).join("SKILL.md"),
        ];
        let selected = candidates
            .into_iter()
            .filter_map(|p| {
                files
                    .get(&p)
                    .and_then(|h| h.as_ref())
                    .map(|h| (p, h.clone()))
            })
            .collect::<Vec<_>>();
        if selected.len() != 1 {
            return Err(
                "legacy required-skill selection is missing or ambiguous; separate requalification is required",
            );
        }
        let (path, digest) = &selected[0];
        qualified.insert(path.clone(), Some(digest.clone()));
    }
    let mut resolved_files = BTreeMap::new();
    for (path, digest) in &qualified {
        if digest.is_some() && existing(path)? != *path {
            return Err(
                "legacy plugin qualification has no unambiguous resolved file identity; separate requalification is required",
            );
        }
        resolved_files.insert(path.clone(), digest.as_ref().map(|_| path.clone()));
    }
    Ok(Some(PluginContent {
        root: root.clone(),
        canonical_root: root.clone(),
        files: qualified,
        resolved_files,
    }))
}
fn qualified_plugin_content(manifest: &Manifest) -> Result<()> {
    if manifest.files.get(&manifest.source_snapshot) != Some(&file_hash(&manifest.source_snapshot)?)
    {
        return Err("source capture changed after planning");
    }
    let proof = read_json(&manifest.source_snapshot)?;
    let checks = proof["checks"]
        .as_array()
        .ok_or("source capture has no plugin qualification checks")?;
    if checks.len() != manifest.pairs.len() {
        return Err("source plugin qualification does not cover the planned cohort");
    }
    for (pair, check) in manifest.pairs.iter().zip(checks) {
        let (_, config) = validate_pair(pair)?;
        if check["receipt"] != json!(pair.input.receipt)
            || check["config"] != json!(pair.input.config)
        {
            return Err("source plugin qualification belongs to a different saved pair");
        }
        let current = plugin_content(&config)?;
        let qualified = if let Some(value) = check.get("pluginContent") {
            serde_json::from_value::<Option<PluginContent>>(value.clone())
                .map_err(|_| "invalid source plugin qualification")?
        } else {
            legacy_plugin_content(&config, &manifest.files)?
        };
        if current != qualified {
            return Err(
                "declared plugin manifest or required skill content/selection changed after qualification",
            );
        }
        if let Some(qualified) = qualified {
            for (path, digest) in qualified.files {
                let absent_manifest = path == qualified.canonical_root.join("plugin.json")
                    && digest.is_none()
                    && !manifest.files.contains_key(&path);
                if !absent_manifest && manifest.files.get(&path) != Some(&digest) {
                    return Err("plugin content evidence differs from the qualified file baseline");
                }
            }
        }
    }
    Ok(())
}
fn route_with_candidate(mut route: Value, candidate: &Candidate, instance: &str) -> Value {
    route["cli"] = json!(candidate.cli);
    route["profile"] = json!(candidate.profile);
    route["instanceId"] = json!(instance);
    route
}
fn validate_pair(pair: &Pair) -> Result<(Value, Config)> {
    if file_hash(&pair.input.config)?.as_ref() != Some(&pair.config_sha256) {
        return Err("saved config changed after migration planning");
    }
    let receipt = read_json(&pair.input.receipt)?;
    if scope(&receipt) != pair.scope {
        return Err("saved receipt scope changed after migration planning");
    }
    let config = Config::read(&pair.input.config, &receipt)?;
    Binding::read(&pair.input.receipt, &receipt)?;
    Ok((receipt, config))
}
fn validate_route(route: &Route, candidate: &Candidate) -> Result<Value> {
    if file_hash(&route.input.from_config)?.as_ref() != Some(&route.from_sha256)
        || file_hash(&route.input.to_config)?.as_ref() != Some(&route.to_sha256)
    {
        return Err("fresh-work route changed after migration planning");
    }
    let from = read_json(&route.input.from_config)?;
    let to = read_json(&route.input.to_config)?;
    Config::from_route(from.clone())?;
    Config::from_route(to.clone())?;
    if route_with_candidate(from, candidate, &candidate.instance_id) != to {
        return Err("candidate route changes more than the explicit editor binding");
    }
    Ok(to)
}
fn qualification(route: &Value) -> Value {
    let mut result = serde_json::Map::new();
    for key in [
        "workspace",
        "model",
        "pluginRoot",
        "provider",
        "maxContextWindow",
        "wsModule",
        "requiredSkills",
        "pluginRevision",
        "pluginName",
        "sessionPolicy",
    ] {
        result.insert(key.into(), route[key].clone());
    }
    Value::Object(result)
}
fn covered_routes(manifest: &Manifest) -> Result<()> {
    let source = read_json(&manifest.source_snapshot)?;
    for route in &manifest.fresh_routes {
        let target = validate_route(route, &manifest.candidate)?;
        crate::action::validate_migration_route(&target)
            .map_err(|_| "fresh route is not a valid managed route")?;
        let full_approval =
            target.pointer("/sessionPolicy/autoApprove") == Some(&json!("autoApprove"));
        let target = qualification(&target);
        let mut configuration_matches = false;
        let mut covered = false;
        for (index, pair) in manifest.pairs.iter().enumerate() {
            if qualification(&read_json(&pair.input.config)?) == target {
                configuration_matches = true;
                // A matching declaration alone cannot establish that the
                // covering saved session actually received full approval.
                // verify() also requires the candidate's reported policy to
                // equal this captured source policy before it can be ready.
                let observed = &source["checks"][index]["sessionPolicy"];
                if !full_approval
                    || ["autoApprove", "effectiveApprovalMode"]
                        .iter()
                        .all(|field| {
                            observed[field]["reported"] == true
                                && observed[field]["value"] == "autoApprove"
                        })
                {
                    covered = true;
                    break;
                }
            }
        }
        if !configuration_matches {
            return Err(
                "every fresh route needs a saved pair with the same workspace, provider, model, skills and session policy",
            );
        }
        if !covered {
            return Err(
                "full-approval fresh route needs a covering saved pair with reported autoApprove and effectiveApprovalMode both autoApprove",
            );
        }
    }
    Ok(())
}
impl Plan {
    fn read(directory: &Path) -> Result<Self> {
        let directory = existing(directory)?;
        let bytes =
            fs::read(directory.join("plan.json")).map_err(|_| "migration plan unavailable")?;
        let manifest: Manifest =
            serde_json::from_slice(&bytes).map_err(|_| "invalid migration plan")?;
        let hash = hash(&bytes);
        let state: State = serde_json::from_value(read_json(&directory.join("state.json"))?)
            .map_err(|_| "invalid migration state")?;
        if manifest.version != 1
            || manifest.directory != directory
            || state.version != 1
            || state.plan_sha256 != hash
            || !matches!(
                state.phase.as_str(),
                "prepared" | "committed" | "rolled-back"
            )
            || state.instance_id.is_empty()
        {
            return Err("migration state differs from immutable plan");
        }
        let plan = Self {
            manifest,
            hash,
            state,
        };
        if plan.state.generation > 0 {
            plan.validation()?;
        } else if plan.state.phase != "prepared"
            || plan.state.validation.is_some()
            || plan.state.validation_sha256.is_some()
        {
            return Err("migration has no validated generation");
        }
        Ok(plan)
    }
    fn validation(&self) -> Result<Value> {
        let name = self
            .state
            .validation
            .as_deref()
            .ok_or("migration validation missing")?;
        if !name.starts_with("validation-")
            || !name.ends_with(".json")
            || Path::new(name).components().count() != 1
        {
            return Err("invalid migration validation address");
        }
        let bytes = fs::read(self.manifest.directory.join(name))
            .map_err(|_| "migration validation unavailable")?;
        if Some(hash(&bytes)) != self.state.validation_sha256 {
            return Err("migration validation changed");
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid migration validation")?;
        if value["planSha256"] != self.hash
            || value["generation"] != self.state.generation
            || value["instanceId"] != self.state.instance_id
            || value["ready"] != true
        {
            return Err("migration validation differs from committed generation");
        }
        Ok(value)
    }
    fn candidate_unchanged(&self) -> Result<()> {
        if self.manifest.files.get(&self.manifest.candidate.cli)
            != Some(&file_hash(&self.manifest.candidate.cli)?)
        {
            return Err("candidate executable changed after planning");
        }
        Ok(())
    }
    fn pointer(&self, kind: &str, index: usize) -> Pointer {
        Pointer {
            version: 1,
            plan: self.manifest.directory.clone(),
            plan_sha256: self.hash.clone(),
            kind: kind.into(),
            index,
        }
    }
    fn pointers(&self) -> Vec<(PathBuf, Pointer)> {
        self.manifest
            .pairs
            .iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    sidecar(&p.input.receipt, ".migration.json"),
                    self.pointer("receipt", i),
                )
            })
            .chain(self.manifest.fresh_routes.iter().enumerate().map(|(i, r)| {
                (
                    sidecar(&r.input.from_config, ".migration-route.json"),
                    self.pointer("route", i),
                )
            }))
            .collect()
    }
    fn check_pointers(&self, require_all: bool) -> Result<()> {
        for (path, wanted) in self.pointers() {
            if file_hash(&path)?.is_some() {
                let actual: Pointer = serde_json::from_value(read_json(&path)?)
                    .map_err(|_| "invalid migration pointer")?;
                if actual != wanted {
                    return Err("scope already belongs to a different migration");
                }
            } else if require_all {
                return Err("committed migration pointer is missing");
            }
        }
        Ok(())
    }
    fn guards(&self) -> Result<Vec<FileLease>> {
        let mut guards = Vec::new();
        let mut paths = self
            .manifest
            .pairs
            .iter()
            .map(|p| sidecar(&p.input.receipt, ".migration-guard.lock"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            guards.push(lock(&path, true)?);
        }
        for pair in &self.manifest.pairs {
            if sidecar(&pair.input.receipt, ".lock").exists() {
                return Err("saved receipt has an operator lock; migration cannot take it over");
            }
        }
        Ok(guards)
    }
    fn current_files(&self) -> Result<BTreeMap<PathBuf, Option<String>>> {
        let mut files = BTreeMap::new();
        for path in self.manifest.files.keys() {
            capture(&mut files, path.clone())?;
        }
        for pair in &self.manifest.pairs {
            capture_results(
                &mut files,
                &pair
                    .input
                    .receipt
                    .parent()
                    .ok_or("invalid receipt directory")?
                    .join("results"),
            )?;
        }
        Ok(files)
    }
    fn summary(&self) -> Result<Value> {
        self.check_pointers(self.state.phase == "committed")?;
        Ok(
            json!({"version":1,"plan":self.manifest.directory,"planSha256":self.hash,"phase":self.state.phase,"generation":self.state.generation,"candidate":{"cli":self.manifest.candidate.cli,"profile":self.manifest.candidate.profile,"instanceId":self.state.instance_id},"pairs":self.manifest.pairs,"freshRoutes":self.manifest.fresh_routes,"actionStores":self.manifest.action_stores,"retainedActions":self.manifest.retained_actions,"originalsPreserved":true,"admissionPauseRequired":true,"legacyProcessesRespectGate":false,"validation":if self.state.generation>0 {self.validation()?}else{Value::Null}}),
        )
    }
}
fn pointed(path: &Path, kind: &str) -> Result<Option<(Plan, usize)>> {
    if file_hash(path)?.is_none() {
        return Ok(None);
    }
    let pointer: Pointer =
        serde_json::from_value(read_json(path)?).map_err(|_| "invalid migration pointer")?;
    if pointer.version != 1 || pointer.kind != kind {
        return Err("migration pointer kind differs");
    }
    let plan = Plan::read(&pointer.plan)?;
    if pointer.plan_sha256 != plan.hash
        || !plan
            .pointers()
            .iter()
            .any(|(p, v)| p == path && *v == pointer)
    {
        return Err("migration pointer scope differs from plan");
    }
    if plan.state.phase != "committed" {
        return Ok(None);
    }
    plan.candidate_unchanged()?;
    plan.check_pointers(true)?;
    Ok(Some((plan, pointer.index)))
}
pub(crate) fn fresh_route(path: &Path, store: &Path) -> Result<Value> {
    let path = existing(path)?;
    let Some((plan, index)) = pointed(&sidecar(&path, ".migration-route.json"), "route")? else {
        return read_json(&path);
    };
    if !plan.manifest.action_stores.contains(&existing(store)?) {
        return Err("migrated fresh route requires an action store included in its migration plan");
    }
    let route = validate_route(&plan.manifest.fresh_routes[index], &plan.manifest.candidate)?;
    Ok(route_with_candidate(
        route,
        &plan.manifest.candidate,
        &plan.state.instance_id,
    ))
}
pub(super) fn saved_override(
    config_path: &Path,
    receipt_path: &Path,
    config: &mut Config,
    receipt: &Value,
) -> Result<Option<String>> {
    let Some((plan, index)) = pointed(&sidecar(receipt_path, ".migration.json"), "receipt")? else {
        return Ok(None);
    };
    let pair = &plan.manifest.pairs[index];
    if existing(config_path)? != pair.input.config || scope(receipt) != pair.scope {
        return Err("migration does not cover this saved assignment");
    }
    validate_pair(pair)?;
    config.target.cli = plan.manifest.candidate.cli.clone();
    config.target.profile = plan.manifest.candidate.profile.clone();
    config.target.instance_id = plan.state.instance_id.clone();
    let validation = plan.validation()?;
    let provider = validation["checks"][index]["provider"]
        .as_str()
        .ok_or("migration provider verification missing")?;
    Ok(Some(provider.into()))
}

async fn check_pair(pair: &Pair, candidate: &Candidate, instance: &str) -> Result<Value> {
    let (receipt, _) = validate_pair(pair)?;
    let config = Config::from_route(route_with_candidate(
        read_json(&pair.input.config)?,
        candidate,
        instance,
    ))?;
    skill_files(&config)?;
    let mut conn = timeout(
        Duration::from_secs(30),
        Connection::open(&config, &receipt, InstanceBinding::Pinned(instance)),
    )
    .await
    .map_err(|_| "candidate editor connection timed out")??;
    conn.attach(&Uuid::new_v4().to_string(), false).await?;
    let (session, chat, provider) =
        observe_scope(&config, &mut conn, pair.provider.as_deref()).await?;
    let mut session_policy = serde_json::Map::new();
    for field in ["autoApprove", "effectiveApprovalMode", "mode", "isolation"] {
        let value = session.pointer(&format!("/config/values/{field}"));
        session_policy.insert(
            field.into(),
            json!({"reported":value.is_some(),"value":value}),
        );
    }
    config.verify_model(&conn.snapshot("ahp-root://").await?, &provider)?;
    if let Some(model) = chat["activeTurn"]
        .get("message")
        .and_then(|m| m.get("model"))
        .or_else(|| {
            chat["turns"]
                .as_array()?
                .last()?
                .get("message")?
                .get("model")
        })
    {
        if !config.target.model.matches_observed(model, Some(&provider)) {
            return Err("candidate chat reports different model or reasoning");
        }
    }
    let SavedHistory {
        active,
        queued,
        sha256: history_hash,
        fields: history_fields,
        turns,
    } = saved_history(&chat)?;
    let unresolved = receipt["attempt"].is_object() && !super::settled(&receipt["attempt"]);
    let ready = !active
        && queued.is_none_or(|n| n == 0)
        && (queued.is_some() || pair.input.acknowledge_unknown_queue)
        && (!unresolved || pair.input.retain_unresolved);
    Ok(
        json!({"config":pair.input.config,"receipt":pair.input.receipt,"provider":provider,"session":receipt["session"],"chat":receipt["chat"],"model":config.target.model.selection(),"sessionPolicy":session_policy,"active":active,"queuedMessages":queued,"queueUnknownAcknowledged":pair.input.acknowledge_unknown_queue,"receiptOutcome":receipt["attempt"]["outcome"],"retainedUnresolved":unresolved && pair.input.retain_unresolved,"skills":"configured-content-available","skillLoadsVerified":false,"historySha256":history_hash,"historyFieldsSha256":history_fields,"historyTurnCount":turns,"ready":ready}),
    )
}

/// Exact saved-history evidence for one chat state.
pub(crate) struct SavedHistory {
    pub active: bool,
    /// `None` when the host reports no queue at all, which is not "empty".
    pub queued: Option<usize>,
    pub sha256: String,
    pub fields: BTreeMap<String, String>,
    pub turns: usize,
}

/// The `sha256-full-turns-json-v1` history evidence shared by cohort migration
/// and shared-runtime checkpoints: one digest of the full ordered turn JSON,
/// and one per field so a difference can be located without printing chat
/// contents. Nothing is normalized; a differing ID or state is a difference.
pub(crate) fn saved_history(chat: &Value) -> Result<SavedHistory> {
    let active = !chat["activeTurn"].is_null();
    let turns = chat["turns"]
        .as_array()
        .ok_or("candidate chat history is unavailable")?;
    let sha256 = hash(&serde_json::to_vec(turns).map_err(|_| "invalid chat history")?);
    let names = turns
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|t| t.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut fields = BTreeMap::new();
    for field in names {
        let values = turns
            .iter()
            .map(|turn| json!({"present":turn.get(&field).is_some(),"value":turn.get(&field)}))
            .collect::<Vec<_>>();
        fields.insert(
            field,
            hash(&serde_json::to_vec(&values).map_err(|_| "invalid history field")?),
        );
    }
    let queued = match &chat["queuedMessages"] {
        Value::Null => None,
        Value::Array(queue) => Some(queue.len()),
        _ => {
            return Err("invalid reported queue; only an array or missing/null queue is supported");
        }
    };
    Ok(SavedHistory {
        active,
        queued,
        sha256,
        fields,
        turns: turns.len(),
    })
}

/// A saved receipt pair as a shared-runtime checkpoint reads it.
pub(crate) struct SavedPair {
    pub config: PathBuf,
    pub receipt: PathBuf,
    pub session: String,
    pub chat: String,
    pub provider: Option<String>,
    /// The pair's own configuration, which supplies its workspace.
    pub route: Value,
    pub receipt_sha256: String,
    /// The saved attempt has no settled outcome.
    pub unresolved: bool,
    _gate: FileLease,
}

/// Validate one saved pair and hold its migration gate exclusively, so no
/// saved operator can attach or submit while its chat is captured or
/// compared. The config, receipt and their sidecars are only read.
pub(crate) fn drained_pair(config: &Path, receipt: &Path) -> Result<SavedPair> {
    let config = existing(config)?;
    let receipt = existing(receipt)?;
    let gate = lock(&sidecar(&receipt, ".migration-guard.lock"), true)?;
    if sidecar(&receipt, ".lock").exists() {
        return Err("saved receipt has an active operator");
    }
    let saved = read_json(&receipt)?;
    let parsed = Config::read(&config, &saved)?;
    let binding = Binding::read(&receipt, &saved)?;
    Ok(SavedPair {
        session: saved["session"]
            .as_str()
            .ok_or("missing session")?
            .to_owned(),
        chat: saved["chat"].as_str().ok_or("missing chat")?.to_owned(),
        provider: binding.map(|b| b.provider).or(parsed.target.provider),
        route: read_json(&config)?,
        receipt_sha256: file_hash(&receipt)?.ok_or("receipt unavailable")?,
        unresolved: saved["attempt"].is_object() && !super::settled(&saved["attempt"]),
        config,
        receipt,
        _gate: gate,
    })
}

/// A digest of the declared plugin manifest and required skill files of a
/// captured route: the content a migration qualification pins. `None` when
/// the route declares no plugin or its declared content is unavailable.
pub(crate) fn plugin_fingerprint(route: &Value) -> Option<String> {
    let config = Config::from_route(route.clone()).ok()?;
    let content = plugin_content(&config).ok()??;
    Some(hash(&serde_json::to_vec(&content).ok()?))
}

fn source_binding(pair: &Pair) -> Result<Candidate> {
    let (receipt, config) = validate_pair(pair)?;
    Ok(Candidate {
        cli: config.target.cli,
        profile: config.target.profile,
        instance_id: Binding::read(&pair.input.receipt, &receipt)?
            .map(|b| b.instance_id)
            .unwrap_or(config.target.instance_id),
    })
}
fn saved_files(pair: &Pair) -> Result<BTreeMap<PathBuf, Option<String>>> {
    let (_, config) = validate_pair(pair)?;
    let mut files = BTreeMap::new();
    capture(&mut files, pair.input.config.clone())?;
    for suffix in [
        "",
        ".connection.json",
        ".status.json",
        ".chat.json",
        ".inspect.json",
    ] {
        capture(&mut files, sidecar(&pair.input.receipt, suffix))?;
    }
    capture_results(
        &mut files,
        &pair
            .input
            .receipt
            .parent()
            .ok_or("invalid receipt directory")?
            .join("results"),
    )?;
    for path in skill_files(&config)? {
        capture(&mut files, path)?;
    }
    Ok(files)
}
fn validate_source_proof(manifest: &Manifest) -> Result<Value> {
    let proof = read_json(&manifest.source_snapshot)?;
    let checks = proof["checks"]
        .as_array()
        .ok_or("source capture has no checks")?;
    if proof["version"] != 1
        || proof["kind"] != "source-history-capture"
        || proof["ready"] != true
        || proof["historyAlgorithm"] != "sha256-full-turns-json-v1"
        || checks.len() != manifest.pairs.len()
    {
        return Err("invalid source history capture");
    }
    let files: BTreeMap<PathBuf, Option<String>> =
        serde_json::from_value(proof["files"].clone())
            .map_err(|_| "invalid source capture file fingerprints")?;
    for (pair, check) in manifest.pairs.iter().zip(checks) {
        if check["receipt"] != json!(pair.input.receipt)
            || check["config"] != json!(pair.input.config)
            || check["scope"] != pair.scope
            || check["configSha256"] != pair.config_sha256
            || check["editor"]
                != serde_json::to_value(source_binding(pair)?)
                    .map_err(|_| "invalid source editor")?
            || check["ready"] != true
            || check["historySha256"]
                .as_str()
                .is_none_or(|s| s.len() != 64)
            || check["queueUnknownAcknowledged"] != pair.input.acknowledge_unknown_queue
            || (check["retainedUnresolved"] == true && !pair.input.retain_unresolved)
        {
            return Err(
                "source capture scope, binding, or acknowledgment differs from planned pair",
            );
        }
        for (path, current) in saved_files(pair)? {
            if files.get(&path) != Some(&current) || manifest.files.get(&path) != Some(&current) {
                return Err("source capture is stale: saved artifacts changed after capture");
            }
        }
    }
    Ok(proof)
}
async fn capture_source(request: &Path, destination: &Path) -> Result<Value> {
    let request: Request =
        serde_json::from_value(read_json(request)?).map_err(|_| "invalid migration request")?;
    destination_namespace(&request, destination)?;
    if request.version != 1 || request.pairs.is_empty() {
        return Err("source capture needs version 1 and saved pairs");
    }
    if !destination.is_absolute() || destination != request.source_snapshot {
        return Err("capture destination must be the request's absolute sourceSnapshot path");
    }
    if destination.exists() {
        return Err(
            "source capture destination already exists; preserve it and use a new reviewed capture",
        );
    }
    let mut pairs = Vec::new();
    let mut guards = Vec::new();
    let mut receipts = BTreeSet::new();
    for mut input in request.pairs {
        input.config = existing(&input.config)?;
        input.receipt = existing(&input.receipt)?;
        if !receipts.insert(input.receipt.clone()) {
            return Err("duplicate source capture receipt");
        }
        guards.push(lock(
            &sidecar(&input.receipt, ".migration-guard.lock"),
            true,
        )?);
        if sidecar(&input.receipt, ".lock").exists() {
            return Err("source capture has an active saved operator");
        }
        if pointed(&sidecar(&input.receipt, ".migration.json"), "receipt")?.is_some() {
            return Err("source capture of an already migrated pair is not supported");
        }
        let receipt = read_json(&input.receipt)?;
        let config = Config::read(&input.config, &receipt)?;
        let binding = Binding::read(&input.receipt, &receipt)?;
        pairs.push(Pair{scope:scope(&receipt),config_sha256:file_hash(&input.config)?.ok_or("config unavailable")?,provider:binding.map(|b|b.provider).or(config.target.provider),original_attempt:json!({"turnId":receipt["attempt"]["turnId"],"outcome":receipt["attempt"]["outcome"]}),input});
    }
    let roots = request
        .action_stores
        .iter()
        .map(|r| existing(r))
        .collect::<Result<Vec<_>>>()?;
    let actions = crate::action::migration_guard(&roots, &request.retained_actions)
        .map_err(|_| "source capture action-store guard failed")?;
    if !actions.blockers.is_empty() {
        return Err("source capture requires drained or explicitly retained managed actions");
    }
    let mut files = BTreeMap::new();
    for pair in &pairs {
        files.extend(saved_files(pair)?);
    }
    let mut checks = Vec::new();
    for pair in &pairs {
        let source = source_binding(pair)?;
        let mut check = check_pair(pair, &source, &source.instance_id).await?;
        if check["ready"] != true {
            return Err(
                "source capture is not ready: source must be idle and queue uncertainty explicitly acknowledged",
            );
        }
        check["editor"] = serde_json::to_value(&source).map_err(|_| "invalid source editor")?;
        check["scope"] = pair.scope.clone();
        check["configSha256"] = json!(pair.config_sha256);
        check["pluginContent"] = serde_json::to_value(plugin_content(&validate_pair(pair)?.1)?)
            .map_err(|_| "invalid plugin content qualification")?;
        checks.push(check);
    }
    let mut after = BTreeMap::new();
    for pair in &pairs {
        after.extend(saved_files(pair)?);
    }
    if files != after {
        return Err("saved artifacts changed during source capture");
    }
    let proof = json!({"version":1,"kind":"source-history-capture","capturedAt":super::now(),"ready":true,"historyAlgorithm":"sha256-full-turns-json-v1","checks":checks,"files":files,"actionInventory":actions.inventory,"remoteWritersFrozen":false,"admissionPauseRequired":true,"legacyProcessesRespectGate":false});
    publish(destination, &proof, true)?;
    Ok(json!({"snapshot":destination,"sha256":file_hash(destination)?,"proof":proof}))
}
async fn verify(
    plan: &Plan,
    instance: &str,
    initial: bool,
) -> Result<(Value, Vec<FileLease>, crate::action::MigrationGuard)> {
    plan.candidate_unchanged()?;
    plan.check_pointers(plan.state.phase == "committed")?;
    let guards = plan.guards()?;
    let actions = crate::action::migration_guard(
        &plan.manifest.action_stores,
        &plan.manifest.retained_actions,
    )
    .map_err(|_| "action-store migration guard failed; inspect drain inventory")?;
    if initial && actions.inventory != plan.manifest.initial_actions {
        return Err("managed action inventory changed after migration planning");
    }
    let before = plan.current_files()?;
    qualified_plugin_content(&plan.manifest)?;
    if initial && before != plan.manifest.files {
        return Err("migration inputs changed after planning");
    }
    let mut checks = Vec::new();
    for pair in &plan.manifest.pairs {
        checks.push(
            match check_pair(pair, &plan.manifest.candidate, instance).await {
                Ok(check) => check,
                Err(error) => {
                    json!({"receipt":pair.input.receipt,"ready":false,"diagnostic":error})
                }
            },
        );
    }
    let proof = if initial {
        validate_source_proof(&plan.manifest)?
    } else {
        if plan.manifest.files.get(&plan.manifest.source_snapshot)
            != Some(&file_hash(&plan.manifest.source_snapshot)?)
        {
            return Err("source capture changed after planning");
        }
        read_json(&plan.manifest.source_snapshot)?
    };
    for (check, source) in checks.iter_mut().zip(
        proof["checks"]
            .as_array()
            .ok_or("invalid source capture checks")?,
    ) {
        for field in ["provider", "model", "session", "chat", "sessionPolicy"] {
            if check[field] != source[field] {
                check["ready"] = json!(false);
                check["diagnostic"] =
                    json!("candidate identity or model differs from observed source capture");
            }
        }
    }
    // Existing validation generations already retain exact history hashes.
    // Reconnect must not replace that evidence merely because the same IDs
    // reappear on an idle host after a restart.
    let history_baseline = if initial {
        proof.clone()
    } else {
        plan.validation()?
    };
    let baseline_checks = history_baseline["checks"]
        .as_array()
        .ok_or("qualified history checks are missing")?;
    if baseline_checks.len() != plan.manifest.pairs.len() {
        return Err("qualified history checks do not cover the planned cohort");
    }
    for ((check, baseline), pair) in checks
        .iter_mut()
        .zip(baseline_checks)
        .zip(&plan.manifest.pairs)
    {
        if baseline["receipt"] != json!(pair.input.receipt)
            || baseline["config"] != json!(pair.input.config)
            || baseline["session"] != pair.scope["session"]
            || baseline["chat"] != pair.scope["chat"]
            || baseline["historySha256"].as_str().is_none_or(|digest| {
                digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err("qualified history evidence does not match the planned saved pair");
        }
        let same = check["historySha256"].is_string()
            && check["historySha256"] == baseline["historySha256"];
        if initial {
            check["sourceHistorySha256"] = baseline["historySha256"].clone();
            check["sourceHistoryFieldsSha256"] = baseline["historyFieldsSha256"].clone();
            check["historyMatchesSource"] = json!(same);
        } else {
            check["lastQualifiedHistorySha256"] = baseline["historySha256"].clone();
            check["lastQualifiedHistoryFieldsSha256"] = baseline["historyFieldsSha256"].clone();
            check["historyMatchesLastValidation"] = json!(same);
            check["historyBaselineGeneration"] = json!(plan.state.generation);
        }
        let fields = baseline["historyFieldsSha256"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .chain(
                check["historyFieldsSha256"]
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.keys()),
            )
            .cloned()
            .collect::<BTreeSet<_>>();
        check["historyDifferenceFields"] = json!(
            fields
                .into_iter()
                .filter(|field| baseline["historyFieldsSha256"][field]
                    != check["historyFieldsSha256"][field])
                .collect::<Vec<_>>()
        );
        if !same {
            check["ready"] = json!(false);
            check["diagnostic"] = json!(if initial {
                "candidate full-turn history differs from source capture; no metadata normalization was applied"
            } else {
                "candidate full-turn history differs from the last qualified validation; reconnect also refuses legitimate new same-chat turns, and no fresh pre-restart capture is implemented"
            });
        }
    }
    covered_routes(&plan.manifest)?;
    qualified_plugin_content(&plan.manifest)?;
    if before != plan.current_files()? {
        return Err("migration inputs changed during verification");
    }
    let ready = actions.blockers.is_empty() && checks.iter().all(|c| c["ready"] == true);
    let report = json!({"planSha256":plan.hash,"generation":plan.state.generation+1,"instanceId":instance,"verifiedAt":super::now(),"ready":ready,"checks":checks,"actionInventory":actions.inventory,"blockers":actions.blockers,"files":before,"admissionPauseRequired":true,"legacyProcessesRespectGate":false});
    Ok((report, guards, actions))
}

fn plan(request: &Path, directory: &Path) -> Result<Value> {
    let request_sha256 = file_hash(request)?.ok_or("migration request unavailable")?;
    let mut request: Request =
        serde_json::from_value(read_json(request)?).map_err(|_| "invalid migration request")?;
    destination_namespace(&request, directory)?;
    if directory.exists() {
        let directory = existing(directory)?;
        let _lock = lock(&directory.join(".lock"), true)?;
        let bytes = fs::read(directory.join("plan.json"))
            .map_err(|_| "existing migration directory has no complete plan")?;
        let manifest: Manifest =
            serde_json::from_slice(&bytes).map_err(|_| "invalid migration plan")?;
        if manifest.request_sha256 != request_sha256 || manifest.directory != directory {
            return Err("existing migration plan belongs to a different request");
        }
        if file_hash(&directory.join("state.json"))?.is_none() {
            let has_pointer = manifest
                .pairs
                .iter()
                .map(|p| sidecar(&p.input.receipt, ".migration.json"))
                .chain(
                    manifest
                        .fresh_routes
                        .iter()
                        .map(|r| sidecar(&r.input.from_config, ".migration-route.json")),
                )
                .any(|p| p.exists());
            let has_validation = fs::read_dir(&directory)
                .map_err(|_| "cannot inspect interrupted plan")?
                .any(|entry| {
                    entry
                        .map(|e| e.file_name().to_string_lossy().starts_with("validation-"))
                        .unwrap_or(true)
                });
            if has_pointer || has_validation {
                return Err(
                    "migration state is missing after staging or validation; refusing to reset routing to prepared",
                );
            }
            let state = State {
                version: 1,
                plan_sha256: hash(&bytes),
                phase: "prepared".into(),
                generation: 0,
                instance_id: manifest.candidate.instance_id.clone(),
                validation: None,
                validation_sha256: None,
            };
            publish(&directory.join("state.json"), &state, true)?;
        }
        let plan = Plan::read(&directory)?;
        if plan.state.generation == 0 && plan.current_files()? != plan.manifest.files {
            return Err("migration inputs changed after planning");
        }
        return plan.summary();
    }
    if request.version != 1 || request.pairs.is_empty() || request.candidate.instance_id.is_empty()
    {
        return Err("migration needs version 1, saved pairs, and an explicit candidate instance");
    }
    request.candidate.cli = existing(&request.candidate.cli)?;
    request.candidate.profile = existing(&request.candidate.profile)?;
    let mut files = BTreeMap::new();
    let mut owned = BTreeSet::new();
    let mut pairs = Vec::new();
    capture(&mut files, request.candidate.cli.clone())?;
    request.source_snapshot = existing(&request.source_snapshot)?;
    capture(&mut files, request.source_snapshot.clone())?;
    for mut input in request.pairs {
        input.config = existing(&input.config)?;
        input.receipt = existing(&input.receipt)?;
        for suffix in [
            "",
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
            ".lock",
            ".migration.json",
            ".migration-guard.lock",
        ] {
            if !owned.insert(sidecar(&input.receipt, suffix)) {
                return Err("migration receipt artifact namespaces overlap");
            }
        }
        let receipt = read_json(&input.receipt)?;
        let config = Config::read(&input.config, &receipt)?;
        let binding = Binding::read(&input.receipt, &receipt)?;
        if config.target.cli == request.candidate.cli
            && config.target.profile == request.candidate.profile
        {
            return Err(
                "initial migration must explicitly change the editor or profile; use reconnect for an instance restart",
            );
        }
        capture(&mut files, input.config.clone())?;
        for suffix in [
            "",
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
        ] {
            capture(&mut files, sidecar(&input.receipt, suffix))?;
        }
        capture_results(
            &mut files,
            &input
                .receipt
                .parent()
                .ok_or("invalid receipt directory")?
                .join("results"),
        )?;
        for path in skill_files(&config)? {
            capture(&mut files, path)?;
        }
        pairs.push(Pair{scope:scope(&receipt),config_sha256:file_hash(&input.config)?.ok_or("config unavailable")?,provider:binding.map(|b|b.provider).or(config.target.provider),original_attempt:json!({"turnId":receipt["attempt"]["turnId"],"outcome":receipt["attempt"]["outcome"]}),input});
    }
    let mut fresh_routes = Vec::new();
    let mut names = BTreeSet::new();
    for mut input in request.fresh_routes {
        input.from_config = existing(&input.from_config)?;
        input.to_config = existing(&input.to_config)?;
        if input.name.is_empty()
            || !names.insert(input.name.clone())
            || !owned.insert(sidecar(&input.from_config, ".migration-route.json"))
        {
            return Err("duplicate or overlapping fresh route");
        }
        let route = Route {
            from_sha256: file_hash(&input.from_config)?.ok_or("route unavailable")?,
            to_sha256: file_hash(&input.to_config)?.ok_or("candidate route unavailable")?,
            input,
        };
        let candidate = validate_route(&route, &request.candidate)?;
        let cfg = Config::from_route(candidate)?;
        for path in skill_files(&cfg)? {
            capture(&mut files, path)?;
        }
        capture(&mut files, route.input.from_config.clone())?;
        capture(&mut files, route.input.to_config.clone())?;
        fresh_routes.push(route);
    }
    for root in &mut request.action_stores {
        *root = existing(root)?;
    }
    request.action_stores.sort();
    if request.action_stores.windows(2).any(|w| w[0] == w[1]) {
        return Err("duplicate action store");
    }
    for retained in &mut request.retained_actions {
        let root = existing(Path::new(
            retained["store"]
                .as_str()
                .ok_or("retained action needs a store")?,
        ))?;
        retained["store"] = json!(root);
    }
    let actions = crate::action::migration_guard(&request.action_stores, &request.retained_actions)
        .map_err(|_| "invalid action-store migration inventory")?;
    if !directory.is_absolute() {
        return Err("migration directory must be absolute");
    }
    let directory = existing(
        directory
            .parent()
            .ok_or("migration directory needs a parent")?,
    )?
    .join(directory.file_name().ok_or("invalid migration directory")?);
    let manifest = Manifest {
        version: 1,
        request_sha256,
        directory: directory.clone(),
        created_at: super::now(),
        candidate: request.candidate,
        source_snapshot: request.source_snapshot,
        pairs,
        fresh_routes,
        action_stores: request.action_stores,
        retained_actions: request.retained_actions,
        files,
        initial_actions: actions.inventory.clone(),
    };
    validate_source_proof(&manifest)?;
    qualified_plugin_content(&manifest)?;
    covered_routes(&manifest)?;
    for pair in &manifest.pairs {
        if owned.contains(&pair.input.config) {
            return Err("config overlaps a receipt artifact namespace");
        }
    }
    for path in &owned {
        if (path.to_string_lossy().ends_with(".migration.json")
            || path.to_string_lossy().ends_with(".migration-route.json"))
            && manifest.files.contains_key(path)
        {
            return Err("migration pointer overlaps a protected input");
        }
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&directory)
        .map_err(|_| "migration directory must be new")?;
    sync_dir(directory.parent().ok_or("invalid migration directory")?)?;
    publish(&directory.join("plan.json"), &manifest, true)?;
    let bytes = fs::read(directory.join("plan.json")).map_err(|_| "migration plan unavailable")?;
    let state = State {
        version: 1,
        plan_sha256: hash(&bytes),
        phase: "prepared".into(),
        generation: 0,
        instance_id: manifest.candidate.instance_id.clone(),
        validation: None,
        validation_sha256: None,
    };
    publish(&directory.join("state.json"), &state, true)?;
    let plan = Plan::read(&directory)?;
    plan.check_pointers(false)?;
    let mut result = plan.summary()?;
    result["blockers"] = json!(actions.blockers);
    Ok(result)
}

fn commit(
    plan: &mut Plan,
    report: &Value,
    instance: String,
    phase: &str,
    mut checkpoint: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    let mut writes = 0;
    for (path, pointer) in plan.pointers() {
        if file_hash(&path)?.is_none() {
            publish(&path, &pointer, true)?;
        }
        writes += 1;
        checkpoint(writes)?;
    }
    plan.check_pointers(true)?;
    let directory = &plan.manifest.directory;
    let name = format!("validation-{}.json", Uuid::new_v4());
    publish(&directory.join(&name), report, true)?;
    writes += 1;
    checkpoint(writes)?;
    plan.state = State {
        version: 1,
        plan_sha256: plan.hash.clone(),
        phase: phase.into(),
        generation: plan.state.generation + 1,
        instance_id: instance,
        validation: Some(name.clone()),
        validation_sha256: file_hash(&directory.join(name))?,
    };
    publish(&directory.join("state.json"), &plan.state, false)?;
    checkpoint(writes + 1)
}

pub(crate) async fn run(command: MigrationCommand, directory: &Path) -> Result<Value> {
    if let MigrationCommand::Capture(request) = command {
        return capture_source(&request, directory).await;
    }
    if let MigrationCommand::Plan(request) = command {
        return plan(&request, directory);
    }
    let directory = existing(directory)?;
    let _lock = lock(&directory.join(".lock"), true)?;
    let mut plan = Plan::read(&directory)?;
    match command {
        MigrationCommand::Status => plan.summary(),
        MigrationCommand::Verify => {
            Ok(
                verify(&plan, &plan.state.instance_id, plan.state.generation == 0)
                    .await?
                    .0,
            )
        }
        MigrationCommand::Apply | MigrationCommand::Reconnect(_) => {
            if plan.state.phase == "rolled-back" {
                return Err(
                    "rolled-back migration is closed; reactivation requires a newly reviewed migration plan",
                );
            }
            let reconnect = matches!(command, MigrationCommand::Reconnect(_));
            if !reconnect && plan.state.phase == "committed" {
                return plan.summary();
            }
            let instance = if let MigrationCommand::Reconnect(instance) = command {
                instance
            } else {
                plan.manifest.candidate.instance_id.clone()
            };
            if reconnect && plan.state.phase != "committed" {
                return Err("central reconnect requires a committed migration");
            }
            if plan.state.phase == "committed" && plan.state.instance_id == instance {
                return plan.summary();
            }
            let (report, _receipt_guards, _action_guards) =
                verify(&plan, &instance, plan.state.generation == 0).await?;
            if report["ready"] != true {
                return Err("migration is not ready; run verify for blockers and exact checks");
            }
            commit(&mut plan, &report, instance, "committed", |_| Ok(()))?;
            plan.summary()
        }
        MigrationCommand::Rollback => {
            if plan.state.phase == "rolled-back" {
                return plan.summary();
            }
            let _guards = plan.guards()?;
            let actions = crate::action::migration_guard(
                &plan.manifest.action_stores,
                &plan.manifest.retained_actions,
            )
            .map_err(|_| "action-store migration guard failed")?;
            if !actions.blockers.is_empty() {
                return Err("managed actions must drain before rollback");
            }
            if plan.current_files()? != plan.manifest.files {
                return Err(
                    "rollback continuity is not qualified: saved artifacts changed; history synchronization requires separate review",
                );
            }
            plan.check_pointers(plan.state.phase == "committed")?;
            if plan.state.generation == 0 {
                return Err("uncommitted migration has no active routing to roll back");
            }
            let mut checks = Vec::new();
            let proof = validate_source_proof(&plan.manifest)?;
            for (index, pair) in plan.manifest.pairs.iter().enumerate() {
                let (receipt, config) = validate_pair(pair)?;
                let source = Candidate {
                    cli: config.target.cli,
                    profile: config.target.profile,
                    instance_id: Binding::read(&pair.input.receipt, &receipt)?
                        .map(|b| b.instance_id)
                        .unwrap_or(config.target.instance_id),
                };
                let source_check=check_pair(pair,&source,&source.instance_id).await.map_err(|_| "rollback continuity is not qualified: original host could not be verified")?;
                let candidate_check=check_pair(pair,&plan.manifest.candidate,&plan.state.instance_id).await.map_err(|_| "rollback continuity is not qualified: candidate host could not be verified")?;
                if source_check["ready"] != true
                    || candidate_check["ready"] != true
                    || source_check["historySha256"] != candidate_check["historySha256"]
                    || source_check["provider"] != proof["checks"][index]["provider"]
                    || candidate_check["provider"] != proof["checks"][index]["provider"]
                    || source_check["sessionPolicy"] != proof["checks"][index]["sessionPolicy"]
                    || candidate_check["sessionPolicy"] != proof["checks"][index]["sessionPolicy"]
                {
                    return Err(
                        "rollback continuity is not qualified: source and candidate must be idle with identical turn history",
                    );
                }
                checks.push(
                    json!({"source":source_check,"candidate":candidate_check,"sameHistory":true}),
                );
            }
            if plan.current_files()? != plan.manifest.files {
                return Err("rollback inputs changed during history verification");
            }
            let report = json!({"planSha256":plan.hash,"generation":plan.state.generation+1,"instanceId":plan.state.instance_id,"verifiedAt":super::now(),"ready":true,"purpose":"rollback","checks":checks,"actionInventory":actions.inventory,"blockers":actions.blockers,"files":plan.manifest.files,"admissionPauseRequired":true,"legacyProcessesRespectGate":false});
            let instance = plan.state.instance_id.clone();
            commit(&mut plan, &report, instance, "rolled-back", |_| Ok(()))?;
            plan.summary()
        }
        MigrationCommand::Plan(_) | MigrationCommand::Capture(_) => unreachable!(),
    }
}

#[cfg(all(test, unix))]
#[path = "migration_tests.rs"]
mod tests;
