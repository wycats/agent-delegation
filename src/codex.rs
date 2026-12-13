use std::{fs, path::PathBuf, process::Command};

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

    let final_path = run_dir.join("final.txt");
    let intent_path = run_dir.join("intent.json");
    let _ = fs::write(
        &intent_path,
        format!(
            "{}\n",
            serde_json::json!({
                "provider": "codex",
                "model": model,
                "codexHome": effective_home,
                "cwd": cwd,
                "sandbox": sandbox,
                "requestedAt": chrono::Utc::now().to_rfc3339(),
            })
        ),
    );

    let mut cmd = Command::new("codex");
    cmd.env("CODEX_HOME", &effective_home);
    cmd.args(["exec", "--sandbox", &sandbox, "-o"]);
    cmd.arg(&final_path);
    if let Some(m) = &model {
        cmd.args(["-m", m]);
    }
    if let Some(dir) = &cwd {
        cmd.arg("-C").arg(dir);
    }
    cmd.arg(&prompt);

    let status = cmd
        .status()
        .map_err(|e| format!("failed to launch `codex exec`: {e}"))?;
    let exit_code = status.code().unwrap_or(1);
    let has_written_reply = fs::read_to_string(&final_path)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let ok = exit_code == 0 && has_written_reply;
    let completion = serde_json::json!({
        "provider": "codex",
        "model": model,
        "codexHome": effective_home,
        "cwd": cwd,
        "ok": ok,
        "resumable": false,
        "hasWrittenReply": has_written_reply,
        "exitCode": exit_code,
        "final": "final.txt",
        "completedAt": chrono::Utc::now().to_rfc3339(),
    });
    let _ = fs::write(
        run_dir.join("completion.json"),
        format!("{}\n", completion),
    );
    Ok(exit_code)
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
