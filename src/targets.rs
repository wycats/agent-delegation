use crate::invocation::{
    ActionCommand, AdmissionCommand, AssignmentCommand, ChatAction, ChatCommand, Editor, HelpTopic,
    Invocation, MigrationCommand, ProviderArgs, UsageError,
};
use ahp_types::state::PendingMessageKind;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    #[allow(dead_code)]
    board: Option<toml::Value>,
    #[serde(default)]
    targets: BTreeMap<String, Target>,
    #[serde(default)]
    #[allow(dead_code)]
    aliases: BTreeMap<String, toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    projects: BTreeMap<String, toml::Value>,
}

#[derive(Deserialize)]
#[serde(tag = "backend", rename_all = "lowercase", deny_unknown_fields)]
enum Target {
    Ahp(AhpTarget),
    Claude {
        model: String,
        #[serde(default)]
        #[allow(dead_code)]
        domain: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        account: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        auth_method: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        profile: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        projects: Option<Vec<String>>,
    },
    Google {
        model: String,
        #[serde(default)]
        #[allow(dead_code)]
        domain: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        account: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        profile: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        projects: Option<Vec<String>>,
    },
    Codex {
        model: String,
        #[serde(default)]
        #[allow(dead_code)]
        domain: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        account: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        codex_home: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        profile: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        projects: Option<Vec<String>>,
    },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum AhpTarget {
    Saved {
        assignment: AssignmentFiles,
        #[serde(default)]
        #[allow(dead_code)]
        domain: Option<String>,
    },
    Chat(ChatTarget),
    Colleague(ColleagueAhpTarget),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ColleagueAhpTarget {
    model: String,
    #[serde(default)]
    #[allow(dead_code)]
    domain: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    reasoning: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    account: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    profile: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    code: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    user_data_dir: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    provider: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    auto_approve: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    projects: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignmentFiles {
    config: PathBuf,
    receipt: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatTarget {
    pub code: Option<String>,
    pub user_data_dir: Option<String>,
    pub session: String,
    pub chat: String,
    pub model: String,
}

impl Target {
    fn backend(&self) -> &'static str {
        match self {
            Self::Ahp(_) => "ahp",
            Self::Claude { .. } => "claude",
            Self::Google { .. } => "google",
            Self::Codex { .. } => "codex",
        }
    }

    fn model(&self, directory: &Path) -> Result<String, String> {
        match self {
            Self::Ahp(AhpTarget::Saved { assignment, .. }) => Ok(assignment.chat(directory)?.model),
            Self::Ahp(AhpTarget::Chat(chat)) => Ok(chat.model.clone()),
            Self::Ahp(AhpTarget::Colleague(colleague)) => Ok(colleague.model.clone()),
            Self::Claude { model, .. } | Self::Google { model, .. } | Self::Codex { model, .. } => {
                Ok(model.clone())
            }
        }
    }

    fn resolve(&self, args: &[String], directory: &Path) -> Result<Invocation, UsageError> {
        if args.is_empty() {
            return Err("a target needs a command".into());
        }
        match self {
            Self::Ahp(target) => ahp(args, Some((target, directory))),
            Self::Claude { model, .. } => Ok(Invocation::Claude(provider_args(args, Some(model), None)?)),
            Self::Google { model, .. } => Ok(Invocation::Google(provider_args(args, Some(model), None)?)),
            Self::Codex {
                model, codex_home, ..
            } => Ok(Invocation::Codex(provider_args(
                args,
                Some(model),
                codex_home.as_ref(),
            )?)),
        }
    }
}

fn provider_args(
    args: &[String],
    model: Option<&String>,
    codex_home: Option<&String>,
) -> Result<ProviderArgs, UsageError> {
    if model.is_some_and(|id| id.trim().is_empty()) {
        return Err("target model must be nonempty".into());
    }
    Ok(ProviderArgs {
        args: args.to_vec(),
        model: model.cloned(),
        codex_home: codex_home.cloned(),
    })
}

impl AssignmentFiles {
    fn chat(&self, directory: &Path) -> Result<ChatTarget, String> {
        crate::assignment::saved_chat(
            &directory.join(&self.config),
            &directory.join(&self.receipt),
        )
        .map_err(str::to_owned)
    }
}

fn ahp(args: &[String], target: Option<(&AhpTarget, &Path)>) -> Result<Invocation, UsageError> {
    let (verb, operands) = args.split_first().ok_or(UsageError::Chat)?;
    if verb == "admission" && target.is_none() {
        let (command, control) = match operands {
            [command, control] if command == "status" => (AdmissionCommand::Status, control),
            [command, control, request] => (match command.as_str() {
                "configure" => AdmissionCommand::Configure(request.into()),
                "pause" => AdmissionCommand::Pause(request.into()),
                "resume" => AdmissionCommand::Resume(request.into()),
                "enroll" => AdmissionCommand::Enroll(request.into()),
                "checkpoint" => AdmissionCommand::Checkpoint(request.into()),
                "switch" => AdmissionCommand::Switch(request.into()),
                "recover" => AdmissionCommand::Recover(request.into()),
                _ => return Err("unknown admission command".into()),
            }, control),
            _ => return Err("use ahp admission status <control>; configure|pause|resume|enroll|checkpoint|switch|recover <control> <request.json>".into()),
        };
        return Ok(Invocation::Admission {
            command,
            control: control.into(),
        });
    }
    if verb == "migration" && target.is_none() {
        let (command, plan) = match operands {
            [command, request, snapshot] if command == "capture" => (MigrationCommand::Capture(request.into()), snapshot),
            [command, request, plan] if command == "plan" => (MigrationCommand::Plan(request.into()), plan),
            [command, plan, instance] if command == "reconnect" && !instance.is_empty() => (MigrationCommand::Reconnect(instance.clone()), plan),
            [command, plan] => (match command.as_str() {
                "verify" => MigrationCommand::Verify,
                "apply" => MigrationCommand::Apply,
                "status" => MigrationCommand::Status,
                "rollback" => MigrationCommand::Rollback,
                _ => return Err("unknown migration command".into()),
            }, plan),
            _ => return Err("use ahp migration capture <request.json> <snapshot.json>; plan <request.json> <plan-directory>; verify|apply|status|rollback <plan-directory>; reconnect <plan-directory> <expected-instance>".into()),
        };
        return Ok(Invocation::Migration {
            command,
            plan: plan.into(),
        });
    }
    if operands.is_empty()
        && (matches!(verb.as_str(), "--help" | "-h") || (target.is_some() && verb == "help"))
    {
        let topic = match target {
            None => HelpTopic::Ahp,
            Some((target, _)) => HelpTopic::NamedAhp {
                assignments: matches!(target, AhpTarget::Saved { .. }),
            },
        };
        return Ok(Invocation::Help(topic));
    }
    if verb == "result" {
        let receipt = match (target, operands) {
            (None, [receipt]) => PathBuf::from(receipt),
            (Some((AhpTarget::Saved { assignment, .. }, directory)), []) => {
                directory.join(&assignment.receipt)
            }
            _ => {
                return Err(
                    "use ahp result <receipt> or --target NAME result with a saved AHP target"
                        .into(),
                );
            }
        };
        return Ok(Invocation::SavedResult { receipt });
    }
    if matches!(
        verb.as_str(),
        "check" | "reconnect" | "new-receipt" | "inspect" | "watch" | "submit"
    ) {
        return assignment_call(verb, operands, target);
    }
    if let Some((AhpTarget::Saved { assignment, .. }, directory)) = target {
        return Ok(Invocation::SavedChat {
            config: directory.join(&assignment.config),
            receipt: directory.join(&assignment.receipt),
            args: args.to_vec(),
        });
    }
    let saved_chat;
    let bound = match target {
        Some((AhpTarget::Chat(chat), _)) => Some(chat),
        Some((AhpTarget::Colleague(_), _)) => {
            return Err("colleague AHP targets are invoked through `action` commands or `glade-board`".into());
        }
        Some((AhpTarget::Saved { assignment, .. }, directory)) => {
            saved_chat = assignment.chat(directory)?;
            Some(&saved_chat)
        }
        None => None,
    };
    chat_call(verb, operands, bound)
}

fn assignment_call(
    verb: &str,
    operands: &[String],
    target: Option<(&AhpTarget, &Path)>,
) -> Result<Invocation, UsageError> {
    let (config, receipt, remaining) = match target {
        Some((AhpTarget::Saved { assignment, .. }, directory)) => (
            directory.join(&assignment.config),
            directory.join(&assignment.receipt),
            operands,
        ),
        Some((AhpTarget::Chat(_), _)) | Some((AhpTarget::Colleague(_), _)) => {
            return Err("this AHP target needs an assignment config and receipt".into());
        }
        None => {
            let [config, receipt, tail @ ..] = operands else {
                return Err(UsageError::Assignment);
            };
            (PathBuf::from(config), PathBuf::from(receipt), tail)
        }
    };
    let command = match (verb, remaining) {
        ("check", []) => AssignmentCommand::Check,
        ("reconnect", []) => AssignmentCommand::Reconnect,
        ("new-receipt", [destination]) => AssignmentCommand::NewReceipt(destination.into()),
        ("inspect", []) => AssignmentCommand::Inspect,
        ("watch", []) => AssignmentCommand::Watch,
        ("submit", [prompt]) => AssignmentCommand::Submit(prompt.into()),
        _ if target.is_some() => {
            return Err(
                "submit takes one prompt file; new-receipt takes a new receipt path; check, reconnect, watch and inspect take no arguments".into(),
            );
        }
        _ => return Err(UsageError::Assignment),
    };
    Ok(Invocation::Assignment {
        config,
        receipt,
        command,
    })
}

pub(crate) fn chat_call(
    verb: &str,
    operands: &[String],
    bound: Option<&ChatTarget>,
) -> Result<Invocation, UsageError> {
    if bound.is_some_and(|chat| {
        [&chat.session, &chat.chat, &chat.model]
            .iter()
            .any(|s| s.trim().is_empty())
    }) {
        return Err("AHP target needs a session, chat and model".into());
    }
    let usage = || {
        if bound.is_some() {
            UsageError::from("unsupported named AHP command or arguments; use --help")
        } else {
            UsageError::Chat
        }
    };
    let mut rest = operands.iter();
    // Named commands bind their destination fields from TOML. Direct commands
    // consume the same fields from positional arguments.
    let mut field =
        |value: Option<&String>| value.or_else(|| rest.next()).cloned().ok_or_else(usage);
    let session = field(bound.map(|t| &t.session))?;
    let command = match verb {
        "chats" => ChatCommand::Chats,
        "models" => ChatCommand::Models,
        "status" | "send" | "steer" => {
            let chat = field(bound.map(|t| &t.chat))?;
            let action = if verb == "status" {
                ChatAction::Status
            } else {
                ChatAction::Message {
                    kind: if verb == "steer" {
                        PendingMessageKind::Steering
                    } else {
                        PendingMessageKind::Queued
                    },
                    model: field(bound.map(|t| &t.model))?,
                    prompt: field(None)?.into(),
                }
            };
            ChatCommand::OnChat { chat, action }
        }
        _ => return Err(usage()),
    };
    if rest.next().is_some() {
        return Err(usage());
    }
    let (code, profile) = match bound {
        Some(chat) => (chat.code.clone(), chat.user_data_dir.clone()),
        None => (
            env::var("AGENT_DELEGATION_CODE").ok(),
            env::var("AGENT_DELEGATION_USER_DATA_DIR").ok(),
        ),
    };
    let editor = Editor {
        code: code.unwrap_or_else(|| "code".into()),
        profile,
    };
    Ok(Invocation::Chat {
        editor,
        session,
        command,
    })
}

fn direct(args: &[String]) -> Result<Invocation, UsageError> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(Invocation::Help(HelpTopic::General));
    };
    match first.as_str() {
        "capabilities" => {
            if rest != ["--json"] {
                return Err("use capabilities --json".into());
            }
            Ok(Invocation::Capabilities)
        }
        "help" | "--help" | "-h" => Ok(Invocation::Help(HelpTopic::General)),
        "--version" | "-V" | "version" => Ok(Invocation::Version),
        "claude" => Ok(Invocation::Claude(provider_args(rest, None, None)?)),
        "google" => Ok(Invocation::Google(provider_args(rest, None, None)?)),
        "codex" => Ok(Invocation::Codex(provider_args(rest, None, None)?)),
        "doctor" => parse_doctor(rest, None),
        "ahp" => ahp(rest, None),
        "action" => {
            let [command, store, request] = rest else {
                return Err(
                    "use action <prepare|start|launch|status|wait|recover|reconcile|result> <store> <request.json>"
                        .into(),
                );
            };
            let command = match command.as_str() {
                "prepare" => ActionCommand::Prepare,
                "start" => ActionCommand::Start,
                "launch" => ActionCommand::Launch,
                "owner" => ActionCommand::Owner,
                "service" => ActionCommand::Service,
                "status" => ActionCommand::Status,
                "wait" => ActionCommand::Wait,
                "recover" => ActionCommand::Recover,
                "reconcile" => ActionCommand::Reconcile,
                "result" => ActionCommand::Result,
                "validate-saved" => ActionCommand::ValidateSaved,
                _ => return Err("unknown action command".into()),
            };
            Ok(Invocation::Action {
                command,
                store: store.into(),
                request: request.into(),
            })
        }
        _ => ahp(args, None), // Original unprefixed AHP commands.
    }
}

fn parse_doctor(args: &[String], initial_config: Option<PathBuf>) -> Result<Invocation, UsageError> {
    let mut config = initial_config;
    let mut target: Option<String> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                json = true;
                i += 1;
            }
            "--config" => {
                let val = args.get(i + 1).ok_or("--config requires a value")?;
                config = Some(PathBuf::from(val));
                i += 2;
            }
            "--target" => {
                let val = args.get(i + 1).ok_or("--target requires a value")?;
                target = Some(val.clone());
                i += 2;
            }
            other => return Err(format!("unknown doctor argument: {other}").into()),
        }
    }
    Ok(Invocation::Doctor {
        config,
        target,
        json,
    })
}

pub(crate) fn default_config_path() -> Option<PathBuf> {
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

fn config_path(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = explicit.map(PathBuf::from) {
        return Ok(path);
    }
    default_config_path().ok_or_else(|| "supply --config PATH to locate targets.toml".to_string())
}

pub fn invocation(args: Vec<String>) -> Result<Option<Invocation>, UsageError> {
    let mut config = None;
    let mut name = None;
    let mut rest = args.as_slice();
    while let Some((option, tail)) = rest.split_first() {
        let slot = match option.as_str() {
            "--config" => &mut config,
            "--target" => &mut name,
            _ => break,
        };
        let (value, remaining) = tail
            .split_first()
            .ok_or_else(|| format!("{option} requires a value"))?;
        if value.trim().is_empty()
            || value.starts_with("--")
            || slot.replace(value.as_str()).is_some()
        {
            return Err(format!("supply {option} once with a value").into());
        }
        rest = remaining;
    }
    if rest.first().is_some_and(|arg| arg == "doctor") {
        return parse_doctor(&rest[1..], config.map(PathBuf::from)).map(|mut inv| {
            if let Invocation::Doctor { target, .. } = &mut inv
                && target.is_none()
            {
                *target = name.map(str::to_owned);
            }
            Some(inv)
        });
    }
    if name.is_none() && rest != ["targets"] {
        if config.is_some() || rest.first().is_some_and(|arg| arg == "targets") {
            return Err(
                "use [--config PATH] targets or [--config PATH] --target NAME <command>".into(),
            );
        }
        return direct(rest).map(Some);
    }
    let path = config_path(config)?;
    let source =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let config: Config = toml::from_str(&source)
        .map_err(|e: toml::de::Error| format!("invalid {}: {}", path.display(), e.message()))?;
    let directory = path.parent().unwrap_or(Path::new("."));
    if let Some(name) = name {
        let target = config
            .targets
            .get(name)
            .ok_or_else(|| format!("unknown target {name:?} in {}", path.display()))?;
        return target.resolve(rest, directory).map(Some);
    }
    for (name, target) in config.targets {
        println!(
            "{}\t{}\t{}",
            name,
            target.backend(),
            target.model(directory)?
        );
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn admission_is_an_explicit_coordinator_surface() {
        assert_eq!(
            direct(&argv(&["ahp", "admission", "status", "/control"])).unwrap(),
            Invocation::Admission {
                command: AdmissionCommand::Status,
                control: "/control".into(),
            }
        );
        for (verb, command) in [
            (
                "configure",
                AdmissionCommand::Configure("request.json".into()),
            ),
            ("pause", AdmissionCommand::Pause("request.json".into())),
            ("resume", AdmissionCommand::Resume("request.json".into())),
            ("enroll", AdmissionCommand::Enroll("request.json".into())),
            (
                "checkpoint",
                AdmissionCommand::Checkpoint("request.json".into()),
            ),
            ("switch", AdmissionCommand::Switch("request.json".into())),
            ("recover", AdmissionCommand::Recover("request.json".into())),
        ] {
            assert_eq!(
                direct(&argv(&[
                    "ahp",
                    "admission",
                    verb,
                    "/control",
                    "request.json"
                ]))
                .unwrap(),
                Invocation::Admission {
                    command,
                    control: "/control".into()
                }
            );
        }
        assert!(direct(&argv(&["ahp", "admission", "resume", "/control"])).is_err());
        assert!(
            direct(&argv(&[
                "ahp",
                "admission",
                "restart",
                "/control",
                "request.json"
            ]))
            .is_err()
        );
    }

    #[test]
    fn named_and_direct_ahp_forms_resolve_to_identical_requests() {
        let registry = Path::new("registry");
        let saved = Target::Ahp(AhpTarget::Saved {
            assignment: AssignmentFiles {
                config: "config.json".into(),
                receipt: "receipt.json".into(),
            },
            domain: None,
        });
        let config = registry.join("config.json");
        let receipt = registry.join("receipt.json");
        let named = saved
            .resolve(&argv(&["submit", "task.txt"]), registry)
            .unwrap();
        let operands = argv(&[
            "submit",
            config.to_str().unwrap(),
            receipt.to_str().unwrap(),
            "task.txt",
        ]);
        assert_eq!(direct(&operands).unwrap(), named);
        let mut prefixed = argv(&["ahp"]);
        prefixed.extend(operands);
        assert_eq!(direct(&prefixed).unwrap(), named);

        let reconnect = saved.resolve(&argv(&["reconnect"]), registry).unwrap();
        assert_eq!(
            direct(&argv(&[
                "ahp",
                "reconnect",
                config.to_str().unwrap(),
                receipt.to_str().unwrap()
            ]))
            .unwrap(),
            reconnect
        );
        assert!(
            saved
                .resolve(&argv(&["reconnect", "extra"]), registry)
                .is_err()
        );

        let chat = Target::Ahp(AhpTarget::Chat(ChatTarget {
            code: env::var("AGENT_DELEGATION_CODE").ok(),
            user_data_dir: env::var("AGENT_DELEGATION_USER_DATA_DIR").ok(),
            session: "session".into(),
            chat: "chat".into(),
            model: "provider/model".into(),
        }));
        for verb in ["send", "steer"] {
            let named = chat.resolve(&argv(&[verb, "task.txt"]), registry).unwrap();
            assert_eq!(
                direct(&argv(&[
                    "ahp",
                    verb,
                    "session",
                    "chat",
                    "provider/model",
                    "task.txt"
                ]))
                .unwrap(),
                named
            );
        }
    }
}
