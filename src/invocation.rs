use ahp_types::state::PendingMessageKind;
use std::path::PathBuf;

#[derive(Debug, PartialEq)]
pub enum Invocation {
    /// Offline protocol discovery; does not load a target or contact an editor.
    Capabilities,
    Admission {
        command: AdmissionCommand,
        control: PathBuf,
    },
    SavedChat {
        config: PathBuf,
        receipt: PathBuf,
        args: Vec<String>,
    },
    Migration {
        command: MigrationCommand,
        plan: PathBuf,
    },
    Action {
        command: ActionCommand,
        store: PathBuf,
        request: PathBuf,
    },
    Help(HelpTopic),
    SavedResult {
        receipt: PathBuf,
    },
    Chat {
        editor: Editor,
        session: String,
        command: ChatCommand,
    },
    Assignment {
        config: PathBuf,
        receipt: PathBuf,
        command: AssignmentCommand,
    },
    Claude(ProviderArgs),
    Google(ProviderArgs),
    Codex(ProviderArgs),
    Doctor {
        config: Option<PathBuf>,
        target: Option<String>,
        json: bool,
    },
    Version,
}

#[derive(Debug, PartialEq)]
pub enum AdmissionCommand {
    Configure(PathBuf),
    Status,
    Pause(PathBuf),
    Resume(PathBuf),
    /// Add populated or new stores to a shared runtime without rewriting them.
    Enroll(PathBuf),
    /// Capture the current drained population and its saved histories.
    Checkpoint(PathBuf),
    /// Compare-and-swap every enrolled store to a verified endpoint.
    Switch(PathBuf),
    /// Restore service ownership for accepted work whose owner is gone.
    Recover(PathBuf),
}

#[derive(Debug, PartialEq)]
pub enum MigrationCommand {
    Capture(PathBuf),
    Plan(PathBuf),
    Verify,
    Apply,
    Status,
    Rollback,
    Reconnect(String),
}

#[derive(Debug, PartialEq)]
pub enum ActionCommand {
    Prepare,
    Start,
    Launch,
    Owner,
    /// The detached worker behind coordinator service recovery.
    Service,
    Status,
    Recover,
    Reconcile,
    Result,
    /// Wait locally for an actionable change; never acquire dispatch authority.
    Wait,
    /// Offline validation of a pinned literal host reply against its journal.
    ValidateSaved,
}

#[derive(Debug, PartialEq)]
pub enum HelpTopic {
    General,
    Ahp,
    NamedAhp { assignments: bool },
}

#[derive(Debug, PartialEq)]
pub struct ProviderArgs {
    // Each runner owns its subcommand grammar.
    pub args: Vec<String>,
    pub model: Option<String>,
    pub codex_home: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Editor {
    pub code: String,
    pub profile: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum ChatCommand {
    Models,
    Chats,
    OnChat { chat: String, action: ChatAction },
}

#[derive(Debug, PartialEq)]
pub enum ChatAction {
    Status,
    Message {
        kind: PendingMessageKind,
        model: String,
        prompt: PathBuf,
    },
}

#[derive(Debug, PartialEq)]
pub enum AssignmentCommand {
    Check,
    Reconnect,
    NewReceipt(PathBuf),
    Inspect,
    Watch,
    Submit(PathBuf),
}

#[derive(Debug)]
pub enum UsageError {
    Arguments(String),
    Chat,
    Assignment,
}

impl From<String> for UsageError {
    fn from(message: String) -> Self {
        Self::Arguments(message)
    }
}

impl From<&str> for UsageError {
    fn from(message: &str) -> Self {
        Self::Arguments(message.into())
    }
}
