//! `foreman roles`: read the root-owned roles file and set one role through the root helper.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use clap::{Args, Subcommand};
use foreman_host_config::roles::{
    ROLES_FILE_PATH, Role, RoleChoice, RoleReply, RoleRequest, RolesError, read_roles,
    single_harness_choice, validate_role_choice,
};
use foreman_protocol::{EXIT_OK, HarnessKind};
use serde::Serialize;

use crate::{CliError, emit_result, write_stdout_line};

use crate::posix::quote_posix_arg;

pub(crate) const HELPER_PATH: &str = "/usr/local/libexec/foreman/roles-helper";

#[derive(Debug, Subcommand)]
pub(crate) enum RolesAction {
    /// Print each role's model, effort and harness from /etc/foreman/roles.json.
    Show,
    /// Validate one role's model and effort, then write it through the root helper.
    Set(RolesSetArgs),
}

#[derive(Debug, Args)]
pub(crate) struct RolesSetArgs {
    /// implementer, designer, reviewer, qa, drafter or verifier.
    role: Role,
    /// Exact model catalogue id.
    #[arg(long)]
    model: String,
    /// Reasoning effort, required when the role and model take one.
    #[arg(long)]
    effort: Option<String>,
    /// Validate and print the entry without running the helper.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct ShowReport {
    path: PathBuf,
    version: u32,
    revision: u64,
    updated_at: String,
    roles: BTreeMap<Role, Option<RoleChoice>>,
    harnesses: BTreeMap<HarnessKind, RefinementPair<RoleChoice>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    implementer_harnesses: BTreeMap<HarnessKind, RoleChoice>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RefinementPair<T> {
    pub(crate) drafter: Option<T>,
    pub(crate) verifier: Option<T>,
}

pub(crate) fn refinement_views<T: Clone>(
    mut drafters: BTreeMap<HarnessKind, T>,
    mut verifiers: BTreeMap<HarnessKind, T>,
) -> (RefinementPair<T>, BTreeMap<HarnessKind, RefinementPair<T>>) {
    let single_entries = RefinementPair {
        drafter: single_harness_choice(&drafters).cloned(),
        verifier: single_harness_choice(&verifiers).cloned(),
    };
    let harnesses = HarnessKind::ALL
        .iter()
        .filter_map(|&harness| {
            let drafter = drafters.remove(&harness);
            let verifier = verifiers.remove(&harness);
            (drafter.is_some() || verifier.is_some())
                .then_some((harness, RefinementPair { drafter, verifier }))
        })
        .collect();
    (single_entries, harnesses)
}

#[derive(Debug, Serialize)]
struct SetReport {
    dry_run: bool,
    role: Role,
    #[serde(flatten)]
    choice: RoleChoice,
    revision: Option<u64>,
    updated_at: Option<String>,
}

pub(crate) fn describe(choice: &RoleChoice) -> String {
    format!(
        "{} (effort {}, harness {})",
        choice.model,
        choice.effort.as_deref().unwrap_or("none"),
        choice.harness
    )
}

pub(crate) fn describe_refinement_roles<T>(
    harnesses: &BTreeMap<HarnessKind, RefinementPair<T>>,
    choice: impl Fn(&T) -> &RoleChoice,
) -> Vec<String> {
    let mut lines = Vec::new();
    for role in [Role::Drafter, Role::Verifier] {
        let start = lines.len();
        let entries = harnesses.values().filter_map(|entries| match role {
            Role::Drafter => entries.drafter.as_ref(),
            Role::Verifier => entries.verifier.as_ref(),
            _ => None,
        });
        lines.extend(entries.map(|entry| format!("{role}: {}", describe(choice(entry)))));
        if lines.len() == start {
            lines.push(format!("{role}: unset"));
        }
    }
    lines
}

fn show(path: &Path, owner_uid: u32) -> Result<ShowReport, CliError> {
    let file = read_roles(path, owner_uid).map_err(|err| CliError::runtime(err.to_string()))?;
    let implementer_harnesses = match file.implementer_choices() {
        Ok(choices) => choices,
        Err(RolesError::Unset { .. }) => BTreeMap::new(),
        Err(err) => return Err(CliError::runtime(err.to_string())),
    };
    let mut roles = BTreeMap::from([(
        Role::Implementer,
        single_harness_choice(&implementer_harnesses).cloned(),
    )]);
    for role in [Role::Designer, Role::Reviewer, Role::Qa] {
        let choice = match file.choice(role) {
            Ok(choice) => Some(choice),
            Err(RolesError::Unset { .. }) => None,
            Err(err) => return Err(CliError::runtime(err.to_string())),
        };
        roles.insert(role, choice);
    }
    let choices = |role| {
        file.refinement_choices(role)
            .map_err(|err| CliError::runtime(err.to_string()))
    };
    let (single, harnesses) = refinement_views(choices(Role::Drafter)?, choices(Role::Verifier)?);
    roles.insert(Role::Drafter, single.drafter);
    roles.insert(Role::Verifier, single.verifier);
    Ok(ShowReport {
        path: file.path,
        version: file.version,
        revision: file.revision,
        updated_at: file.updated_at,
        roles,
        harnesses,
        implementer_harnesses,
    })
}

fn set(
    args: RolesSetArgs,
    run_helper: impl FnOnce(&[u8]) -> io::Result<Output>,
) -> Result<SetReport, CliError> {
    let harness = validate_role_choice(args.role, &args.model, args.effort.as_deref())
        .map_err(|err| CliError::runtime(err.to_string()))?;
    let mut report = SetReport {
        dry_run: args.dry_run,
        role: args.role,
        choice: RoleChoice {
            model: args.model,
            effort: args.effort,
            harness,
        },
        revision: None,
        updated_at: None,
    };
    if report.dry_run {
        return Ok(report);
    }
    let request = serde_json::to_string(&RoleRequest {
        role: report.role,
        model: report.choice.model.clone(),
        effort: report.choice.effort.clone(),
    })
    .map_err(|err| CliError::runtime(err.to_string()))?;
    let reply = run_helper(request.as_bytes())
        .ok()
        .and_then(|output| serde_json::from_slice::<RoleReply>(&output.stdout).ok());
    match reply {
        Some(RoleReply::Written {
            revision,
            updated_at,
        }) => {
            report.revision = Some(revision);
            report.updated_at = Some(updated_at);
            Ok(report)
        }
        Some(RoleReply::Refused { error }) => Err(CliError::runtime(format!(
            "the roles helper refused the change: {error}"
        ))),
        None => {
            let mut message = format!(
                "sudo -n could not run the roles helper; run it yourself:\n  {}",
                fallback_command(&request)
            );
            if fs::symlink_metadata(HELPER_PATH).is_err() {
                message.push_str(&format!(
                    "\n{HELPER_PATH} is not installed: see the roles file section of docs/setup.md"
                ));
            }
            Err(CliError::runtime(message))
        }
    }
}

fn fallback_command(request: &str) -> String {
    format!(
        "printf '%s' {} | sudo {HELPER_PATH}",
        quote_posix_arg(request)
    )
}

fn run_sudo_helper(request: &[u8]) -> io::Result<Output> {
    let mut child = Command::new("/usr/bin/sudo")
        .args(["-n", "--", HELPER_PATH])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(request));
    let output = child.wait_with_output()?;
    written.map(|()| output)
}

pub(crate) fn run(json: bool, action: RolesAction) -> Result<i32, CliError> {
    match action {
        RolesAction::Show => {
            let report = show(Path::new(ROLES_FILE_PATH), 0)?;
            emit_result(json, &report, || {
                write_stdout_line(&format!(
                    "{} revision {}, updated {}",
                    report.path.display(),
                    report.revision,
                    report.updated_at
                ))?;
                if report.implementer_harnesses.is_empty() {
                    write_stdout_line("implementer: unset")?;
                }
                for choice in report.implementer_harnesses.values() {
                    write_stdout_line(&format!("implementer: {}", describe(choice)))?;
                }
                for role in [Role::Designer, Role::Reviewer, Role::Qa] {
                    let choice = &report.roles[&role];
                    let value = choice.as_ref().map_or("unset".to_owned(), describe);
                    write_stdout_line(&format!("{role}: {value}"))?;
                }
                for line in describe_refinement_roles(&report.harnesses, |choice| choice) {
                    write_stdout_line(&line)?;
                }
                Ok(())
            })?;
        }
        RolesAction::Set(args) => {
            let report = set(args, run_sudo_helper)?;
            emit_result(json, &report, || {
                let outcome = match (&report.revision, &report.updated_at) {
                    (Some(revision), Some(updated_at)) => {
                        format!("written, revision {revision}, updated {updated_at}")
                    }
                    _ => "dry run, not written".to_owned(),
                };
                write_stdout_line(&format!(
                    "{}: {} {outcome}",
                    report.role,
                    describe(&report.choice)
                ))
            })?;
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
#[path = "../tests/integration/roles.rs"]
mod tests;
