//! Migration pauses new claims; it never rewrites a captured action route.
use super::*;

pub(crate) struct MigrationGuard {
    _locks: Vec<crate::lease::FileLease>,
    pub inventory: Value,
    pub blockers: Vec<Value>,
    /// The same population as `inventory`, with each recorded action available
    /// to coordinator operations that need its route, chat or stage.
    pub(super) members: Vec<Member>,
}
/// One declared action address in a guarded store.
pub(super) struct Member {
    pub store: PathBuf,
    pub reference: ActionRef,
    /// Absent while the address is unclaimed or holds a route rejection.
    pub action: Option<ActionRecord>,
    pub owner_running: bool,
    /// A retained result, or a refusal that permanently closed the address.
    pub terminal: bool,
    /// Unresolved, but excluded by its exact reviewed record.
    pub retained: bool,
}

/// Retained actions name their store by its registered, canonical path.
pub(super) fn canonical_retained(retained: &mut [Value]) -> Result<()> {
    for entry in retained {
        let root = std::fs::canonicalize(
            entry["store"]
                .as_str()
                .ok_or("retained action needs a store")?,
        )
        .map_err(|_| "retained action store unavailable")?;
        entry["store"] = json!(root);
    }
    Ok(())
}

/// Digest of every journal file in these stores. Callers hold the guard, so a
/// difference between two reads means a journal was rewritten underneath it.
pub(super) fn record_digests(
    roots: &[PathBuf],
) -> Result<std::collections::BTreeMap<PathBuf, String>> {
    let mut digests = std::collections::BTreeMap::new();
    for root in roots {
        for entry in std::fs::read_dir(root).map_err(|_| "cannot inspect action store")? {
            let path = entry.map_err(|_| "cannot inspect action store")?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let record = path.join("record.json");
            let bytes = std::fs::read(&record).map_err(|_| "action journal unavailable")?;
            digests.insert(record, hash(&bytes));
        }
    }
    Ok(digests)
}

pub(crate) fn migration_guard(roots: &[PathBuf], retained: &[Value]) -> Result<MigrationGuard> {
    let mut locks = Vec::new();
    let mut inventory = Vec::new();
    let mut blockers = Vec::new();
    let mut members = Vec::new();
    let mut acknowledged = BTreeSet::new();
    for root in roots {
        for name in [".migration.lock", ".prepare.lock"] {
            let lock = store::open_lock(&root.join(name))?;
            lock.try_lock()
                .map_err(|_| "action store has an active admission or migration")?;
            locks.push(crate::lease::FileLease::acquired(lock));
        }
        let mut operations = std::fs::read_dir(root)
            .map_err(|_| "cannot inspect action store")?
            .map(|entry| {
                entry
                    .map(|e| e.path())
                    .map_err(|_| "cannot inspect action store")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        operations.sort();
        for directory in operations {
            if directory
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let metadata = directory
                .symlink_metadata()
                .map_err(|_| "cannot inspect action journal")?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err("unexpected action-store entry".into());
            }
            let operation = directory
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("invalid operation path")?;
            let journal_lock = store::open_lock(&directory.join(".lock"))?;
            journal_lock
                .try_lock()
                .map_err(|_| "action journal is changing")?;
            locks.push(crate::lease::FileLease::acquired(journal_lock));
            let bytes = std::fs::read(directory.join("record.json"))
                .map_err(|_| "action journal unavailable")?;
            let record: Record =
                serde_json::from_slice(&bytes).map_err(|_| "invalid action journal")?;
            record.validate(&record.original)?;
            if record.original.id()? != operation {
                return Err("action journal address differs".into());
            }
            let record_hash = hash(&bytes);
            let mut actions = Vec::new();
            for key in &record.keys {
                let reference = ActionRef::new(operation.to_owned(), key.clone());
                let owner_path = Store::new(root).owner_path(&reference, "lock");
                let owner_lock = store::open_lock(&owner_path)?;
                let owner_running = owner_lock.try_lock_shared().is_err();
                if !owner_running {
                    locks.push(crate::lease::FileLease::acquired(owner_lock));
                }
                let Some(action) = record.actions.get(key) else {
                    if owner_running {
                        blockers.push(json!({"store":root,"recordSha256":record_hash,"reason":"pending-owner-running","action":reference}));
                    }
                    actions.push(json!({"action":reference,"submission":record.outcome(key)["status"],"terminal":record.rejections.contains_key(key),"ownerRunning":owner_running,"retainedHistorical":false}));
                    members.push(Member {
                        store: root.clone(),
                        reference,
                        action: None,
                        owner_running,
                        terminal: record.rejections.contains_key(key),
                        retained: false,
                    });
                    continue;
                };
                let terminal = action.terminal.is_some()
                    || matches!(
                        action.progress,
                        Stage::Closed { .. } | Stage::Rejected { .. }
                    );
                let exclusion = retained.iter().enumerate().find(|(_, r)| {
                    r["store"] == json!(root) && r["operation"] == operation && r["key"] == *key
                });
                if let Some((index, exclusion)) = exclusion {
                    if exclusion["recordSha256"] != record_hash
                        || exclusion["reason"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                        || terminal
                    {
                        return Err(
                            "retained historical action differs from its reviewed record".into(),
                        );
                    }
                    acknowledged.insert(index);
                }
                let retained_historical = exclusion.is_some() && !owner_running;
                let summary = json!({"action":reference,"submission":record.outcome(key)["status"],"terminal":terminal,"ownerRunning":owner_running,"retainedHistorical":retained_historical});
                if owner_running || (!terminal && !retained_historical) {
                    blockers.push(json!({"store":root,"recordSha256":record_hash,"reason":if owner_running {"owner-running"}else{"unresolved-action-needs-review"},"action":reference}));
                }
                actions.push(summary);
                members.push(Member {
                    store: root.clone(),
                    reference,
                    action: Some(action.clone()),
                    owner_running,
                    terminal,
                    retained: retained_historical,
                });
            }
            inventory.push(json!({"store":root,"operation":operation,"recordSha256":record_hash,"actions":actions}));
        }
    }
    if acknowledged.len() != retained.len() {
        return Err("retained historical action is missing or duplicated".into());
    }
    Ok(MigrationGuard {
        _locks: locks,
        inventory: json!(inventory),
        blockers,
        members,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn later_guard_failure_releases_the_earlier_store_gate() {
        let (_temp, store, _req) = crate::action::tests::setup();
        let preparation = store::open_lock(&store.root().join(".prepare.lock")).unwrap();
        preparation.try_lock().unwrap();
        assert!(migration_guard(&[store.root().into()], &[]).is_err());
        let admission = store::open_lock(&store.root().join(".migration.lock")).unwrap();
        admission
            .try_lock()
            .expect("failed later acquisition must release earlier admission gate");
        admission.unlock().unwrap();
        preparation.unlock().unwrap();
        assert!(
            migration_guard(&[store.root().into()], &[])
                .unwrap()
                .blockers
                .is_empty()
        );
    }
    #[test]
    fn drain_includes_prepared_owners_and_holds_admission_until_release() {
        let (_temp, store, req) = crate::action::tests::setup();
        let reference = ActionRef::new(req.original.id().unwrap(), "neon".into());
        let owner = store::open_lock(&store.owner_path(&reference, "lock")).unwrap();
        owner.try_lock().unwrap();
        let guard = migration_guard(&[store.root().into()], &[]).unwrap();
        assert_eq!(guard.blockers[0]["reason"], "pending-owner-running");
        assert!(claim_with_runtime(&store, &req, true).is_err());
        drop(guard);
        drop(owner);
        let guard = migration_guard(&[store.root().into()], &[]).unwrap();
        assert!(guard.blockers.is_empty());
        drop(guard);
        assert!(claim_with_runtime(&store, &req, true).unwrap().1.is_some());
    }
    #[test]
    fn retained_uncertainty_is_exact_and_never_excludes_a_live_owner() {
        let (_temp, store, req) = crate::action::tests::setup();
        let (_, claimed) = claim_with_runtime(&store, &req, true).unwrap();
        let (owner, action) = claimed.unwrap();
        let record = store
            .root()
            .join(&owner.reference.operation)
            .join("record.json");
        let bytes = std::fs::read(&record).unwrap();
        assert!(
            !migration_guard(&[store.root().into()], &[])
                .unwrap()
                .blockers
                .is_empty()
        );
        let retained = json!({"store":store.root(),"operation":owner.reference.operation,"key":owner.reference.key,"recordSha256":hash(&bytes),"reason":"Reviewed historical uncertainty"});
        let guard = migration_guard(&[store.root().into()], &[retained.clone()]).unwrap();
        assert!(guard.blockers.is_empty());
        assert_eq!(guard.inventory[0]["actions"][0]["retainedHistorical"], true);
        drop(guard);
        let lock = store::open_lock(&store.owner_path(&owner.reference, "lock")).unwrap();
        lock.try_lock().unwrap();
        let guard = migration_guard(&[store.root().into()], &[retained.clone()]).unwrap();
        assert_eq!(guard.blockers[0]["reason"], "owner-running");
        drop(guard);
        drop(lock);
        let mut wrong = retained;
        wrong["recordSha256"] = json!("changed");
        assert!(migration_guard(&[store.root().into()], &[wrong]).is_err());
        assert_eq!(std::fs::read(record).unwrap(), bytes);
        assert_eq!(
            store.lock(&req.original).unwrap().record.actions[&req.key].route,
            action.route
        );
    }
}
