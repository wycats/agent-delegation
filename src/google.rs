use serde_json::{Value, json};
use std::{
    collections::HashSet,
    env, fs,
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const HELP: &str = "agent-delegation google run --cwd DIR --model GEMINI_SLUG --task FILE --run-dir NEW_DIR\n\
agent-delegation google run --resume-from PREVIOUS_DIR --task FILE --run-dir NEW_DIR\n\
agent-delegation google review --run-dir DIR --note TEXT\n\
agent-delegation google reconcile --run-dir DIR --note TEXT\n\
Optional: --expect FILE (repeatable), --timeout-seconds N (default 600)\n\n\
Uses the signed-in Antigravity CLI (agy). Run agy models to see available slugs.\n\
Review final.txt, stderr.txt and any requested files before accepting the work.";

const ROUTE_OVERRIDES: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GENAI_USE_VERTEXAI",
];

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_valid_gemini_model(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("gemini-") else {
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

fn write_exclusive(path: &Path, bytes: &[u8]) -> Result<(), String> {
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

fn write_json_exclusive(dir: &Path, name: &str, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("failed to serialize {name}: {e}"))?;
    write_exclusive(&dir.join(name), format!("{text}\n").as_bytes())
}

fn read_json(dir: &Path, name: &str) -> Result<Value, String> {
    let path = dir.join(name);
    let raw = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))
}

struct TurnSummary {
    id: String,
    response: String,
    tool_failed: bool,
}

fn read_turn(events_path: &Path, model: &str, previous_id: Option<&str>) -> Result<TurnSummary, String> {
    let file = fs::File::open(events_path)
        .map_err(|e| format!("cannot open {}: {e}", events_path.display()))?;
    let reader = BufReader::new(file);
    let mut id: Option<String> = None;
    let mut result_response: Option<String> = None;
    let mut observed_input = false;
    let mut tool_failed = false;

    for line in reader.lines() {
        let line = line.map_err(|e| format!("failed reading events.jsonl: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let event: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid event JSON: {e}"))?;
        if result_response.is_some() {
            return Err("Unexpected output after the terminal result".into());
        }
        match event["event"].as_str() {
            Some("init") => {
                let conv = event["conversation_id"].as_str().unwrap_or("");
                let init_model = event["init"]["model"].as_str();
                let perm = event["init"]["permission_mode"].as_str();
                if id.is_some()
                    || !is_uuid(conv)
                    || init_model != Some(model)
                    || perm != Some("request-review")
                    || previous_id.is_some_and(|prev| prev != conv)
                {
                    return Err(
                        "Antigravity initialization did not match the requested conversation, model or permission mode"
                            .into(),
                    );
                }
                id = Some(conv.to_string());
            }
            Some("step_update") => {
                let step = &event["step_update"];
                if id.as_deref() != step["conversation_id"].as_str() {
                    return Err("Unexpected conversation in step update".into());
                }
                let state = step["state"].as_str().unwrap_or("");
                if step["step_type"].as_str() == Some("user_input") && state == "DONE" {
                    if observed_input {
                        return Err("Multiple completed user inputs for one assignment".into());
                    }
                    observed_input = true;
                }
                if !step["tool_info"]["error"].is_null() || !matches!(state, "ACTIVE" | "DONE") {
                    tool_failed = true;
                }
            }
            Some("result") => {
                let res = &event["result"];
                let res_conv = res["conversation_id"].as_str();
                let status = res["status"].as_str();
                let response = res["response"].as_str();
                if id.is_none()
                    || res_conv != id.as_deref()
                    || status != Some("SUCCESS")
                    || response.is_none()
                {
                    return Err(
                        "Antigravity did not return a successful result for the selected conversation"
                            .into(),
                    );
                }
                result_response = response.map(str::to_owned);
            }
            _ => {}
        }
    }

    let (Some(id), Some(response)) = (id, result_response) else {
        return Err("Missing completed user-input step or terminal result".into());
    };
    if !observed_input {
        return Err("Missing completed user-input step or terminal result".into());
    }
    Ok(TurnSummary {
        id,
        response,
        tool_failed,
    })
}

fn wait_with_timeout(child: &mut Child, limit: Duration) -> Result<ExitStatus, String> {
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

fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) only checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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

pub fn run(args: &[String], bound_model: Option<&str>) -> Result<i32, String> {
    let Some((cmd, rest)) = args.split_first() else {
        println!("{HELP}");
        return Ok(0);
    };
    if matches!(cmd.as_str(), "--help" | "-h" | "help") {
        println!("{HELP}");
        return Ok(0);
    }

    if matches!(cmd.as_str(), "review" | "reconcile") {
        let mut run_dir: Option<PathBuf> = None;
        let mut note: Option<String> = None;
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--run-dir" => {
                    run_dir = Some(PathBuf::from(
                        rest.get(i + 1).ok_or("--run-dir requires a value")?,
                    ));
                    i += 2;
                }
                "--note" => {
                    note = Some(rest.get(i + 1).ok_or("--note requires a value")?.clone());
                    i += 2;
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let dir = run_dir.ok_or(HELP)?;
        let note = note.filter(|n| !n.trim().is_empty()).ok_or(HELP)?;
        let abs_dir = fs::canonicalize(&dir).unwrap_or(dir);
        if let Some(target_model) = bound_model {
            let intent = read_json(&abs_dir, "intent.json")?;
            if intent["provider"].as_str() != Some("antigravity")
                || intent["model"].as_str() != Some(target_model)
            {
                return Err("Run does not belong to the selected Google target model".into());
            }
        }
        if cmd == "review" {
            let receipt = read_json(&abs_dir, "completion.json")?;
            write_json_exclusive(
                &abs_dir,
                "review.json",
                &json!({
                    "reviewedAt": chrono::Utc::now().to_rfc3339(),
                    "ok": receipt["ok"],
                    "note": note,
                }),
            )?;
        } else {
            let intent = read_json(&abs_dir, "intent.json")?;
            let lineage = PathBuf::from(
                intent["lineage"]
                    .as_str()
                    .ok_or("missing lineage in intent.json")?,
            );
            let owner = read_json(&lineage, "owner.json")?;
            let owner_dir = owner["dir"]
                .as_str()
                .map(PathBuf::from)
                .map(|p| fs::canonicalize(&p).unwrap_or(p));
            if owner_dir.as_ref() != Some(&abs_dir) {
                return Err("Lock belongs to a different run".into());
            }
            if let Some(pid) = owner["pid"].as_u64()
                && process_exists(pid as u32)
            {
                return Err("Owner process is still present".into());
            }
            write_json_exclusive(
                &abs_dir,
                "reconciliation.json",
                &json!({
                    "at": chrono::Utc::now().to_rfc3339(),
                    "note": note,
                }),
            )?;
            let _ = fs::remove_file(lineage.join("owner.json"));
        }
        println!("{}", json!({ "runDir": abs_dir, "action": cmd }));
        return Ok(0);
    }

    if cmd != "run" {
        return Err(HELP.into());
    }

    let mut cwd_arg: Option<PathBuf> = None;
    let mut model_arg: Option<String> = None;
    let mut task_arg: Option<PathBuf> = None;
    let mut run_dir_arg: Option<PathBuf> = None;
    let mut resume_from_arg: Option<PathBuf> = None;
    let mut timeout_seconds: u64 = 600;
    let mut expect_args: Vec<String> = Vec::new();

    let mut i = 0;
    while i < rest.len() {
        let flag = rest[i].as_str();
        let val = rest
            .get(i + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag {
            "--cwd" => cwd_arg = Some(PathBuf::from(val)),
            "--model" => model_arg = Some(val.clone()),
            "--task" => task_arg = Some(PathBuf::from(val)),
            "--run-dir" => run_dir_arg = Some(PathBuf::from(val)),
            "--resume-from" => resume_from_arg = Some(PathBuf::from(val)),
            "--timeout-seconds" => {
                timeout_seconds = val
                    .parse::<u64>()
                    .map_err(|_| "Invalid timeout (1..86400 seconds)")?;
            }
            "--expect" => expect_args.push(val.clone()),
            other => return Err(format!("unknown google argument: {other}")),
        }
        i += 2;
    }

    if let Some(target_model) = bound_model {
        if let Some(ref m) = model_arg
            && m != target_model
        {
            return Err("Model differs from selected target".into());
        }
        model_arg = Some(target_model.to_string());
    }

    let task_path = task_arg.ok_or("--task and --run-dir are required")?;
    let run_dir_raw = run_dir_arg.ok_or("--task and --run-dir are required")?;

    let previous = match &resume_from_arg {
        Some(prev_dir) => {
            let receipt = read_json(prev_dir, "completion.json")?;
            let prev_conv = receipt["conversationId"].as_str().unwrap_or("");
            if receipt["provider"].as_str() != Some("antigravity")
                || receipt["resumable"].as_bool() != Some(true)
                || !is_uuid(prev_conv)
            {
                return Err(
                    "Exact resume requires a terminal Antigravity conversation receipt".into(),
                );
            }
            Some(receipt)
        }
        None => None,
    };

    let model = model_arg
        .or_else(|| {
            previous
                .as_ref()
                .and_then(|p| p["model"].as_str().map(str::to_owned))
        })
        .unwrap_or_default();
    if !is_valid_gemini_model(&model) {
        return Err("Select an explicit Gemini slug from agy models".into());
    }

    let cwd_raw = cwd_arg
        .or_else(|| {
            previous
                .as_ref()
                .and_then(|p| p["cwd"].as_str().map(PathBuf::from))
        })
        .ok_or("Select a workspace with --cwd")?;
    let cwd = fs::canonicalize(&cwd_raw).map_err(|_| "Select a workspace with --cwd")?;
    if !cwd.is_dir() {
        return Err("Select a workspace with --cwd".into());
    }
    if let Some(prev) = &previous
        && (prev["cwd"].as_str() != cwd.to_str() || prev["model"].as_str() != Some(model.as_str()))
    {
        return Err("Resume inherits cwd and model".into());
    }
    if !(1..=86400).contains(&timeout_seconds) {
        return Err("Invalid timeout (1..86400 seconds)".into());
    }

    let prompt = fs::read_to_string(&task_path)
        .map_err(|e| format!("cannot read {}: {e}", task_path.display()))?;
    if prompt.trim().is_empty() {
        return Err("Empty task".into());
    }

    let expected: Vec<PathBuf> = expect_args.iter().map(|p| cwd.join(p)).collect();
    let dir_raw = if run_dir_raw.is_absolute() {
        run_dir_raw
    } else {
        env::current_dir()
            .map_err(|e| format!("cannot resolve cwd: {e}"))?
            .join(run_dir_raw)
    };
    fs::create_dir(&dir_raw).map_err(|e| format!("cannot create {}: {e}", dir_raw.display()))?;
    let dir = fs::canonicalize(&dir_raw).unwrap_or(dir_raw);

    let lineage = previous
        .as_ref()
        .and_then(|p| p["lineage"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| dir.clone());
    let lock_path = lineage.join("owner.json");
    write_json_exclusive(
        &lineage,
        "owner.json",
        &json!({ "dir": dir, "pid": std::process::id() }),
    )?;

    let mut attempted = false;
    let mut completed = false;
    let base = json!({
        "provider": "antigravity",
        "model": model,
        "cwd": cwd,
        "lineage": lineage,
        "previous": resume_from_arg,
    });

    let outcome = (|| -> Result<Value, String> {
        let override_set: HashSet<&str> = ROUTE_OVERRIDES.iter().copied().collect();
        let mut stripped = Vec::new();
        for (k, _) in env::vars() {
            if override_set.contains(k.to_ascii_uppercase().as_str()) {
                stripped.push(k);
            }
        }

        let mut intent = base.clone();
        intent["expected"] = json!(expected);
        intent["stripped"] = json!(stripped);
        intent["requestedAt"] = json!(chrono::Utc::now().to_rfc3339());
        write_json_exclusive(&dir, "intent.json", &intent)?;

        let mut auth_cmd = Command::new("agy");
        for k in &stripped {
            auth_cmd.env_remove(k);
        }
        let mut auth_child = auth_cmd
            .args(["-p", "/usage", "--output-format", "text"])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                "Google account preflight failed; sign in with personal Google in agy and verify agy -p /usage"
            })?;
        let auth_stdout_pipe = auth_child.stdout.take();
        let auth_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut pipe) = auth_stdout_pipe {
                let _ = std::io::Read::read_to_string(&mut pipe, &mut buf);
            }
            buf
        });
        let auth_status = wait_with_timeout(&mut auth_child, Duration::from_secs(45)).map_err(|_| {
            "Google account preflight timed out after 45s; sign in with personal Google in agy and verify agy -p /usage"
        })?;
        let auth_stdout = auth_reader.join().unwrap_or_default();
        if !auth_status.success() || auth_stdout.trim().is_empty() {
            return Err(
                "Google account preflight failed; sign in with personal Google in agy and verify agy -p /usage"
                    .into(),
            );
        }
        let lower = auth_stdout.to_ascii_lowercase();
        if lower.contains("gemini api key")
            || lower.contains("gemini enterprise")
            || lower.contains("application default credentials")
        {
            return Err("Antigravity usage report indicates a different account route".into());
        }

        write_exclusive(&dir.join("prompt.txt"), prompt.as_bytes())?;

        let settings = json!({ "toolPermission": "request-review" }).to_string();
        let timeout_arg = format!("{timeout_seconds}s");
        let mut agy_args = vec![
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--model".to_string(),
            model.clone(),
            "--disable-slash-commands".to_string(),
            "--sandbox".to_string(),
            "--settings".to_string(),
            settings,
            "--print-timeout".to_string(),
            timeout_arg,
        ];
        if let Some(prev) = &previous
            && let Some(conv) = prev["conversationId"].as_str()
        {
            agy_args.push("--conversation".to_string());
            agy_args.push(conv.to_string());
        }

        let events_path = dir.join("events.jsonl");
        let stderr_path = dir.join("stderr.txt");
        let mut stdout_opts = OpenOptions::new();
        stdout_opts.write(true).create_new(true);
        let mut stderr_opts = OpenOptions::new();
        stderr_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            stdout_opts.mode(0o600);
            stderr_opts.mode(0o600);
        }
        let stdout_file = stdout_opts
            .open(&events_path)
            .map_err(|e| format!("cannot create events.jsonl: {e}"))?;
        let stderr_file = stderr_opts
            .open(&stderr_path)
            .map_err(|e| format!("cannot create stderr.txt: {e}"))?;

        let mut run_cmd = Command::new("agy");
        for k in &stripped {
            run_cmd.env_remove(k);
        }
        attempted = true;
        let mut child = run_cmd
            .args(&agy_args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("Cannot complete agy process: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            let line = format!(
                "{}\n",
                json!({ "event": "user", "message": { "content": prompt } })
            );
            stdin
                .write_all(line.as_bytes())
                .map_err(|e| format!("failed writing prompt to agy stdin: {e}"))?;
        }
        let status = wait_with_timeout(
            &mut child,
            Duration::from_secs(timeout_seconds.saturating_add(5)),
        )
        .map_err(|e| format!("Cannot complete agy process: {e}"))?;
        if !status.success() {
            return Err(
                "Antigravity exited unsuccessfully; inspect private run diagnostics".into(),
            );
        }

        let prev_id = previous
            .as_ref()
            .and_then(|p| p["conversationId"].as_str());
        let turn = read_turn(&events_path, &model, prev_id)?;
        write_exclusive(&dir.join("final.txt"), turn.response.as_bytes())?;

        let missing: Vec<PathBuf> = expected
            .iter()
            .filter(|f| {
                fs::symlink_metadata(f)
                    .map(|m| !m.is_file() || m.len() == 0)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        let has_diagnostics = fs::metadata(&stderr_path).map(|m| m.len() > 0).unwrap_or(false);
        let ok = missing.is_empty() && !has_diagnostics && !turn.tool_failed;

        let mut receipt = base.clone();
        receipt["ok"] = json!(ok);
        receipt["resumable"] = json!(true);
        receipt["conversationId"] = json!(turn.id);
        receipt["modelEvidence"] = json!("host-selected");
        receipt["authEvidence"] = json!("operator-configured profile; CLI usage check passed");
        receipt["inputEvidence"] = json!("one completed user input step");
        receipt["reviewStatus"] = json!("pending");
        receipt["hasDiagnostics"] = json!(has_diagnostics);
        receipt["toolFailed"] = json!(turn.tool_failed);
        receipt["missing"] = json!(missing);
        receipt["final"] = json!("final.txt");
        write_json_exclusive(&dir, "completion.json", &receipt)?;
        completed = true;
        Ok(receipt)
    })();

    if completed || !attempted {
        let _ = fs::remove_file(&lock_path);
    }

    match outcome {
        Ok(receipt) => {
            println!("{receipt}");
            Ok(if receipt["ok"].as_bool() == Some(true) {
                0
            } else {
                1
            })
        }
        Err(err) => {
            let mut failed = base;
            failed["ok"] = json!(false);
            failed["delivery"] = json!(if attempted { "unconfirmed" } else { "not-started" });
            failed["error"] = json!(err);
            let _ = write_json_exclusive(&dir, "completion.json", &failed);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn validates_gemini_slug_and_parses_stream_json_turn() {
        assert!(is_valid_gemini_model("gemini-4-neon"));
        assert!(is_valid_gemini_model("gemini-2.5-pro"));
        assert!(!is_valid_gemini_model("gpt-6.3-astra"));
        assert!(!is_valid_gemini_model("gemini-"));

        let dir = tempdir().unwrap();
        let events = dir.path().join("events.jsonl");
        let conv = "12345678-1234-1234-1234-123456789abc";
        fs::write(
            &events,
            format!(
                "{}\n{}\n{}\n",
                json!({"event":"init","conversation_id":conv,"init":{"model":"gemini-4-neon","permission_mode":"request-review"}}),
                json!({"event":"step_update","step_update":{"conversation_id":conv,"step_type":"user_input","state":"DONE"}}),
                json!({"event":"result","result":{"conversation_id":conv,"status":"SUCCESS","response":"Reviewed cleanly."}}),
            ),
        )
        .unwrap();

        let summary = read_turn(&events, "gemini-4-neon", None).unwrap();
        assert_eq!(summary.id, conv);
        assert_eq!(summary.response, "Reviewed cleanly.");
        assert!(!summary.tool_failed);
    }
}
