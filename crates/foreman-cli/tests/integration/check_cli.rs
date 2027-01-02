use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::MockUnixRpcServer;
use serde_json::{Value, json};
use tempfile::TempDir;

const CONFIG: &str = "contract: 2\nareas: [app]\ncontrol_issue: 1\nobservations_issue: 2\nmerge:\n  required_checks: [check]\n";
const SCHEDULE: [&str; 5] = ["check", "schedule", "acme/app", "--file", "check.json"];

fn foreman(dir: &Path, args: &[&str]) -> Output {
    foreman_human(dir, &[args, &["--json"]].concat())
}

fn foreman_human(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_foreman"))
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .unwrap()
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
}

fn checkout(draft: &Value) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(".github")).unwrap();
    fs::write(dir.path().join(".github/foreman.yml"), CONFIG).unwrap();
    fs::write(dir.path().join("check.json"), draft.to_string()).unwrap();
    dir
}

fn draft() -> Value {
    json!({
        "check_id": "slow-step", "target_issue": 7,
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "spec": {
            "probe": "reminder", "judge_mode": "never",
            "on_pass": "comment_issue", "on_fail": "notify_only"
        }
    })
}

#[test]
fn validate_checks_a_draft_offline_against_the_schema_and_configured_issues() {
    for (field, value, code) in [
        ("check_id", json!("slow-step"), EXIT_OK),
        ("repo", json!("acme/app"), EXIT_OK),
        ("repo", json!("acme/other"), EXIT_FINDINGS),
        ("issue", json!(3), EXIT_FINDINGS),
        ("check_id", json!("Slow step"), EXIT_FINDINGS),
        ("target_issue", json!(1), EXIT_FINDINGS),
        ("target_issue", json!(2), EXIT_FINDINGS),
        ("deadline", json!("2027-01-09T00:00:00Z"), EXIT_FINDINGS),
        ("spec", json!({"probe": "shell"}), EXIT_FINDINGS),
    ] {
        let mut draft = draft();
        draft[field] = value.clone();
        let dir = checkout(&draft);
        let args = ["check", "validate", "acme/app", "--file", "check.json"];
        let output = foreman(dir.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{field}={value}: {output:?}"
        );
        assert_eq!(
            json_of(&output)["valid"],
            code == EXIT_OK,
            "{field}={value}"
        );
    }
}

#[test]
fn keygen_keeps_one_private_key_and_signing_refuses_an_unsafe_one() {
    let dir = checkout(&draft());
    let key = dir.path().join(".config/foreman/check-signing.key");
    let schedule = || foreman(dir.path(), &SCHEDULE).status.code();
    let keygen = || json_of(&foreman(dir.path(), &["check", "keygen"]));
    assert_eq!(schedule(), Some(EXIT_USAGE_OR_ERROR));

    let created = keygen();
    assert_eq!(created["created"], true);
    let public_key = created["public_key"].as_str().unwrap();
    assert!(public_key.starts_with("ed25519:"));
    let mode = fs::metadata(&key).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let kept = keygen();
    assert_eq!(kept["created"], false);
    assert_eq!(kept["public_key"], public_key);
    assert_eq!(schedule(), Some(EXIT_OK));

    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(schedule(), Some(EXIT_USAGE_OR_ERROR));
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let moved = dir.path().join("moved.key");
    fs::rename(&key, &moved).unwrap();
    symlink(&moved, &key).unwrap();
    assert_eq!(schedule(), Some(EXIT_USAGE_OR_ERROR));
}

#[test]
fn schedule_and_cancel_reach_foremand_only_with_publish() {
    let dir = checkout(&draft());
    let keygen = foreman(dir.path(), &["check", "keygen"]);
    assert!(keygen.status.success(), "{keygen:?}");
    let cancel = ["check", "cancel", "acme/app", "slow-step"];
    for (args, op) in [(&SCHEDULE[..], "schedule"), (&cancel, "cancel")] {
        for (delivery, code) in [
            (json!({"status": "delivered", "comment_id": 9}), EXIT_OK),
            (
                json!({"status": "failed", "reason": "issue #2 is closed"}),
                EXIT_FINDINGS,
            ),
            (
                json!({"status": "uncertain", "reason": "timeout"}),
                EXIT_FINDINGS,
            ),
        ] {
            let server = MockUnixRpcServer::start("foremand.sock", move |_, _| {
                Ok(json!({
                    "repo": "acme/app", "issue": 2, "check_id": "slow-step",
                    "delivery": delivery, "dry_run": false
                }))
            });
            let socket = ["--socket", server.socket_path.to_str().unwrap()];
            let run = |flags: &[&str]| foreman(dir.path(), &[args, &socket, flags].concat());
            let preview = run(&[]);
            assert_eq!(preview.status.code(), Some(EXIT_OK), "{preview:?}");
            let preview = json_of(&preview);
            assert_eq!(preview["dry_run"], true);
            assert_eq!(preview["record"]["op"], op);
            assert_eq!(json_of(&run(&["--dry-run"])), preview);
            let conflicting = run(&["--dry-run", "--publish"]);
            assert_eq!(conflicting.status.code(), Some(EXIT_USAGE_OR_ERROR));
            assert!(server.captured.lock().unwrap().is_empty());

            assert_eq!(run(&["--publish"]).status.code(), Some(code));
            let calls = server.captured.lock().unwrap();
            let [(called, params)] = &calls[..] else {
                panic!("{calls:?}");
            };
            assert_eq!(called, "check.publish");
            assert_eq!(params["signed_marker"], preview["marker"]);
        }
    }
}

#[test]
fn show_prints_the_evidence_of_a_check_without_control_characters() {
    let reply = json!({
        "repo": "acme/app", "issue": 2, "anomalies": [],
        "check": {
            "check_id": "slow-step", "state": "completed", "verdict": "failed",
            "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
            "schedule_digest": "a", "schedule_comment_id": 5, "result_comment_id": 6,
            "schedule": {"summary": "Watch\u{1b}[2J the run",
                "refs": {"issue": 4, "pr": 3, "doc": "docs/latency.md"}, "spec": {
                "probe": "github", "judge_mode": "never",
                "on_pass": "record_only", "on_fail": "notify_only",
                "target": {"kind": "check_run", "name": "e2e\u{1b}[31m\u{9b}\nforged"},
                "ready_when": {"max_sample_age_secs": 600},
                "assertions": [
                    {"metric": "p95_ms", "op": "lte", "value": 50},
                    {"metric": "stage", "op": "eq", "value": "done\u{7f}"}
                ]
            }},
            "result": {"evaluated_at": "2027-01-11T00:00:00Z", "observed": {"p95_ms": 90, "stage": "done"},
                "sample": {"run_id": 91, "sampled_at": "2027-01-10T23:59:00Z"}}
        }
    });
    let served = reply.clone();
    let server = MockUnixRpcServer::start("foremand.sock", move |_, _| Ok(served.clone()));
    let dir = TempDir::new().unwrap();
    let socket = server.socket_path.to_str().unwrap();
    let args = ["check", "show", "acme/app", "slow-step", "--socket", socket];
    assert_eq!(json_of(&foreman(dir.path(), &args)), reply);

    let output = foreman_human(dir.path(), &args);
    assert_eq!(output.status.code(), Some(EXIT_OK), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let is_raw = |c: char| c.is_control() && c != '\n';
    assert!(!text.contains(is_raw), "{text:?}");
    let lines: Vec<_> = text.lines().map(str::trim).collect();
    for expected in [
        "evaluated_at: 2027-01-11T00:00:00Z",
        r"probe: github, kind check_run, name e2e\u{1b}[31m\u{9b}\nforged",
        "ready_when: max_sample_age_secs 600",
        "assertion: p95_ms lte 50",
        r#"assertion: stage eq "done\u{7f}""#,
        "observed: p95_ms 90, stage done",
        r"summary: Watch\u{1b}[2J the run",
        "refs: doc docs/latency.md, issue 4, pr 3",
        "sample: run_id 91, sampled_at 2027-01-10T23:59:00Z",
    ] {
        assert!(lines.contains(&expected), "{expected} is missing: {text}");
    }
}
