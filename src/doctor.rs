use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub version: String,
    pub config_path: Option<String>,
    pub config_exists: bool,
    pub config_error: Option<String>,
    pub targets: Vec<TargetHealth>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_in: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TargetUsage {
    pub source: String,
    pub windows: Vec<UsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetHealth {
    pub name: String,
    pub backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub ready: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TargetUsage>,
    pub details: Value,
}

#[derive(Debug, Deserialize)]
struct LooseConfig {
    #[serde(default)]
    targets: BTreeMap<String, LooseTarget>,
}

#[derive(Debug, Deserialize)]
struct LooseTarget {
    backend: String,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    auth_method: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    user_data_dir: Option<String>,
    #[serde(default)]
    codex_home: Option<String>,
    #[serde(default)]
    assignment: Option<LooseAssignment>,
}

#[derive(Debug, Deserialize)]
struct LooseAssignment {
    config: PathBuf,
    receipt: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CodexConfig {
    #[serde(default)]
    model_provider: Option<String>,
    #[serde(default)]
    model_providers: BTreeMap<String, CodexModelProvider>,
}

#[derive(Debug, Deserialize)]
struct CodexModelProvider {
    #[serde(default)]
    env_key: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
}

pub fn run(config_path: Option<&Path>, target_filter: Option<&str>, json_output: bool) -> Result<String, String> {
    let resolved_path = match config_path {
        Some(p) => Some(p.to_path_buf()),
        None => default_config_path(),
    };

    let (config_exists, config_error, targets_map) = match &resolved_path {
        Some(path) if path.exists() => match fs::read_to_string(path) {
            Ok(raw) => match toml::from_str::<LooseConfig>(&raw) {
                Ok(parsed) => (true, None, parsed.targets),
                Err(err) => (true, Some(format!("invalid {}: {}", path.display(), err.message())), BTreeMap::new()),
            },
            Err(err) => (true, Some(format!("cannot read {}: {err}", path.display())), BTreeMap::new()),
        },
        Some(_) => (false, None, BTreeMap::new()),
        None => (false, Some("could not determine default targets.toml path".into()), BTreeMap::new()),
    };

    let mut targets = Vec::new();
    for (name, target) in targets_map {
        if let Some(filter) = target_filter
            && name != filter
        {
            continue;
        }
        let health = check_target(&name, &target, resolved_path.as_deref());
        targets.push(health);
    }

    if let Some(filter) = target_filter
        && targets.is_empty()
        && config_error.is_none()
    {
        return Err(format!("target {filter:?} not found in targets.toml"));
    }

    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_path: resolved_path.map(|p| p.display().to_string()),
        config_exists,
        config_error,
        targets,
    };

    if json_output {
        serde_json::to_string_pretty(&report).map_err(|e| format!("failed to serialize doctor report: {e}"))
    } else {
        Ok(format_human_report(&report))
    }
}

fn default_config_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("AGENT_DELEGATION_CONFIG") {
        return Some(PathBuf::from(path));
    }
    #[cfg(windows)]
    let root = env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let root = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
    root.map(|r| r.join("agent-delegation").join("targets.toml"))
}

fn check_target(name: &str, target: &LooseTarget, config_path: Option<&Path>) -> TargetHealth {
    match target.backend.as_str() {
        "ahp" => check_ahp_target(name, target, config_path),
        "claude" => check_claude_target(name, target),
        "google" => check_google_target(name, target),
        "codex" => check_codex_target(name, target),
        other => TargetHealth {
            name: name.to_string(),
            backend: other.to_string(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!("unsupported_backend:{other}")),
            remediation: Some("Use backend = \"ahp\" | \"claude\" | \"google\" | \"codex\"".into()),
            usage: None,
            details: json!({}),
        },
    }
}

fn check_ahp_target(name: &str, target: &LooseTarget, config_path: Option<&Path>) -> TargetHealth {
    let saved_chat = target.assignment.as_ref().and_then(|saved| {
        let dir = config_path.and_then(Path::parent)?;
        crate::assignment::saved_chat(&dir.join(&saved.config), &dir.join(&saved.receipt)).ok()
    });
    let code_bin = saved_chat
        .as_ref()
        .and_then(|c| c.code.as_deref())
        .or(target.code.as_deref())
        .unwrap_or("code");
    let effective_user_data_dir = saved_chat
        .as_ref()
        .and_then(|c| c.user_data_dir.as_deref())
        .or(target.user_data_dir.as_deref());
    let mut cmd = Command::new(code_bin);
    cmd.args(["agent", "ps", "--all", "--json"]);
    if let Some(profile) = effective_user_data_dir {
        cmd.args(["--user-data-dir", profile]);
    }
    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) => {
            return TargetHealth {
                name: name.to_string(),
                backend: "ahp".into(),
                domain: target.domain.clone(),
                model: target.model.clone(),
                ready: false,
                status: "degraded".into(),
                reason: Some("vscode_cli_missing".into()),
                remediation: Some(format!("Ensure `{code_bin}` is on PATH and VS Code is installed ({err}).")),
                usage: None,
                details: json!({ "code": code_bin }),
            };
        }
    };

    if !output.status.success() {
        return TargetHealth {
            name: name.to_string(),
            backend: "ahp".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("vscode_ps_failed".into()),
            remediation: Some("Open VS Code so an Agent Host editor instance is running.".into()),
            usage: None,
            details: json!({
                "code": code_bin,
                "exitCode": output.status.code(),
            }),
        };
    }

    let hosts: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let instance_id = hosts
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|h| h["host"]["instanceId"].as_str())
        .map(str::to_owned);

    let Some(instance_id) = instance_id else {
        return TargetHealth {
            name: name.to_string(),
            backend: "ahp".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("no_live_editor".into()),
            remediation: Some("Open a VS Code window so the Agent Host is active.".into()),
            usage: None,
            details: json!({ "code": code_bin }),
        };
    };

    let effective_model = target
        .model
        .clone()
        .or_else(|| saved_chat.as_ref().map(|c| c.model.clone()));

    // Check first-party vscode-vercel status.json if this target uses a vscode-vercel model.
    let uses_vscode_vercel = effective_model
        .as_deref()
        .is_some_and(|m| m.starts_with("vscode-vercel/"));
    if uses_vscode_vercel {
        let Some(status_path) = vscode_vercel_status_path(effective_user_data_dir) else {
            return TargetHealth {
                name: name.to_string(),
                backend: "ahp".into(),
                domain: target.domain.clone(),
                model: effective_model,
                ready: false,
                status: "unknown".into(),
                reason: Some("provider_status_path_unknown".into()),
                remediation: Some(
                    "Set user_data_dir on the target or ensure VS Code globalStorage is accessible.".into(),
                ),
                usage: None,
                details: json!({ "instanceId": instance_id }),
            };
        };
        match fs::read_to_string(&status_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            None => {
                return TargetHealth {
                    name: name.to_string(),
                    backend: "ahp".into(),
                    domain: target.domain.clone(),
                    model: effective_model,
                    ready: false,
                    status: "unknown".into(),
                    reason: Some("provider_status_missing".into()),
                    remediation: Some(
                        "Reload VS Code with the updated vscode-vercel extension so it writes status.json.".into(),
                    ),
                    usage: None,
                    details: json!({
                        "instanceId": instance_id,
                        "statusPath": status_path.display().to_string(),
                    }),
                };
            }
            Some(parsed) => {
                if parsed["schemaVersion"].as_u64() != Some(1) {
                    return TargetHealth {
                        name: name.to_string(),
                        backend: "ahp".into(),
                        domain: target.domain.clone(),
                        model: effective_model,
                        ready: false,
                        status: "unknown".into(),
                        reason: Some("provider_status_schema_unsupported".into()),
                        remediation: Some("Update agent-delegation or vscode-vercel to matching status.json v1.".into()),
                        usage: None,
                        details: json!({
                            "instanceId": instance_id,
                            "statusPath": status_path.display().to_string(),
                        }),
                    };
                }
                let ready = parsed["ready"].as_bool().unwrap_or(false);
                if !ready {
                    let action = parsed["requiredAction"]
                        .as_str()
                        .or_else(|| parsed["accountState"].as_str())
                        .unwrap_or("configure");
                    return TargetHealth {
                        name: name.to_string(),
                        backend: "ahp".into(),
                        domain: target.domain.clone(),
                        model: effective_model,
                        ready: false,
                        status: "degraded".into(),
                        reason: Some(format!("provider_unconfigured:{action}")),
                        remediation: Some(
                            "Run 'Vercel: Configure' in VS Code (and set vscode-vercel.defaultBillingTeamId for unlinked workspaces).".into(),
                        ),
                        usage: None,
                        details: json!({
                            "instanceId": instance_id,
                            "statusPath": status_path.display().to_string(),
                            "providerStatus": parsed,
                        }),
                    };
                }
            }
        }
    }

    TargetHealth {
        name: name.to_string(),
        backend: "ahp".into(),
        domain: target.domain.clone(),
        model: effective_model,
        ready: true,
        status: "ready".into(),
        reason: None,
        remediation: None,
        usage: None,
        details: json!({
            "code": code_bin,
            "instanceId": instance_id,
            "vscodeVercelStatusChecked": uses_vscode_vercel,
        }),
    }
}

fn vscode_vercel_status_path(user_data_dir: Option<&str>) -> Option<PathBuf> {
    let base = if let Some(dir) = user_data_dir {
        PathBuf::from(dir)
    } else {
        #[cfg(target_os = "macos")]
        {
            env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/Code"))?
        }
        #[cfg(windows)]
        {
            env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Code"))?
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?
                .join("Code")
        }
    };
    Some(
        base.join("User")
            .join("globalStorage")
            .join("wycats.vscode-vercel")
            .join("status.json"),
    )
}

fn check_claude_target(name: &str, target: &LooseTarget) -> TargetHealth {
    if let Some(m) = target.model.as_deref()
        && !crate::claude::is_valid_claude_model(m)
    {
        return TargetHealth {
            name: name.to_string(),
            backend: "claude".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!("invalid_model_slug:{m}")),
            remediation: Some(format!(
                "Target {name:?} uses model {m:?}, which is not an explicit `claude-*` slug."
            )),
            usage: None,
            details: json!({ "model": m }),
        };
    }

    // Sanitize billing env vars identically to execution so auth status reflects execution auth.
    let claude_bin = crate::claude::default_claude_bin();
    let mut cmd = Command::new(&claude_bin);
    for key in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        cmd.env_remove(key);
    }
    let output = match cmd.args(["auth", "status"]).output() {
        Ok(out) => out,
        Err(err) => {
            return TargetHealth {
                name: name.to_string(),
                backend: "claude".into(),
                domain: target.domain.clone(),
                model: target.model.clone(),
                ready: false,
                status: "degraded".into(),
                reason: Some("claude_cli_missing".into()),
                remediation: Some(format!(
                    "Install Claude Code CLI ({claude_bin}) on PATH ({err})."
                )),
                usage: None,
                details: json!({}),
            };
        }
    };

    if !output.status.success() {
        return TargetHealth {
            name: name.to_string(),
            backend: "claude".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("claude_auth_status_failed".into()),
            remediation: Some("Run `claude auth login` to sign in with first-party Claude.ai.".into()),
            usage: None,
            details: json!({ "exitCode": output.status.code() }),
        };
    }

    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let logged_in = parsed["loggedIn"].as_bool().unwrap_or(false);
    let auth_method = parsed["authMethod"].as_str().unwrap_or("unknown");
    let api_provider = parsed["apiProvider"].as_str().unwrap_or("unknown");

    if !logged_in {
        return TargetHealth {
            name: name.to_string(),
            backend: "claude".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("claude_not_logged_in".into()),
            remediation: Some("Run `claude auth login` to sign in.".into()),
            usage: None,
            details: parsed,
        };
    }

    // Match claude.rs unconditionally: only first-party claude.ai subscription auth is supported.
    if let Some(configured) = target.auth_method.as_deref()
        && configured != "claude.ai"
    {
        return TargetHealth {
            name: name.to_string(),
            backend: "claude".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!("unsupported_auth_method:{configured}")),
            remediation: Some(
                "Claude runner only supports first-party `claude.ai` subscription auth; remove unsupported `auth_method` override."
                    .into(),
            ),
            usage: None,
            details: parsed,
        };
    }

    if auth_method != "claude.ai" || api_provider != "firstParty" {
        return TargetHealth {
            name: name.to_string(),
            backend: "claude".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!(
                "auth_method_mismatch:expected=claude.ai/firstParty,actual={auth_method}/{api_provider}"
            )),
            remediation: Some(format!(
                "Target {name:?} requires first-party `claude.ai` subscription auth, but `claude auth status` reports {auth_method:?}/{api_provider:?}. Sign in with `claude auth login`."
            )),
            usage: None,
            details: parsed,
        };
    }

    TargetHealth {
        name: name.to_string(),
        backend: "claude".into(),
        domain: target.domain.clone(),
        model: target.model.clone(),
        ready: true,
        status: "ready".into(),
        reason: None,
        remediation: None,
        usage: None,
        details: json!({
            "loggedIn": logged_in,
            "authMethod": auth_method,
            "apiProvider": api_provider,
        }),
    }
}

fn check_google_target(name: &str, target: &LooseTarget) -> TargetHealth {
    if let Some(m) = target.model.as_deref()
        && !crate::google::is_valid_gemini_model(m)
    {
        return TargetHealth {
            name: name.to_string(),
            backend: "google".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!("invalid_model_slug:{m}")),
            remediation: Some(format!(
                "Target {name:?} uses model {m:?}, which is not an explicit `gemini-*` slug (run `agy models`)."
            )),
            usage: None,
            details: json!({ "model": m }),
        };
    }
    let output = match Command::new("agy").arg("--version").output() {
        Ok(out) => out,
        Err(err) => {
            return TargetHealth {
                name: name.to_string(),
                backend: "google".into(),
                domain: target.domain.clone(),
                model: target.model.clone(),
                ready: false,
                status: "degraded".into(),
                reason: Some("agy_cli_missing".into()),
                remediation: Some(format!("Install Antigravity CLI (`agy`) on PATH ({err}).")),
                usage: None,
                details: json!({}),
            };
        }
    };
    if !output.status.success() {
        return TargetHealth {
            name: name.to_string(),
            backend: "google".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("agy_cli_error".into()),
            remediation: Some("Verify `agy --version` succeeds on PATH.".into()),
            usage: None,
            details: json!({ "exitCode": output.status.code() }),
        };
    }

    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let usage = probe_agy_usage();
    TargetHealth {
        name: name.to_string(),
        backend: "google".into(),
        domain: target.domain.clone(),
        model: target.model.clone(),
        ready: true,
        status: "ready".into(),
        reason: None,
        remediation: None,
        usage,
        details: json!({ "agyVersion": version }),
    }
}

fn probe_agy_usage() -> Option<TargetUsage> {
    let mut cmd = Command::new("agy");
    for key in [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_GEMINI_BASE_URL",
        "AGY_ADC_AUTH",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_GENAI_USE_VERTEXAI",
    ] {
        cmd.env_remove(key);
    }
    // Use the dedicated non-inference `agy usage --json` subcommand (never `-p /usage`,
    // which sends "/usage" to the model as a prompt).
    cmd.args(["usage", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let pipe = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut p) = pipe {
            let _ = std::io::Read::read_to_string(&mut p, &mut buf);
        }
        let _ = tx.send(buf);
    });
    let status = crate::provider_io::wait_with_timeout(
        &mut child,
        std::time::Duration::from_secs(6),
    )
    .ok()?;
    if !status.success() {
        return None;
    }
    let text = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
    parse_usage_json("agy usage", &text).or_else(|| parse_usage_text("agy usage", &text))
}

/// Parse structured JSON from `agy usage --json` when an account exposes quota windows.
fn parse_usage_json(source: &str, text: &str) -> Option<TargetUsage> {
    let parsed: Value = serde_json::from_str(text.trim()).ok()?;
    let mut windows = Vec::new();
    let items = parsed
        .get("windows")
        .and_then(Value::as_array)
        .or_else(|| parsed.get("quotas").and_then(Value::as_array))
        .or_else(|| parsed.as_array())?;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let label = obj
            .get("label")
            .or_else(|| obj.get("window"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string)?;
        let used_percent = obj
            .get("usedPercent")
            .or_else(|| obj.get("used_percent"))
            .and_then(Value::as_f64)
            .map(|v| v.round().clamp(0.0, 100.0) as u8);
        let remaining_percent = obj
            .get("remainingPercent")
            .or_else(|| obj.get("remaining_percent"))
            .and_then(Value::as_f64)
            .map(|v| v.round().clamp(0.0, 100.0) as u8)
            .or_else(|| used_percent.map(|u| 100u8.saturating_sub(u)));
        let used_percent = used_percent
            .or_else(|| remaining_percent.map(|r| 100u8.saturating_sub(r)));
        let resets_at = obj
            .get("resetsAt")
            .or_else(|| obj.get("resets_at"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let resets_in = obj
            .get("resetsIn")
            .or_else(|| obj.get("resets_in"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if used_percent.is_some() || resets_at.is_some() || resets_in.is_some() {
            windows.push(UsageWindow {
                label,
                used_percent,
                remaining_percent,
                resets_at,
                resets_in,
            });
        }
    }
    if windows.is_empty() {
        return None;
    }
    Some(TargetUsage {
        source: source.to_string(),
        windows,
        observed_at: Some(crate::provider_io::now_iso()),
    })
}

/// Best-effort parser for CLI usage/quota text lines (e.g. `5h: 78% used (resets at 2026-12-13T18:00:00Z)`
/// or `Weekly quota: 41% used, resets in 3d 4h`). Returns `None` if no window lines are present.
pub fn parse_usage_text(source: &str, text: &str) -> Option<TargetUsage> {
    let mut windows = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Only inspect the prefix before any "resets ..." clause when classifying window labels,
        // so "5h quota ... resets in 1 day" is never misclassified as daily.
        let lower_full = line.to_ascii_lowercase();
        let label_region = match lower_full.find("resets ") {
            Some(idx) => &lower_full[..idx],
            None => lower_full.as_str(),
        };
        let label = if label_region.contains("5h")
            || label_region.contains("5-hour")
            || label_region.contains("5 hour")
        {
            Some("5h")
        } else if label_region.contains("week")
            || label_region.contains("7d")
            || label_region.contains("7-day")
        {
            Some("weekly")
        } else if label_region.contains("day")
            || label_region.contains("24h")
            || label_region.contains("daily")
        {
            Some("daily")
        } else if label_region.contains("month") || label_region.contains("30d") {
            Some("monthly")
        } else {
            None
        };
        let Some(label) = label else {
            continue;
        };

        let (used_percent, remaining_percent) = extract_percent_with_direction(line);
        let (resets_at, resets_in) = extract_reset_info(line);
        if used_percent.is_some() || resets_at.is_some() || resets_in.is_some() {
            windows.push(UsageWindow {
                label: label.to_string(),
                used_percent,
                remaining_percent,
                resets_at,
                resets_in,
            });
        }
    }
    if windows.is_empty() {
        return None;
    }
    Some(TargetUsage {
        source: source.to_string(),
        windows,
        observed_at: Some(crate::provider_io::now_iso()),
    })
}

fn extract_percent_with_direction(line: &str) -> (Option<u8>, Option<u8>) {
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%' {
            let mut start = i;
            let mut seen_dot = false;
            while start > 0 {
                let prev = bytes[start - 1];
                if prev.is_ascii_digit() {
                    start -= 1;
                } else if prev == b'.' && !seen_dot && start >= 2 && bytes[start - 2].is_ascii_digit() {
                    seen_dot = true;
                    start -= 1;
                } else {
                    break;
                }
            }
            if start < i
                && let Ok(val_f) = line[start..i].parse::<f64>()
                && (0.0..=100.0).contains(&val_f)
            {
                let p = val_f.round() as u8;
                // Check the immediate token after `%` to bind direction to THIS number.
                let after = line[i + 1..].trim_start().to_ascii_lowercase();
                if after.starts_with("remaining") || after.starts_with("left") {
                    return (Some(100u8.saturating_sub(p)), Some(p));
                }
                return (Some(p), Some(100u8.saturating_sub(p)));
            }
        }
    }
    (None, None)
}

fn extract_reset_info(line: &str) -> (Option<String>, Option<String>) {
    let lower = line.to_ascii_lowercase();
    if let Some(idx) = lower.find("resets at ") {
        let rest = line[idx + "resets at ".len()..]
            .trim()
            .trim_end_matches([')', '.', ',']);
        if !rest.is_empty() {
            return (Some(rest.to_string()), None);
        }
    }
    if let Some(idx) = lower.find("resets in ") {
        let rest = line[idx + "resets in ".len()..]
            .trim()
            .trim_end_matches([')', '.', ',']);
        if !rest.is_empty() {
            return (None, Some(rest.to_string()));
        }
    }
    (None, None)
}

pub fn check_codex_target_paths(
    name: &str,
    domain: Option<&str>,
    model: Option<&str>,
    codex_home: &Path,
) -> TargetHealth {
    let config_file = codex_home.join("config.toml");
    let config = if config_file.exists() {
        let raw = match fs::read_to_string(&config_file) {
            Ok(raw) => raw,
            Err(err) => {
                return TargetHealth {
                    name: name.to_string(),
                    backend: "codex".into(),
                    domain: domain.map(str::to_owned),
                    model: model.map(str::to_owned),
                    ready: false,
                    status: "degraded".into(),
                    reason: Some("codex_config_unreadable".into()),
                    remediation: Some(format!("Cannot read {}: {err}", config_file.display())),
                    usage: None,
                    details: json!({ "codexHome": codex_home.display().to_string() }),
                };
            }
        };
        match toml::from_str::<CodexConfig>(&raw) {
            Ok(parsed) => Some(parsed),
            Err(err) => {
                return TargetHealth {
                    name: name.to_string(),
                    backend: "codex".into(),
                    domain: domain.map(str::to_owned),
                    model: model.map(str::to_owned),
                    ready: false,
                    status: "degraded".into(),
                    reason: Some("codex_config_invalid".into()),
                    remediation: Some(format!(
                        "Fix invalid TOML in {}: {}",
                        config_file.display(),
                        err.message()
                    )),
                    usage: None,
                    details: json!({ "codexHome": codex_home.display().to_string() }),
                };
            }
        }
    } else {
        None
    };

    if let Some(cfg) = &config
        && let Some(provider_name) = &cfg.model_provider
        && let Some(provider) = cfg.model_providers.get(provider_name)
        && let Some(env_key) = &provider.env_key
        && env::var(env_key).map(|v| v.trim().is_empty()).unwrap_or(true)
    {
        return TargetHealth {
            name: name.to_string(),
            backend: "codex".into(),
            domain: domain.map(str::to_owned),
            model: model.map(str::to_owned),
            ready: false,
            status: "degraded".into(),
            reason: Some(format!("missing_env_key:{env_key}")),
            remediation: Some(format!(
                "Provider {provider_name:?} requires environment variable {env_key}, which is not set in this shell (prefer VS Code AHP for Gateway targets)."
            )),
            usage: None,
            details: json!({
                "codexHome": codex_home.display().to_string(),
                "provider": provider_name,
                "envKey": env_key,
                "baseUrl": provider.base_url,
            }),
        };
    }

    // Check models_cache.json for context_window metadata to prevent compaction loops.
    if let Some(requested_model) = model {
        let cache_file = codex_home.join("models_cache.json");
        let cache_status = check_codex_model_cache(&cache_file, requested_model);
        if let Err(reason) = cache_status {
            return TargetHealth {
                name: name.to_string(),
                backend: "codex".into(),
                domain: domain.map(str::to_owned),
                model: Some(requested_model.to_string()),
                ready: false,
                status: "degraded".into(),
                reason: Some(format!("model_metadata_missing:{requested_model}")),
                remediation: Some(format!(
                    "{reason} Use a cached model slug or route through VS Code AHP to avoid context-window compaction loops."
                )),
                usage: None,
                details: json!({
                    "codexHome": codex_home.display().to_string(),
                    "modelsCache": cache_file.display().to_string(),
                }),
            };
        }
    }

    TargetHealth {
        name: name.to_string(),
        backend: "codex".into(),
        domain: domain.map(str::to_owned),
        model: model.map(str::to_owned),
        ready: true,
        status: "ready".into(),
        reason: None,
        remediation: None,
        usage: None,
        details: json!({
            "codexHome": codex_home.display().to_string(),
        }),
    }
}

fn check_codex_target(name: &str, target: &LooseTarget) -> TargetHealth {
    let codex_bin_ok = Command::new("codex").arg("--version").output().is_ok_and(|o| o.status.success());
    if !codex_bin_ok {
        return TargetHealth {
            name: name.to_string(),
            backend: "codex".into(),
            domain: target.domain.clone(),
            model: target.model.clone(),
            ready: false,
            status: "degraded".into(),
            reason: Some("codex_cli_missing".into()),
            remediation: Some("Install `codex` CLI on PATH.".into()),
            usage: None,
            details: json!({}),
        };
    }

    let codex_home = target
        .codex_home
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(|| {
            #[cfg(windows)]
            {
                env::var_os("USERPROFILE")
                    .or_else(|| env::var_os("HOME"))
                    .map(|h| PathBuf::from(h).join(".codex"))
            }
            #[cfg(not(windows))]
            {
                env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
            }
        })
        .unwrap_or_else(|| PathBuf::from(".codex"));

    check_codex_target_paths(
        name,
        target.domain.as_deref(),
        target.model.as_deref(),
        &codex_home,
    )
}

fn check_codex_model_cache(cache_file: &Path, requested_model: &str) -> Result<(), String> {
    let raw = fs::read_to_string(cache_file).map_err(|_| {
        format!(
            "Codex model cache not found at {}.",
            cache_file.display()
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| format!("Codex model cache {} is invalid JSON.", cache_file.display()))?;
    let models = parsed["models"].as_array().ok_or_else(|| {
        format!(
            "Codex model cache {} has no `models` array.",
            cache_file.display()
        )
    })?;
    let entry = models.iter().find(|m| m["slug"].as_str() == Some(requested_model));
    let Some(entry) = entry else {
        return Err(format!(
            "Model {requested_model:?} is not present in {}.",
            cache_file.display()
        ));
    };
    let context_window = entry["context_window"].as_u64().unwrap_or(0);
    if context_window == 0 {
        return Err(format!(
            "Model {requested_model:?} in {} is missing valid `context_window` metadata.",
            cache_file.display()
        ));
    }
    Ok(())
}

fn format_human_report(report: &DoctorReport) -> String {
    let mut out = format!("agent-delegation doctor (v{})\n", report.version);
    if let Some(path) = &report.config_path {
        out.push_str(&format!(
            "Config: {} ({})\n",
            path,
            if report.config_exists { "found" } else { "missing" }
        ));
    }
    if let Some(err) = &report.config_error {
        out.push_str(&format!("Config error: {err}\n"));
    }
    if report.targets.is_empty() {
        out.push_str("Targets: (none)\n");
    } else {
        for t in &report.targets {
            let badge = match t.status.as_str() {
                "ready" => "READY",
                "unknown" => "UNKNOWN",
                _ => "DEGRADED",
            };
            let model = t.model.as_deref().unwrap_or("-");
            out.push_str(&format!("  [{badge}] {} ({}, model={model})\n", t.name, t.backend));
            if let Some(usage) = &t.usage {
                let summary: Vec<String> = usage
                    .windows
                    .iter()
                    .map(|w| {
                        let pct = w
                            .used_percent
                            .map(|p| format!("{p}% used"))
                            .unwrap_or_else(|| "-".into());
                        let reset = w
                            .resets_at
                            .as_ref()
                            .map(|r| format!(" resets {r}"))
                            .or_else(|| w.resets_in.as_ref().map(|r| format!(" resets in {r}")))
                            .unwrap_or_default();
                        format!("{}: {pct}{reset}", w.label)
                    })
                    .collect();
                if !summary.is_empty() {
                    out.push_str(&format!("          usage:  {}\n", summary.join(" · ")));
                }
            }
            if let Some(reason) = &t.reason {
                out.push_str(&format!("          reason: {reason}\n"));
            }
            if let Some(fix) = &t.remediation {
                out.push_str(&format!("          fix:    {fix}\n"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn codex_doctor_catches_missing_env_key_and_missing_model_metadata() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            r#"
model_provider = "vercel"
[model_providers.vercel]
env_key = "AGENT_DELEGATION_TEST_MISSING_CREDENTIAL_XYZ"
base_url = "https://ai-gateway.vercel.sh/codex/v1"
"#,
        )
        .unwrap();

        let missing_env = check_codex_target_paths(
            "work-astra-cli",
            Some("work"),
            Some("gpt-6.3-astra"),
            dir.path(),
        );
        assert!(!missing_env.ready);
        assert_eq!(
            missing_env.reason.as_deref(),
            Some("missing_env_key:AGENT_DELEGATION_TEST_MISSING_CREDENTIAL_XYZ")
        );

        // Now remove env_key requirement and test missing model_metadata
        fs::write(dir.path().join("config.toml"), "").unwrap();
        fs::write(
            dir.path().join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-6.2-astra","context_window":272000}]}"#,
        )
        .unwrap();

        let missing_model = check_codex_target_paths(
            "personal-astra",
            Some("personal"),
            Some("gpt-6.3-astra"),
            dir.path(),
        );
        assert!(!missing_model.ready);
        assert_eq!(
            missing_model.reason.as_deref(),
            Some("model_metadata_missing:gpt-6.3-astra")
        );

        let ready_model = check_codex_target_paths(
            "personal-astra",
            Some("personal"),
            Some("gpt-6.2-astra"),
            dir.path(),
        );
        assert!(ready_model.ready);
    }

    #[test]
    fn parses_optional_usage_windows_and_reset_timestamps() {
        let sample = "\
5-hour quota: 78% used (resets at 2026-12-13T18:00:00Z)
Weekly quota: 59% remaining, resets in 3d 4h
";
        let usage = parse_usage_text("agy /usage", sample).unwrap();
        assert_eq!(usage.source, "agy /usage");
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, "5h");
        assert_eq!(usage.windows[0].used_percent, Some(78));
        assert_eq!(usage.windows[0].remaining_percent, Some(22));
        assert_eq!(
            usage.windows[0].resets_at.as_deref(),
            Some("2026-12-13T18:00:00Z")
        );
        assert_eq!(usage.windows[1].label, "weekly");
        assert_eq!(usage.windows[1].used_percent, Some(41));
        assert_eq!(usage.windows[1].remaining_percent, Some(59));
        assert_eq!(usage.windows[1].resets_in.as_deref(), Some("3d 4h"));
    }
}
