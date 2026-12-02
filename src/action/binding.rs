//! One store-aware answer to "which editor runtime serves this action".
//!
//! A captured route says two different things. What the work is (workspace,
//! provider, model, plugin, policy) is durable and stays in the journal. How
//! its editor was reached when the action was claimed (CLI, profile, instance)
//! is a connection, and connections are replaced. Once a store is enrolled in
//! a shared runtime, every connection for its actions uses the one committed
//! generation; the captured instance is history and is never a fallback.
use super::{admission, types::Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// How to reach an editor runtime. It carries no semantic route field, so
/// replacing it cannot change what an action asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Transport {
    pub cli: PathBuf,
    pub profile: PathBuf,
    pub instance_id: String,
}

impl Transport {
    pub fn validate(&self) -> Result<()> {
        if !self.cli.is_absolute() || !self.profile.is_absolute() || self.instance_id.is_empty() {
            return Err(
                "a runtime binding needs an absolute CLI, an absolute profile and an instance"
                    .into(),
            );
        }
        Ok(())
    }

    /// The editor a route named when its action was claimed.
    pub fn captured(route: &Value) -> Result<Self> {
        let transport: Self = serde_json::from_value(
            json!({"cli":route["cli"],"profile":route["profile"],"instanceId":route["instanceId"]}),
        )
        .map_err(|_| "captured route has no editor binding")?;
        transport.validate()?;
        Ok(transport)
    }

    /// Name this runtime in a route that is about to be captured.
    pub fn name_in(&self, route: &mut serde_json::Map<String, Value>) {
        route.insert("cli".into(), json!(self.cli));
        route.insert("profile".into(), json!(self.profile));
        route.insert("instanceId".into(), json!(self.instance_id));
    }
}

pub(super) struct Resolved {
    pub transport: Transport,
    /// The committed shared generation; `None` for a store outside any shared
    /// runtime, whose actions keep the editor their routes captured.
    pub generation: Option<u64>,
    /// The coordinator record that justified that generation.
    pub evidence: Option<admission::Evidence>,
}

/// New starts, observers of original actions and managed services all ask
/// here. An enrolled store whose registration is missing, damaged or partial
/// is an error: it is not a legacy store and gets no captured instance.
pub(super) fn resolve(store: &Path, route: &Value) -> Result<Resolved> {
    Ok(match admission::shared_runtime(store)? {
        Some(shared) => Resolved {
            transport: shared.transport,
            generation: Some(shared.generation),
            evidence: Some(shared.evidence),
        },
        None => Resolved {
            transport: Transport::captured(route)?,
            generation: None,
            evidence: None,
        },
    })
}
