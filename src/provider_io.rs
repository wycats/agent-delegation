//! Shared OS, filesystem, and subprocess primitives for native provider runners
//! (`claude`, `google`, `codex`). Keeping liveness checks, atomic/exclusive
//! receipt writes, and parent-enforced subprocess deadlines in one place ensures
//! every backend enforces the same cross-platform invariants.

use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::{Child, ExitStatus},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Write `bytes` atomically via a same-directory unique temp file + rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp"),
        std::process::id(),
        Uuid::new_v4()
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

/// Create `path` exclusively (`O_CREAT | O_EXCL`) with mode `0600` on Unix.
pub fn create_exclusive(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    write_atomic(path, format!("{text}\n").as_bytes())
}

pub fn create_json_exclusive(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    create_exclusive(path, format!("{text}\n").as_bytes())
}

pub fn read_json_opt(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// Poll `child` until exit or `limit` elapses. On expiry, kills and reaps the
/// child before returning an error so stuck provider CLIs never strand locks.
pub fn wait_with_timeout(child: &mut Child, limit: Duration) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("process timed out after {}s", limit.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("failed waiting for process: {e}")),
        }
    }
}

/// Cross-platform fail-closed process liveness check.
/// Returns `true` if the PID is alive or if liveness cannot be established.
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};
        let Ok(out) = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .output()
        else {
            return true;
        };
        if !out.status.success() {
            return true;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.contains(&format!("\"{pid}\""))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn atomic_and_exclusive_json_writes_enforce_invariants() {
        let dir = tempdir().unwrap();
        let exclusive = dir.path().join("once.json");
        create_json_exclusive(&exclusive, &json!({"v": 1})).unwrap();
        assert!(create_json_exclusive(&exclusive, &json!({"v": 2})).is_err());
        assert_eq!(read_json_opt(&exclusive).unwrap()["v"], 1);

        let atomic = dir.path().join("state.json");
        write_json_atomic(&atomic, &json!({"step": 1})).unwrap();
        write_json_atomic(&atomic, &json!({"step": 2})).unwrap();
        assert_eq!(read_json_opt(&atomic).unwrap()["step"], 2);
    }

    #[test]
    fn current_process_is_alive_and_pid_zero_is_not() {
        assert!(!process_alive(0));
        assert!(process_alive(std::process::id()));
    }
}
