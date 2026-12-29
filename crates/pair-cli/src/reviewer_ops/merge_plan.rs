use std::collections::HashSet;

use clap::Args;
use foreman_ipc::cli::{CliError, JsonView, emit_json_or};
use foreman_protocol::ERR_PR_ONLY;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::call_operation;
use crate::local::{effective_evidence_repeat, launcher_declaration_identity, launcher_limits};
use crate::{
    GlobalRpcConfig, validate_git_ref, validate_repo_pr, validate_sha40, validate_sha256_hex,
};

const MAX_MERGE_PLAN_ISSUES: usize = 64;

#[derive(Debug, Args)]
pub struct MergePlanArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "PR")]
    pub pr: u64,
    #[arg(long, value_name = "SHA")]
    pub head: String,
    #[arg(long, value_name = "SHA")]
    pub base: String,
    #[arg(long, value_name = "REF")]
    pub base_ref: String,
    #[arg(long, value_name = "REF")]
    pub default_branch: String,
    /// Expected identity of the default-branch `.github/foreman.yml`. Defaults to the launcher's
    /// hint. The reviewer computes the trusted value and blocks a different one.
    #[arg(long, value_name = "SHA256")]
    pub declaration_identity: Option<String>,
    #[arg(long = "issue", value_name = "NUM[:SHA256[:no-bullet]|unreadable]")]
    pub issues: Vec<String>,
    /// Refuse to arm unless `## Checks` names a test-only red commit before every non-test commit.
    #[arg(long)]
    pub red_commit_required: bool,
    /// Refuse to arm unless `## Screens` holds a labelled author image.
    #[arg(long, conflicts_with = "regression_scenarios")]
    pub screens_required: bool,
    /// Declared scenario of a regression-only UI change; repeat for each one.
    #[arg(long = "regression-scenario", value_name = "PATH")]
    pub regression_scenarios: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct WirePerformanceIssue {
    number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_digest: Option<String>,
    has_bullet: bool,
    block_unreadable: bool,
}

pub fn run_merge_plan(cfg: &GlobalRpcConfig<'_>, args: &MergePlanArgs) -> Result<i32, CliError> {
    validate_repo_pr(&args.repo, args.pr)?;
    let head_sha = validate_sha40("--head", &args.head)?;
    let base_sha = validate_sha40("--base", &args.base)?;
    validate_git_ref("--base-ref", &args.base_ref)?;
    validate_git_ref("--default-branch", &args.default_branch)?;
    let declaration_identity = match &args.declaration_identity {
        Some(identity) => Some(identity.clone()),
        None => launcher_declaration_identity()?,
    };
    if let Some(identity) = &declaration_identity {
        validate_sha256_hex("--declaration-identity", identity)?;
    }
    let issues = parse_merge_plan_issues(&args.issues)?;

    let mut params = Map::from_iter([
        ("repo".into(), json!(args.repo)),
        ("pr".into(), json!(args.pr)),
        ("head_sha".into(), json!(head_sha)),
        ("base_sha".into(), json!(base_sha)),
        ("base_ref_name".into(), json!(args.base_ref)),
        ("default_branch".into(), json!(args.default_branch)),
        ("issues".into(), json!(issues)),
    ]);
    if let Some(identity) = declaration_identity {
        params.insert("declaration_identity".into(), json!(identity));
    }
    if let Some(repeat) = effective_evidence_repeat()? {
        params.insert("evidence_repeat".into(), json!(repeat));
    }
    if args.red_commit_required {
        params.insert("red_commit_required".into(), json!(true));
    }
    if args.screens_required {
        params.insert("screens".into(), json!("required"));
    } else if !args.regression_scenarios.is_empty() {
        params.insert(
            "screens".into(),
            json!({ "regression-only": args.regression_scenarios }),
        );
    }
    let mut res = call_operation(cfg, "reviewer.merge_plan", params)?;
    if launcher_limits()?.pr_only {
        res["arm"] = json!(false);
        match res["reasons"].as_array_mut() {
            Some(reasons) => reasons.push(json!(ERR_PR_ONLY)),
            None => res["reasons"] = json!([ERR_PR_ONLY]),
        }
    }
    emit_json_or(cfg.json, &res, || {
        let v = JsonView(&res);
        let arm = v.bool("arm", false);
        let reasons: Vec<&str> = v.arr("reasons").iter().filter_map(Value::as_str).collect();
        if reasons.is_empty() {
            format!("arm={arm}")
        } else {
            format!("arm={arm} reasons={}", reasons.join(","))
        }
    })
}

fn parse_merge_plan_issues(raw: &[String]) -> Result<Vec<WirePerformanceIssue>, CliError> {
    if raw.len() > MAX_MERGE_PLAN_ISSUES {
        return Err(CliError::usage(format!(
            "--issue accepts at most {MAX_MERGE_PLAN_ISSUES} declarations"
        )));
    }
    let mut seen = HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let parts: Vec<&str> = entry.split(':').collect();
        let number = parts[0]
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                CliError::usage(format!(
                    "--issue expects <NUM>, <NUM>:unreadable, <NUM>:<64hex>, or <NUM>:<64hex>:no-bullet, got {entry:?}"
                ))
            })?;
        if !seen.insert(number) {
            return Err(CliError::usage(format!(
                "duplicate --issue number #{number}"
            )));
        }
        let (block_digest, has_bullet, block_unreadable) = match parts.as_slice() {
            [_] => (None, true, false),
            [_, "unreadable"] => (None, true, true),
            [_, hex] => {
                validate_sha256_hex("--issue digest", hex)?;
                (Some((*hex).to_owned()), true, false)
            }
            [_, hex, "no-bullet"] => {
                validate_sha256_hex("--issue digest", hex)?;
                (Some((*hex).to_owned()), false, false)
            }
            _ => {
                return Err(CliError::usage(format!(
                    "--issue expects <NUM>, <NUM>:unreadable, <NUM>:<64hex>, or <NUM>:<64hex>:no-bullet, got {entry:?}"
                )));
            }
        };
        out.push(WirePerformanceIssue {
            number,
            block_digest,
            has_bullet,
            block_unreadable,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use foreman_ipc::current_euid;
    use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};
    use foreman_test_support::MockUnixRpcServer;

    use super::*;
    use crate::rpc_client::PAIR_REVIEWER_UID_ENV;

    #[test]
    fn merge_plan_forwards_effective_evidence_repeat_and_requested_gates() {
        const CHILD: &str = "PAIR_TEST_EVIDENCE_REPEAT_RPC";
        if let Ok(gates) = std::env::var(CHILD) {
            std::process::exit(crate::run_from(
                "pair --timeout-ms 2000 merge-plan --repo acme/app --pr 7
                 --head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
                 --base bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
                 --base-ref main --default-branch main
                 --declaration-identity cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                    .split_whitespace()
                    .chain(gates.split_whitespace()),
            ));
        }

        let dir = tempfile::tempdir().unwrap();
        let server = MockUnixRpcServer::start("reviewer.sock", |_, _| {
            Ok(json!({ "arm": true, "reasons": [] }))
        });
        let red = json!(true);
        let screens = json!({ "regression-only": ["qa/a.json", "qa/b.json"] });
        for (repo, launcher, gates, expected) in [
            ("once-per-pr", None, "", Some(("once-per-pr", None, None))),
            (
                "every-head",
                Some("once-per-pr"),
                "--red-commit-required --screens-required",
                Some(("once-per-pr", Some(&red), Some(&json!("required")))),
            ),
            (
                "once-per-pr",
                Some("every-head"),
                "--regression-scenario qa/a.json --regression-scenario qa/b.json",
                Some(("every-head", None, Some(&screens))),
            ),
            ("once-per-pr", Some("invalid"), "", None),
        ] {
            fs::write(
                dir.path().join(".pair.json"),
                json!({ "evidence_repeat": repo }).to_string(),
            )
            .unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "reviewer_ops::merge_plan::tests::merge_plan_forwards_effective_evidence_repeat_and_requested_gates"])
                .env_clear()
                .env(CHILD, gates)
                .env("XDG_CONFIG_HOME", dir.path())
                .env("PAIR_TEST_SYSTEM_CONFIG", dir.path().join("system.json"))
                .env("PAIR_REVIEWER_SOCKET", &server.socket_path)
                .env(PAIR_REVIEWER_UID_ENV, current_euid().to_string())
                .current_dir(dir.path());
            if let Some(repeat) = launcher {
                let path = dir.path().join("launcher.json");
                fs::write(
                    &path,
                    json!({ "config": { "evidence_repeat": repeat } }).to_string(),
                )
                .unwrap();
                command.env("PAIR_LAUNCHER_FILE", path);
            }
            let output = command.output().unwrap();
            let calls = std::mem::take(&mut *server.captured.lock().unwrap());
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some((repeat, red, screens)) = expected {
                assert_eq!(output.status.code(), Some(EXIT_OK), "{stderr}");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].0, "reviewer.merge_plan");
                assert_eq!(calls[0].1["evidence_repeat"], repeat);
                assert_eq!(calls[0].1.get("red_commit_required"), red);
                assert_eq!(calls[0].1.get("screens"), screens);
            } else {
                assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{stderr}");
                assert!(stderr.contains("evidence_repeat"), "{stderr}");
                assert!(calls.is_empty());
            }
        }
    }

    #[test]
    fn a_pr_only_launcher_never_arms_or_parks_and_disables_visual_qa() {
        const CHILD: &str = "PAIR_TEST_LAUNCHER_LIMITS";
        if let Ok(command) = std::env::var(CHILD) {
            std::process::exit(crate::run_from(command.split_whitespace()));
        }
        let dir = tempfile::tempdir().unwrap();
        let server = MockUnixRpcServer::start("reviewer.sock", |_, _| {
            Ok(json!({ "arm": true, "reasons": [], "state": "parked_armed" }))
        });
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(64));
        let plan = format!(
            "pair --json merge-plan --repo acme/app --pr 7 --head {a} --base {b} --base-ref main --default-branch main --declaration-identity {c}"
        );
        let park = "pair --json land --repo acme/app --pr 7 --park-armed --issue 42".to_owned();
        let status = format!("pair --json status-qa --repo acme/app --pr 7 --head {a} --base {b}");
        let limited = json!({ "config": { "auto_merge": "off", "pr_only": true }, "visual_qa_disabled": true });
        let manual = json!({ "config": { "auto_merge": "off" } });
        let open = json!({ "config": { "auto_merge": "squash" } });
        for (command, launcher, exit, calls, expected) in [
            (
                &plan,
                &limited,
                EXIT_OK,
                1,
                json!({ "arm": false, "reasons": ["pr_only"] }),
            ),
            (
                &plan,
                &open,
                EXIT_OK,
                1,
                json!({ "arm": true, "reasons": [] }),
            ),
            (
                &plan,
                &manual,
                EXIT_OK,
                1,
                json!({ "arm": true, "reasons": [] }),
            ),
            (
                &park,
                &manual,
                EXIT_OK,
                1,
                json!({ "state": "parked_armed" }),
            ),
            (
                &park,
                &limited,
                EXIT_OK,
                0,
                json!({ "outcome": "hand_back", "cause": "founder_step", "exit": 0 }),
            ),
            (&park, &open, EXIT_OK, 1, json!({ "state": "parked_armed" })),
            (
                &status,
                &limited,
                EXIT_OK,
                0,
                json!({ "state": "disabled", "advisory": true, "head_sha": a }),
            ),
            (&status, &open, EXIT_USAGE_OR_ERROR, 0, json!({})),
        ] {
            let path = dir.path().join("launcher.json");
            fs::write(&path, launcher.to_string()).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture", "reviewer_ops::merge_plan::tests::a_pr_only_launcher_never_arms_or_parks_and_disables_visual_qa"])
                .env_clear()
                .env(CHILD, command)
                .env("XDG_CONFIG_HOME", dir.path())
                .env("PAIR_TEST_SYSTEM_CONFIG", dir.path().join("system.json"))
                .env("PAIR_LAUNCHER_FILE", &path)
                .env("PAIR_REVIEWER_SOCKET", &server.socket_path)
                .env(PAIR_REVIEWER_UID_ENV, current_euid().to_string())
                .env("FOREMAN_SOCKET", &server.socket_path)
                .env("FOREMAN_DAEMON_UID", current_euid().to_string())
                .env("PAIR_QA_LANE_SOCKET", dir.path().join("no-qa.sock"))
                .env(foreman_protocol::FOREMAN_LANE_CAP_ENV, "fixture-capability")
                .current_dir(dir.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(exit), "{command}: {stderr}");
            assert_eq!(
                std::mem::take(&mut *server.captured.lock().unwrap()).len(),
                calls,
                "{command}"
            );
            let answer = stdout.find('{').map_or(json!({}), |start| {
                serde_json::from_str(stdout[start..].trim()).unwrap()
            });
            for (field, value) in expected.as_object().unwrap() {
                assert_eq!(&answer[field], value, "{command}: {field}");
            }
        }
    }

    #[test]
    fn merge_plan_sends_the_launcher_hint_unless_the_flag_overrides_it() {
        const CHILD: &str = "PAIR_TEST_DECLARATION_HINT";
        if let Ok(command) = std::env::var(CHILD) {
            std::process::exit(crate::run_from(command.split_whitespace()));
        }
        let dir = tempfile::tempdir().unwrap();
        let server = MockUnixRpcServer::start("reviewer.sock", |_, _| {
            Ok(json!({ "arm": true, "reasons": [] }))
        });
        let (sha, hint, flag) = ("a".repeat(40), "b".repeat(64), "c".repeat(64));
        for (launcher, given, sent) in [
            (json!({ "declaration_identity": hint }), None, Some(&hint)),
            (
                json!({ "declaration_identity": hint }),
                Some(&flag),
                Some(&flag),
            ),
            (json!({}), Some(&flag), Some(&flag)),
            (json!({}), None, None),
        ] {
            let path = dir.path().join("launcher.json");
            fs::write(&path, launcher.to_string()).unwrap();
            let given = given.map_or(String::new(), |id| format!("--declaration-identity {id}"));
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "reviewer_ops::merge_plan::tests::merge_plan_sends_the_launcher_hint_unless_the_flag_overrides_it"])
                .env_clear()
                .env(CHILD, format!("pair merge-plan --repo acme/app --pr 7 --head {sha} --base {sha} --base-ref main --default-branch main {given}"))
                .env("XDG_CONFIG_HOME", dir.path())
                .env("PAIR_TEST_SYSTEM_CONFIG", dir.path().join("system.json"))
                .env("PAIR_LAUNCHER_FILE", &path)
                .env("PAIR_REVIEWER_SOCKET", &server.socket_path)
                .env(PAIR_REVIEWER_UID_ENV, current_euid().to_string())
                .current_dir(dir.path())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(EXIT_OK), "{stderr}");
            let calls = std::mem::take(&mut *server.captured.lock().unwrap());
            let identity = calls[0].1.get("declaration_identity");
            assert_eq!(identity.and_then(Value::as_str), sent.map(String::as_str));
        }
    }

    #[test]
    fn merge_plan_issue_arguments_preserve_available_evidence() {
        let d = "a".repeat(64);
        let parsed = parse_merge_plan_issues(&[
            format!("42:{d}"),
            "99".into(),
            "100:unreadable".into(),
            format!("101:{d}:no-bullet"),
        ])
        .unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(
            parsed[0],
            WirePerformanceIssue {
                number: 42,
                block_digest: Some(d.clone()),
                has_bullet: true,
                block_unreadable: false,
            }
        );
        assert_eq!(
            parsed[1],
            WirePerformanceIssue {
                number: 99,
                block_digest: None,
                has_bullet: true,
                block_unreadable: false,
            }
        );
        assert_eq!(
            parsed[2],
            WirePerformanceIssue {
                number: 100,
                block_digest: None,
                has_bullet: true,
                block_unreadable: true,
            }
        );
        assert_eq!(
            parsed[3],
            WirePerformanceIssue {
                number: 101,
                block_digest: Some(d),
                has_bullet: false,
                block_unreadable: false,
            }
        );
        assert!(parse_merge_plan_issues(&["0".into()]).is_err());
        assert!(parse_merge_plan_issues(&["42:bad".into()]).is_err());
        assert!(parse_merge_plan_issues(&["42:unreadable:extra".into()]).is_err());
        assert!(parse_merge_plan_issues(&["42".into(), "42".into()]).is_err());
    }
}
