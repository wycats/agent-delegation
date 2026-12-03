use super::types::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) struct Store {
    root: PathBuf,
    #[cfg(test)]
    pub failure: Failure,
}
pub(super) struct Locked {
    _lock: File,
    path: PathBuf,
    pub record: Record,
    #[cfg(test)]
    failure: Failure,
}
impl Store {
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn migration_claim_guard(&self) -> Result<crate::lease::FileLease> {
        let lock = open_lock(&self.root.join(".migration.lock"))?;
        lock.try_lock_shared()
            .map_err(|_| "action admission is paused by migration")?;
        Ok(crate::lease::FileLease::acquired(lock))
    }
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            #[cfg(test)]
            failure: Failure::default(),
        }
    }
    pub fn prepare(
        &self,
        original: &Original,
        keys: std::collections::BTreeSet<String>,
    ) -> Result<Record> {
        original.input_digest()?;
        if keys.is_empty() || keys.iter().any(String::is_empty) {
            return Err("expected keys must be nonempty".into());
        }
        fs::create_dir_all(&self.root).map_err(|_| "cannot create action store")?;
        let path = self.root.join(original.id()?);
        // A shared root lock serializes initial publication. It releases on crash;
        // existence of an incomplete operation directory then fails closed.
        let lock = open_lock(&self.root.join(".prepare.lock"))?;
        lock.lock().map_err(|_| "cannot lock action store")?;
        match fs::create_dir(&path) {
            Ok(()) => {
                let record = Record {
                    version: 1,
                    original: original.clone(),
                    input_digest: original.input_digest()?,
                    keys,
                    actions: Default::default(),
                    rejections: Default::default(),
                };
                #[cfg(test)]
                let after = self.failure.before()?;
                save(&path.join("record.json"), &record)?;
                #[cfg(test)]
                Failure::after(after)?;
                sync_dir(&self.root)?;
                Ok(record)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let locked = self.lock(original)?;
                if locked.record.keys != keys {
                    return Err("expected action keys differ from manifest".into());
                }
                Ok(locked.record.clone())
            }
            Err(_) => Err("cannot create operation journal".into()),
        }
    }
    pub fn lock(&self, original: &Original) -> Result<Locked> {
        let locked = self.lock_operation(&original.id()?)?;
        locked.record.validate(original)?;
        Ok(locked)
    }
    pub fn lock_ref(&self, reference: &ActionRef) -> Result<Locked> {
        let locked = self.lock_manifest_ref(reference)?;
        if !locked.record.actions.contains_key(&reference.key)
            && !locked.record.rejections.contains_key(&reference.key)
        {
            return Err("action reference is not recorded".into());
        }
        Ok(locked)
    }
    pub fn lock_manifest_ref(&self, reference: &ActionRef) -> Result<Locked> {
        reference.validate()?;
        let locked = self.lock_operation(&reference.operation)?;
        if !locked.record.keys.contains(&reference.key) {
            return Err("action reference is not recorded".into());
        }
        if (locked.record.actions.contains_key(&reference.key)
            || locked.record.rejections.contains_key(&reference.key))
            && locked.record.reference(&reference.key) != *reference
        {
            return Err("action reference kind differs from journal".into());
        }
        Ok(locked)
    }
    pub fn owner_path(&self, reference: &ActionRef, suffix: &str) -> PathBuf {
        self.root.join(&reference.operation).join(format!(
            "owner-{}.{}",
            hash(reference.key.as_bytes()),
            suffix
        ))
    }
    /// Where separately versioned evidence about one action is kept. It sits
    /// beside the journal and is never part of it.
    pub fn evidence_path(&self, reference: &ActionRef) -> PathBuf {
        self.root
            .join(&reference.operation)
            .join(format!("evidence-{}.json", hash(reference.key.as_bytes())))
    }
    /// Every declared action address in this store. Each journal is read under
    /// its ordinary lock; nothing is claimed or changed.
    pub fn references(&self) -> Result<Vec<ActionRef>> {
        let mut references = Vec::new();
        for operation in self.operation_ids()? {
            let locked = self.lock_operation(&operation)?;
            references.extend(
                locked
                    .record
                    .keys
                    .iter()
                    .map(|key| locked.record.reference(key)),
            );
        }
        Ok(references)
    }
    /// Immutable operation addresses, without guessing the kind of unclaimed
    /// action keys. A caller scanning changing records must inspect each
    /// action's current kind and contents together under its journal lock.
    pub fn operation_ids(&self) -> Result<Vec<String>> {
        let mut operations = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|_| "cannot inspect action store")? {
            let name = entry
                .map_err(|_| "cannot inspect action store")?
                .file_name();
            match name.to_str() {
                Some(name) if name.starts_with('.') => {}
                Some(name) => operations.push(name.to_owned()),
                None => return Err("unexpected action-store entry".into()),
            }
        }
        operations.sort();
        Ok(operations)
    }
    pub fn lock_operation(&self, operation: &str) -> Result<Locked> {
        if operation.len() != 64
            || !operation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid operation address".into());
        }
        let directory = self.root.join(operation);
        if !directory.is_dir() {
            return Err("operation journal unavailable".into());
        }
        let lock = open_lock(&directory.join(".lock"))?;
        lock.lock().map_err(|_| "cannot lock operation journal")?;
        let path = directory.join("record.json");
        let record: Record = serde_json::from_reader(
            File::open(&path).map_err(|_| "operation journal unavailable")?,
        )
        .map_err(|_| "invalid operation journal")?;
        record.validate(&record.original)?;
        if record.original.id()? != operation {
            return Err("journal operation address differs".into());
        }
        Ok(Locked {
            _lock: lock,
            path,
            record,
            #[cfg(test)]
            failure: self.failure.clone(),
        })
    }
}
impl Locked {
    pub fn save(&self) -> Result<()> {
        #[cfg(test)]
        let after = self.failure.before()?;
        save(&self.path, &self.record)?;
        #[cfg(test)]
        Failure::after(after)?;
        Ok(())
    }
}

// Injectable checkpoint failures exist only in unit tests, never via runtime
// options or environment variables. `after` covers uncertain publication.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct Failure(std::sync::Arc<std::sync::Mutex<Option<(usize, bool)>>>);
#[cfg(test)]
impl Failure {
    pub fn at(&self, nth: usize, after: bool) {
        *self.0.lock().unwrap() = Some((nth, after));
    }
    fn before(&self) -> Result<bool> {
        let mut fault = self.0.lock().unwrap();
        let Some((count, after)) = fault.as_mut() else {
            return Ok(false);
        };
        *count -= 1;
        if *count != 0 {
            return Ok(false);
        };
        let after = *after;
        *fault = None;
        if after {
            Ok(true)
        } else {
            Err("injected checkpoint failure".into())
        }
    }
    fn after(fail: bool) -> Result<()> {
        if fail {
            Err("injected uncertain publication".into())
        } else {
            Ok(())
        }
    }
}
pub(super) fn open_lock(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|_| "cannot open journal lock".into())
}
pub(super) fn save(path: &Path, record: &impl serde::Serialize) -> Result<()> {
    let parent = path.parent().ok_or("invalid journal path")?;
    let mut file =
        NamedTempFile::new_in(parent).map_err(|_| "cannot prepare journal checkpoint")?;
    serde_json::to_writer(&mut file, record).map_err(|_| "cannot encode journal checkpoint")?;
    file.write_all(b"\n")
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| "cannot flush journal checkpoint")?;
    file.persist(path)
        .map_err(|_| "cannot publish journal checkpoint")?;
    sync_dir(parent)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|_| "cannot flush journal directory")?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
