use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use clap::{ArgGroup, Args};
use foreman_contract::config::{ForemanConfig, explain_config_rows, parse_config};
use foreman_contract::planner::state::{DerivedState, derive_states};
use foreman_contract::report::format_state;
use foreman_host_config::pair_config::{
    LeftoverRoleKey, PairConfigError, REPO_CONFIG_REL, read_repo_config,
};
use foreman_host_config::providers::{
    PROVIDERS_FILE_PATH, ProviderRegistry, ProvidersError, read_providers,
};
use foreman_host_config::roles::{
    ExplainedRoute, ROLES_FILE_PATH, RoleChoice, RolesError, explain_lane_roles, fallback_provider,
    single_harness_choice,
};
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::{open_subdir_nofollow, read_regular_file_at_nofollow};
use foreman_protocol::models::PAIR_ROLE_KEYS;
use foreman_protocol::{
    ConfigExplainRow, ConfigExplainStatus, EXIT_FINDINGS, EXIT_OK, HarnessKind, RepoConfigParams,
    RepoConfigResult, RepoStateParams, RepoStateResult,
};
use serde_json::{Value, json};

use super::context::detect_git_repo_info;
use super::{
    MAX_LOCAL_FILE_BYTES, decode_utf8_no_nul, is_not_found_trusted_err, read_regular_utf8_nofollow,
    resolve_cwd,
};
use crate::{RpcOptions, load_override_config, load_snapshot_source, validate_today_opt};

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .args(["fixture", "snapshot", "repo"])
))]
pub(crate) struct StateArgs {
    /// Repository slug (`owner/name`) for online state via `foremand`.
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    /// Offline YAML contract fixture path.
    #[arg(long, value_name = "PATH")]
    fixture: Option<PathBuf>,
    /// Offline format-1 JSON snapshot path.
    #[arg(long, value_name = "PATH")]
    snapshot: Option<PathBuf>,
    /// Override reference calendar date (`YYYY-MM-DD`).
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
    /// Optional `.github/foreman.yml` override file.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

pub(crate) fn run_state(rpc: RpcOptions<'_>, args: StateArgs) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;
    let override_cfg = load_override_config(args.config.as_ref())?;

    if let Some(repo) = args.repo {
        let params = RepoStateParams {
            repo,
            today: args.today,
            config_yaml: override_cfg,
        };
        let raw = rpc.call_unary("repo.state", &params)?;
        let res: RepoStateResult = serde_json::from_value(raw)
            .map_err(|e| CliError::runtime(format!("invalid repo.state response: {e}")))?;
        emit_result(rpc.json, &res, || write_stdout_line(&res.rendered))?;
        return Ok(if res.has_invalid {
            EXIT_FINDINGS
        } else {
            EXIT_OK
        });
    }

    let snapshot = load_snapshot_source(args.fixture.as_ref(), args.snapshot.as_ref())?;
    let today = args.today.unwrap_or_else(|| {
        snapshot
            .fetched_at
            .get(..10)
            .unwrap_or("1970-01-01")
            .to_owned()
    });
    let derived = derive_states(
        &snapshot,
        override_cfg.as_deref(),
        &HashSet::new(),
        &today,
        None,
    );
    let has_invalid = derived.iter().any(|d| d.state == DerivedState::Invalid);
    let rendered = format_state(&snapshot, &today, &derived);
    let payload = json!({
        "repo": snapshot.repo,
        "today": today,
        "has_invalid": has_invalid,
        "issues": derived,
    });
    emit_result(rpc.json, &payload, || write_stdout_line(&rendered))?;
    Ok(if has_invalid { EXIT_FINDINGS } else { EXIT_OK })
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .args(["file", "cwd", "repo"])
))]
pub(crate) struct ConfigArgs {
    /// Repository slug (`owner/name`) for online config via `foremand`.
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    /// Offline `.github/foreman.yml` file path.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// Offline checkout directory containing `.github/foreman.yml`.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
    /// Emit effective settings and their derivation sources.
    #[arg(long)]
    explain: bool,
    /// Explain the implementer selection for this route.
    #[arg(long, requires = "explain", value_name = "ROUTE")]
    route: Option<String>,
}

fn format_config_result(res: &RepoConfigResult) -> String {
    let mut lines = vec![format!(
        "foreman config {} [{}] ({})",
        res.repo,
        res.status.as_str(),
        res.source
    )];
    if let Some(ref err) = res.error {
        lines.push(format!("error: {err}"));
    }
    for row in &res.rows {
        let error = row
            .error
            .as_ref()
            .map_or_else(String::new, |err| format!(" [{err}]"));
        lines.push(format!(
            "  {}: {} ({}){error}",
            row.key, row.value, row.source
        ));
    }
    lines.join("\n")
}

pub(crate) fn run_config(rpc: RpcOptions<'_>, args: ConfigArgs) -> Result<i32, CliError> {
    let route = args.route.as_deref().map(str::trim);
    if route == Some("") {
        return Err(CliError::usage("--route requires a non-blank route"));
    }
    if let Some(repo) = args.repo {
        let params = RepoConfigParams {
            repo,
            explain: args.explain,
            route: route.map(str::to_owned),
        };
        let raw = rpc.call_unary("repo.config", &params)?;
        let res: RepoConfigResult = serde_json::from_value(raw)
            .map_err(|e| CliError::runtime(format!("invalid repo.config response: {e}")))?;
        emit_result(rpc.json, &res, || {
            write_stdout_line(&format_config_result(&res))
        })?;
        return Ok(if res.status == ConfigExplainStatus::Ok {
            EXIT_OK
        } else {
            EXIT_FINDINGS
        });
    }

    let cwd = args
        .cwd
        .as_deref()
        .map(|cwd| resolve_cwd(Some(cwd)))
        .transpose()?;
    let (source, repo_label, loaded_text) = load_local_config(args.file, cwd.as_deref())?;
    let parsed = loaded_text.as_deref().map(parse_config).transpose();

    let (status, config, error) = match &parsed {
        Ok(None) => (
            ConfigExplainStatus::Missing,
            None,
            Some(format!("config file not found: {source}")),
        ),
        Ok(Some(config)) => (ConfigExplainStatus::Ok, Some(config), None),
        Err(err) => (ConfigExplainStatus::Invalid, None, Some(err.to_string())),
    };

    let mut rows = Vec::new();
    if args.explain {
        if let Some(config) = config {
            rows.extend(explain_config_rows(config, loaded_text.as_deref(), &source));
        }
        let providers = read_providers(Path::new(PROVIDERS_FILE_PATH), 0);
        rows.extend(explain_lane_roles(
            Path::new(ROLES_FILE_PATH),
            0,
            |choices| explain_offline_route(route, (config, &source), &providers, choices),
        ));
        if let Some(cwd) = cwd.as_deref() {
            rows.extend(explain_leftover_pair_keys(cwd));
        }
    }
    let res = RepoConfigResult {
        repo: repo_label,
        status,
        source,
        config_sha: None,
        config: config.and_then(|config| serde_json::to_value(config).ok()),
        rows,
        error,
    };
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format_config_result(&res))
    })?;
    Ok(if res.status == ConfigExplainStatus::Ok {
        EXIT_OK
    } else {
        EXIT_FINDINGS
    })
}

fn explain_offline_route<'a>(
    route: Option<&str>,
    (config, config_source): (Option<&ForemanConfig>, &'a str),
    providers: &Result<ProviderRegistry, ProvidersError>,
    choices: Result<&BTreeMap<HarnessKind, RoleChoice>, &RolesError>,
) -> (&'a str, Result<ExplainedRoute, String>) {
    let providers = match providers {
        Ok(providers) => providers,
        Err(err) => return (PROVIDERS_FILE_PATH, Err(err.to_string())),
    };
    let route = route.unwrap_or("default").to_ascii_lowercase();
    let is_default = matches!(route.as_str(), "default" | "primary");
    let harness = route.parse::<HarnessKind>();
    if !is_default && harness.is_err() {
        let selection = config
            .and_then(|cfg| cfg.implementer.fallback_for_route(&route))
            .ok_or_else(|| format!("{config_source} has no implementer fallback for {route:?}"))
            .and_then(|fallback| {
                fallback_provider(
                    providers,
                    &fallback.provider,
                    fallback.harness,
                    &fallback.model,
                    fallback.effort.as_deref(),
                )
                .map_err(|reason| {
                    format!(
                        "{config_source} implementer fallback {:?}: {reason}",
                        fallback.name
                    )
                })
                .map(|_| ExplainedRoute {
                    route: fallback.name.clone(),
                    model: fallback.model.clone(),
                    effort: fallback.effort.clone(),
                })
            });
        return (config_source, selection);
    }

    let selection = choices.map_err(ToString::to_string).and_then(|choices| {
        match harness {
            Ok(harness) => choices.get(&harness).ok_or_else(|| {
                format!("roles file {ROLES_FILE_PATH} does not set implementer for {harness}")
            }),
            Err(_) => single_harness_choice(choices).ok_or_else(|| {
                format!("roles file {ROLES_FILE_PATH} has multiple implementer harnesses. Pass --route <harness> or run online against <REPO>")
            }),
        }.map(|choice| ExplainedRoute {
            route: choice.harness.as_str().to_owned(),
            model: choice.model.clone(),
            effort: choice.effort.clone(),
        })
    });
    (ROLES_FILE_PATH, selection)
}

fn explain_leftover_pair_keys(cwd: &Path) -> Vec<ConfigExplainRow> {
    let source = cwd.join(REPO_CONFIG_REL).display().to_string();
    let read = cwd
        .components()
        .any(|component| component == Component::ParentDir)
        .then(|| cwd.canonicalize())
        .transpose()
        .map_err(|source| PairConfigError::Io {
            path: cwd.to_owned(),
            source,
        })
        .and_then(|resolved| read_repo_config(resolved.as_deref().unwrap_or(cwd)));
    let config = match read {
        Ok(Some(config)) => config,
        Ok(None) => return Vec::new(),
        Err(error) => {
            return vec![ConfigExplainRow {
                key: REPO_CONFIG_REL.to_owned(),
                value: Value::Null,
                source,
                error: Some(error.to_string()),
            }];
        }
    };
    config
        .values
        .into_iter()
        .filter(|(key, _)| PAIR_ROLE_KEYS.contains(&key.as_str()))
        .map(|(key, value)| {
            let leftover = LeftoverRoleKey {
                path: source.clone(),
                key,
            };
            let error = Some(leftover.warning());
            ConfigExplainRow {
                key: leftover.key,
                value,
                source: leftover.path,
                error,
            }
        })
        .collect()
}

fn load_local_config(
    file: Option<PathBuf>,
    cwd: Option<&Path>,
) -> Result<(String, String, Option<String>), CliError> {
    if let Some(file) = file {
        let source = file.display().to_string();
        let loaded = match fs::symlink_metadata(&file) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CliError::usage(format!(
                    "config {} must not be a symlink",
                    file.display()
                )));
            }
            Ok(_) => Some(read_regular_utf8_nofollow(
                &file,
                MAX_LOCAL_FILE_BYTES,
                "config",
            )?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(CliError::runtime(format!(
                    "failed to stat config {}: {err}",
                    file.display()
                )));
            }
        };
        Ok((source, "offline".to_owned(), loaded))
    } else {
        let dir = cwd.ok_or_else(|| CliError::usage("expected --file or --cwd"))?;
        let detected = detect_git_repo_info(dir)?
            .repo
            .unwrap_or_else(|| "offline".to_owned());
        let path = dir.join(".github").join("foreman.yml");
        let source = path.display().to_string();
        let loaded = match open_subdir_nofollow(dir, &[".github"]) {
            Ok(gh_fd) => match read_regular_file_at_nofollow(
                &gh_fd,
                "foreman.yml",
                &path,
                MAX_LOCAL_FILE_BYTES,
            ) {
                Ok(bytes) => Some(decode_utf8_no_nul(bytes, &path, "config")?),
                Err(ref err) if is_not_found_trusted_err(err) => None,
                Err(err) => {
                    return Err(CliError::usage(format!(
                        "cannot read config {}: {err}",
                        path.display()
                    )));
                }
            },
            Err(ref err) if is_not_found_trusted_err(err) => None,
            Err(err) => {
                return Err(CliError::usage(format!(
                    "unsafe .github directory {}: {err}",
                    dir.join(".github").display()
                )));
            }
        };
        Ok((source, detected, loaded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_routes_resolve_their_provider_and_refuse_an_invalid_providers_file() {
        let config = parse_config(
            "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\nimplementer:\n  fallbacks:\n    - {name: metered, provider: openrouter, harness: codex, model: qwen/qwen3}\n    - {name: gateway, provider: gateway, harness: claude, model: '@preset/deepseek-only'}\n    - {name: malformed, provider: gateway, harness: claude, model: bad..model}\n    - {name: mismatched, provider: gateway, harness: claude, model: gpt-6.2-sol, effort: high}\n",
        )
        .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("providers.json");
        let read = |contents: Option<&str>| {
            if let Some(contents) = contents {
                fs::write(&path, contents).unwrap();
            }
            read_providers(&path, foreman_ipc::current_euid())
        };
        let builtin = read(None);
        let configured = read(Some(
            r#"{"version":1,"providers":{"gateway":{"base_url":"https://gateway.test","credential_key":"GATEWAY_KEY"}}}"#,
        ));
        let malformed = read(Some("{"));
        let choices = BTreeMap::new();
        for (providers, route, source, expected) in [
            (&builtin, "open-weights", "foreman.yml", Some("metered")),
            (&builtin, "gateway", "foreman.yml", None),
            (&configured, "gateway", "foreman.yml", Some("gateway")),
            (&configured, "malformed", "foreman.yml", None),
            (&configured, "mismatched", "foreman.yml", None),
            (&malformed, "metered", PROVIDERS_FILE_PATH, None),
            (&malformed, "claude", PROVIDERS_FILE_PATH, None),
        ] {
            let (actual_source, selected) = explain_offline_route(
                Some(route),
                (Some(&config), "foreman.yml"),
                providers,
                Ok(&choices),
            );
            assert_eq!(actual_source, source, "{route}");
            assert_eq!(
                selected.ok().map(|route| route.route).as_deref(),
                expected,
                "{route}"
            );
        }
    }
}
