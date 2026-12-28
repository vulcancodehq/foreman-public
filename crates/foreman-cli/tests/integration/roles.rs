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

fn private_tmp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn roles_set(argv: &[&str], helper_stdout: &str) -> (i32, Option<Value>, Vec<String>) {
    let argv: Vec<_> = ["set"].iter().chain(argv).copied().collect();
    let tmp = private_tmp();
    roles_change(&argv, tmp.path(), helper_stdout)
}

fn roles_change(
    argv: &[&str],
    dir: &Path,
    helper_stdout: &str,
) -> (i32, Option<Value>, Vec<String>) {
    let mut requests = Vec::new();
    let args = ["foreman", "roles"].iter().chain(argv);
    let action = match Cli::try_parse_from(args) {
        Ok(Cli {
            command: Some(CliCommand::Roles { action }),
            ..
        }) => action,
        Ok(other) => panic!("unexpected parse {other:?}"),
        Err(err) => return (err.exit_code(), None, requests),
    };
    let run_helper = |request: &[u8]| {
        requests.push(String::from_utf8(request.to_vec()).unwrap());
        Ok(Output {
            status: ExitStatus::from_raw(0),
            stdout: helper_stdout.into(),
            stderr: Vec::new(),
        })
    };
    let uid = current_euid();
    let result = match action {
        RolesAction::Set(args) => set(args, &dir.join("providers.json"), uid, run_helper)
            .map(|report| serde_json::to_value(report).unwrap()),
        RolesAction::Unset(args) => unset(args, &dir.join("roles.json"), uid, run_helper)
            .map(|report| serde_json::to_value(report).unwrap()),
        RolesAction::Show => panic!("show never runs the helper"),
    };
    match result {
        Ok(report) => (EXIT_OK, Some(report), requests),
        Err(err) => (exit_code(&err), None, requests),
    }
}

#[test]
fn set_validates_before_running_the_helper_and_reports_its_reply() {
    let written = r#"{"revision":4,"updated_at":"2026-12-17T10:00:00Z"}"#;
    let request = r#"{"action":"set","role":"reviewer","model":"opus","effort":"high"}"#;
    let qa_request = r#"{"action":"set","role":"qa","model":"sonnet","effort":"low"}"#;
    let drafter_request = r#"{"action":"set","role":"drafter","model":"haiku"}"#;
    let verifier_request = r#"{"action":"set","role":"verifier","model":"opus","effort":"max"}"#;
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
    let tmp = private_tmp();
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

    let route = json!({
        "provider": "opencode", "model": "glm-5", "effort": "high",
        "context_window_tokens": 200_000, "auto_compact_window_tokens": 150_000,
        "max_output_tokens": 64_000,
    });
    let minimal = json!({"provider": "openrouter", "model": "@preset/deepseek-only"});
    let native = json!({"model": "opus", "effort": "high"});
    let choice = json!({"model": "opus", "effort": "high", "harness": "claude"});
    for (implementer, role, harnesses) in [
        (
            json!({"claude": native, "glm": route, "open-weights": minimal}),
            choice.clone(),
            json!({"claude": choice}),
        ),
        (
            json!({"glm": route, "open-weights": minimal}),
            Value::Null,
            Value::Null,
        ),
    ] {
        let mut file = file.clone();
        file["roles"]["implementer"] = implementer;
        fs::write(&path, file.to_string()).unwrap();
        let report = serde_json::to_value(show(&path, uid).unwrap()).unwrap();
        assert_eq!(report["roles"]["implementer"], role);
        assert_eq!(report["implementer_harnesses"], harnesses);
        assert_eq!(
            report["implementer_providers"],
            json!({"glm": route, "open-weights": minimal})
        );
        foreman_contract::schema::validate_command_result("v2-roles-show", &report).unwrap();
    }

    fs::write(
        &path,
        file.to_string().replace("sonnet", "claude-sonnet-4-6"),
    )
    .unwrap();
    assert_eq!(exit_code(&show(&path, uid).unwrap_err()), 2);
}

#[test]
fn provider_routes_are_validated_before_the_helper_runs() {
    let tmp = private_tmp();
    let providers = tmp.path().join("providers.json");
    let gateway = r#"{"version":1,"providers":{"gateway":{"base_url":"https://gateway.test","credential_key":"GATEWAY_KEY"}}}"#;
    let roles = json!({
        "version": 1, "revision": 3, "updated_at": "",
        "roles": {"implementer": {"glm": {"provider": "gateway", "model": "glm-5"}}},
    });
    fs::write(tmp.path().join("roles.json"), roles.to_string()).unwrap();
    let written = r#"{"revision":4,"updated_at":"2026-12-17T10:00:00Z"}"#;
    let run = |command: &str| {
        let argv: Vec<_> = command.split(' ').collect();
        roles_change(&argv, tmp.path(), written)
    };

    let openrouter =
        "set implementer --model @preset/deepseek-only --route open-weights --provider openrouter";
    let set_gateway = "set implementer --model glm-5 --effort high --route glm --provider gateway \
        --context-window-tokens 200000 --auto-compact-window-tokens 150000 --max-output-tokens 64000";
    let unset_glm = "unset implementer --route glm";
    assert_eq!(run(openrouter).0, EXIT_OK);
    assert_eq!(run(set_gateway).0, 2);
    fs::write(&providers, gateway).unwrap();

    for (command, schema, mut report, request) in [
        (
            openrouter,
            "v2-roles-set",
            json!({
                "role": "implementer", "route": "open-weights", "provider": "openrouter",
                "model": "@preset/deepseek-only", "effort": null, "harness": "claude",
            }),
            json!({
                "action": "set_route", "role": "implementer", "route": "open-weights",
                "entry": {"provider": "openrouter", "model": "@preset/deepseek-only"},
            }),
        ),
        (
            set_gateway,
            "v2-roles-set",
            json!({
                "role": "implementer", "route": "glm", "provider": "gateway",
                "model": "glm-5", "effort": "high", "harness": "claude",
                "context_window_tokens": 200_000, "auto_compact_window_tokens": 150_000,
                "max_output_tokens": 64_000,
            }),
            json!({
                "action": "set_route", "role": "implementer", "route": "glm",
                "entry": {
                    "provider": "gateway", "model": "glm-5", "effort": "high",
                    "context_window_tokens": 200_000, "auto_compact_window_tokens": 150_000,
                    "max_output_tokens": 64_000,
                },
            }),
        ),
        (
            unset_glm,
            "v2-roles-unset",
            json!({"role": "implementer", "route": "glm"}),
            json!({"action": "unset_route", "role": "implementer", "route": "glm"}),
        ),
    ] {
        for dry_run in [false, true] {
            let (exit, actual, requests) = if dry_run {
                run(&format!("{command} --dry-run"))
            } else {
                run(command)
            };
            assert_eq!(exit, EXIT_OK, "{command}");
            report["dry_run"] = json!(dry_run);
            report["revision"] = if dry_run { Value::Null } else { json!(4) };
            report["updated_at"] = if dry_run {
                Value::Null
            } else {
                json!("2026-12-17T10:00:00Z")
            };
            let actual = actual.unwrap();
            assert_eq!(actual, report, "{command}");
            foreman_contract::schema::validate_command_result(schema, &actual).unwrap();
            let requests: Vec<Value> = requests
                .iter()
                .map(|request| serde_json::from_str(request).unwrap())
                .collect();
            let expected = if dry_run {
                vec![]
            } else {
                vec![request.clone()]
            };
            assert_eq!(requests, expected, "{command}");
        }
    }

    let refused = |command: &str| {
        let (exit, _, requests) = run(command);
        assert_eq!((exit, requests), (2, vec![]), "{command}");
    };
    for command in [
        "set implementer --model glm-5 --route glm",
        "set implementer --model glm-5 --provider gateway",
        "set implementer --model opus --effort high --max-output-tokens 1000",
        "set implementer --model glm-5 --route claude --provider gateway",
        "set implementer --model glm-5 --route glm --provider unknown",
        "set implementer --model bad..model --route glm --provider gateway",
        "set implementer --model glm-5 --effort ultra --route glm --provider gateway",
        "set implementer --model glm-5 --route glm --provider gateway --max-output-tokens 128001",
        "set designer --model glm-5 --route glm --provider gateway",
        "set reviewer --model glm-5 --route glm --provider gateway",
        "set qa --model glm-5 --route glm --provider gateway",
        "set drafter --model glm-5 --route glm --provider gateway",
        "set verifier --model glm-5 --route glm --provider gateway",
        "unset implementer",
        "unset reviewer --route glm",
        "unset implementer --route claude",
        "unset implementer --route absent --dry-run",
    ] {
        refused(command);
    }
    fs::write(&providers, "{").unwrap();
    refused(openrouter);
}

#[test]
fn requests_past_the_helper_limit_are_refused_before_a_dry_run_or_the_helper() {
    let tmp = private_tmp();
    let written = r#"{"revision":4,"updated_at":"2026-12-17T10:00:00Z"}"#;
    let set = "set implementer --model glm-5 --provider openrouter --route";
    let unset = "unset implementer --route";
    let set_request = json!({
        "action": "set_route", "role": "implementer", "route": "",
        "entry": {"provider": "openrouter", "model": "glm-5"},
    });
    let unset_request = json!({"action": "unset_route", "role": "implementer", "route": ""});
    for (command, request) in [(set, set_request), (unset, unset_request)] {
        let longest = MAX_ROLE_REQUEST_BYTES - request.to_string().len();
        for (length, accepted) in [(longest, true), (longest + 1, false)] {
            let route = "r".repeat(length);
            let roles = json!({
                "version": 1, "revision": 3, "updated_at": "",
                "roles": {"implementer": {route.as_str(): {"provider": "openrouter", "model": "m"}}},
            });
            fs::write(tmp.path().join("roles.json"), roles.to_string()).unwrap();
            for dry_run in [false, true] {
                let mut argv: Vec<_> = command.split(' ').chain([route.as_str()]).collect();
                argv.extend(dry_run.then_some("--dry-run"));
                let (exit, _, requests) = roles_change(&argv, tmp.path(), written);
                let sizes: Vec<_> = requests.iter().map(String::len).collect();
                let expected = if accepted && !dry_run {
                    vec![MAX_ROLE_REQUEST_BYTES]
                } else {
                    vec![]
                };
                let context = format!("{command} {length} {dry_run}");
                assert_eq!(exit, if accepted { EXIT_OK } else { 2 }, "{context}");
                assert_eq!(sizes, expected, "{context}");
            }
        }
    }

    let model = "m".repeat(MAX_ROLE_REQUEST_BYTES);
    for argv in [
        &["set", "implementer", "--model", &model, "--dry-run"][..],
        &[
            "set",
            "qa",
            "--model",
            "sonnet",
            "--effort",
            &model,
            "--dry-run",
        ],
    ] {
        let (exit, _, requests) = roles_change(argv, tmp.path(), written);
        assert_eq!((exit, requests), (2, vec![]));
    }
}

#[test]
fn result_schemas_refuse_provider_routes_that_the_command_cannot_report() {
    let valid = |schema: &str, value: &Value| {
        foreman_contract::schema::validate_command_result(schema, value).is_ok()
    };
    let native = json!({
        "dry_run": true, "role": "qa", "model": "gpt-6.1-sol", "effort": "high",
        "harness": "codex", "revision": null, "updated_at": null,
    });
    assert!(valid("v2-roles-set", &native));
    let route = json!({
        "dry_run": true, "role": "implementer", "model": "glm-5", "effort": null,
        "harness": "claude", "route": "glm", "provider": "gateway",
        "revision": null, "updated_at": null,
    });
    assert!(valid("v2-roles-set", &route));
    let entry = json!({"provider": "gateway", "model": "glm-5"});
    let show = |name: &str, entry: &Value| {
        json!({
            "path": "/etc/foreman/roles.json", "version": 1, "revision": 1, "updated_at": "",
            "roles": {
                "implementer": null, "designer": null, "reviewer": null,
                "qa": null, "drafter": null, "verifier": null,
            },
            "implementer_providers": {name: entry},
        })
    };
    assert!(valid("v2-roles-show", &show("glm", &entry)));

    let reserved = [
        "primary",
        "default",
        "claude",
        "codex",
        "agy",
        "open-weights",
    ];
    let mut rows = vec![
        ("role", json!("qa")),
        ("role", json!("designer")),
        ("harness", json!("codex")),
        ("harness", json!("agy")),
        ("effort", json!("ultra")),
        ("route", json!("claude")),
        ("provider", json!("Gateway")),
    ];
    rows.extend(reserved.map(|id| ("provider", json!(id))));
    for (field, value) in rows {
        let mut report = route.clone();
        report[field] = value;
        assert!(!valid("v2-roles-set", &report), "{report}");
    }
    for field in ["route", "provider"] {
        let mut report = route.clone();
        report.as_object_mut().unwrap().remove(field);
        assert!(!valid("v2-roles-set", &report), "{report}");
    }
    for id in reserved {
        let mut entry = entry.clone();
        entry["provider"] = json!(id);
        assert!(!valid("v2-roles-show", &show("glm", &entry)), "{id}");
    }
    assert!(!valid("v2-roles-show", &show("primary", &entry)));
}

#[test]
fn fallback_command_preserves_request_as_one_argument() {
    let request = r#"{"model":"name with spaces, apostrophe ', dollar $ and backtick `"}"#;
    let cmd = format!("sudo() {{ cat; }}; {}", fallback_command(request));
    let out = Command::new("/bin/sh").args(["-c", &cmd]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, request.as_bytes());
}
