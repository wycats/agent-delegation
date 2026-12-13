//! Local, resumable observation. One process owns a subscription while waiting;
//! its durable outbox is acknowledged only by the next caller's cursor. A timer
//! samples local evidence, but never returns a periodic timeout to the model.
use super::*;
use std::{collections::BTreeMap, fs, io::Read};
use tokio::time::{Duration, sleep};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Wait {
    action: ActionRef,
    #[serde(default = "subscription")]
    subscription: String,
    #[serde(default)]
    after_cursor: Option<String>,
    #[serde(default)]
    signals: Vec<Signal>,
    /// An explicit review deadline, not a recurring polling timeout.
    checkpoint_at: Option<String>,
}
fn subscription() -> String {
    "review".into()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Signal {
    name: String,
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    kind: String,
    key: String,
    data: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Outbox {
    version: u32,
    scope: String,
    sequence: u64,
    acknowledged: u64,
    observed: BTreeMap<String, Notification>,
    pending: Vec<Notification>,
    #[serde(default)]
    fired_checkpoints: BTreeSet<String>,
}
impl Outbox {
    fn new(scope: String) -> Self {
        Self {
            version: 1,
            scope,
            sequence: 0,
            acknowledged: 0,
            observed: BTreeMap::new(),
            pending: Vec::new(),
            fired_checkpoints: BTreeSet::new(),
        }
    }
    fn cursor(&self) -> String {
        format!("{}:{}", self.scope, self.sequence)
    }
    fn acknowledge(&mut self, cursor: Option<&str>) -> Result<bool> {
        let Some(cursor) = cursor else {
            return Ok(false);
        };
        let Some((scope, sequence)) = cursor.split_once(':') else {
            return Err("invalid wait cursor".into());
        };
        let sequence: u64 = sequence.parse().map_err(|_| "invalid wait cursor")?;
        if scope != self.scope || sequence > self.sequence || sequence < self.acknowledged {
            return Err("wait cursor does not match this subscription".into());
        }
        if sequence == self.acknowledged {
            return Ok(false);
        }
        if sequence != self.sequence {
            return Err("wait cursor was not delivered".into());
        }
        self.acknowledged = sequence;
        self.pending.clear();
        Ok(true)
    }
    fn observe(&mut self, current: BTreeMap<String, Notification>) -> Result<bool> {
        if self.observed == current {
            return Ok(false);
        }
        for (key, notification) in &current {
            if self.observed.get(key) != Some(notification) {
                self.pending.push(notification.clone());
            }
        }
        self.observed = current;
        if !self.pending.is_empty() {
            self.sequence = self
                .sequence
                .checked_add(1)
                .ok_or("wait cursor exhausted")?;
        }
        Ok(true)
    }
    fn delivery(&self, action: &ActionRef, snapshot: &Option<Value>) -> Option<Value> {
        (!self.pending.is_empty()).then(|| {
            json!({
                "version":1, "action":action, "cursor":self.cursor(),
                "notifications":self.pending, "snapshot":snapshot,
            })
        })
    }
}

fn notice(map: &mut BTreeMap<String, Notification>, kind: &str, key: &str, data: Value) {
    map.insert(
        key.into(),
        Notification {
            kind: kind.into(),
            key: key.into(),
            data,
        },
    );
}

/// Project only actionable evidence. Progress timestamps, text deltas, resource
/// reads and successful transport heartbeats deliberately have no notification.
fn actionable(status: &Result<Value>) -> BTreeMap<String, Notification> {
    let mut events = BTreeMap::new();
    let s = match status {
        Ok(s) => s,
        Err(error) => {
            notice(
                &mut events,
                "observation-unavailable",
                "observation",
                json!({"reason":error}),
            );
            return events;
        }
    };
    let observation = &s["observation"];
    let submission = &s["submission"];
    if observation["state"] == "terminal" {
        notice(
            &mut events,
            "terminal",
            "terminal",
            json!({
                "turnId":observation["turnId"], "state":observation["terminalState"],
                "localSettlement":observation["localSettlement"],
                "completion":observation["completion"],
            }),
        );
        return events;
    }
    if submission["status"] != "accepted" {
        notice(&mut events, "submission", "submission", submission.clone());
        // During uncertain dispatch, an owner can disappear before acceptance.
        // Its loss is actionable even when the submission itself stays unchanged.
        if s["owner"]["state"] == "needs-recovery" || !s["owner"]["setupFailure"].is_null() {
            notice(
                &mut events,
                "owner-unavailable",
                "owner",
                json!({
                    "state":s["owner"]["state"], "setupFailure":s["owner"]["setupFailure"],
                }),
            );
        }
        return events;
    }
    if observation["inputNeeded"] == true
        || observation["pendingApprovals"].as_u64().unwrap_or(0) > 0
    {
        notice(
            &mut events,
            "attention",
            "attention",
            json!({
                "inputNeeded":observation["inputNeeded"],
                "pendingApprovals":observation["pendingApprovals"],
                "attentionDigest":observation["attentionDigest"],
            }),
        );
    }
    let owner = &s["owner"];
    if owner["state"] != "running"
        || owner["transportConnected"] != true
        || owner["skills"] == "unavailable"
        || !owner["setupFailure"].is_null()
    {
        notice(
            &mut events,
            "owner-unavailable",
            "owner",
            json!({
                "state":owner["state"], "transportConnected":owner["transportConnected"],
                "skills":owner["skills"], "setupFailure":owner["setupFailure"],
            }),
        );
    }
    if observation["state"] == "unknown" {
        notice(
            &mut events,
            "observation-unavailable",
            "observation",
            json!({"reason":"exact-turn-unobserved"}),
        );
    }
    events
}

fn signal_value(signal: &Signal) -> Option<Value> {
    let failed = |state: &str| Some(json!({"name":signal.name,"state":state}));
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A configured FIFO must not trap the observer before it can check kind.
        options.custom_flags(libc::O_NONBLOCK);
    }
    match fs::metadata(&signal.path) {
        Ok(metadata) if !metadata.is_file() => return failed("not-regular"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return failed("unreadable"),
        _ => (),
    }
    let file = match options.open(&signal.path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return failed("unreadable"),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return failed("not-regular");
    }
    let mut bytes = Vec::new();
    if file.take(1_048_577).read_to_end(&mut bytes).is_err() {
        return failed("unreadable");
    }
    if bytes.len() > 1_048_576 {
        return failed("too-large");
    }
    Some(json!({"name":signal.name,"state":"present","sha256":hash(&bytes)}))
}

/// The local journal's retained result remains authoritative even when the
/// optional owner-health file is damaged. Health cannot hide completion.
fn sample(store: &Store, action: &ActionRef) -> (BTreeMap<String, Notification>, Option<Value>) {
    let status = runtime::status(store, action);
    if status.is_ok() {
        return (actionable(&status), status.ok());
    }
    if let Ok(result) = super::result(store, action)
        && result["status"] == "terminal"
    {
        let mut events = BTreeMap::new();
        notice(
            &mut events,
            "terminal",
            "terminal",
            json!({
                "turnId":result["turnId"], "state":result["turn"]["state"],
                "localSettlement":result["localSettlement"],
                "completion":result["completion"],
            }),
        );
        return (events, None);
    }
    (actionable(&status), None)
}

pub(super) async fn run(store: &Store, request: Wait) -> Result<Value> {
    let parent_bound = std::env::var_os("AGENT_DELEGATION_WAIT_PARENT").as_deref()
        == Some(std::ffi::OsStr::new("1"));
    if parent_bound {
        // The Glade caller owns this pipe. A hard caller exit must release our
        // observer lease too. This thread never targets the assignment owner;
        // ordinary process completion does not wait for detached Rust threads.
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            std::process::exit(1);
        });
    }
    // Validate the reference before forming any sidecar path. No dispatch,
    // service lease, remote read, enrollment or journal mutation is acquired.
    drop(store.lock_manifest_ref(&request.action)?);
    if request.subscription.is_empty()
        || request.subscription.len() > 128
        || request.signals.len() > 32
    {
        return Err("invalid wait subscription".into());
    }
    let mut names = BTreeSet::new();
    for signal in &request.signals {
        if signal.name.is_empty() || !names.insert(&signal.name) || !signal.path.is_absolute() {
            return Err("wait signals need unique names and absolute paths".into());
        }
    }
    let checkpoint = request
        .checkpoint_at
        .as_ref()
        .map(|at| chrono::DateTime::parse_from_rfc3339(at).map_err(|_| "invalid wait checkpoint"))
        .transpose()?;
    let scope = hash(
        &serde_json::to_vec(&json!({
            "store":fs::canonicalize(store.root()).map_err(|_| "cannot resolve action store")?,
            "action":request.action, "subscription":request.subscription,
            "signals":request.signals,
        }))
        .unwrap(),
    );
    let stem = format!(
        "wait-{}",
        hash(&serde_json::to_vec(&(&request.action.key, &request.subscription)).unwrap())
    );
    let directory = store.root().join(&request.action.operation);
    let lock = store::open_lock(&directory.join(format!("{stem}.lock")))?;
    // A recovered Glade caller may arrive before its old observer gets CPU to
    // notice pipe EOF. Absorb that bounded race here without model retries.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock)
                if parent_bound && tokio::time::Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(25)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("this wait subscription already has an observer".into());
            }
            Err(_) => return Err("cannot acquire wait subscription".into()),
        }
    }
    let state_path = directory.join(format!("{stem}.json"));
    let mut outbox = match File::open(&state_path) {
        Ok(file) => {
            let saved: Outbox =
                serde_json::from_reader(file).map_err(|_| "invalid wait checkpoint file")?;
            if saved.version != 1 || saved.scope != scope || saved.acknowledged > saved.sequence {
                return Err("wait subscription changed; use a new subscription name".into());
            }
            saved
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outbox::new(scope),
        Err(_) => return Err("wait checkpoint is unavailable".into()),
    };
    if outbox.acknowledge(request.after_cursor.as_deref())? {
        store::save(&state_path, &outbox)?;
    }
    // An interrupted delivery remains available before any new sampling.
    if let Some(delivery) = outbox.delivery(
        &request.action,
        &runtime::status(store, &request.action).ok(),
    ) {
        return Ok(delivery);
    }
    loop {
        let (mut events, snapshot) = sample(store, &request.action);
        for signal in &request.signals {
            if let Some(value) = signal_value(signal) {
                notice(
                    &mut events,
                    "signal",
                    &format!("signal:{}", signal.name),
                    value,
                );
            }
        }
        if let Some(at) = checkpoint.filter(|at| chrono::Utc::now() >= *at) {
            let identity = at.with_timezone(&chrono::Utc).to_rfc3339();
            if outbox.fired_checkpoints.insert(identity.clone()) {
                notice(
                    &mut events,
                    "checkpoint",
                    "checkpoint",
                    json!({"at":identity}),
                );
            }
        }
        if outbox.observe(events)? {
            store::save(&state_path, &outbox)?;
        }
        if let Some(delivery) = outbox.delivery(&request.action, &snapshot) {
            return Ok(delivery);
        }
        sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests;
