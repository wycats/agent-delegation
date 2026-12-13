use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Reference {
    pub run_id: String,
    pub step_id: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Original {
    pub reference: Reference,
    pub submission_id: String,
    pub call_id: String,
    pub recorded_input: Value,
}
impl Original {
    pub fn id(&self) -> Result<String> {
        for value in [
            &self.reference.run_id,
            &self.reference.step_id,
            &self.submission_id,
            &self.call_id,
        ] {
            if value.is_empty() {
                return Err("operation identity must be nonempty".into());
            }
        }
        Ok(hash(
            &serde_json::to_vec(&(&self.reference, &self.submission_id, &self.call_id)).unwrap(),
        ))
    }
    pub fn input_digest(&self) -> Result<String> {
        digest(&self.recorded_input)
    }
}

pub(super) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Deliberately narrower than arbitrary serde_json numbers: these values survive
/// JavaScript's JSON representation without changing identity. Canonicalization
/// lives here, not in the caller bridge.
pub(super) fn digest(value: &Value) -> Result<String> {
    fn canonical(value: &Value) -> Result<Value> {
        Ok(match value {
            Value::Number(number) => {
                let n = number
                    .as_i64()
                    .ok_or("recorded input supports safe integers only")?;
                if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&n) {
                    return Err("recorded input integer exceeds JavaScript's safe range".into());
                }
                Value::from(n)
            }
            Value::Array(values) => {
                Value::Array(values.iter().map(canonical).collect::<Result<_>>()?)
            }
            Value::Object(values) => Value::Object(
                values
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), canonical(v)?)))
                    .collect::<Result<_>>()?,
            ),
            other => other.clone(),
        })
    }
    Ok(hash(&serde_json::to_vec(&canonical(value)?).unwrap()))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActionRef {
    pub version: u32,
    pub operation: String,
    pub key: String,
    pub kind: String,
}
impl ActionRef {
    pub fn new(operation: String, key: String) -> Self {
        Self {
            version: 1,
            operation,
            key,
            kind: "start".into(),
        }
    }
    pub fn with_kind(mut self, kind: &str) -> Self {
        self.kind = kind.into();
        self
    }
    pub fn validate(&self) -> Result<()> {
        if self.version != 1
            || !matches!(self.kind.as_str(), "start" | "continue")
            || self.key.is_empty()
            || self.operation.len() != 64
            || !self
                .operation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid action reference".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub kind: String,
    pub target: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<ActionRef>,
}
impl Request {
    pub fn validate(&self) -> Result<()> {
        match (self.kind.as_str(), &self.predecessor) {
            ("start", None) => {}
            ("continue", Some(predecessor)) => predecessor.validate()?,
            _ => return Err("continue requires a predecessor; start must not name one".into()),
        }
        if self.target.is_empty() || self.prompt.trim().is_empty() {
            return Err("target and prompt must be nonempty".into());
        }
        Ok(())
    }
    pub fn digest(&self) -> Result<String> {
        self.validate()?;
        digest(&serde_json::to_value(self).unwrap())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Stage {
    Claimed,
    Creating,
    Located {
        chat: String,
    },
    Sending {
        chat: String,
    },
    Accepted {
        chat: String,
    },
    Closed {
        reason: String,
    },
    /// A host refusal matched to this owner's exact turn and client sequence.
    /// Unlike route rejection, a send intent and remote session already exist.
    Rejected {
        chat: String,
        reason: String,
    },
}
impl Stage {
    pub fn chat(&self) -> Option<&str> {
        match self {
            Self::Located { chat }
            | Self::Sending { chat }
            | Self::Accepted { chat }
            | Self::Rejected { chat, .. } => Some(chat),
            _ => None,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Delivery {
    pub pending_message_id: String,
    pub queued: bool,
    pub consumed: Option<Consumed>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Consumed {
    pub turn_id: String,
    pub server_seq: u64,
}
impl Delivery {
    pub fn summary(&self) -> Value {
        serde_json::json!({"state":if self.consumed.is_some(){"consumed"}else if self.queued{"queued"}else{"pending"},
            "pendingMessageId":self.pending_message_id,"turnId":self.consumed.as_ref().map(|c|&c.turn_id)})
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ActionRecord {
    pub request: Request,
    pub request_digest: String,
    pub route: Value,
    pub route_digest: String,
    pub owner: String,
    pub session: String,
    pub turn_id: String,
    pub client_id: String,
    pub client_seq: u64,
    pub progress: Stage,
    pub terminal: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum RejectionCode {
    UnsupportedCapability,
    InvalidRoute,
    ContinuationUnavailable,
    // Stored before a route or dispatch owner can be established. Public
    // callers receive the existing not-dispatched outcome, not a route code.
    AdmissionUnavailable,
}

/// A resolved refusal before a dispatch claim exists. It has no owner or remote
/// locator because no process has been granted permission to send this action.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RouteRejection {
    pub code: RejectionCode,
    pub reason: String,
}
impl RouteRejection {
    pub fn invalid(reason: impl Into<String>) -> Self {
        Self {
            code: RejectionCode::InvalidRoute,
            reason: reason.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RejectedAction {
    pub request: Request,
    pub request_digest: String,
    pub rejection: RouteRejection,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Record {
    pub version: u32,
    pub original: Original,
    pub input_digest: String,
    pub keys: BTreeSet<String>,
    pub actions: BTreeMap<String, ActionRecord>,
    // Absent in earlier journals. A key can have a dispatch claim or a resolved
    // rejection, never both; either one permanently occupies its address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rejections: BTreeMap<String, RejectedAction>,
}
impl Record {
    pub fn reference(&self, key: &str) -> ActionRef {
        let kind = self
            .actions
            .get(key)
            .map(|a| a.request.kind.as_str())
            .or_else(|| self.rejections.get(key).map(|a| a.request.kind.as_str()))
            .unwrap_or("start");
        ActionRef::new(self.original.id().unwrap(), key.into()).with_kind(kind)
    }
    pub fn validate(&self, original: &Original) -> Result<()> {
        if self.version != 1
            || self.original.id()? != original.id()?
            || self.input_digest != original.input_digest()?
            || self.input_digest != self.original.input_digest()?
        {
            return Err("operation identity or recorded input differs from journal".into());
        }
        if self.keys.is_empty() || self.keys.iter().any(String::is_empty) {
            return Err("invalid expected action keys".into());
        }
        for (key, rejected) in &self.rejections {
            if !self.keys.contains(key)
                || self.actions.contains_key(key)
                || rejected.request_digest != rejected.request.digest()?
                || rejected.rejection.reason.is_empty()
            {
                return Err("invalid recorded action rejection".into());
            }
        }
        for (key, a) in &self.actions {
            if !self.keys.contains(key)
                || a.request_digest != a.request.digest()?
                || a.route_digest != digest(&a.route)?
                || a.owner.is_empty()
                || a.client_id.is_empty()
                || !a.session.starts_with("ahp-session:/")
            {
                return Err("invalid recorded action identity".into());
            }
            match (&a.delivery, a.request.kind.as_str()) {
                (None, "start") if !a.turn_id.is_empty() && a.client_seq == 1 => {}
                (Some(delivery), "continue")
                    if !delivery.pending_message_id.is_empty() && a.client_seq == 2 =>
                {
                    match &delivery.consumed {
                        Some(c)
                            if !c.turn_id.is_empty()
                                && c.turn_id == a.turn_id
                                && delivery.queued
                                && matches!(a.progress, Stage::Accepted { .. }) => {}
                        None if a.turn_id.is_empty()
                            && !matches!(a.progress, Stage::Accepted { .. }) => {}
                        _ => {
                            return Err(
                                "continuation turn differs from its exact consumption event".into(),
                            );
                        }
                    }
                }
                _ => return Err("action delivery differs from its kind".into()),
            }
            if a.progress
                .chat()
                .is_some_and(|chat| !chat.starts_with("ahp-chat:/"))
            {
                return Err("invalid recorded chat".into());
            }
            if a.terminal.is_some() && !matches!(a.progress, Stage::Accepted { .. }) {
                return Err("result without committed acceptance".into());
            }
            if let Some(turn) = &a.terminal {
                if !super::verify_evidence(a, turn)? {
                    return Err("retained result is not terminal".into());
                }
            }
        }
        Ok(())
    }
    pub fn outcome(&self, key: &str) -> Value {
        let mut value = self.outcome_inner(key);
        if let Some(delivery) = self.actions.get(key).and_then(|a| a.delivery.as_ref()) {
            value["delivery"] = delivery.summary();
        }
        value
    }
    pub fn outcome_for(&self, reference: &ActionRef) -> Value {
        let mut value = self.outcome(&reference.key);
        if value["status"] == "not-recorded" {
            value["action"] = serde_json::to_value(reference).unwrap();
        }
        value
    }
    fn outcome_inner(&self, key: &str) -> Value {
        let reference = self.reference(key);
        if let Some(rejected) = self.rejections.get(key) {
            if matches!(rejected.rejection.code, RejectionCode::AdmissionUnavailable) {
                return serde_json::json!({"status":"not-dispatched", "action":reference,
                    "reason":rejected.rejection.reason});
            }
            return serde_json::json!({"status":"rejected", "action":reference,
                "code":rejected.rejection.code, "reason":rejected.rejection.reason});
        }
        match self.actions.get(key) {
            None => serde_json::json!({"status":"not-recorded","action":reference}),
            Some(a) => match &a.progress {
                Stage::Accepted { .. } => {
                    serde_json::json!({"status":"accepted","action":reference,"assignment":reference})
                }
                Stage::Closed { reason } => {
                    serde_json::json!({"status":"not-dispatched","action":reference,"reason":reason})
                }
                Stage::Rejected { reason, .. } => {
                    serde_json::json!({"status":"rejected","action":reference,"code":"host-rejected","reason":reason})
                }
                _ => {
                    serde_json::json!({"status":"uncertain","action":reference,"reason":"Acceptance has not been established."})
                }
            },
        }
    }
}
