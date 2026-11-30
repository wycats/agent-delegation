//! A managed assignment has one native service owner. Launch transfers the
//! request over a private pipe; only the detached child can claim dispatch.
//! Reopening a reference can observe it, never recreate that authority.
use super::*;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, process::Stdio};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Duration, Instant, sleep},
};

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Health {
    pid: u32,
    connected: bool,
    skills: bool,
    observed: bool,
    resource_reads: u64,
    last_resource_read_at: Option<String>,
    pending_approvals: Option<u64>,
    input_needed: Option<bool>,
    updated_at: String,
    detail: Option<String>,
    #[serde(default)]
    setup_failure: Option<backend::SetupDiagnostic>,
}
impl Health {
    fn sample(&mut self, backend: &Ahp) {
        self.resource_reads = backend.resource_reads;
        self.last_resource_read_at = backend.last_resource_read.clone();
        self.pending_approvals = backend.pending_approvals;
        self.input_needed = backend.input_needed;
    }
    fn save(&mut self, store: &Store, reference: &ActionRef) -> Result<()> {
        self.updated_at = chrono::Utc::now().to_rfc3339();
        let path = store.owner_path(reference, "json");
        let parent = path.parent().ok_or("invalid owner status path")?;
        let mut file = NamedTempFile::new_in(parent).map_err(|_| "cannot prepare owner status")?;
        serde_json::to_writer(&mut file, self).map_err(|_| "cannot encode owner status")?;
        file.write_all(b"\n")
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| "cannot flush owner status")?;
        file.persist(path)
            .map_err(|_| "cannot publish owner status")?;
        Ok(())
    }
    fn disconnected(&mut self, detail: &str) {
        self.connected = false;
        self.skills = false;
        self.observed = false;
        self.pending_approvals = None;
        self.input_needed = None;
        self.detail = Some(detail.into());
    }
}

fn expected(req: &Start) -> ExpectedStart {
    ExpectedStart {
        key: req.key.clone(),
        request: Request {
            kind: req.kind.clone(),
            target: req.target.clone(),
            prompt: req.prompt.clone(),
        },
    }
}

fn rejected(store: &Store, owner: &Owner, health: &mut Health) -> Result<Value> {
    let detail = "The host rejected the exact original turn; no retry was sent.";
    let chat = store.lock_ref(&owner.reference)?.record.actions[&owner.reference.key]
        .progress
        .chat()
        .ok_or("rejected turn has no recorded chat")?
        .to_owned();
    owner.advance(
        store,
        Stage::Rejected {
            chat,
            reason: detail.into(),
        },
    )?;
    health.disconnected(detail);
    health.save(store, &owner.reference)?;
    outcome(store, &owner.reference)
}

pub(super) async fn launch(store: &Store, root: &Path, req: Start) -> Result<Value> {
    let reference = ActionRef::new(req.original.id()?, req.key.clone());
    let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
    if recovered[&req.key]["status"] != "not-recorded" {
        return Ok(recovered[&req.key].clone());
    }
    let executable =
        std::env::current_exe().map_err(|_| "cannot locate native owner executable")?;
    let log = store::open_lock(&store.owner_path(&reference, "log"))?;
    let mut command = Command::new(executable);
    command
        .args(["action", "owner"])
        .arg(root)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(false);
    #[cfg(unix)]
    unsafe {
        // Only async-signal-safe work belongs between fork and exec. setsid
        // detaches the owner's lifetime from the invoking terminal/process group.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    command.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    let mut child = command
        .spawn()
        .map_err(|_| "cannot launch native assignment owner")?;
    let mut input = child.stdin.take().ok_or("owner handoff unavailable")?;
    let bytes = serde_json::to_vec(&req).map_err(|_| "cannot encode owner handoff")?;
    // A partial handoff is not valid JSON. The child parses through EOF before
    // it can acquire a claim, including when the launch process disappears.
    input
        .write_all(&bytes)
        .await
        .map_err(|_| "owner handoff interrupted; inspect the original action")?;
    input
        .shutdown()
        .await
        .map_err(|_| "owner handoff interrupted; inspect the original action")?;
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
        let outcome = recovered[&req.key].clone();
        if matches!(
            outcome["status"].as_str(),
            Some("accepted" | "rejected" | "not-dispatched")
        ) {
            return Ok(outcome);
        }
        if child
            .try_wait()
            .map_err(|_| "cannot inspect owner handoff")?
            .is_some()
            || Instant::now() >= deadline
        {
            return Ok(outcome);
        }
        sleep(Duration::from_millis(50)).await;
    }
}

pub(super) async fn own(store: &Store, req: Start) -> Result<Value> {
    let reference = ActionRef::new(req.original.id()?, req.key.clone());
    let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
    if recovered[&req.key]["status"] != "not-recorded" {
        return Ok(recovered[&req.key].clone());
    }
    let lifetime = store::open_lock(&store.owner_path(&reference, "lock"))?;
    match lifetime.try_lock() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => {
            return Ok(
                recover_expected(store, &req.original, Some(&expected(&req)))?[&req.key].clone(),
            );
        }
        Err(_) => return Err("cannot acquire owner lifetime lock".into()),
    }
    // Competing launch children cannot reconstruct a claim after the original
    // owner has exited. Check again while holding the independent lifetime lock.
    let recovered = recover_expected(store, &req.original, Some(&expected(&req)))?;
    if recovered[&req.key]["status"] != "not-recorded" {
        return Ok(recovered[&req.key].clone());
    }
    let mut health = Health {
        pid: std::process::id(),
        ..Default::default()
    };
    health.save(store, &reference)?;
    let (outcome, claimed) = claim_with_runtime(store, &req, true)?;
    let Some((owner, a)) = claimed else {
        return Ok(outcome);
    };
    let mut backend = match Ahp::connect(&a, false).await {
        Ok(backend) => backend,
        Err(_) => {
            owner.advance(
                store,
                Stage::Closed {
                    reason: "The original owner closed before dispatch after preflight failed."
                        .into(),
                },
            )?;
            health.disconnected("Preflight failed before any remote mutation.");
            health.save(store, &reference)?;
            return super::outcome(store, &reference);
        }
    };
    health.connected = true;
    health.save(store, &reference)?;
    let run = async {
        // The original owner can prove it never reached turn dispatch even if
        // session creation happened remotely before an acknowledgement failed.
        // Closing here must never make this address dispatchable again.
        let (creating, permit) = owner.begin(store, Stage::Creating)?;
        let chat = match backend.create(&creating, permit).await {
            Ok(chat) => chat,
            Err(_) => {
                let reason = backend
                    .setup_failure
                    .as_ref()
                    .map(backend::SetupDiagnostic::reason)
                    .unwrap_or_else(|| {
                        "Session setup could not be verified; no prompt was sent.".into()
                    });
                owner.advance(
                    store,
                    Stage::Closed {
                        reason: reason.clone(),
                    },
                )?;
                health.sample(&backend);
                health.setup_failure = backend.setup_failure.clone();
                health.disconnected(&reason);
                health.save(store, &reference)?;
                return super::outcome(store, &reference);
            }
        };
        owner.advance(store, Stage::Located { chat: chat.clone() })?;
        let (sending, permit) = owner.begin(store, Stage::Sending { chat: chat.clone() })?;
        // Once sending begins, a lost acknowledgement is uncertainty. Never
        // invoke start again, even if the transport reports an error.
        let _ = backend.start(&sending, &chat, permit).await;
        loop {
            let a = store.lock_ref(&reference)?.record.actions[&reference.key].clone();
            health.sample(&backend);
            if a.terminal.is_some() {
                health.disconnected("Exact terminal result retained.");
                health.save(store, &reference)?;
                return super::outcome(store, &reference);
            }
            if backend.rejected {
                return rejected(store, &owner, &mut health);
            }
            let Some(chat) = a
                .progress
                .chat()
                .filter(|_| matches!(a.progress, Stage::Sending { .. } | Stage::Accepted { .. }))
                .map(str::to_owned)
            else {
                return Err(
                    "Dispatch could not be established; the original action requires recovery."
                        .into(),
                );
            };
            match backend.observe(&a, &chat).await {
                Ok(turn) => {
                    health.connected = true;
                    health.skills = backend.has_skills();
                    health.observed = turn.is_some();
                    health.detail = None;
                    health.sample(&backend);
                    if let Some(turn) = turn {
                        commit_evidence(store, &reference, &turn)?;
                        if matches!(
                            turn["state"].as_str(),
                            Some("complete" | "error" | "cancelled")
                        ) {
                            continue;
                        }
                    }
                    health.save(store, &reference)?;
                    if backend
                        .serve_until(Instant::now() + Duration::from_millis(250))
                        .await
                        .is_ok()
                    {
                        continue;
                    }
                }
                Err(_) => (),
            }
            health.disconnected("Connection lost; observing the original turn only.");
            health.save(store, &reference)?;
            // Reconnect uses this process's existing client and service. Neither
            // reconnect nor an observer can mint a create/start permit.
            loop {
                // An independent read-only observer may have retained the exact
                // terminal result while this connection was unavailable.
                if store.lock_ref(&reference)?.record.actions[&reference.key]
                    .terminal
                    .is_some()
                {
                    health.disconnected("Exact terminal result retained.");
                    health.save(store, &reference)?;
                    return super::outcome(store, &reference);
                }
                if backend.rejected {
                    return rejected(store, &owner, &mut health);
                }
                match backend.reconnect(&a).await {
                    Ok(()) => break,
                    Err(_) => {
                        health.sample(&backend);
                        health.disconnected("Original host unavailable; no prompt was resent.");
                        health.save(store, &reference)?;
                        sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }
    .await;
    if run.is_err() {
        // Error details are static local descriptions, never raw remote payloads
        // that could contain endpoint tokens or transcript content.
        health.disconnected(
            "Owner stopped before retaining a terminal result; recovery is required.",
        );
        health.save(store, &reference)?;
    }
    drop(lifetime);
    run
}

pub(super) fn status(store: &Store, reference: &ActionRef) -> Result<Value> {
    let record = store.lock_manifest_ref(reference)?.record.clone();
    let a = record.actions.get(&reference.key);
    let path = store.owner_path(reference, "json");
    let health: Option<Health> = match fs::File::open(&path) {
        Ok(file) => Some(serde_json::from_reader(file).map_err(|_| "invalid owner status")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("owner status unavailable".into()),
    };
    let running = if health.is_some() {
        let lifetime = store::open_lock(&store.owner_path(reference, "lock"))?;
        match lifetime.try_lock() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(_) => return Err("cannot inspect owner lifetime".into()),
        }
    } else {
        false
    };
    let terminal = a.and_then(|a| a.terminal.as_ref());
    let closed = a
        .is_some_and(|a| matches!(a.progress, Stage::Closed { .. } | Stage::Rejected { .. }))
        || record.rejections.contains_key(&reference.key);
    let connected = running && health.as_ref().is_some_and(|h| h.connected);
    let skill_required = a.is_some_and(|a| a.route.get("pluginRoot").is_some_and(|p| !p.is_null()));
    let state = if health.is_none() {
        "not-managed"
    } else if terminal.is_some() || closed {
        "stopped"
    } else if running {
        "running"
    } else {
        "needs-recovery"
    };
    let live = health.as_ref().filter(|_| connected && terminal.is_none());
    let stale_detail = "Owner service is no longer running; the recorded assignment is unchanged.";
    Ok(json!({
        "submission":record.outcome(&reference.key),
        "owner":{
            "state":state, "connected":connected && terminal.is_none(),
            "skills":if !skill_required { "not-required" } else if live.is_some_and(|h| h.skills) { "serving" } else { "unavailable" },
            "pid":health.as_ref().map(|h|h.pid), "updatedAt":health.as_ref().map(|h|&h.updated_at),
            "detail":if state == "needs-recovery" { Some(stale_detail) } else { health.as_ref().and_then(|h|h.detail.as_deref()) },
            "resourceReads":health.as_ref().map_or(0,|h|h.resource_reads),
            "lastResourceReadAt":health.as_ref().and_then(|h|h.last_resource_read_at.as_ref()),
            "setupFailure":health.as_ref().and_then(|h|h.setup_failure.as_ref()),
        },
        "observation":{
            "state":if terminal.is_some() { "terminal" } else if live.is_some_and(|h|h.observed) { "active" } else { "unknown" },
            "turnId":a.map(|a|&a.turn_id), "terminalState":terminal.and_then(|t|t["state"].as_str()),
            "pendingApprovals":if terminal.is_some() { Some(0) } else { live.and_then(|h|h.pending_approvals) },
            "inputNeeded":if terminal.is_some() { Some(false) } else { live.and_then(|h|h.input_needed) },
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{setup, terminal};
    use super::*;

    #[tokio::test]
    async fn lifetime_lock_overrides_stale_pid_and_reopening_never_recreates_an_owner() {
        let (root, store, req) = setup();
        let config = req.config.as_ref().unwrap();
        let mut route: Value = serde_json::from_reader(File::open(config).unwrap()).unwrap();
        route["pluginRoot"] = json!(root.path());
        route["pluginRevision"] = json!("revision");
        route["requiredSkills"] = json!(["rule"]);
        fs::write(config, route.to_string()).unwrap();
        let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/managed".into(),
                },
            )
            .unwrap();
        let (a, _) = owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/managed".into(),
                },
            )
            .unwrap();
        let mut active = terminal(&a);
        active.as_object_mut().unwrap().remove("state");
        commit_evidence(&store, &owner.reference, &active).unwrap();
        let lifetime = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        lifetime.lock().unwrap();
        let mut health = Health {
            pid: std::process::id(),
            connected: true,
            skills: true,
            observed: true,
            resource_reads: 2,
            pending_approvals: Some(1),
            input_needed: Some(true),
            ..Default::default()
        };
        health.save(&store, &owner.reference).unwrap();
        let before = fs::read(store.owner_path(&owner.reference, "json")).unwrap();
        let live = status(&store, &owner.reference).unwrap();
        assert_eq!(live["submission"]["status"], "accepted");
        assert_eq!(live["owner"]["state"], "running");
        assert_eq!(live["owner"]["skills"], "serving");
        assert_eq!(live["observation"]["pendingApprovals"], 1);
        drop(lifetime);
        let stopped = status(&store, &owner.reference).unwrap();
        assert_eq!(stopped["submission"]["status"], "accepted");
        assert_eq!(stopped["owner"]["state"], "needs-recovery");
        assert_eq!(stopped["owner"]["connected"], false);
        assert_eq!(stopped["owner"]["skills"], "unavailable");
        assert_eq!(stopped["observation"]["state"], "unknown");
        assert!(stopped["observation"]["pendingApprovals"].is_null());
        assert_eq!(stopped["owner"]["resourceReads"], 2);
        assert_eq!(
            launch(
                &store,
                &root.path().join("store"),
                serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap()
            )
            .await
            .unwrap()["status"],
            "accepted"
        );
        assert_eq!(own(&store, req).await.unwrap()["status"], "accepted");
        assert_eq!(
            fs::read(store.owner_path(&owner.reference, "json")).unwrap(),
            before
        );
        commit_evidence(&store, &owner.reference, &terminal(&a)).unwrap();
        let retained = status(&store, &owner.reference).unwrap();
        assert_eq!(retained["owner"]["state"], "stopped");
        assert_eq!(retained["observation"]["state"], "terminal");
        assert_eq!(
            result(&store, &owner.reference).unwrap()["turn"],
            terminal(&a)
        );
    }

    #[tokio::test]
    async fn exact_host_rejection_is_durable_and_cannot_relaunch() {
        let (_root, store, req) = setup();
        let (owner, _) = claim_with_runtime(&store, &req, true).unwrap().1.unwrap();
        owner.begin(&store, Stage::Creating).unwrap();
        owner
            .advance(
                &store,
                Stage::Located {
                    chat: "ahp-chat:/rejected".into(),
                },
            )
            .unwrap();
        owner
            .begin(
                &store,
                Stage::Sending {
                    chat: "ahp-chat:/rejected".into(),
                },
            )
            .unwrap();
        let mut health = Health {
            pid: std::process::id(),
            ..Default::default()
        };
        let refused = rejected(&store, &owner, &mut health).unwrap();
        assert_eq!(refused["status"], "rejected");
        assert_eq!(refused["code"], "host-rejected");
        assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_none());
        assert_eq!(own(&store, req).await.unwrap(), refused);
        assert_eq!(
            status(&store, &owner.reference).unwrap()["owner"]["state"],
            "stopped"
        );
        assert_eq!(
            store.lock_ref(&owner.reference).unwrap().record.actions[&owner.reference.key]
                .progress
                .chat(),
            Some("ahp-chat:/rejected")
        );
    }
}
