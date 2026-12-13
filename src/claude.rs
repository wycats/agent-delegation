use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const DEFAULT_MODEL: &str = "claude-opus-5-5";
const DEFAULT_TOOLS: &str = "Read,Write";
const DEFAULT_MAX_TURNS: u64 = 40;
const DEFAULT_MAX_BUDGET_USD: f64 = 5.0;
const DEFAULT_TIMEOUT_SECONDS: u64 = 1800;
const DEFAULT_SHUTDOWN_SECONDS: u64 = 20;
const STALE_MS: u128 = 10_000;

const BILLING_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

const DELIVERY_NOTE: &str = "queued = durably enqueued for the live owner; sending/sent = written to the CLI stdin pipe; \
replayed = CLI echoed this UUID; answered = a result event followed the replay. None of these prove the model applied the feedback.";

const HELP: &str = "Usage: agent-delegation claude <command> [options]\n\n\
  run       --run-dir ABS --cwd ABS --task FILE [--expect PATH]... [--resume-from OLD-RUN-DIR]\n\
            [--timeout-seconds N] [--shutdown-seconds N] [--max-turns N] [--max-budget-usd N]\n\
            [--tools CSV] [--allowed-tools CSV] [--background-tasks inherit|disabled] [--model ID] [--lock-dir ABS]\n\
            [--claude-bin PATH] [--claude-prefix-arg ARG]...\n\
  steer     --run-dir ABS --task FILE [--id UUID] [--priority next|later|now]\n\
            [--replace-expect PATH]... [--wait-seconds N]\n\
  status    --run-dir ABS\n\
  wait      --run-dir ABS [--timeout-seconds N]\n\
  review    --run-dir ABS --note TEXT\n\
  reconcile --run-dir ABS --note TEXT [--assume-owner-dead]\n\n\
Exit codes: 0 ok, 1 delegate failed/rejected, 2 usage/refused, 3 wait timeout, 4 owner dead/unknown (reconcile).\n\
See docs/claude.md in the agent-delegation repository.\n";

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn is_valid_claude_model(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("claude-") else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
}

fn is_valid_tool_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_allowed_tool(s: &str) -> bool {
    if let Some((name, rest)) = s.split_once('(') {
        is_valid_tool_name(name)
            && rest.ends_with(')')
            && !rest[..rest.len() - 1].contains(['(', ')'])
    } else {
        is_valid_tool_name(s)
    }
}

fn parse_csv(raw: &str, allowed: bool, flag: &str) -> Result<String, String> {
    let items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty()
        || items.iter().any(|s| {
            if allowed {
                !is_valid_allowed_tool(s)
            } else {
                !is_valid_tool_name(s)
            }
        })
    {
        return Err(format!(
            "{flag} must be a comma-separated list of tool names: {raw}"
        ));
    }
    Ok(items.join(","))
}

fn abs_path(raw: &str, flag: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        return Err(format!("{flag} must be an absolute path: {raw}"));
    }
    Ok(p)
}

fn same_workspace(a: &str, b: &str) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) checks existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
    #[cfg(windows)]
    {
        // Fail closed: if liveness cannot be established, treat the owner as alive.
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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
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

fn create_exclusive(path: &Path, bytes: &[u8]) -> Result<(), String> {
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

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    write_atomic(path, format!("{text}\n").as_bytes())
}

fn create_json_exclusive(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    create_exclusive(path, format!("{text}\n").as_bytes())
}

fn read_json_opt(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn default_lock_dir() -> PathBuf {
    if let Some(d) = env::var_os("CLAUDE_DELEGATE_LOCK_DIR") {
        return PathBuf::from(d);
    }
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("claude-delegate-runner")
        .join("session-locks")
}

fn default_claude_bin() -> String {
    let home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    if let Some(h) = home {
        let bin_name = if cfg!(windows) { "claude.exe" } else { "claude" };
        let candidate = PathBuf::from(h).join(".local").join("bin").join(bin_name);
        if candidate.exists() {
            return candidate.display().to_string();
        }
    }
    "claude".to_string()
}

fn sanitized_env() -> (HashMap<String, String>, Vec<String>) {
    let strip_set: HashSet<&str> = BILLING_ENV.iter().copied().collect();
    let mut kept = HashMap::new();
    let mut stripped = Vec::new();
    for (k, v) in env::vars() {
        if strip_set.contains(k.to_ascii_uppercase().as_str()) {
            stripped.push(k);
        } else {
            kept.insert(k, v);
        }
    }
    (kept, stripped)
}

fn check_artifacts(paths: &[PathBuf]) -> Vec<Value> {
    paths
        .iter()
        .map(|p| match fs::symlink_metadata(p) {
            Ok(meta) if !meta.is_file() => json!({
                "path": p,
                "ok": false,
                "reason": if meta.file_type().is_symlink() { "symlink, not a regular file" } else { "not a regular file" }
            }),
            Ok(meta) if meta.len() == 0 => json!({ "path": p, "ok": false, "reason": "empty" }),
            Ok(meta) => json!({ "path": p, "ok": true, "size": meta.len() }),
            Err(e) => json!({
                "path": p,
                "ok": false,
                "reason": if e.kind() == std::io::ErrorKind::NotFound { "missing".to_string() } else { e.to_string() }
            }),
        })
        .collect()
}

fn liveness(intent: &Value, state: Option<&Value>, completion: Option<&Value>) -> &'static str {
    if completion.is_some() {
        return "terminal";
    }
    let pid = state
        .and_then(|s| s["ownerPid"].as_u64())
        .or_else(|| intent["ownerPid"].as_u64())
        .unwrap_or(0) as u32;
    if !pid_alive(pid) {
        return "owner-dead";
    }
    let beat = state
        .and_then(|s| s["heartbeatAt"].as_u64())
        .map(u128::from)
        .unwrap_or(0);
    if beat > 0 && now_ms().saturating_sub(beat) > STALE_MS {
        "owner-unknown"
    } else {
        "active"
    }
}

fn release_session_lock(lock_file: &Path, run_id: &str) -> bool {
    if let Some(holder) = read_json_opt(lock_file)
        && holder["runId"].as_str() == Some(run_id)
    {
        return fs::remove_file(lock_file).is_ok();
    }
    false
}

#[derive(Default)]
struct ParsedArgs {
    singles: BTreeMap<String, String>,
    multis: BTreeMap<String, Vec<String>>,
    flags: HashSet<String>,
}

fn parse_args(cmd: &str, argv: &[String]) -> Result<ParsedArgs, String> {
    let mut out = ParsedArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let raw = &argv[i];
        let Some(key) = raw.strip_prefix("--") else {
            return Err(format!("unknown argument {raw} for {cmd}"));
        };
        if key == "assume-owner-dead" && cmd == "reconcile" {
            out.flags.insert(key.to_string());
            i += 1;
            continue;
        }
        let val = argv
            .get(i + 1)
            .ok_or_else(|| format!("{raw} needs a value"))?;
        match (cmd, key) {
            ("run", "expect" | "claude-prefix-arg") | ("steer", "replace-expect") => {
                out.multis
                    .entry(key.to_string())
                    .or_default()
                    .push(val.clone());
            }
            (
                "run",
                "run-dir" | "cwd" | "task" | "resume-from" | "timeout-seconds"
                | "shutdown-seconds" | "max-turns" | "max-budget-usd" | "tools"
                | "allowed-tools" | "model" | "background-tasks" | "lock-dir" | "claude-bin",
            )
            | ("steer", "run-dir" | "task" | "id" | "priority" | "wait-seconds")
            | ("status", "run-dir")
            | ("wait", "run-dir" | "timeout-seconds")
            | ("review", "run-dir" | "note")
            | ("reconcile", "run-dir" | "note") => {
                if out.singles.contains_key(key) {
                    return Err(format!("{raw} given twice"));
                }
                out.singles.insert(key.to_string(), val.clone());
            }
            _ => return Err(format!("unknown argument {raw} for {cmd}")),
        }
        i += 2;
    }
    Ok(out)
}

fn need<'a>(o: &'a ParsedArgs, key: &str) -> Result<&'a str, String> {
    o.singles
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("--{key} is required"))
}

fn check_claude_auth(
    bin: &str,
    prefix: &[String],
    cwd: &Path,
    env_map: &HashMap<String, String>,
    auth_file: &Path,
) -> Result<Value, String> {
    let mut cmd = Command::new(bin);
    cmd.args(prefix)
        .args(["auth", "status"])
        .current_dir(cwd)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::null());
    let output = cmd
        .output()
        .map_err(|e| format!("auth status spawn failed: {e}"))?;
    let exit_code = output.status.code().unwrap_or(-1);
    let parsed: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| format!("auth status exit {exit_code}; output was not JSON"))?;
    let filtered = json!({
        "loggedIn": parsed["loggedIn"],
        "authMethod": parsed["authMethod"],
        "apiProvider": parsed["apiProvider"],
        "subscriptionType": parsed["subscriptionType"],
    });
    let _ = write_json_atomic(
        auth_file,
        &json!({
            "checkedAt": now_iso(),
            "exitCode": exit_code,
            "loggedIn": filtered["loggedIn"],
            "authMethod": filtered["authMethod"],
            "apiProvider": filtered["apiProvider"],
            "subscriptionType": filtered["subscriptionType"],
        }),
    );
    if !output.status.success() {
        return Err(format!("auth status exited {exit_code}"));
    }
    if filtered["loggedIn"].as_bool() != Some(true)
        || filtered["authMethod"].as_str() != Some("claude.ai")
        || filtered["apiProvider"].as_str() != Some("firstParty")
    {
        return Err(format!(
            "requires loggedIn claude.ai firstParty subscription auth; got {filtered}"
        ));
    }
    Ok(filtered)
}

fn cmd_run(o: &ParsedArgs) -> Result<i32, String> {
    let run_dir = abs_path(need(o, "run-dir")?, "--run-dir")?;
    let task_path = PathBuf::from(need(o, "task")?);
    let task_bytes =
        fs::read(&task_path).map_err(|e| format!("cannot read task {}: {e}", task_path.display()))?;
    let task_text = String::from_utf8(task_bytes.clone())
        .map_err(|_| format!("task {} is not valid UTF-8", task_path.display()))?;
    if task_text.trim().is_empty() {
        return Err(format!("task {} is empty", task_path.display()));
    }

    let prefix = o
        .multis
        .get("claude-prefix-arg")
        .cloned()
        .unwrap_or_default();
    if prefix.iter().any(|a| a.starts_with('-')) {
        return Err("--claude-prefix-arg values must be positional, not flags".into());
    }

    let max_turns = o
        .singles
        .get("max-turns")
        .map(|v| v.parse::<u64>().map_err(|_| "--max-turns must be a positive integer".to_string()))
        .transpose()?
        .unwrap_or(DEFAULT_MAX_TURNS);
    let max_budget_usd = o
        .singles
        .get("max-budget-usd")
        .map(|v| v.parse::<f64>().map_err(|_| "--max-budget-usd must be a positive number".to_string()))
        .transpose()?
        .unwrap_or(DEFAULT_MAX_BUDGET_USD);
    let timeout_seconds = o
        .singles
        .get("timeout-seconds")
        .map(|v| v.parse::<u64>().map_err(|_| "--timeout-seconds must be positive".to_string()))
        .transpose()?
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    let shutdown_seconds = o
        .singles
        .get("shutdown-seconds")
        .map(|v| v.parse::<u64>().map_err(|_| "--shutdown-seconds must be positive".to_string()))
        .transpose()?
        .unwrap_or(DEFAULT_SHUTDOWN_SECONDS);

    let bg_tasks_arg = o.singles.get("background-tasks").map(String::as_str);
    if let Some(bg) = bg_tasks_arg
        && !matches!(bg, "inherit" | "disabled")
    {
        return Err("--background-tasks must be inherit or disabled".into());
    }

    let (cwd, model, tools, allowed_tools, claude_bin, claude_prefix, lock_dir, background_tasks, session_id, resume_from) =
        if let Some(prev_raw) = o.singles.get("resume-from") {
            let prev_dir = abs_path(prev_raw, "--resume-from")?;
            let prev_intent = read_json_opt(&prev_dir.join("intent.json"))
                .ok_or_else(|| format!("no run at {} (missing intent.json)", prev_dir.display()))?;
            let prev_completion = read_json_opt(&prev_dir.join("completion.json")).ok_or_else(|| {
                format!(
                    "predecessor {} is not terminal (no completion.json); wait for it or reconcile it",
                    prev_dir.display()
                )
            })?;
            let cfg = &prev_intent["config"];
            let cwd = PathBuf::from(cfg["cwd"].as_str().ok_or("missing predecessor cwd")?);
            let model = cfg["model"].as_str().ok_or("missing predecessor model")?.to_string();
            let tools = cfg["tools"].as_str().unwrap_or(DEFAULT_TOOLS).to_string();
            let allowed_tools = cfg["allowedTools"].as_str().unwrap_or(&tools).to_string();
            let claude_bin = cfg["claudeBin"].as_str().unwrap_or("claude").to_string();
            let claude_prefix: Vec<String> = cfg["claudePrefixArgs"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let lock_dir = PathBuf::from(cfg["lockDir"].as_str().ok_or("missing predecessor lockDir")?);
            let background_tasks = cfg["backgroundTasks"].as_str().unwrap_or("inherit").to_string();
            let session_id = prev_intent["sessionId"]
                .as_str()
                .ok_or("missing predecessor sessionId")?
                .to_string();

            if let Some(m) = o.singles.get("model")
                && m != &model
            {
                return Err(format!("resume inherits model={model} from predecessor; got {m}"));
            }
            if let Some(c) = o.singles.get("cwd")
                && !same_workspace(c, &cwd.display().to_string())
            {
                return Err(format!(
                    "resume inherits cwd={} from predecessor; got {c}",
                    cwd.display()
                ));
            }
            let resume_from = Some(json!({
                "runDir": prev_dir,
                "runId": prev_intent["runId"],
                "ok": prev_completion["ok"],
            }));
            (
                cwd,
                model,
                tools,
                allowed_tools,
                claude_bin,
                claude_prefix,
                lock_dir,
                background_tasks,
                session_id,
                resume_from,
            )
        } else {
            let cwd = abs_path(need(o, "cwd")?, "--cwd")?;
            if !cwd.is_dir() {
                return Err(format!("--cwd is not a directory: {}", cwd.display()));
            }
            let model = o
                .singles
                .get("model")
                .cloned()
                .unwrap_or_else(|| DEFAULT_MODEL.to_string());
            if !is_valid_claude_model(&model) {
                return Err(format!("invalid --model {model}"));
            }
            let tools = parse_csv(
                o.singles.get("tools").map(String::as_str).unwrap_or(DEFAULT_TOOLS),
                false,
                "--tools",
            )?;
            let allowed_tools = match o.singles.get("allowed-tools") {
                Some(v) => parse_csv(v, true, "--allowed-tools")?,
                None => tools.clone(),
            };
            let claude_bin = o
                .singles
                .get("claude-bin")
                .cloned()
                .unwrap_or_else(default_claude_bin);
            let lock_dir = match o.singles.get("lock-dir") {
                Some(v) => abs_path(v, "--lock-dir")?,
                None => default_lock_dir(),
            };
            let background_tasks = bg_tasks_arg.unwrap_or("inherit").to_string();
            (
                cwd,
                model,
                tools,
                allowed_tools,
                claude_bin,
                prefix,
                lock_dir,
                background_tasks,
                Uuid::new_v4().to_string(),
                None,
            )
        };

    let expect: Vec<PathBuf> = o
        .multis
        .get("expect")
        .map(|list| list.iter().map(|p| cwd.join(p)).collect())
        .unwrap_or_default();

    fs::create_dir_all(&run_dir).map_err(|e| format!("cannot create {}: {e}", run_dir.display()))?;
    if fs::read_dir(&run_dir)
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err(format!(
            "run-dir {} is not empty; refusing to overwrite",
            run_dir.display()
        ));
    }

    let run_id = Uuid::new_v4().to_string();
    let task_message_id = Uuid::new_v4().to_string();
    fs::create_dir_all(&lock_dir)
        .map_err(|e| format!("cannot create lock-dir {}: {e}", lock_dir.display()))?;
    let lock_file = lock_dir.join(format!("{session_id}.lock"));
    create_json_exclusive(
        &lock_file,
        &json!({
            "runId": run_id,
            "runDir": run_dir,
            "pid": std::process::id(),
            "at": now_iso(),
        }),
    )
    .map_err(|_| {
        format!(
            "session {session_id} is locked ({}); refusing to start",
            lock_file.display()
        )
    })?;

    let mcp_file = run_dir.join("empty-mcp.json");
    let intent_file = run_dir.join("intent.json");
    let state_file = run_dir.join("state.json");
    let completion_file = run_dir.join("completion.json");
    let final_file = run_dir.join("final.txt");
    let events_file = run_dir.join("events.jsonl");
    let stderr_file = run_dir.join("stderr.txt");
    let auth_file = run_dir.join("auth-status.json");

    let (mut env_map, stripped) = sanitized_env();
    if background_tasks == "disabled" {
        env_map.insert("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".into(), "1".into());
    }

    let cli_args = vec![
        "-p".to_string(),
        "--model".to_string(),
        model.clone(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--replay-user-messages".to_string(),
        "--verbose".to_string(),
        "--max-turns".to_string(),
        max_turns.to_string(),
        "--max-budget-usd".to_string(),
        max_budget_usd.to_string(),
        if resume_from.is_some() {
            "--resume".to_string()
        } else {
            "--session-id".to_string()
        },
        session_id.clone(),
        "--safe-mode".to_string(),
        "--strict-mcp-config".to_string(),
        "--mcp-config".to_string(),
        mcp_file.display().to_string(),
        "--no-chrome".to_string(),
        "--tools".to_string(),
        tools.clone(),
        "--allowedTools".to_string(),
        allowed_tools.clone(),
        "--permission-mode".to_string(),
        "dontAsk".to_string(),
        "--permission-prompts".to_string(),
        "none".to_string(),
    ];

    let intent = json!({
        "schema": 1,
        "runId": run_id,
        "runDir": run_dir,
        "createdAt": now_iso(),
        "ownerPid": std::process::id(),
        "sessionId": session_id,
        "sessionMode": if resume_from.is_some() { "resume" } else { "new" },
        "resumeFrom": resume_from,
        "model": model,
        "cwd": cwd,
        "config": {
            "cwd": cwd,
            "model": model,
            "tools": tools,
            "backgroundTasks": background_tasks,
            "allowedTools": allowed_tools,
            "claudeBin": claude_bin,
            "claudePrefixArgs": claude_prefix,
            "lockDir": lock_dir,
            "safeMode": true,
            "strictMcp": true,
            "chrome": false,
            "permissionMode": "dontAsk",
            "permissionPrompts": "none",
        },
        "bounds": {
            "maxTurns": max_turns,
            "maxBudgetUsd": max_budget_usd,
            "timeoutSeconds": timeout_seconds,
            "shutdownSeconds": shutdown_seconds,
        },
        "taskMessageId": task_message_id,
        "task": {
            "source": task_path,
            "sha256": sha256_hex(&task_bytes),
            "bytes": task_bytes.len(),
        },
        "expect": expect,
        "lockFile": lock_file,
        "strippedBillingEnv": stripped,
    });
    if let Err(e) = create_json_exclusive(&intent_file, &intent) {
        release_session_lock(&lock_file, &run_id);
        return Err(e);
    }
    let _ = fs::write(run_dir.join("prompt.txt"), &task_bytes);
    let _ = fs::write(&mcp_file, "{\"mcpServers\":{}}\n");
    let _ = fs::create_dir_all(run_dir.join("mailbox"));

    let mut failures: Vec<Value> = Vec::new();
    let mut init_info: Option<Value> = None;
    let mut results: Vec<Value> = Vec::new();
    let mut replayed = false;
    let mut answered = false;

    let auth_res = check_claude_auth(&claude_bin, &claude_prefix, &cwd, &env_map, &auth_file);
    if let Err(reason) = auth_res {
        failures.push(json!({ "code": "auth-refused", "detail": reason }));
        let lock_released = release_session_lock(&lock_file, &run_id);
        let completion = json!({
            "schema": 1,
            "runId": run_id,
            "runDir": run_dir,
            "sessionId": session_id,
            "model": model,
            "cwd": cwd,
            "ok": false,
            "failures": failures,
            "results": results,
            "finalTextFile": Value::Null,
            "sessionLockReleased": lock_released,
            "completedAt": now_iso(),
            "reviewStatus": "pending",
        });
        let _ = create_json_exclusive(&completion_file, &completion);
        println!(
            "{}",
            json!({ "event": "terminal", "ok": false, "failures": ["auth-refused"], "completion": completion_file })
        );
        return Ok(1);
    }

    let stderr_handle = OpenOptions::new()
        .write(true)
        .create(true)
        .append(true)
        .open(&stderr_file)
        .map_err(|e| format!("cannot open stderr.txt: {e}"))?;
    let mut events_log = OpenOptions::new()
        .write(true)
        .create(true)
        .append(true)
        .open(&events_file)
        .map_err(|e| format!("cannot open events.jsonl: {e}"))?;

    let mut cmd = Command::new(&claude_bin);
    cmd.args(&claude_prefix)
        .args(&cli_args)
        .current_dir(&cwd)
        .env_clear()
        .envs(&env_map)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_handle));

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            failures.push(json!({ "code": "spawn-failed", "detail": e.to_string() }));
            let lock_released = release_session_lock(&lock_file, &run_id);
            let _ = create_json_exclusive(
                &completion_file,
                &json!({
                    "schema": 1, "runId": run_id, "runDir": run_dir, "sessionId": session_id,
                    "model": model, "cwd": cwd, "ok": false, "failures": failures,
                    "sessionLockReleased": lock_released, "completedAt": now_iso(), "reviewStatus": "pending"
                }),
            );
            return Ok(1);
        }
    };

    let _ = write_json_atomic(
        &state_file,
        &json!({
            "schema": 1,
            "runId": run_id,
            "phase": "active",
            "ownerPid": std::process::id(),
            "heartbeatAt": now_ms() as u64,
            "childPid": child.id(),
            "sessionId": session_id,
            "model": model,
            "expect": expect,
            "results": results,
            "failures": failures,
        }),
    );

    if let Some(mut stdin) = child.stdin.take() {
        let msg_line = format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": task_message_id,
                "session_id": session_id,
                "parent_tool_use_id": Value::Null,
                "client_composed": true,
                "priority": "next",
                "message": { "role": "user", "content": task_text }
            })
        );
        if let Err(e) = stdin.write_all(msg_line.as_bytes()) {
            failures.push(json!({ "code": "stdin-write-failed", "detail": e.to_string() }));
        }
        // Close stdin after writing the prompt so claude exits cleanly after its result.
        drop(stdin);
    }

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line_res in reader.lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(e) => {
                    failures.push(json!({ "code": "stdout-read-error", "detail": e.to_string() }));
                    break;
                }
            };
            let _ = writeln!(events_log, "{line}");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
                failures.push(json!({ "code": "malformed-output", "detail": "unparseable stdout line" }));
                let _ = child.kill();
                break;
            };
            if let Some(sid) = ev["session_id"].as_str()
                && sid != session_id
            {
                failures.push(json!({ "code": "session-mismatch", "detail": format!("got {sid}, expected {session_id}") }));
                let _ = child.kill();
                break;
            }
            match (ev["type"].as_str(), ev["subtype"].as_str()) {
                (Some("system"), Some("init")) => {
                    init_info = Some(json!({
                        "model": ev["model"],
                        "cwd": ev["cwd"],
                        "apiKeySource": ev["apiKeySource"],
                    }));
                    if ev["model"].as_str() != Some(model.as_str()) {
                        failures.push(json!({ "code": "model-mismatch", "detail": format!("init model {}, expected {model}", ev["model"]) }));
                        let _ = child.kill();
                        break;
                    }
                    if let Some(src) = ev["apiKeySource"].as_str()
                        && src != "none"
                    {
                        failures.push(json!({ "code": "api-key-source", "detail": format!("init apiKeySource {src}") }));
                        let _ = child.kill();
                        break;
                    }
                    if let Some(icwd) = ev["cwd"].as_str()
                        && !same_workspace(icwd, &cwd.display().to_string())
                    {
                        failures.push(json!({ "code": "cwd-mismatch", "detail": format!("init cwd {icwd}") }));
                        let _ = child.kill();
                        break;
                    }
                }
                (Some("assistant"), _) => {
                    if ev["message"]["model"].as_str() != Some(model.as_str()) {
                        failures.push(json!({
                            "code": "model-mismatch",
                            "detail": format!("assistant model {}, expected {model}", ev["message"]["model"])
                        }));
                        let _ = child.kill();
                        break;
                    }
                }
                (Some("user"), _) => {
                    if ev["uuid"].as_str() == Some(task_message_id.as_str()) {
                        replayed = true;
                    }
                }
                (Some("result"), _) => {
                    if let Some(text) = ev["result"].as_str() {
                        let _ = write_atomic(&final_file, text.as_bytes());
                    }
                    if replayed {
                        answered = true;
                    }
                    let denials = ev["permission_denials"].as_array();
                    results.push(json!({
                        "n": results.len() + 1,
                        "subtype": ev["subtype"],
                        "is_error": ev["is_error"],
                        "num_turns": ev["num_turns"],
                        "permissionDenials": denials.map(|d| d.len()),
                    }));
                    if ev["subtype"].as_str() != Some("success") {
                        failures.push(json!({ "code": "result-subtype", "detail": format!("subtype {}", ev["subtype"]) }));
                    }
                    if ev["is_error"].as_bool() != Some(false) {
                        failures.push(json!({ "code": "result-is-error", "detail": format!("is_error {}", ev["is_error"]) }));
                    }
                    match denials {
                        None => failures.push(json!({ "code": "permission-denials-unreported", "detail": "missing permission_denials array" })),
                        Some(d) if !d.is_empty() => failures.push(json!({ "code": "permission-denied", "detail": format!("{} tool denials", d.len()) })),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    let exit_status = child.wait().ok();
    if init_info.is_none() {
        failures.push(json!({ "code": "missing-init", "detail": "no init event observed" }));
    }
    if results.is_empty() {
        failures.push(json!({ "code": "missing-result", "detail": "no result event observed" }));
    }
    if let Some(st) = exit_status {
        if !st.success() {
            failures.push(json!({ "code": "nonzero-exit", "detail": format!("exit {:?}", st.code()) }));
        }
    } else {
        failures.push(json!({ "code": "child-exit-unknown", "detail": "no exit status observed" }));
    }
    if !answered && failures.is_empty() {
        failures.push(json!({ "code": "unaccounted-message", "detail": "task message was not replayed and answered" }));
    }

    let artifacts = check_artifacts(&expect);
    for a in &artifacts {
        if a["ok"].as_bool() != Some(true) {
            failures.push(json!({ "code": "artifact", "detail": format!("{}: {}", a["path"], a["reason"]) }));
        }
    }

    let ok = failures.is_empty();
    let terminal_at = now_iso();
    let _ = write_json_atomic(
        &state_file,
        &json!({
            "schema": 1,
            "runId": run_id,
            "phase": "terminal",
            "ownerPid": std::process::id(),
            "heartbeatAt": now_ms() as u64,
            "sessionId": session_id,
            "model": model,
            "init": init_info,
            "results": results,
            "failures": failures,
            "terminalAt": terminal_at,
        }),
    );
    let lock_released = release_session_lock(&lock_file, &run_id);
    let completion = json!({
        "schema": 1,
        "runId": run_id,
        "runDir": run_dir,
        "sessionId": session_id,
        "model": model,
        "sessionMode": if resume_from.is_some() { "resume" } else { "new" },
        "resumeFrom": resume_from,
        "cwd": cwd,
        "ok": ok,
        "failures": failures,
        "results": results,
        "finalTextFile": if final_file.exists() { json!(final_file) } else { Value::Null },
        "artifacts": artifacts,
        "sessionLockReleased": lock_released,
        "completedAt": terminal_at,
        "reviewStatus": "pending",
        "review": Value::Null,
    });
    let _ = create_json_exclusive(&completion_file, &completion);
    println!(
        "{}",
        json!({
            "event": "terminal",
            "ok": ok,
            "failures": failures.iter().filter_map(|f| f["code"].as_str()).collect::<Vec<_>>(),
            "completion": completion_file,
            "reviewStatus": "pending"
        })
    );
    Ok(if ok { 0 } else { 1 })
}

fn status_of(run_dir: &Path) -> Result<Value, String> {
    let intent = read_json_opt(&run_dir.join("intent.json"))
        .ok_or_else(|| format!("no run at {} (missing intent.json)", run_dir.display()))?;
    let state = read_json_opt(&run_dir.join("state.json"));
    let completion = read_json_opt(&run_dir.join("completion.json"));
    let live = liveness(&intent, state.as_ref(), completion.as_ref());
    Ok(json!({
        "runDir": run_dir,
        "runId": intent["runId"],
        "phase": state.as_ref().and_then(|s| s["phase"].as_str()).unwrap_or("unknown"),
        "liveness": live,
        "needsReconcile": matches!(live, "owner-dead" | "owner-unknown"),
        "sessionId": intent["sessionId"],
        "model": intent["model"],
        "cwd": intent["cwd"],
        "ok": completion.as_ref().map(|c| c["ok"].clone()).unwrap_or(Value::Null),
        "reviewStatus": completion.as_ref().map(|c| c["reviewStatus"].clone()).unwrap_or(Value::Null),
        "completion": if completion.is_some() { json!(run_dir.join("completion.json")) } else { Value::Null },
        "finalTextFile": completion.as_ref().map(|c| c["finalTextFile"].clone()).unwrap_or(Value::Null),
    }))
}

pub fn run(args: &[String], bound_model: Option<&str>) -> Result<i32, String> {
    let Some((cmd, rest)) = args.split_first() else {
        print!("{HELP}");
        return Ok(0);
    };
    if matches!(cmd.as_str(), "--help" | "-h" | "help") {
        print!("{HELP}");
        return Ok(0);
    }
    let mut o = parse_args(cmd, rest)?;
    if let Some(target_model) = bound_model {
        if cmd == "run" {
            if let Some(m) = o.singles.get("model")
                && m != target_model
            {
                return Err("Model differs from selected target".into());
            }
            o.singles.insert("model".into(), target_model.to_string());
        } else {
            let run_dir = abs_path(need(&o, "run-dir")?, "--run-dir")?;
            let intent = read_json_opt(&run_dir.join("intent.json"))
                .ok_or_else(|| format!("no run at {} (missing intent.json)", run_dir.display()))?;
            if intent["sessionId"].as_str().unwrap_or("").is_empty()
                || intent["config"]["model"].as_str() != Some(target_model)
                || intent["model"].as_str() != Some(target_model)
            {
                return Err("Run does not belong to the selected Claude target model".into());
            }
        }
    }

    match cmd.as_str() {
        "run" => cmd_run(&o),
        "status" => {
            let s = status_of(&abs_path(need(&o, "run-dir")?, "--run-dir")?)?;
            println!("{s}");
            Ok(if s["needsReconcile"].as_bool() == Some(true) {
                4
            } else {
                0
            })
        }
        "wait" => {
            let run_dir = abs_path(need(&o, "run-dir")?, "--run-dir")?;
            let timeout_secs = o
                .singles
                .get("timeout-seconds")
                .and_then(|v| v.parse::<u64>().ok());
            let start = Instant::now();
            loop {
                let s = status_of(&run_dir)?;
                if s["liveness"].as_str() == Some("terminal") {
                    println!("{s}");
                    return Ok(if s["ok"].as_bool() == Some(true) { 0 } else { 1 });
                }
                if s["needsReconcile"].as_bool() == Some(true) {
                    println!("{s}");
                    return Ok(4);
                }
                if let Some(secs) = timeout_secs
                    && start.elapsed() >= Duration::from_secs(secs)
                {
                    println!("{s}");
                    return Ok(3);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "review" => {
            let run_dir = abs_path(need(&o, "run-dir")?, "--run-dir")?;
            let note = need(&o, "note")?.trim().to_string();
            if note.is_empty() {
                return Err("--note with an explicit independent review note is required".into());
            }
            let comp_path = run_dir.join("completion.json");
            let mut completion = read_json_opt(&comp_path)
                .ok_or("run is not terminal; review is only allowed after completion")?;
            let review = json!({
                "reviewedAt": now_iso(),
                "note": note,
                "delegateOk": completion["ok"],
            });
            create_json_exclusive(&run_dir.join("review.json"), &review)?;
            completion["reviewStatus"] = json!("reviewed");
            completion["review"] = review;
            write_json_atomic(&comp_path, &completion)?;
            println!(
                "{}",
                json!({ "runDir": run_dir, "reviewStatus": "reviewed", "delegateOk": completion["ok"] })
            );
            Ok(0)
        }
        "reconcile" => {
            let run_dir = abs_path(need(&o, "run-dir")?, "--run-dir")?;
            let note = need(&o, "note")?.trim().to_string();
            if note.is_empty() {
                return Err("--note explaining the reconciliation is required".into());
            }
            let intent = read_json_opt(&run_dir.join("intent.json"))
                .ok_or_else(|| format!("no run at {} (missing intent.json)", run_dir.display()))?;
            let state = read_json_opt(&run_dir.join("state.json"));
            let comp_path = run_dir.join("completion.json");
            if comp_path.exists() {
                return Err("run is already terminal; nothing to reconcile".into());
            }
            let live = liveness(&intent, state.as_ref(), None);
            if live == "active" {
                return Err("owner is alive and heartbeating; refusing to reconcile".into());
            }
            if live == "owner-unknown" && !o.flags.contains("assume-owner-dead") {
                return Err("owner pid is alive but heartbeat is stale; pass --assume-owner-dead".into());
            }
            let lock_file = PathBuf::from(intent["lockFile"].as_str().unwrap_or(""));
            let run_id = intent["runId"].as_str().unwrap_or("");
            let lock_released = release_session_lock(&lock_file, run_id);
            let comp = json!({
                "schema": 1,
                "runId": run_id,
                "runDir": run_dir,
                "sessionId": intent["sessionId"],
                "model": intent["model"],
                "cwd": intent["cwd"],
                "ok": false,
                "failures": [{ "code": "owner-dead-reconciled", "detail": note }],
                "sessionLockReleased": lock_released,
                "completedAt": now_iso(),
                "reviewStatus": "pending",
            });
            create_json_exclusive(&comp_path, &comp)?;
            println!("{}", json!({ "runDir": run_dir, "reconciled": true, "sessionLockReleased": lock_released }));
            Ok(0)
        }
        "steer" => {
            let run_dir = abs_path(need(&o, "run-dir")?, "--run-dir")?;
            let id = o
                .singles
                .get("id")
                .cloned()
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let priority = o
                .singles
                .get("priority")
                .cloned()
                .unwrap_or_else(|| "next".to_string());
            let task_text = fs::read_to_string(need(&o, "task")?)
                .map_err(|e| format!("cannot read steer task: {e}"))?;
            let req_file = run_dir.join("mailbox").join(format!("{id}.json"));
            create_json_exclusive(
                &req_file,
                &json!({
                    "id": id,
                    "priority": priority,
                    "text": task_text,
                    "enqueuedAt": now_iso(),
                }),
            )?;
            println!(
                "{}",
                json!({ "id": id, "status": "queued", "priority": priority, "runDir": run_dir, "note": DELIVERY_NOTE })
            );
            Ok(0)
        }
        _ => Err(format!("unknown claude command {cmd:?}; see --help")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_claude_models_and_tool_lists() {
        assert!(is_valid_claude_model("claude-opus-5-5"));
        assert!(is_valid_claude_model("claude-fable-5.2"));
        assert!(!is_valid_claude_model("gpt-6.3-astra"));
        assert_eq!(parse_csv("Read, Write", false, "--tools").unwrap(), "Read,Write");
        assert!(parse_csv("Read,Bash(git status)", true, "--allowed-tools").is_ok());
        assert!(parse_csv("123bad", false, "--tools").is_err());
    }
}
