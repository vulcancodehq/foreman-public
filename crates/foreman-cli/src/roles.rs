//! `foreman roles`: read the root-owned roles file and change one role through the root helper.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use clap::{Args, Subcommand};
use foreman_host_config::providers::{PROVIDERS_FILE_PATH, read_providers};
use foreman_host_config::roles::{
    MAX_ROLE_REQUEST_BYTES, ProviderRoleEntry, ROLES_FILE_PATH, Role, RoleChoice, RoleReply,
    RoleRequest, RolesError, read_roles, single_harness_choice, validate_provider_route,
    validate_provider_route_name, validate_role_choice,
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
    /// Remove one implementer provider route through the root helper.
    Unset(RolesUnsetArgs),
}

#[derive(Debug, Args)]
pub(crate) struct RolesSetArgs {
    /// implementer, designer, reviewer, qa, drafter or verifier.
    role: Role,
    /// Exact model catalogue id, or the provider's model id with --route.
    #[arg(long)]
    model: String,
    /// Reasoning effort, required when the role and model take one.
    #[arg(long)]
    effort: Option<String>,
    #[command(flatten)]
    provider_route: ProviderRouteArgs,
    /// Validate and print the entry without running the helper.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args, Serialize)]
struct ProviderRouteArgs {
    /// Name of the implementer provider route to write.
    #[arg(long, requires = "provider")]
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<String>,
    /// Provider from /etc/foreman/providers.json, or the built-in openrouter.
    #[arg(long, requires = "route")]
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    /// Model context window, at least 1.
    #[arg(long, requires = "route")]
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window_tokens: Option<u64>,
    /// Auto-compaction window, from 100000 to 1000000.
    #[arg(long, requires = "route")]
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_compact_window_tokens: Option<u64>,
    /// Output limit, from 1 to 128000.
    #[arg(long, requires = "route")]
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
}

impl ProviderRouteArgs {
    fn selected(&self) -> Option<(&String, &String)> {
        self.route.as_ref().zip(self.provider.as_ref())
    }
}

#[derive(Debug, Args)]
pub(crate) struct RolesUnsetArgs {
    /// Only implementer has provider routes.
    role: Role,
    /// Name of the provider route to remove.
    #[arg(long)]
    route: String,
    /// Check that the route exists without running the helper.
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
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    implementer_providers: BTreeMap<String, ProviderRoleEntry>,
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
    #[serde(flatten)]
    provider_route: ProviderRouteArgs,
    #[serde(flatten)]
    outcome: WriteOutcome,
}

#[derive(Debug, Serialize)]
struct UnsetReport {
    dry_run: bool,
    role: Role,
    route: String,
    #[serde(flatten)]
    outcome: WriteOutcome,
}

/// The written file's revision and time, both null on a dry run.
#[derive(Debug, Default, Serialize)]
struct WriteOutcome {
    revision: Option<u64>,
    updated_at: Option<String>,
}

impl WriteOutcome {
    fn describe(&self) -> String {
        match (&self.revision, &self.updated_at) {
            (Some(revision), Some(updated_at)) => {
                format!("written, revision {revision}, updated {updated_at}")
            }
            _ => "dry run, not written".to_owned(),
        }
    }
}

pub(crate) fn describe(choice: &RoleChoice) -> String {
    format!(
        "{} (effort {}, harness {})",
        choice.model,
        choice.effort.as_deref().unwrap_or("none"),
        choice.harness
    )
}

fn describe_provider_route(
    route: &str,
    provider: &str,
    model: &str,
    effort: Option<&str>,
) -> String {
    format!(
        "implementer route {route}: {model} (effort {}, provider {provider})",
        effort.unwrap_or("none")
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
    let implementer_providers = file
        .implementer_provider_routes()
        .map_err(|err| CliError::runtime(err.to_string()))?;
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
        implementer_providers,
    })
}

fn set(
    args: RolesSetArgs,
    providers_path: &Path,
    owner_uid: u32,
    run_helper: impl FnOnce(&[u8]) -> io::Result<Output>,
) -> Result<SetReport, CliError> {
    let RolesSetArgs {
        role,
        model,
        effort,
        provider_route,
        dry_run,
    } = args;
    let (harness, request) = if let Some((route, provider)) = provider_route.selected() {
        let entry = ProviderRoleEntry {
            provider: provider.clone(),
            model: model.clone(),
            effort: effort.clone(),
            context_window_tokens: provider_route.context_window_tokens,
            auto_compact_window_tokens: provider_route.auto_compact_window_tokens,
            max_output_tokens: provider_route.max_output_tokens,
        };
        let registry = read_providers(providers_path, owner_uid)
            .map_err(|err| CliError::runtime(err.to_string()))?;
        validate_provider_route(role, route, &entry, &registry).map_err(CliError::runtime)?;
        let route = route.clone();
        let request = RoleRequest::SetRoute { role, route, entry };
        (HarnessKind::Claude, request)
    } else {
        let harness = validate_role_choice(role, &model, effort.as_deref())
            .map_err(|err| CliError::runtime(err.to_string()))?;
        let request = RoleRequest::Set {
            role,
            model: model.clone(),
            effort: effort.clone(),
        };
        (harness, request)
    };
    Ok(SetReport {
        dry_run,
        role,
        choice: RoleChoice {
            model,
            effort,
            harness,
        },
        provider_route,
        outcome: write_unless(dry_run, &request, run_helper)?,
    })
}

fn unset(
    args: RolesUnsetArgs,
    path: &Path,
    owner_uid: u32,
    run_helper: impl FnOnce(&[u8]) -> io::Result<Output>,
) -> Result<UnsetReport, CliError> {
    let RolesUnsetArgs {
        role,
        route,
        dry_run,
    } = args;
    validate_provider_route_name(role, &route).map_err(CliError::runtime)?;
    read_roles(path, owner_uid)
        .map_err(|err| CliError::runtime(err.to_string()))?
        .unset_provider_route(&route)
        .map_err(CliError::runtime)?;
    let request = RoleRequest::UnsetRoute {
        role,
        route: route.clone(),
    };
    Ok(UnsetReport {
        dry_run,
        role,
        route,
        outcome: write_unless(dry_run, &request, run_helper)?,
    })
}

fn write_unless(
    dry_run: bool,
    request: &RoleRequest,
    run_helper: impl FnOnce(&[u8]) -> io::Result<Output>,
) -> Result<WriteOutcome, CliError> {
    let request =
        serde_json::to_string(request).map_err(|err| CliError::runtime(err.to_string()))?;
    if request.len() > MAX_ROLE_REQUEST_BYTES {
        return Err(CliError::runtime(format!(
            "the request exceeds {MAX_ROLE_REQUEST_BYTES} bytes"
        )));
    }
    if dry_run {
        return Ok(WriteOutcome::default());
    }
    let reply = run_helper(request.as_bytes())
        .ok()
        .and_then(|output| serde_json::from_slice::<RoleReply>(&output.stdout).ok());
    match reply {
        Some(RoleReply::Written {
            revision,
            updated_at,
        }) => Ok(WriteOutcome {
            revision: Some(revision),
            updated_at: Some(updated_at),
        }),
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
                if report.implementer_harnesses.is_empty()
                    && report.implementer_providers.is_empty()
                {
                    write_stdout_line("implementer: unset")?;
                }
                for choice in report.implementer_harnesses.values() {
                    write_stdout_line(&format!("implementer: {}", describe(choice)))?;
                }
                for (route, entry) in &report.implementer_providers {
                    write_stdout_line(&describe_provider_route(
                        route,
                        &entry.provider,
                        &entry.model,
                        entry.effort.as_deref(),
                    ))?;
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
            let report = set(args, Path::new(PROVIDERS_FILE_PATH), 0, run_sudo_helper)?;
            emit_result(json, &report, || {
                let choice = &report.choice;
                let entry = report.provider_route.selected().map_or_else(
                    || format!("{}: {}", report.role, describe(choice)),
                    |(route, provider)| {
                        describe_provider_route(
                            route,
                            provider,
                            &choice.model,
                            choice.effort.as_deref(),
                        )
                    },
                );
                write_stdout_line(&format!("{entry} {}", report.outcome.describe()))
            })?;
        }
        RolesAction::Unset(args) => {
            let report = unset(args, Path::new(ROLES_FILE_PATH), 0, run_sudo_helper)?;
            emit_result(json, &report, || {
                write_stdout_line(&format!(
                    "{} route {}: removal {}",
                    report.role,
                    report.route,
                    report.outcome.describe()
                ))
            })?;
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
#[path = "../tests/integration/roles.rs"]
mod tests;
