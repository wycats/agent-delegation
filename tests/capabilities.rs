use std::{fs, process::Command};

#[test]
fn capabilities_do_not_require_configuration_or_an_editor() {
    let empty = tempfile::tempdir().unwrap();
    let missing = empty.path().join("must-not-be-read");
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agent-delegation"))
            .args(args)
            .current_dir(empty.path())
            .env("PATH", empty.path())
            .env("AGENT_DELEGATION_CONFIG", &missing)
            .env("AGENT_DELEGATION_CODE", &missing)
            .env("AGENT_DELEGATION_USER_DATA_DIR", &missing)
            .output()
            .unwrap()
    };
    let output = invoke(&["capabilities", "--json"]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let capability: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(capability["version"], 1);
    assert_eq!(capability["scope"], "compiled-protocol-only");
    assert_eq!(capability["action"]["wait"]["hostQueries"], false);
    assert_eq!(
        capability["action"]["completion"],
        serde_json::json!({"version":1,"scope":"retained-terminal","legacyDiagnostic":"exact-final-markdown-suffix","taskAcceptance":false,"retryAuthorization":false})
    );
    assert_eq!(
        capability["action"]["kinds"],
        serde_json::json!(["start", "continue"])
    );
    assert_eq!(
        capability["action"]["continuation"]["predecessorCompareAndSwap"],
        false
    );
    assert_eq!(
        capability["action"]["continuation"]["predecessorAuthority"],
        "retained-local-chain"
    );
    assert_eq!(
        capability["action"]["continuation"]["remoteHistory"],
        "may-include-outside-contributions"
    );
    assert_eq!(fs::read_dir(empty.path()).unwrap().count(), 0);
    for malformed in [
        vec!["capabilities"],
        vec!["capabilities", "--json", "unexpected"],
        vec!["--config", "absent", "capabilities", "--json"],
    ] {
        let refused = invoke(&malformed);
        assert!(!refused.status.success());
        assert!(refused.stdout.is_empty());
    }
}
