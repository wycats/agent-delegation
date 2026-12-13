//! A process-local lock scope, with no intentional transfer to child processes.
use std::fs::File;

pub(crate) struct FileLease(File);

impl FileLease {
    /// Call only after this independently opened file acquired its lock.
    pub(crate) fn acquired(file: File) -> Self {
        Self(file)
    }
}

impl Drop for FileLease {
    fn drop(&mut self) {
        // Closing our descriptor alone is insufficient while a concurrently
        // forked child still holds the same open description before exec.
        // Explicit release ends this scope even if that descriptor survives.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn independent_shared_owners_release_only_their_own_lease() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("gate");
        let first = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        first.try_lock_shared().unwrap();
        let second = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        second.try_lock_shared().unwrap();
        let first = FileLease::acquired(first);
        let second = FileLease::acquired(second);
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(contender.try_lock().is_err());
        drop(first);
        assert!(contender.try_lock().is_err());
        drop(second);
        contender.try_lock().unwrap();
    }

    #[test]
    fn release_does_not_wait_for_an_inherited_open_description() {
        for shared in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let path = temp.path().join("gate");
            let file = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            if shared {
                file.try_lock_shared().unwrap();
            } else {
                file.try_lock().unwrap();
            }
            let inherited = file.try_clone().unwrap();
            let lease = FileLease::acquired(file);
            let contender = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            assert!(contender.try_lock().is_err());
            drop(lease);
            contender
                .try_lock()
                .expect("scope release must not depend on inherited descriptor closing");
            drop(inherited);
            contender.unlock().unwrap();
        }
    }

    #[test]
    fn an_error_releases_prior_acquisitions_without_unlocking_a_failed_acquisition() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("gate");
        let acquired = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        acquired.try_lock().unwrap();
        let inherited = acquired.try_clone().unwrap();
        let error = || -> std::io::Result<()> {
            let _scope = FileLease::acquired(acquired);
            let failed = OpenOptions::new().read(true).write(true).open(&path)?;
            assert!(failed.try_lock().is_err());
            // Failed acquisitions are never wrapped, and cannot release the
            // owner's lock when their descriptor closes.
            drop(failed);
            let contender = OpenOptions::new().read(true).write(true).open(&path)?;
            assert!(contender.try_lock().is_err());
            Err(std::io::Error::other("later validation refused"))
        };
        assert!(error().is_err());
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        contender.try_lock().unwrap();
        drop(inherited);
    }
}
