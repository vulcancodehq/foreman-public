use std::collections::HashSet;

use clap::Args;
use foreman_ipc::cli::{CliError, JsonView, emit_json_or};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::call_operation;
use crate::local::effective_evidence_repeat;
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
    #[arg(long, value_name = "SHA256")]
    pub declaration_identity: String,
    #[arg(long = "issue", value_name = "NUM[:SHA256[:no-bullet]|unreadable]")]
    pub issues: Vec<String>,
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
    validate_sha256_hex("--declaration-identity", &args.declaration_identity)?;
    let issues = parse_merge_plan_issues(&args.issues)?;

    let mut params = Map::from_iter([
        ("repo".into(), json!(args.repo)),
        ("pr".into(), json!(args.pr)),
        ("head_sha".into(), json!(head_sha)),
        ("base_sha".into(), json!(base_sha)),
        ("base_ref_name".into(), json!(args.base_ref)),
        ("default_branch".into(), json!(args.default_branch)),
        (
            "declaration_identity".into(),
            json!(args.declaration_identity),
        ),
        ("issues".into(), json!(issues)),
    ]);
    if let Some(repeat) = effective_evidence_repeat()? {
        params.insert("evidence_repeat".into(), json!(repeat));
    }
    let res = call_operation(cfg, "reviewer.merge_plan", params)?;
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
    fn merge_plan_forwards_effective_evidence_repeat() {
        const CHILD: &str = "PAIR_TEST_EVIDENCE_REPEAT_RPC";
        if std::env::var_os(CHILD).is_some() {
            std::process::exit(crate::run_from(
                "pair --timeout-ms 2000 merge-plan --repo acme/app --pr 7
                 --head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
                 --base bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
                 --base-ref main --default-branch main
                 --declaration-identity cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                    .split_whitespace(),
            ));
        }

        let dir = tempfile::tempdir().unwrap();
        let server = MockUnixRpcServer::start("reviewer.sock", |_, _| {
            Ok(json!({ "arm": true, "reasons": [] }))
        });
        for (repo, launcher, expected) in [
            ("once-per-pr", None, Some("once-per-pr")),
            ("every-head", Some("once-per-pr"), Some("once-per-pr")),
            ("once-per-pr", Some("every-head"), Some("every-head")),
            ("once-per-pr", Some("invalid"), None),
        ] {
            fs::write(
                dir.path().join(".pair.json"),
                json!({ "evidence_repeat": repo }).to_string(),
            )
            .unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "reviewer_ops::merge_plan::tests::merge_plan_forwards_effective_evidence_repeat"])
                .env_clear()
                .env(CHILD, "1")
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
            if let Some(repeat) = expected {
                assert_eq!(output.status.code(), Some(EXIT_OK), "{stderr}");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].0, "reviewer.merge_plan");
                assert_eq!(calls[0].1["evidence_repeat"], repeat);
            } else {
                assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{stderr}");
                assert!(stderr.contains("evidence_repeat"), "{stderr}");
                assert!(calls.is_empty());
            }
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
