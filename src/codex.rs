use crate::provider_io::{now_iso, write_json_atomic};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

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
                    "Usage: agent-delegation codex run --task FILE --run-dir DIR [--cwd DIR] [--model ID] [--codex-home DIR] [--sandbox MODE]"
                );
                return Ok(0);
            }
            "--task" | "--run-dir" | "--cwd" | "--model" | "--codex-home" | "--sandbox" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                match arg.as_str() {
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
                    "--codex-home" => codex_home = Some(PathBuf::from(val)),
                    "--sandbox" => sandbox = val.clone(),
                    _ => unreachable!(),
                }
                i += 2;
            }
            other => return Err(format!("unknown codex argument: {other}")),
        }
    }

    if subcmd != Some("run") {
        return Err("use `agent-delegation codex run --task FILE --run-dir DIR [--cwd DIR] [--model ID]`".into());
    }

    let task_path = task_path.ok_or("--task is required")?;
    let run_dir = run_dir.ok_or("--run-dir is required")?;
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("failed to create {}: {e}", run_dir.display()))?;

    let prompt = fs::read_to_string(&task_path)
        .map_err(|e| format!("failed to read {}: {e}", task_path.display()))?;

    let effective_home = codex_home
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(default_codex_home)
        .unwrap_or_else(|| PathBuf::from(".codex"));

    // Fail-closed preflight check before launching codex exec
    let health = crate::doctor::check_codex_target_paths(
        "codex",
        None,
        model.as_deref(),
        &effective_home,
    );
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

    let final_path = run_dir.join("final.txt");
    let events_path = run_dir.join("events.jsonl");
    let stderr_path = run_dir.join("stderr.txt");
    let intent_path = run_dir.join("intent.json");
    let _ = write_json_atomic(
        &intent_path,
        &serde_json::json!({
            "provider": "codex",
            "model": model,
            "codexHome": effective_home,
            "cwd": cwd,
            "sandbox": sandbox,
            "requestedAt": now_iso(),
        }),
    );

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
    let (thread_id, tool_errors) = parse_codex_events(&events_path);
    let ok = exit_code == 0 && has_written_reply && tool_errors.is_empty();
    let completion = serde_json::json!({
        "provider": "codex",
        "model": model,
        "codexHome": effective_home,
        "cwd": cwd,
        "ok": ok,
        "resumable": false,
        "threadId": thread_id,
        "hasWrittenReply": has_written_reply,
        "toolErrors": tool_errors,
        "exitCode": exit_code,
        "final": "final.txt",
        "events": "events.jsonl",
        "stderr": "stderr.txt",
        "completedAt": now_iso(),
    });
    let _ = write_json_atomic(&run_dir.join("completion.json"), &completion);
    Ok(if ok { 0 } else if exit_code != 0 { exit_code } else { 1 })
}

fn parse_codex_events(events_path: &std::path::Path) -> (Option<String>, Vec<String>) {
    let Ok(raw) = fs::read_to_string(events_path) else {
        return (None, Vec::new());
    };
    let mut thread_id: Option<String> = None;
    let mut errors = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if thread_id.is_none() {
            if let Some(tid) = ev["thread_id"]
                .as_str()
                .or_else(|| ev["session_id"].as_str())
            {
                thread_id = Some(tid.to_string());
            }
        }
        match ev["type"].as_str() {
            Some("error") | Some("turn.failed") => {
                let msg = ev["message"]
                    .as_str()
                    .or_else(|| ev["error"]["message"].as_str())
                    .unwrap_or("codex turn error");
                errors.push(msg.to_string());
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
                    errors.push(format!("item {}: {detail}", item["status"].as_str().unwrap_or("failed")));
                }
            }
            _ => {}
        }
    }
    (thread_id, errors)
}

fn default_codex_home() -> Option<PathBuf> {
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
