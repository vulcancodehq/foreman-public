use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::Args;
use foreman_contract::config::{parse_config, parse_yaml_to_json};
use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::{open_subdir_nofollow, read_dir_names_at, read_regular_file_at_nofollow};
use serde::Serialize;
use serde_json::Value;

use super::{MAX_LOCAL_FILE_BYTES, decode_utf8_no_nul, is_not_found_trusted_err, resolve_cwd};

#[derive(Debug, Args)]
pub(crate) struct CiProfileArgs {
    /// Repository checkout directory containing `.github/workflows/` (default: current directory).
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct WorkflowJobSummary {
    id: String,
    check_name: String,
}

#[derive(Debug, Serialize)]
struct WorkflowSummary {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    triggers: Vec<String>,
    jobs: Vec<WorkflowJobSummary>,
}

#[derive(Debug, Serialize)]
struct CiProfileOutput {
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_profile: Option<String>,
    required_checks: Vec<String>,
    workflows: Vec<WorkflowSummary>,
    check_names: Vec<String>,
}

fn extract_triggers(on_val: Option<&Value>) -> Vec<String> {
    let mut set = BTreeSet::new();
    match on_val {
        Some(Value::String(s)) => {
            set.insert(s.clone());
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    set.insert(s.to_owned());
                }
            }
        }
        Some(Value::Object(map)) => {
            for key in map.keys() {
                set.insert(key.clone());
            }
        }
        _ => {}
    }
    set.into_iter().collect()
}

pub(crate) fn run_ci_profile(json_mode: bool, args: CiProfileArgs) -> Result<i32, CliError> {
    let cwd = resolve_cwd(args.cwd.as_deref())?;

    let (configured_profile, required_checks) = read_ci_config(&cwd)?;
    let workflows = read_workflows(&cwd)?;
    let all_checks: BTreeSet<_> = workflows
        .iter()
        .flat_map(|wf| &wf.jobs)
        .map(|job| job.check_name.clone())
        .collect();
    let output = CiProfileOutput {
        cwd: cwd.display().to_string(),
        configured_profile,
        required_checks,
        workflows,
        check_names: all_checks.into_iter().collect(),
    };

    emit_json_or(json_mode, &output, || {
        let mut lines = vec![format!(
            "foreman ci-profile: {} workflow(s), {} check(s)",
            output.workflows.len(),
            output.check_names.len()
        )];
        if let Some(ref prof) = output.configured_profile {
            lines.push(format!("profile: {prof}"));
        }
        for wf in &output.workflows {
            let checks = wf
                .jobs
                .iter()
                .map(|j| j.check_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "  {} [{}]: {}",
                wf.file,
                wf.triggers.join(","),
                if checks.is_empty() {
                    "no jobs"
                } else {
                    &checks
                }
            ));
        }
        lines.join("\n")
    })
}

fn read_ci_config(cwd: &Path) -> Result<(Option<String>, Vec<String>), CliError> {
    let mut configured_profile = None;
    let mut required_checks = Vec::new();
    let github_dir = cwd.join(".github");
    let github_fd = match open_subdir_nofollow(cwd, &[".github"]) {
        Ok(fd) => Some(fd),
        Err(ref err) if is_not_found_trusted_err(err) => None,
        Err(err) => {
            return Err(CliError::usage(format!(
                "unsafe .github directory {}: {err}",
                github_dir.display()
            )));
        }
    };

    if let Some(ref gh_fd) = github_fd {
        let foreman_yml = github_dir.join("foreman.yml");
        match read_regular_file_at_nofollow(
            gh_fd,
            "foreman.yml",
            &foreman_yml,
            MAX_LOCAL_FILE_BYTES,
        ) {
            Ok(bytes) => {
                let text = decode_utf8_no_nul(bytes, &foreman_yml, "foreman.yml")?;
                if let Ok(cfg) = parse_config(&text) {
                    configured_profile = cfg
                        .ci
                        .as_ref()
                        .and_then(|c| serde_json::to_value(c.profile).ok())
                        .and_then(|v| v.as_str().map(ToOwned::to_owned));
                    required_checks = cfg.merge.required_checks;
                }
            }
            Err(ref err) if is_not_found_trusted_err(err) => {}
            Err(err) => {
                return Err(CliError::usage(format!(
                    "cannot read foreman.yml {}: {err}",
                    foreman_yml.display()
                )));
            }
        }
    }

    Ok((configured_profile, required_checks))
}

fn read_workflows(cwd: &Path) -> Result<Vec<WorkflowSummary>, CliError> {
    let workflows_dir = cwd.join(".github/workflows");
    let wf_dir_fd = match open_subdir_nofollow(cwd, &[".github", "workflows"]) {
        Ok(fd) => Some(fd),
        Err(ref err) if is_not_found_trusted_err(err) => None,
        Err(err) => {
            return Err(CliError::usage(format!(
                "unsafe workflows directory {}: {err}",
                workflows_dir.display()
            )));
        }
    };

    let mut workflows = Vec::new();
    if let Some(ref dir_fd) = wf_dir_fd {
        let names = read_dir_names_at(dir_fd, &workflows_dir).map_err(|e| {
            CliError::runtime(format!("failed to read {}: {e}", workflows_dir.display()))
        })?;
        for name in names {
            let ext = Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("yml" | "yaml")) {
                continue;
            }
            let wf_path = workflows_dir.join(&name);
            let bytes =
                read_regular_file_at_nofollow(dir_fd, &name, &wf_path, MAX_LOCAL_FILE_BYTES)
                    .map_err(|e| {
                        CliError::usage(format!("cannot read workflow {}: {e}", wf_path.display()))
                    })?;
            let text = decode_utf8_no_nul(bytes, &wf_path, "workflow")?;
            let doc = parse_yaml_to_json(&text).map_err(|e| {
                CliError::usage(format!("invalid workflow {}: {e}", wf_path.display()))
            })?;
            let Some(obj) = doc.as_object() else {
                return Err(CliError::usage(format!(
                    "workflow {} must be a YAML mapping",
                    wf_path.display()
                )));
            };
            let wf_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let triggers = extract_triggers(obj.get("on"));
            let mut jobs = Vec::new();
            if let Some(jobs_map) = obj.get("jobs").and_then(Value::as_object) {
                for (job_id, job_val) in jobs_map {
                    let check_name = job_val
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(job_id.as_str())
                        .to_owned();
                    jobs.push(WorkflowJobSummary {
                        id: job_id.clone(),
                        check_name,
                    });
                }
            }
            jobs.sort_by(|a, b| a.id.cmp(&b.id));
            let rel = wf_path
                .strip_prefix(cwd)
                .unwrap_or(&wf_path)
                .display()
                .to_string();
            workflows.push(WorkflowSummary {
                file: rel,
                name: wf_name,
                triggers,
                jobs,
            });
        }
    }

    Ok(workflows)
}
