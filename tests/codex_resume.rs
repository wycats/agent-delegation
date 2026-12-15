#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

const ID: &str = "52cad445-e754-41ed-b947-2dbe768072a3";
const OTHER: &str = "07a23e94-0a40-4e81-b845-ea9fbaa99af9";
const TIME: &str = "2026-12-14T08:00:00Z";

fn rollout_record(kind: &str, payload: Value) -> Value {
    json!({"timestamp": TIME, "type": kind, "payload": payload})
}

fn rollout_records(cwd: &Path) -> Vec<Value> {
    vec![
        rollout_record(
            "session_meta",
            json!({"id": ID, "timestamp": TIME, "cwd": cwd, "originator": "codex_exec", "cli_version": "fixture"}),
        ),
        rollout_record(
            "event_msg",
            json!({"type": "task_started", "turn_id": OTHER}),
        ),
        rollout_record(
            "response_item",
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first prompt"}]}),
        ),
        rollout_record(
            "response_item",
            json!({"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "first reply"}]}),
        ),
        rollout_record(
            "event_msg",
            json!({"type": "task_complete", "turn_id": OTHER, "last_agent_message": "first reply"}),
        ),
    ]
}

fn write_rollout(path: &Path, records: &[Value]) {
    let lines: Vec<_> = records.iter().map(Value::to_string).collect();
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

struct Fixture {
    tmp: TempDir,
    home: PathBuf,
    rollout: PathBuf,
    prior: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("home");
        let day = home.join("sessions/2026/12/14");
        fs::create_dir_all(&day).unwrap();
        fs::write(home.join("models_cache.json"),
            r#"{"models":[{"slug":"astra","context_window":10000},{"slug":"other","context_window":10000}]}"#).unwrap();
        let rollout = day.join(format!("rollout-2026-12-14T08-00-00-{ID}.jsonl"));
        write_rollout(&rollout, &rollout_records(root));
        fs::write(root.join("prompt"), "first prompt\n").unwrap();
        let fake = root.join("codex");
        fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$LOG"
printf '%s\n' "$CODEX_HOME" >> "$LOG"
while [ "$1" != "-o" ]; do shift; done
IFS= read -r prompt
if [ "$prompt" = "first prompt" ]; then prompt="first reply"; fi
printf '%s\n' "$prompt" > "$2"
printf '{"type":"thread.started","thread_id":"%s"}\n' "$EMITTED_ID"
if [ -f "$HOME/events" ]; then
  /bin/cat "$HOME/events"
else
  printf '{"type":"turn.completed"}\n'
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let prior = root.join("round1/runner");
        let fixture = Self {
            tmp,
            home,
            rollout,
            prior,
        };
        let output = fixture.run(&fixture.prior, false, ID, &[]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture
    }

    fn run(&self, dir: &Path, resume: bool, emitted: &str, extra: &[&str]) -> Output {
        let root = self.tmp.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-delegation"));
        cmd.current_dir(if resume { &self.home } else { root })
            .env_clear()
            .env("PATH", root)
            .env("HOME", root)
            .env("LOG", root.join("argv"))
            .env("EMITTED_ID", emitted)
            .args(["codex", "run", "--model", "astra", "--codex-home"])
            .arg(&self.home)
            .arg("--task")
            .arg(root.join("prompt"))
            .arg("--run-dir")
            .arg(dir)
            .arg("--cwd")
            .arg(root);
        if resume {
            cmd.arg("--resume-from").arg(&self.prior);
        }
        cmd.args(extra).output().unwrap()
    }

    fn read_completion(&self) -> Value {
        serde_json::from_slice(&fs::read(self.prior.join("completion.json")).unwrap()).unwrap()
    }

    fn refuse(&self, extra: &[&str]) {
        let log = self.tmp.path().join("argv");
        fs::write(&log, "uninvoked").unwrap();
        let out = self.run(&self.tmp.path().join("new/runner"), true, ID, extra);
        assert!(!out.status.success());
        assert!(!out.stderr.is_empty());
        assert_eq!(fs::read_to_string(log).unwrap(), "uninvoked");
        assert!(!self.tmp.path().join("new/runner").exists());
    }
}

#[test]
fn relative_workspace_and_home_remain_bound_after_the_caller_moves() {
    let f = Fixture::new();
    let root = fs::canonicalize(f.tmp.path()).unwrap();
    let home = root.join("home");
    assert!(
        f.run(&f.prior, false, ID, &["--cwd", ".", "--codex-home", "home"])
            .status
            .success()
    );
    for name in ["intent.json", "completion.json"] {
        let record: Value = serde_json::from_slice(&fs::read(f.prior.join(name)).unwrap()).unwrap();
        assert_eq!(record["cwd"], json!(root));
        assert_eq!(record["codexHome"], json!(home));
    }
    assert_eq!(f.read_completion()["resumable"], true);
    let output = f.run(
        &root.join("followup"),
        true,
        ID,
        &[
            "--cwd",
            root.to_str().unwrap(),
            "--codex-home",
            home.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn search_misses_on_a_completed_turn_succeed_and_legacy_failures_still_resume() {
    let f = Fixture::new();
    let root = f.tmp.path();
    let item = |command: &str| {
        json!({"type":"item.completed", "item":{
            "type":"command_execution", "command":command, "exit_code":1,
            "status":"failed", "aggregated_output":""
        }})
    };
    let events = [
        item(r#"/bin/zsh -lc "rg -n -i 'first|second' src""#),
        item("/usr/bin/grep -F 'no match' file"),
        json!({"type":"turn.completed"}),
    ];
    fs::write(
        root.join("events"),
        events.map(|e| e.to_string()).join("\n"),
    )
    .unwrap();
    assert!(f.run(&f.prior, false, ID, &[]).status.success());
    let mut receipt = f.read_completion();
    assert_eq!(receipt["toolErrors"], json!([]));
    assert_eq!(receipt["resumable"], true);
    assert!(
        f.run(&root.join("ordinary"), true, ID, &[])
            .status
            .success()
    );

    receipt["ok"] = json!(false);
    receipt["resumable"] = json!(false);
    let failure = "item failed: command_execution";
    receipt["toolErrors"] = json!([failure, failure]);
    let path = f.prior.join("completion.json");
    fs::write(&path, receipt.to_string()).unwrap();
    f.refuse(&[]);
    assert!(
        f.run(
            &root.join("reviewed"),
            true,
            ID,
            &["--reviewed-tool-failure"]
        )
        .status
        .success()
    );
    receipt["toolErrors"] = json!([failure]);
    fs::write(path, receipt.to_string()).unwrap();
    f.refuse(&["--reviewed-tool-failure"]);
}

#[test]
fn ambiguous_commands_diagnostics_and_unsuccessful_turns_keep_their_errors() {
    let f = Fixture::new();
    let root = f.tmp.path();
    let miss = json!({"type":"command_execution","command":"rg word file",
        "exit_code":1, "status":"failed", "aggregated_output":""});
    for (field, value) in [
        ("command", json!("rg word file; false")),
        (
            "command",
            json!("/bin/bash -lc 'rg word file | grep other'"),
        ),
        ("command", json!(r#"rg "$(false)" file"#)),
        ("command", json!("rg word file 2>/dev/null")),
        ("command", json!("git grep word file")),
        ("command", json!("./rg word file")),
        ("exit_code", json!(2)),
        ("status", json!("declined")),
        ("aggregated_output", json!("grep: file: Permission denied")),
        ("error", json!("permission denied")),
        ("type", json!("other_tool")),
    ] {
        let mut real = miss.clone();
        real[field] = value;
        let events = [
            json!({"type":"item.completed","item":miss}),
            json!({"type":"item.completed","item":real}),
            json!({"type":"turn.completed"}),
        ];
        fs::write(
            root.join("events"),
            events.map(|e| e.to_string()).join("\n"),
        )
        .unwrap();
        assert!(!f.run(&f.prior, false, ID, &[]).status.success(), "{real}");
        let receipt = f.read_completion();
        assert_eq!(receipt["toolErrors"].as_array().unwrap().len(), 1, "{real}");
        assert_eq!(receipt["resumable"], false);
    }
    let failed_item = json!({"type":"item.completed","item":miss});
    for tail in ["", r#"{"type":"turn.failed","message":"provider failed"}"#] {
        fs::write(root.join("events"), format!("{failed_item}\n{tail}")).unwrap();
        assert!(!f.run(&f.prior, false, ID, &[]).status.success());
        assert_eq!(
            f.read_completion()["toolErrors"][0],
            "item failed: command_execution"
        );
    }
}

#[test]
fn resumes_a_legacy_receipt_by_exact_uuid_with_fresh_output() {
    let f = Fixture::new();
    let root = f.tmp.path();
    let mut legacy = f.read_completion();
    assert_eq!(legacy["resumable"], true);
    legacy["resumable"] = json!(false);
    fs::write(f.prior.join("completion.json"), legacy.to_string()).unwrap();
    let dir = root.join("round2/runner");
    fs::write(root.join("prompt"), "follow up\n").unwrap();
    let out = f.run(&dir, true, ID, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = fs::read_to_string(root.join("argv")).unwrap();
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        [
            "-a",
            "never",
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "workspace-write",
            "-o",
            dir.join("final.txt").to_str().unwrap(),
            "-m",
            "astra",
            "-C",
            root.to_str().unwrap(),
            "resume",
            ID,
            "-",
            f.home.to_str().unwrap()
        ]
    );
    assert_eq!(
        fs::read_to_string(dir.join("final.txt")).unwrap(),
        "follow up\n"
    );
    assert_eq!(
        fs::read_to_string(f.prior.join("final.txt")).unwrap(),
        "first reply\n"
    );
    assert_eq!(f.read_completion(), legacy);
    assert!(!f.run(&dir, true, ID, &[]).status.success());
    assert!(!f.run(&f.prior, true, ID, &[]).status.success());
}

#[test]
fn refuses_missing_mismatched_or_unsuccessful_evidence_before_launch() {
    let f = Fixture::new();
    let original = f.read_completion();
    let receipt = f.prior.join("completion.json");
    for (key, value) in [
        ("threadId", json!(OTHER)),
        ("threadId", json!("--last")),
        ("provider", json!("claude")),
        ("ok", json!(false)),
        ("exitCode", json!(1)),
        ("hasWrittenReply", json!(false)),
        ("model", json!("other")),
        ("codexHome", json!("/other")),
        ("cwd", json!("/")),
        ("events", json!("../events.jsonl")),
        ("toolErrors", json!(["failed"])),
    ] {
        let mut bad = original.clone();
        bad[key] = value;
        fs::write(&receipt, bad.to_string()).unwrap();
        f.refuse(&[]);
    }
    fs::remove_file(&receipt).unwrap();
    f.refuse(&[]);
    fs::write(&receipt, original.to_string()).unwrap();
    f.refuse(&["--model", "other"]);
    f.refuse(&["--sandbox", "read-only"]);
    let events = f.prior.join("events.jsonl");
    let good = fs::read_to_string(&events).unwrap();
    for bad in [
        String::new(),
        "bad json".into(),
        good.replace(ID, OTHER),
        good.replace("turn.completed", "turn.started"),
        format!("{good}{good}"),
    ] {
        fs::write(&events, bad).unwrap();
        f.refuse(&[]);
    }
    fs::write(&events, good).unwrap();
    let mut records = rollout_records(f.tmp.path());
    records[0]["payload"]["id"] = json!(OTHER);
    write_rollout(&f.rollout, &records);
    f.refuse(&[]);
    fs::remove_file(&f.rollout).unwrap();
    f.refuse(&[]);
}

#[test]
fn refuses_partial_or_discarded_rollout_history_before_launch() {
    let f = Fixture::new();
    let records = rollout_records(f.tmp.path());
    for len in 0..records.len() {
        write_rollout(&f.rollout, &records[..len]);
        f.refuse(&[]);
    }
    for missing in [1, 2, 3] {
        let mut partial = records.clone();
        partial.remove(missing);
        write_rollout(&f.rollout, &partial);
        f.refuse(&[]);
    }
    let mut numbered = records.clone();
    for (index, record) in numbered.iter_mut().enumerate() {
        // Leave a gap before the reply, as if an intervening tool record were lost.
        record["ordinal"] = json!(if index >= 3 { index + 1 } else { index });
    }
    write_rollout(&f.rollout, &numbered);
    f.refuse(&[]);
    for (index, pointer, value) in [
        (2, "/payload/content/0/text", " "),
        (2, "/type", "event_msg"),
        (3, "/payload/content/0/text", "unrelated reply"),
        (3, "/payload/phase", "commentary"),
        (4, "/payload/turn_id", ID),
        (4, "/payload/last_agent_message", "unrelated reply"),
    ] {
        let mut partial = records.clone();
        *partial[index].pointer_mut(pointer).unwrap() = json!(value);
        write_rollout(&f.rollout, &partial);
        f.refuse(&[]);
    }
    for tail in [
        records[1].clone(),
        rollout_record("compacted", json!({"message":"", "replacement_history":[]})),
        rollout_record(
            "event_msg",
            json!({"type":"thread_rolled_back","num_turns":1}),
        ),
    ] {
        let mut changed = records.clone();
        changed.push(tail);
        write_rollout(&f.rollout, &changed);
        f.refuse(&[]);
    }
    write_rollout(&f.rollout, &records);
    let mut damaged = fs::read(&f.rollout).unwrap();
    damaged.extend_from_slice(br#"{"timestamp":"#);
    fs::write(&f.rollout, damaged).unwrap();
    f.refuse(&[]);
}

#[test]
fn cli_returning_another_thread_cannot_report_completion() {
    let f = Fixture::new();
    let dir = f.tmp.path().join("new");
    let out = f.run(&dir, true, OTHER, &[]);
    assert!(!out.status.success());
    let receipt: Value =
        serde_json::from_slice(&fs::read(dir.join("completion.json")).unwrap()).unwrap();
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["resumable"], false);
    assert_eq!(receipt["threadId"], OTHER);
}

#[test]
fn explicit_review_can_continue_a_completed_turn_with_failed_tool_items() {
    let f = Fixture::new();
    let path = f.prior.join("events.jsonl");
    let good = fs::read_to_string(&path).unwrap().replace(
        r#"{"type":"turn.completed"}"#,
        "{\"type\":\"item.completed\",\"item\":{\"status\":\"failed\",\"type\":\"command_execution\"}}\n{\"type\":\"turn.completed\"}"
    );
    fs::write(&path, &good).unwrap();
    let mut receipt = f.read_completion();
    receipt["ok"] = json!(false);
    receipt["resumable"] = json!(false);
    receipt["toolErrors"] = json!(["item failed: command_execution"]);
    fs::write(f.prior.join("completion.json"), receipt.to_string()).unwrap();
    f.refuse(&[]);
    let out = f.run(
        &f.tmp.path().join("reviewed"),
        true,
        ID,
        &["--reviewed-tool-failure"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A provider failure with the same text must not qualify as an item failure.
    fs::write(
        path,
        good.replace(
            r#""type":"item.completed""#,
            r#""type":"turn.failed","message":"item failed: command_execution""#,
        ),
    )
    .unwrap();
    f.refuse(&["--reviewed-tool-failure"]);
}

#[test]
fn workspace_independent_turns_move_only_between_attempt_scratch_directories() {
    let f = Fixture::new();
    let old = f.prior.parent().unwrap().join("scratch");
    let new = f.tmp.path().join("round2/scratch");
    fs::create_dir(&old).unwrap();
    fs::create_dir_all(&new).unwrap();
    for file in ["completion.json", "intent.json"] {
        let path = f.prior.join(file);
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["cwd"] = json!(old);
        fs::write(path, record.to_string()).unwrap();
    }
    let dir = new.parent().unwrap().join("runner");
    assert!(
        !f.run(&dir, true, ID, &["--cwd", new.to_str().unwrap()])
            .status
            .success()
    );
    assert!(!f.run(&dir, true, ID, &["--fresh-scratch"]).status.success());
    let out = f.run(
        &dir,
        true,
        ID,
        &["--cwd", new.to_str().unwrap(), "--fresh-scratch"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fresh_turn_requires_turn_completed_and_discounts_empty_command_v_probes() {
    let f = Fixture::new();

    // Missing turn.completed on a fresh turn must not report ok: true.
    fs::write(f.tmp.path().join("events"), "").unwrap();
    let missing_dir = f.tmp.path().join("missing-completed");
    let out = f.run(&missing_dir, false, ID, &[]);
    assert!(!out.status.success());
    let completion: Value =
        serde_json::from_slice(&fs::read(missing_dir.join("completion.json")).unwrap()).unwrap();
    assert_eq!(completion["ok"], json!(false));

    // Empty `command -v ... || command -v ...` exit 1 probe is discounted on a completed turn.
    let probe_events = concat!(
        r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1,"error":null,"aggregated_output":"","command":"/bin/zsh -lc 'command -v magick || command -v convert'"}}"#,
        "\n",
        r#"{"type":"turn.completed"}"#,
        "\n",
    );
    fs::write(f.tmp.path().join("events"), probe_events).unwrap();
    let probe_dir = f.tmp.path().join("probe-ok");
    let out = f.run(&probe_dir, false, ID, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let completion: Value =
        serde_json::from_slice(&fs::read(probe_dir.join("completion.json")).unwrap()).unwrap();
    assert_eq!(completion["ok"], json!(true));
    assert_eq!(completion["toolErrors"], json!([]));

    // Unwrapped `command -v missing` (no shell wrapper, no ||) is also discounted.
    let direct_events = concat!(
        r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1,"error":null,"aggregated_output":"","command":"command -v missing"}}"#,
        "\n",
        r#"{"type":"turn.completed"}"#,
        "\n",
    );
    fs::write(f.tmp.path().join("events"), direct_events).unwrap();
    let direct_dir = f.tmp.path().join("direct-probe-ok");
    let out = f.run(&direct_dir, false, ID, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn reviewed_tool_failure_accepts_legacy_v045_and_pr21_mixed_probe_receipts() {
    let f = Fixture::new();
    let path = f.prior.join("events.jsonl");
    let mixed = concat!(
        r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1,"error":null,"aggregated_output":"","command":"/bin/zsh -lc 'rg nope src'"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1,"error":null,"aggregated_output":"","command":"/bin/zsh -lc 'command -v magick'"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1,"error":null,"aggregated_output":"","command":"command -v missing"}}"#,
        "\n",
        r#"{"type":"turn.completed"}"#,
    );
    let updated = fs::read_to_string(&path)
        .unwrap()
        .replace(r#"{"type":"turn.completed"}"#, mixed);
    fs::write(&path, updated).unwrap();

    // PR #21 (5eb4aec) recorded only the unwrapped probe (1 toolError).
    let mut receipt = f.read_completion();
    receipt["ok"] = json!(false);
    receipt["resumable"] = json!(false);
    receipt["toolErrors"] = json!(["item failed: command_execution"]);
    fs::write(f.prior.join("completion.json"), receipt.to_string()).unwrap();
    let out = f.run(
        &f.tmp.path().join("reviewed-pr21"),
        true,
        ID,
        &["--reviewed-tool-failure"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // v0.4.5 recorded both command -v probes (2 toolErrors).
    receipt["toolErrors"] = json!([
        "item failed: command_execution",
        "item failed: command_execution"
    ]);
    fs::write(f.prior.join("completion.json"), receipt.to_string()).unwrap();
    let out = f.run(
        &f.tmp.path().join("reviewed-v045"),
        true,
        ID,
        &["--reviewed-tool-failure"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
