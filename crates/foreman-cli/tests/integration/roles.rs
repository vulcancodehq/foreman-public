use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use clap::Parser;
use foreman_ipc::current_euid;
use serde_json::{Value, json};

use super::*;
use crate::{Cli, Command as CliCommand};

fn exit_code(err: &CliError) -> i32 {
    match err {
        CliError::Runtime { exit_code, .. } => *exit_code,
        CliError::Usage(_) => foreman_protocol::EXIT_USAGE_OR_ERROR,
        CliError::BrokenPipe => EXIT_OK,
    }
}

fn roles_set(argv: &[&str], helper_stdout: &str) -> (i32, Option<Value>, Vec<String>) {
    let mut requests = Vec::new();
    let args = ["foreman", "roles", "set"].iter().chain(argv);
    let args = match Cli::try_parse_from(args) {
        Ok(Cli {
            command:
                Some(CliCommand::Roles {
                    action: RolesAction::Set(args),
                }),
            ..
        }) => args,
        Ok(other) => panic!("unexpected parse {other:?}"),
        Err(err) => return (err.exit_code(), None, requests),
    };
    let result = set(args, |request| {
        requests.push(String::from_utf8(request.to_vec()).unwrap());
        Ok(Output {
            status: ExitStatus::from_raw(0),
            stdout: helper_stdout.into(),
            stderr: Vec::new(),
        })
    });
    match result {
        Ok(report) => (
            EXIT_OK,
            Some(serde_json::to_value(report).unwrap()),
            requests,
        ),
        Err(err) => (exit_code(&err), None, requests),
    }
}

#[test]
fn set_validates_before_running_the_helper_and_reports_its_reply() {
    let written = r#"{"revision":4,"updated_at":"2026-12-17T10:00:00Z"}"#;
    let request = r#"{"role":"reviewer","model":"opus","effort":"high"}"#;
    let qa_request = r#"{"role":"qa","model":"sonnet","effort":"low"}"#;
    let drafter_request = r#"{"role":"drafter","model":"haiku"}"#;
    let verifier_request = r#"{"role":"verifier","model":"opus","effort":"max"}"#;
    let cases: &[(&[&str], &str, i32, Option<&str>)] = &[
        (
            &["drafter", "--model", "haiku"],
            written,
            0,
            Some(drafter_request),
        ),
        (
            &["verifier", "--model", "opus", "--effort", "max"],
            written,
            0,
            Some(verifier_request),
        ),
        (
            &["lead", "--model", "opus", "--effort", "high"],
            written,
            2,
            None,
        ),
        (
            &["reviewer", "--model", "claude-opus-4-6", "--effort", "high"],
            written,
            2,
            None,
        ),
        (
            &["reviewer", "--model", "opus", "--effort", "max"],
            written,
            2,
            None,
        ),
        (
            &["qa", "--model", "sonnet", "--effort", "max"],
            written,
            2,
            None,
        ),
        (
            &["qa", "--model", "sonnet", "--effort", "low"],
            written,
            0,
            Some(qa_request),
        ),
        (
            &[
                "reviewer",
                "--model",
                "opus",
                "--effort",
                "high",
                "--dry-run",
            ],
            written,
            0,
            None,
        ),
        (
            &["reviewer", "--model", "opus", "--effort", "high"],
            written,
            0,
            Some(request),
        ),
        (
            &["reviewer", "--model", "opus", "--effort", "high"],
            r#"{"error":"no"}"#,
            2,
            Some(request),
        ),
        (
            &["reviewer", "--model", "opus", "--effort", "high"],
            "",
            2,
            Some(request),
        ),
        (&["drafter", "--model", "unlisted-model"], written, 2, None),
        (
            &["verifier", "--model", "gpt-6-luna", "--effort", "ultra"],
            written,
            2,
            None,
        ),
    ];
    for (argv, helper_stdout, expected_exit, expected_request) in cases {
        let (exit, report, requests) = roles_set(argv, helper_stdout);
        assert_eq!(exit, *expected_exit, "{argv:?}");
        assert_eq!(
            requests,
            expected_request
                .iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>(),
            "{argv:?}"
        );
        if exit == EXIT_OK {
            let dry_run = argv.contains(&"--dry-run");
            let effort = argv
                .windows(2)
                .find_map(|pair| (pair[0] == "--effort").then_some(pair[1]));
            let report = report.unwrap();
            assert_eq!(
                report,
                json!({
                    "dry_run": dry_run,
                    "role": argv[0],
                    "model": argv[2],
                    "effort": effort,
                    "harness": "claude",
                    "revision": if dry_run { Value::Null } else { json!(4) },
                    "updated_at": if dry_run { Value::Null } else { json!("2026-12-17T10:00:00Z") },
                })
            );
            foreman_contract::schema::validate_command_result("v2-roles-set", &report).unwrap();
        }
    }
}

#[test]
fn show_lists_roles_by_harness_and_refuses_invalid_files() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let path = tmp.path().join("roles.json");
    let uid = current_euid();
    assert_eq!(exit_code(&show(&path, uid).unwrap_err()), 2);

    let file = json!({
        "version": 1,
        "revision": 2,
        "updated_at": "2026-12-17T10:00:00Z",
        "roles": {
            "implementer": {
                "claude": {"model": "opus", "effort": "high"},
                "codex": {"model": "gpt-6.2-sol", "effort": "ultra"},
            },
            "reviewer": {"model": "gpt-6.1-sol", "effort": "high"},
            "qa": {"model": "sonnet"},
            "drafter": {
                "agy": {"model": "gemini-4-neon", "effort": "xhigh"},
                "codex": {"model": "gpt-6.2-sol", "effort": "ultra"},
            },
            "verifier": {"model": "haiku"},
        },
    });
    fs::write(&path, file.to_string()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let report = serde_json::to_value(show(&path, uid).unwrap()).unwrap();
    assert_eq!(
        report,
        json!({
            "path": path,
            "version": 1,
            "revision": 2,
            "updated_at": "2026-12-17T10:00:00Z",
            "roles": {
                "implementer": null,
                "designer": null,
                "reviewer": {"model": "gpt-6.1-sol", "effort": "high", "harness": "codex"},
                "qa": {"model": "sonnet", "effort": null, "harness": "claude"},
                "drafter": null,
                "verifier": {"model": "haiku", "effort": null, "harness": "claude"},
            },
            "harnesses": {
                "agy": {
                    "drafter": {"model": "gemini-4-neon", "effort": "xhigh", "harness": "agy"},
                    "verifier": null,
                },
                "claude": {
                    "drafter": null,
                    "verifier": {"model": "haiku", "effort": null, "harness": "claude"},
                },
                "codex": {
                    "drafter": {"model": "gpt-6.2-sol", "effort": "ultra", "harness": "codex"},
                    "verifier": null,
                },
            },
            "implementer_harnesses": {
                "claude": {"model": "opus", "effort": "high", "harness": "claude"},
                "codex": {"model": "gpt-6.2-sol", "effort": "ultra", "harness": "codex"},
            },
        })
    );
    foreman_contract::schema::validate_command_result("v2-roles-show", &report).unwrap();

    fs::write(
        &path,
        file.to_string().replace("sonnet", "claude-sonnet-4-6"),
    )
    .unwrap();
    assert_eq!(exit_code(&show(&path, uid).unwrap_err()), 2);
}

#[test]
fn fallback_command_preserves_request_as_one_argument() {
    let request = r#"{"model":"name with spaces, apostrophe ', dollar $ and backtick `"}"#;
    let cmd = format!("sudo() {{ cat; }}; {}", fallback_command(request));
    let out = Command::new("/bin/sh").args(["-c", &cmd]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, request.as_bytes());
}
