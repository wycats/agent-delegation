use crate::provider_io::{now_iso, write_json_atomic};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use uuid::Uuid;

pub fn run(
    args: &[String],
    bound_model: Option<&str>,
    bound_codex_home: Option<&str>,
) -> Result<i32, String> {
    let mut subcmd = None;
    let mut task_path: Option<PathBuf> = None;
    let mut run_dir: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut model: Option<String> = bound_model.map(str::to_owned);
    let mut codex_home: Option<PathBuf> = bound_codex_home.map(PathBuf::from);
    let mut resume_from = None;
    let mut reviewed_failure = false;
    let mut fresh_scratch = false;
    let mut sandbox = "workspace-write".to_string();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if i == 0 && !arg.starts_with("--") {
            subcmd = Some(arg.as_str());
            i += 1;
            continue;
        }
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: agent-delegation codex run --task FILE --run-dir DIR [--cwd DIR] [--model ID] [--codex-home DIR] [--sandbox MODE] [--resume-from PREVIOUS_RUN [--fresh-scratch] [--reviewed-tool-failure]]"
                );
                return Ok(0);
            }
            "--reviewed-tool-failure" => {
                reviewed_failure = true;
                i += 1;
            }
            "--fresh-scratch" => {
                fresh_scratch = true;
                i += 1;
            }
            "--resume-from" | "--task" | "--run-dir" | "--cwd" | "--model" | "--codex-home"
            | "--sandbox" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                match arg.as_str() {
                    "--resume-from" => resume_from = Some(PathBuf::from(val)),
                    "--task" => task_path = Some(PathBuf::from(val)),
                    "--run-dir" => run_dir = Some(PathBuf::from(val)),
                    "--cwd" => cwd = Some(PathBuf::from(val)),
                    "--model" => {
                        if let Some(bound) = bound_model
                            && bound != val
                        {
                            return Err(format!(
                                "target model is bound to {bound:?}; refusing conflicting --model {val:?}"
                            ));
                        }
                        model = Some(val.clone());
                    }
                    "--codex-home" => {
                        if bound_codex_home.is_some_and(|bound| Path::new(bound) != Path::new(val))
                        {
                            return Err("refusing to override bound Codex home".into());
                        }
                        codex_home = Some(PathBuf::from(val));
                    }
                    "--sandbox" => sandbox = val.clone(),
                    _ => unreachable!(),
                }
                i += 2;
            }
            other => return Err(format!("unknown codex argument: {other}")),
        }
    }

    if subcmd != Some("run") {
        return Err(
            "use `agent-delegation codex run --task FILE --run-dir DIR [--cwd DIR] [--model ID]`"
                .into(),
        );
    }

    let task_path = task_path.ok_or("--task is required")?;
    let run_dir = run_dir.ok_or("--run-dir is required")?;
    if (fresh_scratch || reviewed_failure) && resume_from.is_none() {
        return Err("Codex continuation options require --resume-from".into());
    }

    let prompt = fs::read_to_string(&task_path)
        .map_err(|e| format!("failed to read {}: {e}", task_path.display()))?;

    let effective_home = codex_home
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(default_codex_home)
        .unwrap_or_else(|| PathBuf::from(".codex"));
    // Persist the caller's interpretation of relative paths before Codex changes workspace.
    let absolute = |path: PathBuf| {
        std::path::absolute(&path)
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))
    };
    let cwd = cwd.map(absolute).transpose()?;
    let effective_home = absolute(effective_home)?;

    // Fail-closed preflight check before launching codex exec
    let health =
        crate::doctor::check_codex_target_paths("codex", None, model.as_deref(), &effective_home);
    if !health.ready {
        return Err(format!(
            "codex preflight failed ({}): {}",
            health.reason.as_deref().unwrap_or("unready"),
            health.remediation.as_deref().unwrap_or("check CODEX_HOME")
        ));
    }

    if !matches!(
        sandbox.as_str(),
        "read-only" | "workspace-write" | "danger-full-access"
    ) {
        return Err(format!(
            "invalid --sandbox {sandbox:?}; expected read-only, workspace-write, or danger-full-access"
        ));
    }

    let resume_id = if let Some(prior) = &resume_from {
        let id = predecessor_thread(
            prior,
            model.as_deref(),
            &effective_home,
            cwd.as_deref(),
            &sandbox,
            fresh_scratch.then_some(run_dir.as_path()),
            reviewed_failure,
        )?;
        if let Some(parent) = run_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create attempt parent: {e}"))?;
        }
        fs::create_dir(&run_dir)
            .map_err(|e| format!("Codex resume requires a fresh run directory: {e}"))?;
        Some(id)
    } else {
        fs::create_dir_all(&run_dir)
            .map_err(|e| format!("failed to create {}: {e}", run_dir.display()))?;
        None
    };

    let final_path = run_dir.join("final.txt");
    let events_path = run_dir.join("events.jsonl");
    let stderr_path = run_dir.join("stderr.txt");
    let intent_path = run_dir.join("intent.json");
    write_json_atomic(
        &intent_path,
        &serde_json::json!({
            "provider": "codex",
            "model": model,
            "codexHome": effective_home,
            "cwd": cwd,
            "sandbox": sandbox,
            "resumedThreadId": resume_id,
            "requestedAt": now_iso(),
        }),
    )?;

    let stdout_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&events_path)
        .map_err(|e| format!("failed to open {}: {e}", events_path.display()))?;
    let stderr_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&stderr_path)
        .map_err(|e| format!("failed to open {}: {e}", stderr_path.display()))?;

    let mut cmd = Command::new("codex");
    cmd.env("CODEX_HOME", &effective_home);
    // `-a never` is a top-level codex flag (must precede `exec`), and passing the
    // prompt over stdin (`-`) avoids Windows `.cmd` newline mangling and non-TTY hangs.
    cmd.args([
        "-a",
        "never",
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--sandbox",
        &sandbox,
        "-o",
    ]);
    cmd.arg(&final_path);
    if let Some(m) = &model {
        cmd.args(["-m", m]);
    }
    if let Some(dir) = &cwd {
        cmd.arg("-C").arg(dir);
    }
    if let Some(id) = &resume_id {
        cmd.arg("resume").arg(id);
    }
    cmd.arg("-");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch `codex exec`: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(prompt.as_bytes())
            .map_err(|e| format!("failed to write prompt to `codex exec` stdin: {e}"))?;
    }
    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for `codex exec`: {e}"))?;
    let exit_code = status.code().unwrap_or(1);
    let has_written_reply = fs::read_to_string(&final_path)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    // Inspect JSONL events to detect rejected tool calls / error turns and capture thread ID.
    let events = parse_codex_events(&events_path).unwrap_or_else(|error| Events {
        turn_failed: true,
        failures: vec![EventFailure {
            detail: error,
            search_miss: false,
            probe_miss: false,
            legacy_pr21_miss: false,
        }],
        ..Events::default()
    });
    let thread_id = &events.thread_id;
    let mut tool_errors = events.tool_errors(exit_code == 0 && has_written_reply);
    if let Some(expected) = &resume_id {
        if thread_id.as_ref() != Some(expected) || !events.completed {
            tool_errors
                .push("resumed turn did not confirm the original Codex thread and completion");
        }
    } else if !events.completed && !events.turn_failed {
        tool_errors.push("codex turn did not emit turn.completed");
    }
    let ok = exit_code == 0 && has_written_reply && events.completed && tool_errors.is_empty();
    let completion = serde_json::json!({
        "provider": "codex",
        "model": model,
        "codexHome": effective_home,
        "cwd": cwd,
        "ok": ok,
        "resumable": ok && thread_id.is_some() && events.completed && model.is_some() && cwd.is_some(),
        "threadId": thread_id,
        "hasWrittenReply": has_written_reply,
        "toolErrors": tool_errors,
        "exitCode": exit_code,
        "final": "final.txt",
        "events": "events.jsonl",
        "stderr": "stderr.txt",
        "completedAt": now_iso(),
    });
    write_json_atomic(&run_dir.join("completion.json"), &completion)?;
    if !ok && resume_id.is_some() {
        eprintln!("Codex resume failed; see completion.json for thread identity and tool errors");
    }
    Ok(if ok {
        0
    } else if exit_code != 0 {
        exit_code
    } else {
        1
    })
}

fn evidence_file(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let path = dir.join(name);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "missing or unsafe Codex evidence: {}",
            path.display()
        ));
    }
    Ok(path)
}

fn receipt(dir: &Path, name: &str) -> Result<Value, String> {
    let file = fs::File::open(evidence_file(dir, name)?).map_err(|e| e.to_string())?;
    serde_json::from_reader(file).map_err(|e| format!("invalid {name}: {e}"))
}

fn predecessor_thread(
    prior: &Path,
    model: Option<&str>,
    home: &Path,
    cwd: Option<&Path>,
    sandbox: &str,
    scratch_run: Option<&Path>,
    reviewed_failure: bool,
) -> Result<String, String> {
    let cwd = cwd
        .filter(|p| p.is_absolute() && p.is_dir())
        .ok_or("Codex resume requires an explicit absolute workspace")?;
    let model = model
        .filter(|m| !m.trim().is_empty())
        .ok_or("Codex resume requires a pinned model")?;
    if !home.is_absolute() || !home.is_dir() {
        return Err("Codex resume requires an absolute Codex home".into());
    }
    if !fs::symlink_metadata(prior).is_ok_and(|m| m.is_dir()) {
        return Err("missing or unsafe Codex predecessor directory".into());
    }
    let intent = receipt(prior, "intent.json")?;
    let completion = receipt(prior, "completion.json")?;
    let expected_cwd = if let Some(run) = scratch_run {
        let scratch = |dir: &Path| -> Result<PathBuf, String> {
            let parent = dir.parent().ok_or("missing scratch attempt parent")?;
            let expected = fs::canonicalize(parent)
                .map_err(|e| e.to_string())?
                .join("scratch");
            if !fs::symlink_metadata(&expected).is_ok_and(|m| m.is_dir()) {
                return Err("missing or unsafe attempt scratch workspace".into());
            }
            Ok(expected)
        };
        if fs::canonicalize(cwd).map_err(|e| e.to_string())? != scratch(run)? {
            return Err("Codex scratch workspace is outside new attempt".into());
        }
        scratch(prior)?
    } else {
        cwd.to_owned()
    };

    let expected_cwd = fs::canonicalize(&expected_cwd)
        .map_err(|e| format!("cannot resolve expected workspace: {e}"))?;
    for record in [&intent, &completion] {
        if record["provider"] != "codex"
            || record["model"] != model
            || record["codexHome"] != json!(home)
        {
            return Err("predecessor provider, model or Codex home mismatch".into());
        }
        let recorded = record["cwd"]
            .as_str()
            .map(Path::new)
            .filter(|p| p.is_absolute())
            .ok_or("missing predecessor workspace")?;
        if fs::canonicalize(recorded)
            .map_err(|e| format!("cannot resolve predecessor workspace: {e}"))?
            != expected_cwd
        {
            return Err("predecessor workspace mismatch".into());
        }
    }
    let reply =
        fs::read_to_string(evidence_file(prior, "final.txt")?).map_err(|e| e.to_string())?;
    if intent["sandbox"] != sandbox
        || completion["ok"] != !reviewed_failure
        || completion["exitCode"] != 0
        || completion["hasWrittenReply"] != true
        || completion["events"] != "events.jsonl"
        || completion["final"] != "final.txt"
        || reply.trim().is_empty()
    {
        return Err("unsuccessful or incompatible Codex predecessor receipts".into());
    }
    // v0.4.3 always wrote resumable=false. Independently verify its native evidence.
    let events = parse_codex_events(&evidence_file(prior, "events.jsonl")?)?;
    let id = events
        .thread_id
        .as_deref()
        .ok_or("missing predecessor thread.started UUID")?;
    let current_errors = events.tool_errors(true);
    let legacy_v045_errors = events.legacy_v045_tool_errors(true);
    let legacy_pr21_errors = events.legacy_pr21_tool_errors(true);
    // Older runners included every failed item (v0.4.3), only discounted
    // grep/rg misses (v0.4.4/v0.4.5), or discounted grep/rg + wrapped/chained
    // probes (PR #21). Board may explicitly review that failed receipt. Require
    // the entire list in order against any supported epoch.
    let matches_receipt = |errors: &[&str]| {
        reviewed_failure != errors.is_empty() && completion["toolErrors"] == json!(errors)
    };
    if completion["threadId"] != id
        || !events.completed
        || events.turn_failed
        || !(matches_receipt(&current_errors)
            || (reviewed_failure && matches_receipt(&legacy_pr21_errors))
            || (reviewed_failure && matches_receipt(&legacy_v045_errors))
            || (reviewed_failure && matches_receipt(&events.tool_errors(false))))
        || (!intent["resumedThreadId"].is_null() && intent["resumedThreadId"] != id)
    {
        return Err("predecessor completion and event evidence disagree".into());
    }
    verify_rollout(home, id, reply.trim())?;
    Ok(id.to_owned())
}

// Match Codex's active sessions/YYYY/MM/DD/rollout-...-UUID.jsonl layout.
fn verify_rollout(home: &Path, id: &str, reply: &str) -> Result<(), String> {
    let root = home.join("sessions");
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
        return Err("missing or unsafe Codex sessions directory".into());
    }
    let mut dirs = vec![root];
    for width in [4, 2, 2] {
        let mut next = Vec::new();
        for dir in dirs {
            for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.len() == width
                    && name.bytes().all(|b| b.is_ascii_digit())
                    && entry.file_type().map_err(|e| e.to_string())?.is_dir()
                {
                    next.push(entry.path());
                }
            }
        }
        dirs = next;
    }
    let suffix = format!("-{id}.jsonl");
    let mut found = false;
    for day in dirs {
        for entry in fs::read_dir(day).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("rollout-") || !name.ends_with(&suffix) {
                continue;
            }
            if found || !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                return Err("ambiguous or unsafe Codex rollout".into());
            }
            let file = fs::File::open(entry.path()).map_err(|e| e.to_string())?;
            verify_rollout_history(BufReader::new(file), id, reply)?;
            found = true;
        }
    }
    if !found {
        return Err("missing persisted Codex rollout".into());
    }
    Ok(())
}

fn verify_rollout_history(reader: impl BufRead, id: &str, reply: &str) -> Result<(), String> {
    let mut numbered = false;
    let mut turn_id = None;
    let mut saw_input = false;
    let mut saw_answer = false;
    let mut completed = false;
    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        let record: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid Codex rollout: {e}"))?;
        let payload = &record["payload"];
        if !record["timestamp"].is_string() || !record["type"].is_string() || !payload.is_object() {
            return Err("invalid Codex rollout record".into());
        }
        // Recent Mac rollouts number every persisted record, including tool history.
        if index == 0 {
            numbered = record.get("ordinal").is_some();
        }
        if numbered && record["ordinal"].as_u64() != Some(index as u64) {
            return Err("missing or out-of-order Codex rollout record".into());
        }
        if index == 0 {
            if record["type"] != "session_meta" || payload["id"] != id {
                return Err("Codex rollout identity mismatch".into());
            }
            continue;
        }
        match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("turn_started" | "task_started")) => {
                turn_id = payload["turn_id"].as_str().map(str::to_owned);
                saw_input = false;
                saw_answer = false;
                completed = false;
            }
            (Some("compacted"), _)
            | (Some("event_msg"), Some("thread_rolled_back" | "turn_aborted")) => {
                // The preceding messages may no longer be in the replayed history.
                saw_input = false;
                saw_answer = false;
                completed = false;
            }
            (Some("response_item"), Some("message")) => {
                // Only response items supply replayable messages. Display events alone cannot.
                match payload["role"].as_str() {
                    Some("user") => {
                        saw_input = message_text(payload, "input_text")
                            .is_some_and(|s| !s.trim().is_empty());
                        saw_answer = false;
                        completed = false;
                    }
                    Some("assistant") => {
                        saw_answer = saw_input
                            && (payload["phase"].is_null() || payload["phase"] == "final_answer")
                            && message_text(payload, "output_text")
                                .is_some_and(|s| s.trim() == reply);
                        completed = false;
                    }
                    _ => {}
                }
            }
            (Some("event_msg"), Some("turn_complete" | "task_complete")) => {
                completed = saw_answer
                    && turn_id.is_some()
                    && turn_id.as_deref() == payload["turn_id"].as_str()
                    && payload["last_agent_message"].as_str().map(str::trim) == Some(reply);
            }
            _ => {}
        }
    }
    if !completed {
        return Err("Codex rollout lacks the completed predecessor conversation".into());
    }
    Ok(())
}

fn message_text(message: &Value, kind: &str) -> Option<String> {
    message["content"]
        .as_array()?
        .iter()
        .map(|part| {
            if part["type"] == kind {
                part["text"].as_str()
            } else {
                None
            }
        })
        .collect()
}

struct EventFailure {
    detail: String,
    search_miss: bool,
    probe_miss: bool,
    legacy_pr21_miss: bool,
}

#[derive(Default)]
struct Events {
    thread_id: Option<String>,
    completed: bool,
    turn_failed: bool,
    failures: Vec<EventFailure>,
}

impl Events {
    fn tool_errors(&self, successful_process_and_reply: bool) -> Vec<&str> {
        let completed = successful_process_and_reply && self.completed && !self.turn_failed;
        self.failures
            .iter()
            .filter(|failure| !(completed && (failure.search_miss || failure.probe_miss)))
            .map(|failure| failure.detail.as_str())
            .collect()
    }

    fn legacy_v045_tool_errors(&self, successful_process_and_reply: bool) -> Vec<&str> {
        let completed = successful_process_and_reply && self.completed && !self.turn_failed;
        self.failures
            .iter()
            .filter(|failure| !(completed && failure.search_miss))
            .map(|failure| failure.detail.as_str())
            .collect()
    }

    fn legacy_pr21_tool_errors(&self, successful_process_and_reply: bool) -> Vec<&str> {
        let completed = successful_process_and_reply && self.completed && !self.turn_failed;
        self.failures
            .iter()
            .filter(|failure| !(completed && failure.legacy_pr21_miss))
            .map(|failure| failure.detail.as_str())
            .collect()
    }
}

fn parse_codex_events(events_path: &Path) -> Result<Events, String> {
    let file = fs::File::open(events_path).map_err(|e| e.to_string())?;
    let mut thread_id = None;
    let mut failures = Vec::new();
    let mut completed = false;
    let mut turn_failed = false;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let ev: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid Codex event log: {e}"))?;
        match ev["type"].as_str() {
            Some("thread.started") => {
                let id = ev["thread_id"]
                    .as_str()
                    .ok_or("missing thread.started ID")?;
                let uuid = Uuid::parse_str(id).map_err(|_| "invalid thread.started UUID")?;
                if id != uuid.to_string() || thread_id.is_some() {
                    return Err("invalid or ambiguous thread.started UUID".into());
                }
                thread_id = Some(id.to_owned());
            }
            Some("turn.started") => completed = false,
            Some("turn.completed") => completed = true,
            Some("error") | Some("turn.failed") => {
                turn_failed = true;
                let msg = ev["message"]
                    .as_str()
                    .or_else(|| ev["error"]["message"].as_str())
                    .unwrap_or("codex turn error");
                failures.push(EventFailure {
                    detail: msg.to_owned(),
                    search_miss: false,
                    probe_miss: false,
                    legacy_pr21_miss: false,
                });
            }
            Some("item.completed") => {
                let item = &ev["item"];
                if item["status"].as_str() == Some("failed")
                    || item["status"].as_str() == Some("declined")
                {
                    let detail = item["error"]
                        .as_str()
                        .or_else(|| item["type"].as_str())
                        .unwrap_or("tool execution rejected");
                    failures.push(EventFailure {
                        search_miss: search_no_match(item),
                        probe_miss: command_probe_miss(item),
                        legacy_pr21_miss: legacy_pr21_search_or_probe_miss(item),
                        detail: format!(
                            "item {}: {detail}",
                            item["status"].as_str().unwrap_or("failed")
                        ),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(Events {
        thread_id,
        completed,
        turn_failed,
        failures,
    })
}

fn is_empty_exit1_command(item: &Value) -> bool {
    item["type"] == "command_execution"
        && item["status"] == "failed"
        && item["exit_code"] == 1
        && item["error"].is_null()
        && item["aggregated_output"] == ""
}

fn unwrap_shell_script(command: &str) -> &str {
    if let Some(argv) = literal_argv(command)
        && let [shell, flag, script] = argv.as_slice()
        && matches!(
            shell.as_str(),
            "sh" | "/bin/sh" | "bash" | "/bin/bash" | "zsh" | "/bin/zsh"
        )
        && matches!(flag.as_str(), "-c" | "-lc")
        && let Some(pos) = command.find(script.as_str())
    {
        return &command[pos..pos + script.len()];
    }
    command
}

fn search_no_match(item: &Value) -> bool {
    if !is_empty_exit1_command(item) {
        return false;
    }
    let Some(mut argv) = item["command"].as_str().and_then(literal_argv) else {
        return false;
    };
    // Codex renders the shell and its script as argv, e.g. /bin/zsh -lc "rg ...".
    if let [shell, flag, script] = argv.as_slice()
        && matches!(
            shell.as_str(),
            "sh" | "/bin/sh" | "bash" | "/bin/bash" | "zsh" | "/bin/zsh"
        )
        && matches!(flag.as_str(), "-c" | "-lc")
    {
        let Some(inner) = literal_argv(script) else {
            return false;
        };
        argv = inner;
    }
    matches!(argv.split_first(), Some((program, args)) if !args.is_empty()
        && matches!(program.as_str(), "grep" | "/usr/bin/grep" | "/bin/grep" |
            "rg" | "/usr/bin/rg" | "/usr/local/bin/rg" | "/opt/homebrew/bin/rg"))
}

fn command_probe_miss(item: &Value) -> bool {
    if !is_empty_exit1_command(item) {
        return false;
    }
    let Some(command) = item["command"].as_str() else {
        return false;
    };
    let script = if let Some(argv) = literal_argv(command)
        && let [shell, flag, inner] = argv.as_slice()
        && matches!(
            shell.as_str(),
            "sh" | "/bin/sh" | "bash" | "/bin/bash" | "zsh" | "/bin/zsh"
        )
        && matches!(flag.as_str(), "-c" | "-lc")
    {
        inner.clone()
    } else {
        unwrap_shell_script(command).to_owned()
    };
    is_empty_command_existence_probe(&script)
}

fn legacy_pr21_search_or_probe_miss(item: &Value) -> bool {
    if !is_empty_exit1_command(item) {
        return false;
    }
    let is_pr21_probe = |script: &str| {
        let parts: Vec<&str> = script.split("||").map(str::trim).collect();
        !parts.is_empty()
            && parts.iter().all(|part| {
                let Some(argv) = literal_argv(part) else {
                    return false;
                };
                matches!(
                    argv.as_slice(),
                    [cmd, flag, name] if cmd == "command" && flag == "-v" && !name.is_empty()
                ) || matches!(
                    argv.as_slice(),
                    [cmd, name]
                        if matches!(cmd.as_str(), "which" | "/usr/bin/which") && !name.is_empty()
                )
            })
    };
    let Some(mut argv) = item["command"].as_str().and_then(literal_argv) else {
        return item["command"].as_str().is_some_and(is_pr21_probe);
    };
    if let [shell, flag, script] = argv.as_slice()
        && matches!(
            shell.as_str(),
            "sh" | "/bin/sh" | "bash" | "/bin/bash" | "zsh" | "/bin/zsh"
        )
        && matches!(flag.as_str(), "-c" | "-lc")
    {
        if is_pr21_probe(script) {
            return true;
        }
        let Some(inner) = literal_argv(script) else {
            return false;
        };
        argv = inner;
    }
    matches!(argv.split_first(), Some((program, args)) if !args.is_empty()
        && matches!(program.as_str(), "grep" | "/usr/bin/grep" | "/bin/grep" |
            "rg" | "/usr/bin/rg" | "/usr/local/bin/rg" | "/opt/homebrew/bin/rg" |
            "which" | "/usr/bin/which"))
}

fn is_empty_command_existence_probe(script: &str) -> bool {
    let parts: Vec<&str> = script.split("||").map(str::trim).collect();
    !parts.is_empty()
        && parts.iter().all(|part| {
            let Some(argv) = literal_argv(part) else {
                return false;
            };
            match argv.as_slice() {
                [cmd, flag, rest @ ..] if cmd == "command" && flag == "-v" && !rest.is_empty() => {
                    true
                }
                [cmd, rest @ ..]
                    if matches!(cmd.as_str(), "which" | "/usr/bin/which") && !rest.is_empty() =>
                {
                    true
                }
                _ => false,
            }
        })
}

// shlex decodes quoted words, but does not parse pipelines, redirections or
// substitutions. Accept only literal arguments so exit 1 belongs to the search.
fn literal_argv(command: &str) -> Option<Vec<String>> {
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\n' | '\r' | '\0') => return None,
            (Some(q), c) if c == q => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                if matches!(chars.next(), None | Some('\n' | '\r' | '\0')) {
                    return None;
                }
            }
            (_, '$' | '`') => return None,
            (Some('"'), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, c) if c.is_alphanumeric() || " \t_.,:/@%+=-".contains(c) => {}
            _ => return None,
        }
    }
    shlex::split(command)
}

pub(crate) fn default_codex_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(|h| PathBuf::from(h).join(".codex"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
    }
}
