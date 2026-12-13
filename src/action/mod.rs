//! Durable, single-owner actions. The journal grants one dispatch claim; taking
//! its storage lock later never grants another. Recovery only reads evidence.
//!
//! Three things with different lifetimes are kept apart here. Accepted work is
//! durable: its journal, references and retained results are never rewritten.
//! Service ownership is replaceable: the process serving an action's plugin can
//! die and be explicitly recovered without any dispatch authority. A connection
//! to the editor runtime is replaceable too: an enrolled store resolves it
//! through one shared binding instead of each action's captured instance.
pub(crate) mod admission;
mod backend;
mod binding;
mod checkpoint;
mod completion;
mod continuation;
mod evidence;
mod migration;
mod runtime;
mod service;
mod settlement;
pub(crate) use migration::{MigrationGuard, migration_guard};
mod store;
mod types;
mod validate;
mod wait;

use crate::invocation::{ActionCommand, AdmissionCommand};
use backend::{Ahp, AssignmentBackend, Role};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::File,
    path::{Path, PathBuf},
};
use store::Store;
use types::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    original: Original,
    keys: Vec<String>,
    // A caller configured for a shared runtime names its control here. Its
    // new, empty store joins on this first use; nothing joins on a read.
    #[serde(default, rename = "sharedControl")]
    shared_control: Option<PathBuf>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Start {
    original: Original,
    key: String,
    kind: String,
    target: String,
    config: Option<PathBuf>,
    prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    predecessor: Option<ActionRef>,
}
impl Start {
    fn request(&self) -> Request {
        Request {
            kind: self.kind.clone(),
            target: self.target.clone(),
            prompt: self.prompt.clone(),
            predecessor: self.predecessor.clone(),
        }
    }
    fn reference(&self) -> Result<ActionRef> {
        Ok(ActionRef::new(self.original.id()?, self.key.clone()).with_kind(&self.kind))
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Recover {
    original: Original,
    expected_start: Option<ExpectedStart>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedStart {
    key: String,
    request: Request,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reconcile {
    action: ActionRef,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Collect {
    assignment: ActionRef,
}

/// How much an observation of the exact turn may establish.
#[derive(Clone, Copy, PartialEq)]
enum Trust {
    /// May retain a terminal state. Either the host has no accepted-turn
    /// lookup, which is the original contract, or the observing process
    /// dispatched or watched the turn on the same editor instance.
    Terminal,
    /// Shows the turn exists, which settles acceptance. How it ended is the
    /// host's recorded terminal evidence to state, not a replayed state's.
    Identity,
}

fn terminal_state(turn: &Value) -> bool {
    matches!(
        turn["state"].as_str(),
        Some("complete" | "error" | "cancelled")
    )
}

/// Non-cloneable authority held only by the process that created the claim.
/// It is never reconstructed from a retained reference or loaded journal.
struct Owner {
    reference: ActionRef,
    token: String,
    // Serializes the captured conversation while this original owner can send
    // or serve. This grants no dispatch authority to a reopened reference.
    _conversation: Option<continuation::Guard>,
}
/// One mutation, issued only after its typed intent has been durably published.
struct SendPermit {
    owner: String,
    session: String,
    turn_id: String,
    step: &'static str,
    admission: Option<crate::lease::FileLease>,
}
enum Begin {
    Admitted(ActionRecord, SendPermit),
    Refused(admission::Refusal),
}
enum Admission {
    Granted(Option<crate::lease::FileLease>),
    Refused(admission::Refusal),
}
impl SendPermit {
    fn check(self, action: &ActionRecord, step: &str) -> Result<Option<crate::lease::FileLease>> {
        if self.owner != action.owner
            || self.session != action.session
            || self.turn_id != action.turn_id
            || self.step != step
        {
            return Err("send permit differs from recorded intent".into());
        }
        Ok(self.admission)
    }
}
impl Owner {
    fn advance(&self, store: &Store, next: Stage) -> Result<ActionRecord> {
        let mut locked = store.lock_ref(&self.reference)?;
        let a = locked
            .record
            .actions
            .get_mut(&self.reference.key)
            .ok_or("action has no dispatch owner")?;
        if a.owner != self.token {
            return Err("action owner differs".into());
        }
        let valid = matches!(
            (&a.progress, &next),
            (Stage::Claimed, Stage::Creating | Stage::Closed { .. })
                | (
                    Stage::Creating,
                    Stage::Located { .. } | Stage::Closed { .. }
                )
                | (
                    Stage::Located { .. },
                    Stage::Sending { .. } | Stage::Closed { .. }
                )
                | (Stage::Sending { .. }, Stage::Rejected { .. })
        );
        if !valid {
            return Err("action owner cannot advance this stage".into());
        }
        if let (Some(before), Some(after)) = (a.progress.chat(), next.chat()) {
            if before != after {
                return Err("recorded chat cannot change".into());
            }
        }
        a.progress = next;
        let action = a.clone();
        locked.save()?;
        Ok(action)
    }
    fn admission(
        &self,
        store: &Store,
        before_close: impl FnOnce(admission::Refusal) -> Result<()>,
    ) -> Result<Admission> {
        match admission::enter(store.root()) {
            Ok(lease) => Ok(Admission::Granted(lease)),
            Err(failure) => {
                // Only the original owner knows it has not written this prompt.
                // A durable refusal occupies the address forever, including
                // after the coordinator resumes admission.
                // Managed diagnostics publish before the terminal outcome. If
                // that write fails, the occupied address stays uncertain and
                // this owner returns without acquiring any send authority.
                before_close(failure)?;
                self.advance(
                    store,
                    Stage::Closed {
                        reason: failure.reason().into(),
                    },
                )?;
                Ok(Admission::Refused(failure))
            }
        }
    }
    fn preflight_admission(
        &self,
        store: &Store,
        before_close: impl FnOnce(admission::Refusal) -> Result<()>,
    ) -> Result<bool> {
        match self.admission(store, before_close)? {
            Admission::Granted(lease) => {
                // Discovery and connection do not retain admission authority.
                // Both actual mutations check again with their own permits.
                drop(lease);
                Ok(true)
            }
            Admission::Refused(_) => Ok(false),
        }
    }
    fn begin_checked(
        &self,
        store: &Store,
        next: Stage,
        before_close: impl FnOnce(admission::Refusal) -> Result<()>,
    ) -> Result<Begin> {
        match self.admission(store, before_close)? {
            Admission::Granted(lease) => {
                let (action, permit) = self.begin_admitted(store, next, lease)?;
                Ok(Begin::Admitted(action, permit))
            }
            Admission::Refused(failure) => Ok(Begin::Refused(failure)),
        }
    }
    #[cfg(test)]
    fn begin(&self, store: &Store, next: Stage) -> Result<(ActionRecord, SendPermit)> {
        match self.begin_checked(store, next, |_| Ok(()))? {
            Begin::Admitted(action, permit) => Ok((action, permit)),
            Begin::Refused(failure) => Err(failure.reason().into()),
        }
    }
    fn begin_admitted(
        &self,
        store: &Store,
        next: Stage,
        admission: Option<crate::lease::FileLease>,
    ) -> Result<(ActionRecord, SendPermit)> {
        let step = match &next {
            Stage::Creating => "create",
            Stage::Sending { .. } => "turn",
            _ => return Err("stage is not a mutation intent".into()),
        };
        let a = self.advance(store, next)?;
        let permit = SendPermit {
            owner: self.token.clone(),
            session: a.session.clone(),
            turn_id: a.turn_id.clone(),
            step,
            admission,
        };
        Ok((a, permit))
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(File::open(path).map_err(|_| "cannot open action request")?)
        .map_err(|_| "invalid action request".into())
}

/// The coordinator's surface over one control directory. Operations that
/// contact a host or wait for a worker run here; the rest are local.
pub(crate) async fn coordinate(command: AdmissionCommand, control: &Path) -> Result<Value> {
    match command {
        AdmissionCommand::Checkpoint(request) => checkpoint::capture(control, &request).await,
        AdmissionCommand::Switch(request) => checkpoint::switch(control, &request).await,
        AdmissionCommand::Recover(request) => service::recover(control, &request).await,
        local => admission::run(local, control),
    }
}

/// Every connection for an action asks its store which runtime serves it.
async fn connect(
    store: &Store,
    action: &ActionRecord,
    role: Role,
) -> Result<(Ahp, binding::Resolved)> {
    let resolved = binding::resolve(store.root(), &action.route)?;
    let backend = Ahp::connect(action, role, resolved.transport.clone()).await?;
    Ok((backend, resolved))
}

pub(crate) async fn run(command: ActionCommand, root: &Path, request: &Path) -> Result<Value> {
    let store = Store::new(root);
    match command {
        ActionCommand::Prepare => {
            let req: Prepare = read(request)?;
            let keys: BTreeSet<_> = req.keys.iter().cloned().collect();
            if keys.len() != req.keys.len() {
                return Err("duplicate expected action key".into());
            }
            if let Some(control) = &req.shared_control {
                admission::join(root, control)?;
            }
            let record = store.prepare(&req.original, keys)?;
            Ok(json!({"operation":record.original.id()?,"keys":record.keys}))
        }
        ActionCommand::Start => start(&store, read(request)?).await,
        ActionCommand::Launch => runtime::launch(&store, root, read(request)?).await,
        ActionCommand::Owner => {
            if request != Path::new("-") {
                return Err("owner request must arrive on private stdin".into());
            }
            let req: Start =
                serde_json::from_reader(std::io::stdin()).map_err(|_| "invalid owner handoff")?;
            runtime::own(&store, req).await
        }
        ActionCommand::Service => {
            if request != Path::new("-") {
                return Err("service request must arrive on private stdin".into());
            }
            let req: service::Handoff =
                serde_json::from_reader(std::io::stdin()).map_err(|_| "invalid service handoff")?;
            service::serve_recovered(&store, &req).await
        }
        ActionCommand::Status => {
            let req: Reconcile = read(request)?;
            runtime::status(&store, &req.action)
        }
        ActionCommand::Wait => wait::run(&store, read(request)?).await,
        ActionCommand::Recover => {
            let req: Recover = read(request)?;
            recover_expected(&store, &req.original, req.expected_start.as_ref())
        }
        ActionCommand::Reconcile => {
            let req: Reconcile = read(request)?;
            reconcile(&store, &req.action).await
        }
        ActionCommand::Result => {
            let req: Collect = read(request)?;
            result(&store, &req.assignment)
        }
        ActionCommand::ValidateSaved => validate::saved(root, request),
    }
}

/// The explicitly opted-in deployment supplies this binding for old callers
/// whose prepare request predates sharedControl. Reads never call this helper.
pub(crate) fn require_deployment(root: &Path, control: &Path, may_join: bool) -> Result<()> {
    if !admission::is_registered(root)? && !may_join {
        return Err("deployment store requires explicit coordinator enrollment".into());
    }
    admission::join(root, control)?;
    if admission::shared_runtime(root)?.is_none() {
        return Err("deployment store has no committed shared runtime".into());
    }
    Ok(())
}

pub(crate) async fn deployed(
    command: ActionCommand,
    root: &Path,
    request: &Path,
    control: &Path,
    may_join: bool,
) -> Result<Value> {
    if command == ActionCommand::Prepare {
        let req: Prepare = read(request)?;
        if req
            .shared_control
            .as_ref()
            .is_some_and(|declared| declared != control)
        {
            return Err("caller shared control differs from deployment".into());
        }
        // Validate the request before a first-use enrollment changes membership.
        req.original.id()?;
        req.original.input_digest()?;
        let keys: BTreeSet<_> = req.keys.iter().cloned().collect();
        if keys.is_empty() || keys.len() != req.keys.len() || keys.iter().any(String::is_empty) {
            return Err("invalid expected action keys".into());
        }
        require_deployment(root, control, may_join)?;
        let record = Store::new(root).prepare(&req.original, keys)?;
        return Ok(json!({"operation":record.original.id()?,"keys":record.keys}));
    }
    if matches!(
        command,
        ActionCommand::Start | ActionCommand::Launch | ActionCommand::Reconcile
    ) {
        require_deployment(root, control, false)?;
    }
    run(command, root, request).await
}

#[cfg(test)]
fn recover(store: &Store, original: &Original) -> Result<Value> {
    recover_expected(store, original, None)
}

fn recover_expected(
    store: &Store,
    original: &Original,
    expected: Option<&ExpectedStart>,
) -> Result<Value> {
    let locked = store.lock(original)?;
    recover_record(&locked.record, expected)
}

fn recover_record(record: &Record, expected: Option<&ExpectedStart>) -> Result<Value> {
    if let Some(expected) = expected {
        let digest = expected.request.digest()?;
        if !record.keys.contains(&expected.key) {
            return Err("action key absent from operation manifest".into());
        }
        let retained = record
            .actions
            .get(&expected.key)
            .map(|a| &a.request_digest)
            .or_else(|| {
                record
                    .rejections
                    .get(&expected.key)
                    .map(|a| &a.request_digest)
            });
        if retained.is_some_and(|retained| retained != &digest) {
            return Err("action request differs at this address".into());
        }
    }
    let mut outcomes = Value::Object(
        record
            .keys
            .iter()
            .map(|key| (key.clone(), record.outcome(key)))
            .collect(),
    );
    if let Some(expected) = expected
        && outcomes[&expected.key]["status"] == "not-recorded"
    {
        outcomes[&expected.key]["action"]["kind"] = json!(expected.request.kind);
    }
    Ok(outcomes)
}

fn claim(store: &Store, req: &Start) -> Result<(Value, Option<(Owner, ActionRecord)>)> {
    claim_with_runtime(store, req, false)
}

fn claim_with_runtime(
    store: &Store,
    req: &Start,
    managed: bool,
) -> Result<(Value, Option<(Owner, ActionRecord)>)> {
    let _migration_gate = store.migration_claim_guard()?;
    let request = req.request();
    let request_digest = request.digest()?;
    if req.kind == "continue" && req.config.is_some() {
        return Err(
            "continuation uses its predecessor's captured route; config must be absent".into(),
        );
    }
    let mut locked = store.lock(&req.original)?;
    if !locked.record.keys.contains(&req.key) {
        return Err("action key absent from operation manifest".into());
    }
    if let Some(a) = locked.record.actions.get(&req.key) {
        if a.request_digest != request_digest {
            return Err("action request differs at this address".into());
        }
        return Ok((locked.record.outcome(&req.key), None));
    }
    if let Some(rejected) = locked.record.rejections.get(&req.key) {
        if rejected.request_digest != request_digest {
            return Err("action request differs at this address".into());
        }
        return Ok((locked.record.outcome(&req.key), None));
    }
    if req.kind == "continue" {
        drop(locked);
        return continuation::claim(store, req, request, request_digest, managed);
    }
    // A missing admission control can also prevent resolving the runtime.
    // Record the refusal before reading a route or granting an owner, so it
    // remains explicit after repair without ever selecting a captured editor.
    // Shared generation evidence is part of admission coverage. Other binding
    // or route errors keep their distinct handling while admission is verifiable.
    let shared = match admission::shared_runtime(store.root()) {
        Ok(shared) => shared,
        Err(error) => {
            if admission::enter(store.root()).err() != Some(admission::Refusal::Unavailable) {
                return Err(error);
            }
            locked.record.rejections.insert(
                req.key.clone(),
                RejectedAction {
                    request,
                    request_digest,
                    rejection: RouteRejection {
                        code: RejectionCode::AdmissionUnavailable,
                        reason: admission::Refusal::Unavailable.reason().into(),
                    },
                },
            );
            locked.save()?;
            return Ok((locked.record.outcome(&req.key), None));
        }
    };
    // Read the mutable config only for an unclaimed key. It is never a recovery
    // dependency, and route validation precedes even a session-creation effect.
    let (route, route_digest) = match resolve_route(
        req.config.as_deref(),
        managed,
        store.root(),
        shared.as_ref(),
    ) {
        Ok(resolved) => resolved,
        Err(rejection) => {
            locked.record.rejections.insert(
                req.key.clone(),
                RejectedAction {
                    request,
                    request_digest,
                    rejection,
                },
            );
            // A failed checkpoint must not report an uncommitted rejection.
            locked.save()?;
            return Ok((locked.record.outcome(&req.key), None));
        }
    };
    let owner = Owner {
        reference: ActionRef::new(req.original.id()?, req.key.clone()),
        token: uuid::Uuid::new_v4().to_string(),
        _conversation: None,
    };
    let a = ActionRecord {
        request,
        request_digest,
        route,
        route_digest,
        owner: owner.token.clone(),
        session: format!("ahp-session:/{}", uuid::Uuid::new_v4()),
        turn_id: uuid::Uuid::new_v4().to_string(),
        client_id: uuid::Uuid::new_v4().to_string(),
        client_seq: 1,
        progress: Stage::Claimed,
        terminal: None,
        delivery: None,
    };
    locked.record.actions.insert(req.key.clone(), a.clone());
    locked.save()?;
    Ok((locked.record.outcome(&req.key), Some((owner, a))))
}

fn resolve_route(
    path: Option<&Path>,
    managed: bool,
    store: &Path,
    shared: Option<&admission::SharedRuntime>,
) -> std::result::Result<(Value, String), RouteRejection> {
    let path = path.ok_or_else(|| RouteRejection::invalid("target route is not configured"))?;
    if !path.is_absolute() {
        return Err(RouteRejection::invalid(
            "action config must be an absolute path",
        ));
    }
    let mut route =
        crate::assignment::migration::fresh_route(path, store).map_err(RouteRejection::invalid)?;
    // A route may say `"runtime":"shared"` instead of naming a CLI, profile
    // and instance. Either way an enrolled store captures the committed
    // binding, so a stale per-chat instance in a route file is never used.
    let declared = match route.get("runtime") {
        None => false,
        Some(value) if *value == "shared" => true,
        Some(_) => {
            return Err(RouteRejection::invalid(
                "action route runtime must be \"shared\" when present",
            ));
        }
    };
    match (shared, route.as_object_mut()) {
        (Some(shared), Some(fields)) => shared.transport.name_in(fields),
        (None, _) if declared => {
            return Err(RouteRejection::invalid(
                "action route requires a store enrolled in the shared runtime",
            ));
        }
        _ => {}
    }
    if managed {
        Ahp::validate_managed_route(&route)?;
    } else {
        Ahp::validate_route(&route)?;
    }
    let route_digest = digest(&route).map_err(RouteRejection::invalid)?;
    Ok((route, route_digest))
}

pub(crate) fn validate_migration_route(route: &Value) -> Result<()> {
    Ahp::validate_managed_route(route).map_err(|rejection| rejection.reason)
}

async fn start(store: &Store, req: Start) -> Result<Value> {
    let (outcome, claimed) = claim(store, &req)?;
    let Some((owner, a)) = claimed else {
        return Ok(outcome);
    };
    if !owner.preflight_admission(store, |_| Ok(()))? {
        return self::outcome(store, &owner.reference);
    }
    let mut backend = match connect(store, &a, Role::Owner).await {
        Ok((backend, _)) => backend,
        Err(_) => {
            // Only the original owner can close this claim before any mutation.
            // A later process finding Claimed must leave it uncertain.
            owner.advance(
                store,
                Stage::Closed {
                    reason: "The original owner closed before dispatch after preflight failed."
                        .into(),
                },
            )?;
            return Ok(store.lock_ref(&owner.reference)?.record.outcome(&req.key));
        }
    };
    execute_owner(store, &owner, &mut backend).await
}

async fn execute_owner<B: AssignmentBackend<Intent = ActionRecord, Locator = String>>(
    store: &Store,
    owner: &Owner,
    backend: &mut B,
) -> Result<Value> {
    let Begin::Admitted(a, permit) = owner.begin_checked(store, Stage::Creating, |_| Ok(()))?
    else {
        return outcome(store, &owner.reference);
    };
    let chat = match backend.create(&a, permit).await {
        Ok(chat) => chat,
        Err(_) => return outcome(store, &owner.reference),
    };
    if !chat.starts_with("ahp-chat:/") {
        return outcome(store, &owner.reference);
    }
    // If publication fails, the function returns immediately. In particular a
    // known created chat is never used to send before it has been retained.
    owner.advance(store, Stage::Located { chat: chat.clone() })?;
    let Begin::Admitted(a, permit) =
        owner.begin_checked(store, Stage::Sending { chat: chat.clone() }, |_| Ok(()))?
    else {
        return outcome(store, &owner.reference);
    };
    if backend.start(&a, &chat, permit).await.is_err() {
        return outcome(store, &owner.reference);
    }
    if let Ok(Some(turn)) = backend.observe(&a, &chat).await {
        // Failure after remote acceptance remains uncertainty, never an
        // AssignmentRef derived from uncommitted in-memory state.
        if commit_observed(store, &owner.reference, &turn, backend.trust()).is_err() {
            return Ok(uncertain(&owner.reference));
        }
    }
    outcome(store, &owner.reference)
}
fn uncertain(reference: &ActionRef) -> Value {
    json!({"status":"uncertain","action":reference,"reason":"Acceptance has not been established."})
}
fn outcome(store: &Store, reference: &ActionRef) -> Result<Value> {
    Ok(store.lock_ref(reference)?.record.outcome(&reference.key))
}

fn verify_evidence(a: &ActionRecord, turn: &Value) -> Result<bool> {
    let route =
        crate::assignment::profile::Config::from_route(a.route.clone()).map_err(str::to_owned)?;
    if turn["id"] != a.turn_id
        || turn["message"]["text"] != a.request.prompt
        || !route
            .target
            .model
            .matches_observed(&turn["message"]["model"], route.target.provider.as_deref())
    {
        return Err("exact turn evidence differs from recorded request".into());
    }
    let terminal = matches!(
        turn["state"].as_str(),
        Some("complete" | "error" | "cancelled")
    );
    if terminal {
        let raw = serde_json::value::to_raw_value(turn).map_err(|_| "invalid terminal turn")?;
        crate::assignment::verify_terminal_turn(
            &raw,
            &a.turn_id,
            &hash(a.request.prompt.as_bytes()),
            None,
        )
        .map_err(str::to_owned)?;
    } else if turn.get("state").is_some() {
        return Err("unrecognized turn state".into());
    }
    Ok(terminal)
}
/// Evidence from a process entitled to say how the turn ended.
fn commit_evidence(store: &Store, reference: &ActionRef, turn: &Value) -> Result<()> {
    commit_observed(store, reference, turn, Trust::Terminal)
}
/// Commit what one observation of the exact turn establishes. Acceptance
/// follows from the turn existing. A terminal result is retained only at
/// `Trust::Terminal`; otherwise a terminal-looking state is left for the
/// host's recorded evidence to confirm.
fn commit_observed(store: &Store, reference: &ActionRef, turn: &Value, trust: Trust) -> Result<()> {
    let mut locked = store.lock_ref(reference)?;
    let a = locked
        .record
        .actions
        .get_mut(&reference.key)
        .ok_or("rejected action cannot receive turn evidence")?;
    // Once retained, the original terminal result wins over later replay.
    if a.terminal.is_some() {
        return Ok(());
    }
    if !matches!(a.progress, Stage::Sending { .. } | Stage::Accepted { .. }) {
        return Err("turn evidence precedes committed send intent".into());
    }
    let terminal = verify_evidence(a, turn)?;
    let chat = a.progress.chat().unwrap().to_owned();
    a.progress = Stage::Accepted { chat };
    if terminal && trust == Trust::Terminal {
        a.terminal = Some(turn.clone());
    }
    locked.save()
}

async fn reconcile(store: &Store, reference: &ActionRef) -> Result<Value> {
    let a = {
        let locked = store.lock_manifest_ref(reference)?;
        let Some(action) = locked.record.actions.get(&reference.key) else {
            // A detached owner may not have claimed the prepared key yet.
            // Its address remains observable, but observation never claims it.
            return Ok(locked.record.outcome_for(reference));
        };
        action.clone()
    };
    if a.turn_id.is_empty()
        || a.terminal.is_some()
        || !matches!(a.progress, Stage::Sending { .. } | Stage::Accepted { .. })
    {
        return outcome(store, reference);
    }
    let Some(chat) = a.progress.chat().map(str::to_owned) else {
        return outcome(store, reference);
    };
    let mut observed = None;
    if let Ok((mut backend, resolved)) = connect(store, &a, Role::Observer).await {
        // Saved-history reads establish identity and retained terminality
        // without restoring executable provider state. An enrolled store
        // without that capability remains unresolved; subscription is not
        // a safe fallback for its recovery.
        let accepted_turn = if backend.looks_up_accepted_turns() {
            evidence::lookup(store, reference, &a, &chat, &mut backend, &resolved).await
        } else if resolved.generation.is_some() {
            Some("unsupported")
        } else {
            match backend.observe(&a, &chat).await {
                Ok(Some(turn)) => {
                    let trust = backend.trust();
                    // Bad/absent/newly unreachable evidence cannot regress acceptance.
                    if commit_observed(store, reference, &turn, trust).is_err()
                        && !matches!(a.progress, Stage::Accepted { .. })
                    {
                        return Ok(uncertain(reference));
                    }
                    if trust == Trust::Identity && terminal_state(&turn) {
                        // This observer did not watch the turn run. Its terminal
                        // state needs the host's recorded evidence.
                        evidence::lookup(store, reference, &a, &chat, &mut backend, &resolved).await
                    } else {
                        Some("direct")
                    }
                }
                // The exact ID is absent from this view of the chat. Only the
                // host's own accepted-turn mapping may say which saved turn it is.
                Ok(None) => {
                    evidence::lookup(store, reference, &a, &chat, &mut backend, &resolved).await
                }
                Err(_) => None,
            }
        };
        // Report provenance only where it adds something: an enrolled store's
        // generation, or an answer from the saved accepted-turn lookup.
        // A legacy store on a host without the lookup reports exactly as before.
        if resolved.generation.is_some()
            || accepted_turn.is_some_and(|kind| !matches!(kind, "direct" | "unsupported"))
        {
            observed = Some(json!({
                "binding": match resolved.generation {
                    Some(generation) => json!({"shared":true,"generation":generation}),
                    None => json!({"shared":false}),
                },
                "acceptedTurn": accepted_turn,
            }));
        }
    }
    let mut outcome = outcome(store, reference)?;
    if let Some(observed) = observed {
        outcome["observed"] = observed;
    }
    Ok(outcome)
}
fn result(store: &Store, reference: &ActionRef) -> Result<Value> {
    let locked = store.lock_manifest_ref(reference)?;
    let Some(a) = locked.record.actions.get(&reference.key) else {
        let reason = if locked.record.rejections.contains_key(&reference.key) {
            "Rejected action has no assignment."
        } else {
            "No assignment has been recorded at this action address."
        };
        return Ok(
            json!({"status":"unknown","reason":reason,"completion":completion::describe(None)}),
        );
    };
    // Saved identity evidence is validated against this exact action on
    // every use. Evidence that fails validation is simply not shown.
    let mapping = evidence::load(store, reference, a).ok().flatten();
    // One retained terminal turn serves every reader. It always carries the
    // accepted ID: observed directly, or recorded by the host when the turn
    // ended. A replayed turn is never stored here.
    let Some(turn) = &a.terminal else {
        let Some(mapping) = mapping else {
            return Ok(
                json!({"status":"unknown","reason":"No retained terminal result.","completion":completion::describe(None)}),
            );
        };
        // The turn is identified in saved history, but the host recorded no
        // terminal evidence for it. Its replay is shown as an observation,
        // with whatever partial output it holds; it is not a result.
        return Ok(json!({
            "status":"unknown",
            "completion":completion::describe(None),
            "reason":"The accepted turn is identified in saved history, but the host recorded no terminal evidence for it.",
            "savedReplay":mapping.replay(),
        }));
    };
    verify_evidence(a, turn)?;
    let mut value = json!({"status":"terminal","assignment":reference,"session":a.session,"chat":a.progress.chat(),"turnId":a.turn_id,"turn":turn,"localSettlement":settlement::local_settlement(turn),"completion":completion::describe(Some(turn))});
    // Say so when this result is the host's recorded terminal turn, and how
    // the saved replay of that turn currently reads.
    if let Some(evidence) = mapping.and_then(|mapping| mapping.recorded(turn)) {
        value["evidence"] = evidence;
    }
    Ok(value)
}

#[cfg(test)]
#[path = "shared_tests.rs"]
mod shared_tests;
#[cfg(test)]
mod tests;
