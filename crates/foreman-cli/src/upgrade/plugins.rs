use std::path::Path;

use foreman_ipc::cli::CliError;
use foreman_protocol::HarnessKind;
use serde::Deserialize;

use super::ops::{CmdOutput, first_non_empty};
use super::{UpgradeRun, UpgradeStep, progress};
use crate::posix::quote_posix_argv;

#[derive(Debug, Deserialize)]
pub(super) struct InstallPlanJson {
    pub(super) install: Vec<Vec<String>>,
    #[serde(default)]
    rollback: Vec<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct LinkSkillsJson {
    links: Vec<SkillLinkEntry>,
}

#[derive(Debug, Deserialize)]
struct SkillLinkEntry {
    skill: String,
    path: String,
    status: String,
    detail: String,
    #[serde(default)]
    fix: Option<String>,
}

/// Parses `install.mjs plan <host> --json` and refuses a command that does not start with `host`.
pub(super) fn parse_install_plan(
    host: &str,
    out: Result<CmdOutput, String>,
) -> Result<InstallPlanJson, String> {
    let out = out?;
    if out.exit_code != 0 {
        return Err(format!(
            "install.mjs plan {host} exited {}: {}",
            out.exit_code,
            first_non_empty(&out.stderr, &out.stdout)
        ));
    }
    let plan: InstallPlanJson = serde_json::from_str(&out.stdout)
        .map_err(|e| format!("invalid JSON from install.mjs plan {host}: {e}"))?;
    if plan
        .install
        .iter()
        .any(|argv| argv.first().map(String::as_str) != Some(host))
    {
        return Err(format!(
            "install.mjs plan {host} returned a command whose executable is not {host:?}"
        ));
    }
    Ok(plan)
}

/// Runs the plan's install commands in order and stops at the first failure.
pub(super) fn run_install_plan(
    plan: &InstallPlanJson,
    run: impl Fn(&[String]) -> Result<CmdOutput, String>,
) -> Result<(), String> {
    for argv in &plan.install {
        let failure = match run(argv) {
            Ok(out) if out.exit_code == 0 => continue,
            Ok(out) => format!(
                "command `{}` exited {}: {}",
                quote_posix_argv(argv),
                out.exit_code,
                first_non_empty(&out.stderr, &out.stdout)
            ),
            Err(err) => format!("command `{}` failed: {err}", quote_posix_argv(argv)),
        };
        if plan.rollback.is_empty() {
            return Err(failure);
        }
        let rollback: Vec<String> = plan.rollback.iter().map(|r| quote_posix_argv(r)).collect();
        return Err(format!("{failure}; rollback: {}", rollback.join(" && ")));
    }
    Ok(())
}

pub(super) fn verify(
    run: &UpgradeRun<'_>,
    installer: &Path,
    root: &Path,
    steps: &mut Vec<UpgradeStep>,
) -> Result<(), CliError> {
    progress(run.rpc.json, "Verifying extracted distribution...");
    let verify_out = run
        .ops
        .run_node_installer(installer, &["verify"], &run.upgraded_path)
        .map_err(CliError::runtime)?;
    if verify_out.exit_code != 0 {
        let detail = first_non_empty(&verify_out.stderr, &verify_out.stdout);
        return Err(CliError::runtime(format!(
            "distribution verification failed (exit {}): {detail}",
            verify_out.exit_code
        )));
    }
    steps.push(UpgradeStep {
        step: "distribution-verify".to_owned(),
        status: "ok",
        detail: format!("verified {}", root.display()),
    });

    Ok(())
}

pub(super) fn link_skills(
    run: &UpgradeRun<'_>,
    installer: &Path,
    steps: &mut Vec<UpgradeStep>,
) -> Result<(), CliError> {
    progress(run.rpc.json, "Linking workflow skills...");
    let link_out = run
        .ops
        .run_node_installer(installer, &["link-skills", "--json"], &run.upgraded_path)
        .map_err(CliError::runtime)?;
    let (status, detail) = match link_out.exit_code {
        0 => {
            let parsed: LinkSkillsJson = serde_json::from_str(&link_out.stdout).map_err(|e| {
                CliError::runtime(format!("invalid JSON from install.mjs link-skills: {e}"))
            })?;
            let applied = parsed
                .links
                .iter()
                .filter(|l| l.status == "applied")
                .count();
            let done = parsed.links.iter().filter(|l| l.status == "done").count();
            (
                "ok",
                format!(
                    "{} links processed (applied={applied}, already-current={done})",
                    parsed.links.len()
                ),
            )
        }
        1 => {
            let detail = match serde_json::from_str::<LinkSkillsJson>(&link_out.stdout) {
                Ok(parsed) => {
                    let issues: Vec<String> = parsed
                        .links
                        .iter()
                        .filter(|l| matches!(l.status.as_str(), "refused" | "failed"))
                        .map(|l| match &l.fix {
                            Some(fix) => {
                                format!("{} ({}): {} — {fix}", l.skill, l.path, l.detail)
                            }
                            None => format!("{} ({}): {}", l.skill, l.path, l.detail),
                        })
                        .collect();
                    if issues.is_empty() {
                        first_non_empty(&link_out.stderr, &link_out.stdout).to_owned()
                    } else {
                        issues.join("; ")
                    }
                }
                Err(_) => first_non_empty(&link_out.stderr, &link_out.stdout).to_owned(),
            };
            ("findings", detail)
        }
        code => {
            let detail = first_non_empty(&link_out.stderr, &link_out.stdout);
            (
                "failed",
                format!("install.mjs link-skills exited {code}: {detail}"),
            )
        }
    };
    steps.push(UpgradeStep::new("link-skills", status, detail));
    Ok(())
}

pub(super) fn refresh_founder_plugins(
    run: &UpgradeRun<'_>,
    installer: &Path,
    previous: Option<&Path>,
    steps: &mut Vec<UpgradeStep>,
) {
    for host in HarnessKind::ALL.iter().map(|h| h.as_str()) {
        let step_name = format!("plugin-{host}");
        if !run.ops.command_on_path(host, &run.upgraded_path) {
            steps.push(UpgradeStep {
                step: step_name,
                status: "skipped",
                detail: format!("{host} not found on PATH"),
            });
            continue;
        }
        progress(run.rpc.json, &format!("Refreshing {host} Pair plugin..."));
        let prev_str = previous.map(|p| p.to_string_lossy().into_owned());
        let mut plan_args: Vec<&str> = vec!["plan", host];
        if let Some(ref prev) = prev_str {
            plan_args.push("--previous");
            plan_args.push(prev.as_str());
        }
        plan_args.push("--json");
        let result = parse_install_plan(
            host,
            run.ops
                .run_node_installer(installer, &plan_args, &run.upgraded_path),
        )
        .and_then(|plan| {
            run_install_plan(&plan, |argv| {
                run.ops.run_host_command(argv, &run.upgraded_path)
            })
            .map(|()| plan.install.len())
        });
        match result {
            Ok(commands) => steps.push(UpgradeStep {
                step: step_name,
                status: "ok",
                detail: format!(
                    "executed {commands} {host} plugin command(s){}",
                    if previous.is_some() {
                        " (upgraded from previous release)"
                    } else {
                        ""
                    }
                ),
            }),
            Err(detail) => steps.push(UpgradeStep::new(step_name, "failed", detail)),
        }
    }
}
