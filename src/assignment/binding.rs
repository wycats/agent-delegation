//! Verified connection metadata is separate from the durable assignment receipt.
//! It cannot change the saved target or move an assignment to a different chat.
use super::{
    Result,
    profile::{read_json, save, save_new, sidecar},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Binding {
    version: u32,
    target_sha256: String,
    session: String,
    chat: String,
    pub instance_id: String,
    pub provider: String,
    verified_at: String,
}
fn target_digest(receipt: &Value) -> Result<String> {
    if !receipt["target"].is_object() {
        return Err("missing receipt target");
    }
    let bytes = serde_json::to_vec(&receipt["target"]).map_err(|_| "invalid receipt target")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
impl Binding {
    pub fn path(receipt_path: &Path) -> PathBuf {
        sidecar(receipt_path, ".connection.json")
    }
    pub fn read(receipt_path: &Path, receipt: &Value) -> Result<Option<Self>> {
        let path = Self::path(receipt_path);
        if !path
            .try_exists()
            .map_err(|_| "cannot inspect connection binding")?
        {
            return Ok(None);
        };
        let binding: Self =
            serde_json::from_value(read_json(&path)?).map_err(|_| "invalid connection binding")?;
        if binding.version != 1
            || binding.target_sha256 != target_digest(receipt)?
            || receipt["session"] != binding.session
            || receipt["chat"] != binding.chat
            || binding.instance_id.is_empty()
            || binding.provider.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&binding.verified_at).is_err()
        {
            return Err("connection binding differs from the saved assignment");
        }
        Ok(Some(binding))
    }
    pub fn verified(receipt: &Value, instance_id: String, provider: String) -> Result<Self> {
        Ok(Self {
            version: 1,
            target_sha256: target_digest(receipt)?,
            session: receipt["session"].as_str().ok_or("missing session")?.into(),
            chat: receipt["chat"].as_str().ok_or("missing chat")?.into(),
            instance_id,
            provider,
            verified_at: super::now(),
        })
    }
    pub fn publish(&self, receipt_path: &Path) -> Result<()> {
        save(
            &Self::path(receipt_path),
            &serde_json::to_value(self).map_err(|_| "invalid connection binding")?,
        )
    }
    pub fn publish_new(&self, receipt_path: &Path) -> Result<()> {
        save_new(
            &Self::path(receipt_path),
            &serde_json::to_value(self).map_err(|_| "invalid connection binding")?,
        )
    }
}
