//! Saved conversations can share the same replaceable transport as managed
//! actions. Only sidecar declarations join; original receipts and configs do
//! not become connection state. The admission control owns the full population.
use super::{
    Binding, Config,
    profile::{read_json, sidecar},
};
use crate::lease::FileLease;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;
pub(crate) const REQUIRED: &str = ".shared-runtime-required.json";
pub(crate) const BINDING: &str = ".shared-runtime.json";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub config: PathBuf,
    pub receipt: PathBuf,
    pub config_sha256: String,
    pub receipt_sha256: String,
    pub provider: String,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Member {
    pub config: PathBuf,
    pub receipt: PathBuf,
    config_sha256: String,
    scope: Value,
    pub provider: String,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Declaration {
    pub version: u32,
    pub control: PathBuf,
    pub scope_id: String,
    pub member_sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Retained {
    pub receipt: PathBuf,
    pub receipt_sha256: String,
    pub reason: String,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(crate) fn physical(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("saved-pair paths must be clean absolute paths".into());
    }
    for parent in path.ancestors() {
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("saved-pair paths cannot traverse symlinks".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("saved-pair path unavailable".into()),
        }
    }
    Ok(())
}
fn file_hash(path: &Path) -> Result<Option<String>> {
    physical(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(hash(
            &fs::read(path).map_err(|_| "saved-pair file unavailable")?,
        ))),
        Ok(_) => Err("saved-pair artifacts must be regular files".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("saved-pair artifact unavailable".into()),
    }
}
fn scope(receipt: &Value) -> Result<Value> {
    if !receipt["target"].is_object()
        || ["session", "chat", "clientId"]
            .iter()
            .any(|key| receipt[*key].as_str().is_none_or(str::is_empty))
    {
        return Err("saved receipt has no complete original scope".into());
    }
    Ok(
        json!({"target":receipt["target"],"session":receipt["session"],"chat":receipt["chat"],"clientId":receipt["clientId"]}),
    )
}
fn no_legacy(receipt: &Path) -> Result<()> {
    if file_hash(&sidecar(receipt, ".migration.json"))?.is_some() {
        return Err(
            "saved pair has legacy migration evidence; shared enrollment cannot override it".into(),
        );
    }
    Ok(())
}
impl Member {
    pub fn prepare(request: &Request) -> Result<Self> {
        if file_hash(&request.config)?.as_ref() != Some(&request.config_sha256)
            || file_hash(&request.receipt)?.as_ref() != Some(&request.receipt_sha256)
        {
            return Err("saved-pair enrollment input digest differs".into());
        }
        let receipt = read_json(&request.receipt).map_err(str::to_owned)?;
        let member = Self {
            config: request.config.clone(),
            receipt: request.receipt.clone(),
            config_sha256: request.config_sha256.clone(),
            scope: scope(&receipt)?,
            provider: request.provider.clone(),
        };
        member.validate()?;
        Ok(member)
    }
    pub fn validate(&self) -> Result<(Value, Config)> {
        no_legacy(&self.receipt)?;
        if file_hash(&self.config)?.as_ref() != Some(&self.config_sha256)
            || self.provider.is_empty()
        {
            return Err("registered saved config or provider differs".into());
        }
        physical(&self.receipt)?;
        let receipt = read_json(&self.receipt).map_err(str::to_owned)?;
        if scope(&receipt)? != self.scope {
            return Err("registered saved receipt identity differs".into());
        }
        let config = Config::read(&self.config, &receipt).map_err(str::to_owned)?;
        let binding = Binding::read(&self.receipt, &receipt).map_err(str::to_owned)?;
        let configured = config.target.provider.as_deref().or(config
            .target
            .ws_module
            .as_ref()
            .map(|_| "copilotcli"));
        if [configured, binding.as_ref().map(|b| b.provider.as_str())]
            .into_iter()
            .flatten()
            .any(|provider| provider != self.provider)
        {
            return Err("registered saved provider differs from original evidence".into());
        }
        Ok((receipt, config))
    }
    pub fn declaration(&self, control: &Path, scope_id: &str) -> Result<Declaration> {
        Ok(Declaration {
            version: 1,
            control: control.into(),
            scope_id: scope_id.into(),
            member_sha256: hash(
                &serde_json::to_vec(self).map_err(|_| "invalid saved-pair member")?,
            ),
        })
    }
    pub fn route(&self) -> Result<Value> {
        let (_, config) = self.validate()?;
        let mut value = read_json(&self.config).map_err(str::to_owned)?;
        value["provider"] = json!(self.provider);
        // Config::read already checked the original receipt target. This copy
        // supplies the expected workspace/model; transport is resolved centrally.
        value["workspace"] = json!(config.target.workspace);
        Ok(value)
    }
    pub fn session(&self) -> &str {
        self.scope["session"].as_str().unwrap()
    }
    pub fn chat(&self) -> &str {
        self.scope["chat"].as_str().unwrap()
    }
}

pub(crate) fn declaration(receipt: &Path) -> Result<Option<Declaration>> {
    let required = sidecar(receipt, REQUIRED);
    let binding = sidecar(receipt, BINDING);
    match (file_hash(&required)?, file_hash(&binding)?) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => {
            let a: Declaration =
                serde_json::from_value(read_json(&required).map_err(str::to_owned)?)
                    .map_err(|_| "invalid saved-pair declaration")?;
            let b: Declaration =
                serde_json::from_value(read_json(&binding).map_err(str::to_owned)?)
                    .map_err(|_| "invalid saved-pair binding")?;
            if a != b || a.version != 1 {
                return Err("saved-pair declarations disagree".into());
            }
            physical(&a.control)?;
            Ok(Some(a))
        }
        _ => Err(
            "saved-pair registration is incomplete; captured transport is not a fallback".into(),
        ),
    }
}

pub(crate) fn check_existing(member: &Member, expected: &Declaration) -> Result<()> {
    for suffix in [REQUIRED, BINDING] {
        let path = sidecar(&member.receipt, suffix);
        if file_hash(&path)?.is_some() {
            let found: Declaration =
                serde_json::from_value(read_json(&path).map_err(str::to_owned)?)
                    .map_err(|_| "invalid saved-pair declaration")?;
            if &found != expected {
                return Err("saved pair already belongs to a different shared scope".into());
            }
        }
    }
    Ok(())
}
pub(crate) fn publish(member: &Member, expected: &Declaration) -> Result<()> {
    check_existing(member, expected)?;
    for suffix in [REQUIRED, BINDING] {
        let path = sidecar(&member.receipt, suffix);
        if file_hash(&path)?.is_none() {
            super::profile::save_new(&path, &serde_json::to_value(expected).unwrap())
                .map_err(str::to_owned)?;
        }
    }
    Ok(())
}
pub(crate) fn coverage(members: &[Member], control: &Path, scope_id: &str) -> Result<()> {
    for member in members {
        member.validate()?;
        if declaration(&member.receipt)?.as_ref() != Some(&member.declaration(control, scope_id)?) {
            return Err("saved-pair declaration coverage is incomplete".into());
        }
    }
    Ok(())
}
pub(crate) fn guards(members: &[Member]) -> Result<Vec<FileLease>> {
    let mut guards = Vec::new();
    for member in members {
        guards.push(
            super::migration::receipt_guard_exclusive(&member.receipt).map_err(str::to_owned)?,
        );
        if file_hash(&sidecar(&member.receipt, ".lock"))?.is_some() {
            return Err("saved pair has an operator lock; cannot take it over".into());
        }
    }
    Ok(guards)
}
pub(crate) fn inventory(members: &[Member], retained: &[Retained]) -> Result<Value> {
    let mut values = Vec::new();
    for member in members {
        let (receipt, _) = member.validate()?;
        let mut files = BTreeMap::new();
        files.insert(member.config.clone(), file_hash(&member.config)?);
        for suffix in [
            "",
            ".connection.json",
            ".status.json",
            ".chat.json",
            ".inspect.json",
        ] {
            let path = sidecar(&member.receipt, suffix);
            files.insert(path.clone(), file_hash(&path)?);
        }
        let results = member
            .receipt
            .parent()
            .ok_or("saved receipt has no parent")?
            .join("results");
        physical(&results)?;
        if results.exists() {
            for entry in fs::read_dir(results).map_err(|_| "saved results unavailable")? {
                let path = entry.map_err(|_| "saved result unavailable")?.path();
                files.insert(path.clone(), file_hash(&path)?);
            }
        }
        let unresolved = receipt["attempt"].is_object() && !super::settled(&receipt["attempt"]);
        let matches: Vec<_> = retained
            .iter()
            .filter(|item| item.receipt == member.receipt)
            .collect();
        if matches.len() > 1
            || matches.iter().any(|item| {
                item.reason.trim().is_empty()
                    || files[&member.receipt].as_ref() != Some(&item.receipt_sha256)
            })
        {
            return Err("saved-pair retention differs from its exact current receipt".into());
        }
        if unresolved && matches.is_empty() {
            return Err("unsettled saved pair requires an exact reviewed retention".into());
        }
        values.push(json!({"member":member,"files":files,"unsettled":unresolved,"retainedUnresolved":unresolved && !matches.is_empty()}));
    }
    if retained
        .iter()
        .any(|item| !members.iter().any(|m| m.receipt == item.receipt))
    {
        return Err("saved-pair retention is outside registered population".into());
    }
    Ok(json!(values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{action, invocation::AdmissionCommand};
    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        control: PathBuf,
        store: PathBuf,
        pairs: Vec<Request>,
    }
    fn write(path: &Path, value: &Value) {
        fs::write(path, value.to_string()).unwrap();
    }
    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let mut pairs = Vec::new();
            for name in ["one", "two"] {
                let config = root.join(format!("{name}-config.json"));
                let receipt = root.join(format!("{name}-receipt.json"));
                let route = json!({"cli":root.join("old-cli"),"profile":root.join("old-profile"),"instanceId":"old","workspace":root,"provider":"fixture","model":{"id":"fixture-model","thinkingLevel":"high"}});
                write(&config, &route);
                write(
                    &receipt,
                    &json!({"target":route,"session":format!("ahp-session:/{name}"),"chat":format!("ahp-chat:/{name}"),"clientId":name,"attempt":{"turnId":"original","outcome":"complete"}}),
                );
                pairs.push(Request {
                    config: config.clone(),
                    receipt: receipt.clone(),
                    config_sha256: file_hash(&config).unwrap().unwrap(),
                    receipt_sha256: file_hash(&receipt).unwrap().unwrap(),
                    provider: "fixture".into(),
                });
            }
            Self {
                _temp: temp,
                control: root.join("control"),
                store: root.join("store"),
                root,
                pairs,
            }
        }
        fn request(&self, pairs: &[Request], revision: Value) -> Value {
            json!({"version":1,"scopeId":"saved-test","expectedRevision":revision,"stores":[self.store],"runtime":{"cli":self.root.join("new-cli"),"profile":self.root.join("new-profile"),"instanceId":"new"},"savedPairs":pairs})
        }
        async fn command(&self, verb: &str, value: Value) -> Result<Value> {
            let file = self.root.join("request.json");
            write(&file, &value);
            let command = match verb {
                "enroll" => AdmissionCommand::Enroll(file),
                "resume" => AdmissionCommand::Resume(file),
                "pause" => AdmissionCommand::Pause(file),
                _ => panic!(),
            };
            action::coordinate(command, &self.control).await
        }
    }
    #[tokio::test]
    async fn saved_conversation_reservation_excludes_services_but_allows_nested_observers() {
        let f = Fixture::new();
        let state = f
            .command("enroll", f.request(&f.pairs, Value::Null))
            .await
            .unwrap();
        f.command(
            "resume",
            json!({"expectedRevision":state["revision"],"pauseId":state["pause"]["id"]}),
        )
        .await
        .unwrap();
        let pair = &f.pairs[0];
        let mut service = action::admission::saved_operation(&pair.config, &pair.receipt)
            .unwrap()
            .unwrap();
        service.reserve_conversation().unwrap();
        // run_saved_chat retains a transport lease before resolving the same
        // pair through saved_chat. Resolution must not recursively reserve it.
        let target = super::super::saved_chat(&pair.config, &pair.receipt).unwrap();
        assert_eq!(target.session, "ahp-session:/one");
        let mut observer = action::admission::saved_operation(&pair.config, &pair.receipt)
            .unwrap()
            .unwrap();
        assert!(observer.reserve_conversation().is_err());
        // Different sessions do not exclude one another, even in one scope.
        let other = &f.pairs[1];
        let mut independent = action::admission::saved_operation(&other.config, &other.receipt)
            .unwrap()
            .unwrap();
        independent.reserve_conversation().unwrap();
        drop(service);
        observer.reserve_conversation().unwrap();
        observer.reserve_conversation().unwrap();
    }

    #[tokio::test]
    async fn shared_saved_enrollment_holds_originals_and_every_invocation_keeps_one_generation() {
        let f = Fixture::new();
        let bytes = f
            .pairs
            .iter()
            .map(|p| fs::read(&p.receipt).unwrap())
            .collect::<Vec<_>>();
        let pair_guard = super::super::migration::receipt_guard(&f.pairs[1].receipt).unwrap();
        assert!(
            f.command("enroll", f.request(&f.pairs, Value::Null))
                .await
                .is_err()
        );
        assert!(declaration(&f.pairs[0].receipt).unwrap().is_none());
        drop(pair_guard);
        let state = f
            .command("enroll", f.request(&f.pairs, Value::Null))
            .await
            .unwrap();
        assert!(
            action::admission::saved_operation(&f.pairs[0].config, &f.pairs[0].receipt).is_err()
        );
        let opened = f
            .command(
                "resume",
                json!({"expectedRevision":state["revision"],"pauseId":state["pause"]["id"]}),
            )
            .await
            .unwrap();
        let lease = action::admission::saved_operation(&f.pairs[0].config, &f.pairs[0].receipt)
            .unwrap()
            .unwrap();
        let (_, mut config) = Member::prepare(&f.pairs[0]).unwrap().validate().unwrap();
        lease.apply(&mut config);
        assert_eq!(config.target.cli, f.root.join("new-cli"));
        assert_eq!(config.target.profile, f.root.join("new-profile"));
        assert_eq!(lease.generation, 1);
        let pause = json!({"expectedRevision":opened["revision"],"pauseId":"hold","reason":"test"});
        assert!(f.command("pause", pause.clone()).await.is_err());
        drop(lease);
        f.command("pause", pause).await.unwrap();
        for (pair, bytes) in f.pairs.iter().zip(bytes) {
            assert_eq!(fs::read(&pair.receipt).unwrap(), bytes);
        }
    }
    #[tokio::test]
    async fn partial_batch_and_lost_declarations_never_rebind_or_shrink_saved_population() {
        let f = Fixture::new();
        let mut bad = f.pairs.clone();
        bad[1].receipt_sha256 = "0".repeat(64);
        assert!(
            f.command("enroll", f.request(&bad, Value::Null))
                .await
                .is_err()
        );
        assert!(declaration(&f.pairs[0].receipt).unwrap().is_none());
        let first = f
            .command("enroll", f.request(&f.pairs[..1], Value::Null))
            .await
            .unwrap();
        let added = f
            .command(
                "enroll",
                f.request(&f.pairs[1..], first["revision"].clone()),
            )
            .await
            .unwrap();
        assert_eq!(added["savedPairs"].as_array().unwrap().len(), 2);
        let both = f
            .command("enroll", f.request(&[], added["revision"].clone()))
            .await
            .unwrap();
        assert_eq!(both["savedPairs"].as_array().unwrap().len(), 2);
        fs::remove_file(sidecar(&f.pairs[1].receipt, BINDING)).unwrap();
        assert!(
            action::admission::saved_operation(&f.pairs[1].config, &f.pairs[1].receipt).is_err()
        );
        assert!(
            f.command(
                "resume",
                json!({"expectedRevision":both["revision"],"pauseId":both["pause"]["id"]})
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn enrollment_cannot_legitimize_a_dropped_committed_saved_pair() {
        let f = Fixture::new();
        let enrolled = f
            .command("enroll", f.request(&f.pairs, Value::Null))
            .await
            .unwrap();
        let control_path = f.control.join("control.json");
        let mut damaged = read_json(&control_path).unwrap();
        damaged["scope"]["savedPairs"].as_array_mut().unwrap().pop();
        write(&control_path, &damaged);
        let before = fs::read(&control_path).unwrap();
        let files_before = fs::read_dir(&f.control).unwrap().count();
        let error = f
            .command("enroll", f.request(&[], enrolled["revision"].clone()))
            .await
            .unwrap_err();
        assert!(error.contains("population differs"), "{error}");
        assert_eq!(fs::read(&control_path).unwrap(), before);
        assert_eq!(fs::read_dir(&f.control).unwrap().count(), files_before);
    }

    #[tokio::test]
    async fn interrupted_first_saved_enrollment_completes_its_partial_declaration() {
        let f = Fixture::new();
        fs::create_dir(&f.control).unwrap();
        let member = Member::prepare(&f.pairs[0]).unwrap();
        let declaration = member.declaration(&f.control, "saved-test").unwrap();
        write(
            &sidecar(&f.pairs[0].receipt, REQUIRED),
            &serde_json::to_value(&declaration).unwrap(),
        );
        assert!(
            action::admission::saved_operation(&f.pairs[0].config, &f.pairs[0].receipt).is_err()
        );
        let enrolled = f
            .command("enroll", f.request(&f.pairs, Value::Null))
            .await
            .unwrap();
        assert_eq!(enrolled["savedPairs"].as_array().unwrap().len(), 2);
        f.command(
            "resume",
            json!({"expectedRevision":enrolled["revision"],"pauseId":enrolled["pause"]["id"]}),
        )
        .await
        .unwrap();
        assert!(
            action::admission::saved_operation(&f.pairs[0].config, &f.pairs[0].receipt)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn legacy_evidence_and_unreviewed_uncertainty_refuse_before_membership_writes() {
        let mut f = Fixture::new();
        write(
            &sidecar(&f.pairs[1].receipt, ".migration.json"),
            &json!({"existing":"do-not-override"}),
        );
        assert!(
            f.command("enroll", f.request(&f.pairs, Value::Null))
                .await
                .is_err()
        );
        assert!(declaration(&f.pairs[0].receipt).unwrap().is_none());
        fs::remove_file(sidecar(&f.pairs[1].receipt, ".migration.json")).unwrap();
        let mut receipt = read_json(&f.pairs[1].receipt).unwrap();
        receipt["attempt"]["outcome"] = json!("uncertain");
        write(&f.pairs[1].receipt, &receipt);
        f.pairs[1].receipt_sha256 = file_hash(&f.pairs[1].receipt).unwrap().unwrap();
        assert!(
            f.command("enroll", f.request(&f.pairs, Value::Null))
                .await
                .is_err()
        );
        assert!(declaration(&f.pairs[0].receipt).unwrap().is_none());
        let mut req = f.request(&f.pairs, Value::Null);
        req["retainedSavedPairs"] = json!([{"receipt":f.pairs[1].receipt,"receiptSha256":f.pairs[1].receipt_sha256,"reason":"Exact synthetic uncertainty remains unresolved"}]);
        f.command("enroll", req).await.unwrap();
        assert_eq!(read_json(&f.pairs[1].receipt).unwrap(), receipt);
    }
}
