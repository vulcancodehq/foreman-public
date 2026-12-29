use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use clap::{Args, Subcommand};
use foreman_host_config::pair_config::{
    self, ConfigLayer, LeftoverRoleKey, MAX_PAIR_CONFIG_BYTES, PairConfigError, PairConfigLayers,
    REPO_CONFIG_REL, RepoConfig, SYSTEM_CONFIG_PATH,
};
use foreman_host_config::roles::{
    ProviderRoleEntry, ROLES_FILE_PATH, Role, RoleChoice, RolesError, RolesFile, read_roles,
    single_harness_choice,
};
use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::read_regular_file_bounded;
use foreman_protocol::HarnessKind;
use serde_json::{Map, Value, json};

use super::resolve_cwd;

#[derive(Debug, Clone)]
pub(super) struct LauncherImplementer {
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) resolved_model: Option<String>,
    pub(super) provider: Option<String>,
}

pub(super) struct ResolvedPairConfig {
    user_path: PathBuf,
    system_path: PathBuf,
    repo_path: Option<PathBuf>,
    pub(super) config: Map<String, Value>,
    sources: BTreeMap<String, String>,
    leftover_role_keys: Vec<LeftoverRoleKey>,
    pub(super) launcher_implementer: Option<LauncherImplementer>,
}

fn config_usage(error: PairConfigError) -> CliError {
    match error {
        PairConfigError::UntrustedSystem { .. } => CliError::runtime(error.to_string()),
        _ => CliError::usage(error.to_string()),
    }
}

fn config_user_path(explicit: Option<&Path>) -> Result<PathBuf, CliError> {
    match explicit {
        Some(path) if path.is_absolute() => Ok(path.to_path_buf()),
        Some(path) => std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| CliError::runtime(format!("failed to read cwd: {e}"))),
        None => pair_config::user_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(config_usage)?
        .ok_or_else(|| CliError::usage("HOME must be an absolute path (or pass --config <PATH>)")),
    }
}

fn read_system_layer() -> Result<(PathBuf, Option<Map<String, Value>>), CliError> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("PAIR_TEST_SYSTEM_CONFIG") {
        let path = PathBuf::from(path);
        let map = pair_config::read_system_config_readonly(&path, foreman_ipc::current_euid())
            .map_err(config_usage)?;
        return Ok((path, map));
    }
    let path = PathBuf::from(SYSTEM_CONFIG_PATH);
    let map = pair_config::read_system_config_readonly(&path, 0).map_err(config_usage)?;
    Ok((path, map))
}

pub(super) fn read_pair_roles() -> (PathBuf, Result<RolesFile, RolesError>) {
    let (path, uid) = pair_roles_source();
    let roles = read_roles(&path, uid);
    (path, roles)
}

fn pair_roles_source() -> (PathBuf, u32) {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("PAIR_TEST_ROLES_FILE") {
        return (PathBuf::from(path), foreman_ipc::current_euid());
    }
    (PathBuf::from(ROLES_FILE_PATH), 0)
}

/// What the supervisor that started this lane does not want from it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LauncherLimits {
    /// The host never merges or arms, whatever the repository sets as `auto_merge`.
    pub(crate) pr_only: bool,
    pub(crate) visual_qa_disabled: bool,
}

pub(crate) fn launcher_limits() -> Result<LauncherLimits, CliError> {
    Ok(
        read_launcher_file_optional()?.map_or_else(LauncherLimits::default, |launcher| {
            LauncherLimits {
                pr_only: launcher.pr_only,
                visual_qa_disabled: launcher.visual_qa_disabled,
            }
        }),
    )
}

/// The declaration identity that Foreman wrote at launch. It is only a hint, because the default
/// branch can have moved since; the reviewer recomputes the trusted value.
pub(crate) fn launcher_declaration_identity() -> Result<Option<String>, CliError> {
    Ok(read_launcher_file_optional()?.and_then(|launcher| launcher.declaration_identity))
}

struct LauncherFileData {
    source: String,
    config: Map<String, Value>,
    pr_only: bool,
    visual_qa_disabled: bool,
    implementer: Option<LauncherImplementer>,
    declaration_identity: Option<String>,
}

fn read_launcher_file_optional() -> Result<Option<LauncherFileData>, CliError> {
    let Some(raw_path) = std::env::var_os("PAIR_LAUNCHER_FILE") else {
        return Ok(None);
    };
    if raw_path.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(&raw_path);
    let bytes = read_regular_file_bounded(&path, MAX_PAIR_CONFIG_BYTES).map_err(|e| {
        CliError::runtime(format!(
            "failed to read PAIR_LAUNCHER_FILE {}: {e}",
            path.display()
        ))
    })?;
    let obj = pair_config::parse_config("PAIR_LAUNCHER_FILE", &bytes).map_err(config_usage)?;
    let mut cfg_map = obj
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pr_only = cfg_map.remove("pr_only") == Some(Value::Bool(true));
    let implementer = obj
        .get("implementer")
        .and_then(Value::as_object)
        .and_then(|imp| {
            let model = imp.get("model")?.as_str()?.to_owned();
            if model.is_empty() {
                return None;
            }
            Some(LauncherImplementer {
                model,
                effort: imp
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                resolved_model: imp
                    .get("resolved_model")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                provider: imp
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
        });
    Ok(Some(LauncherFileData {
        source: format!("launcher (PAIR_LAUNCHER_FILE={})", path.display()),
        config: cfg_map,
        pr_only,
        visual_qa_disabled: obj.get("visual_qa_disabled") == Some(&Value::Bool(true)),
        implementer,
        declaration_identity: obj
            .get("declaration_identity")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    }))
}

fn read_repo_layer(cwd: &Path) -> Result<Option<RepoConfig>, CliError> {
    let canonical = cwd
        .components()
        .any(|component| component == Component::ParentDir)
        .then(|| cwd.canonicalize())
        .transpose()
        .map_err(|e| CliError::usage(format!("cannot resolve --cwd {}: {e}", cwd.display())))?;
    let mut repo =
        pair_config::read_repo_config(canonical.as_deref().unwrap_or(cwd)).map_err(config_usage)?;
    if canonical.is_some()
        && let Some(repo) = &mut repo
    {
        repo.path = cwd.join(REPO_CONFIG_REL);
    }
    Ok(repo)
}

pub(super) fn resolve_pair_config(
    explicit_user_config: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<ResolvedPairConfig, CliError> {
    let user_path = config_user_path(explicit_user_config)?;
    let system = read_system_layer()?;
    let stored = pair_config::read_user_config(&user_path).map_err(config_usage)?;
    resolve_pair_config_with_user(&user_path, &system, stored.as_ref(), cwd)
}

fn resolve_pair_config_with_user(
    user_path: &Path,
    (system_path, system): &(PathBuf, Option<Map<String, Value>>),
    user: Option<&Map<String, Value>>,
    cwd: Option<&Path>,
) -> Result<ResolvedPairConfig, CliError> {
    let cwd = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    let repo = cwd.as_deref().map(read_repo_layer).transpose()?.flatten();
    let launcher = read_launcher_file_optional()?;
    let system_source = system_path.to_string_lossy();
    let user_source = user_path.to_string_lossy();
    let repo_source = repo.as_ref().map(|repo| repo.path.to_string_lossy());
    let resolved = pair_config::resolve_pair_config(
        user_path,
        PairConfigLayers {
            system: system.as_ref().map(|values| ConfigLayer {
                source: &system_source,
                values,
            }),
            user: user.map(|values| ConfigLayer {
                source: &user_source,
                values,
            }),
            repo: repo
                .as_ref()
                .zip(repo_source.as_deref())
                .map(|(repo, source)| ConfigLayer {
                    source,
                    values: &repo.values,
                }),
            launcher: launcher.as_ref().map(|data| ConfigLayer {
                source: &data.source,
                values: &data.config,
            }),
            ..Default::default()
        },
    )
    .map_err(config_usage)?;

    Ok(ResolvedPairConfig {
        user_path: user_path.to_path_buf(),
        system_path: system_path.clone(),
        repo_path: repo.map(|repo| repo.path),
        config: resolved.config,
        sources: resolved.sources,
        leftover_role_keys: resolved.leftover_role_keys,
        launcher_implementer: launcher.and_then(|data| data.implementer),
    })
}

#[derive(Debug, Args)]
pub struct PairConfigArgs {
    /// Override user config JSON path (must not target `/etc/pair` or contain `..`).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Working directory containing optional `.pair.json` (default: current directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub cwd: Option<PathBuf>,
    #[command(subcommand)]
    pub action: Option<PairConfigAction>,
}

#[derive(Debug, Subcommand)]
pub enum PairConfigAction {
    /// Show merged effective Pair configuration and key sources (default).
    Show,
    /// Read a single effective configuration key.
    Get {
        #[arg(value_name = "KEY")]
        key: String,
    },
    /// Set a validated configuration key in the user config file atomically (mode 0600).
    Set {
        #[arg(value_name = "KEY")]
        key: String,
        #[arg(value_name = "VALUE")]
        value: String,
    },
    /// Remove a configuration key from the user config file atomically (mode 0600).
    Unset {
        #[arg(value_name = "KEY")]
        key: String,
    },
}

pub fn run_pair_config(json_mode: bool, args: &PairConfigArgs) -> Result<i32, CliError> {
    let cwd = args
        .cwd
        .as_deref()
        .map(|p| resolve_cwd(Some(p)))
        .transpose()?;
    let config = args.config.as_deref();
    let cwd = cwd.as_deref();
    match args.action.as_ref().unwrap_or(&PairConfigAction::Show) {
        PairConfigAction::Show => show_config(json_mode, config, cwd),
        PairConfigAction::Get { key } => get_config(json_mode, config, cwd, key),
        PairConfigAction::Set { key, value } => {
            let parsed = pair_config::parse_config_value(key, value).map_err(CliError::usage)?;
            let mut edit = ConfigEdit::load(config, cwd)?;
            edit.stored.insert(key.clone(), parsed.clone());
            let resolved = edit.commit()?;
            let payload = json!({
                "path": edit.path.display().to_string(),
                "key": key,
                "value": parsed,
                "config": resolved.config,
                "sources": resolved.sources,
            });
            emit_json_or(json_mode, &payload, || {
                format!("pair config set {key}={value} ({})", edit.path.display())
            })
        }
        PairConfigAction::Unset { key } => {
            pair_config::validate_config_key(key).map_err(CliError::usage)?;
            let mut edit = ConfigEdit::load(config, cwd)?;
            let removed = edit.stored.remove(key).is_some();
            let resolved = edit.commit()?;
            let payload = json!({
                "path": edit.path.display().to_string(),
                "key": key,
                "removed": removed,
                "config": resolved.config,
                "sources": resolved.sources,
            });
            emit_json_or(json_mode, &payload, || {
                format!(
                    "pair config unset {key} (removed={removed}, {})",
                    edit.path.display()
                )
            })
        }
    }
}

fn show_config(
    json_mode: bool,
    config: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<i32, CliError> {
    let resolved = resolve_pair_config(config, cwd)?;
    let (roles_path, roles_file) = read_pair_roles();
    let mut roles = BTreeMap::new();
    let mut implementer_harnesses = BTreeMap::new();
    let mut implementer_providers = BTreeMap::new();
    let mut roles_error = None;
    for role in Role::DAEMON_ROLES {
        let choice = roles_file.as_ref().ok().and_then(|file| {
            let choice = if role == Role::Implementer {
                file.implementer_choices().map(|choices| {
                    implementer_harnesses = choices;
                    single_harness_choice(&implementer_harnesses).cloned()
                })
            } else {
                file.choice(role).map(Some)
            };
            match choice {
                Ok(choice) => choice,
                Err(RolesError::Unset { .. }) => None,
                Err(error) => {
                    roles_error.get_or_insert(error);
                    None
                }
            }
        });
        roles.insert(role.as_str(), choice);
    }
    if let Ok(file) = &roles_file {
        match file.implementer_provider_routes() {
            Ok(routes) => implementer_providers = routes,
            Err(error) => {
                roles_error.get_or_insert(error);
            }
        }
    }
    let roles_error = roles_file.err().or(roles_error);
    let roles_state = roles_error.as_ref().map_or("ok", RolesError::file_state);
    let roles_error = roles_error.map(|error| error.to_string());
    let payload = json!({
        "path": resolved.user_path.display().to_string(),
        "system_path": resolved.system_path.display().to_string(),
        "repo_path": resolved.repo_path.as_ref().map(|p| p.display().to_string()),
        "config": resolved.config,
        "sources": resolved.sources,
        "roles_file": {"path": roles_path.display().to_string(), "state": roles_state, "error": roles_error},
        "roles": roles,
        "implementer_harnesses": implementer_harnesses,
        "implementer_providers": implementer_providers,
        "leftover_role_keys": resolved.leftover_role_keys,
    });
    emit_json_or(json_mode, &payload, || {
        let mut lines = vec![format!("pair config ({})", resolved.user_path.display())];
        for (k, v) in &resolved.config {
            let src = resolved
                .sources
                .get(k)
                .map(String::as_str)
                .unwrap_or("default");
            lines.push(format!("  {k}: {v} ({src})"));
        }
        lines.push(format!(
            "  roles file {} ({roles_state})",
            roles_path.display()
        ));
        lines.extend(role_lines(
            &roles,
            &implementer_harnesses,
            &implementer_providers,
        ));
        if let Some(error) = &roles_error {
            lines.push(format!("  warning: {error}"));
        }
        for leftover in &resolved.leftover_role_keys {
            lines.push(format!("  warning: {}", leftover.warning()));
        }
        lines.join("\n")
    })
}

fn role_lines(
    roles: &BTreeMap<&str, Option<RoleChoice>>,
    implementer_harnesses: &BTreeMap<HarnessKind, RoleChoice>,
    implementer_providers: &BTreeMap<String, ProviderRoleEntry>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (role, choice) in roles {
        let is_implementer = *role == Role::Implementer.as_str();
        let choices = if is_implementer {
            implementer_harnesses.values().collect::<Vec<_>>()
        } else {
            choice.iter().collect()
        };
        if choices.is_empty() && !(is_implementer && !implementer_providers.is_empty()) {
            lines.push(format!("  {role}: unset"));
        }
        for choice in choices {
            let value = choice.effort.as_ref().map_or_else(
                || format!("{} ({})", choice.model, choice.harness),
                |effort| format!("{} ({}, effort {effort})", choice.model, choice.harness),
            );
            lines.push(format!("  {role}: {value}"));
        }
        if is_implementer {
            for (route, entry) in implementer_providers {
                let effort = entry
                    .effort
                    .as_ref()
                    .map_or_else(String::new, |effort| format!(", effort {effort}"));
                lines.push(format!(
                    "  {role} route {route}: {} ({}{effort})",
                    entry.model, entry.provider
                ));
            }
        }
    }
    lines
}

fn get_config(
    json_mode: bool,
    config: Option<&Path>,
    cwd: Option<&Path>,
    key: &str,
) -> Result<i32, CliError> {
    pair_config::validate_config_key(key).map_err(CliError::usage)?;
    let resolved = resolve_pair_config(config, cwd)?;
    let val = resolved.config.get(key).unwrap_or(&Value::Null);
    let src = resolved
        .sources
        .get(key)
        .map(String::as_str)
        .unwrap_or("default");
    let payload = json!({"key": key, "value": val, "source": src});
    emit_json_or(json_mode, &payload, || format!("{key}: {val} ({src})"))
}

struct ConfigEdit<'a> {
    path: PathBuf,
    system: (PathBuf, Option<Map<String, Value>>),
    stored: Map<String, Value>,
    cwd: Option<&'a Path>,
}

impl<'a> ConfigEdit<'a> {
    fn load(config: Option<&Path>, cwd: Option<&'a Path>) -> Result<Self, CliError> {
        let path = config_user_path(config)?;
        let system = read_system_layer()?;
        let stored = pair_config::read_user_config(&path)
            .map_err(config_usage)?
            .unwrap_or_default();
        Ok(Self {
            path,
            system,
            stored,
            cwd,
        })
    }

    fn resolve(&self) -> Result<ResolvedPairConfig, CliError> {
        resolve_pair_config_with_user(&self.path, &self.system, Some(&self.stored), self.cwd)
    }

    fn write(&self) -> Result<(), CliError> {
        pair_config::write_user_config_atomic_0600(&self.path, &self.stored)
            .map_err(|err| CliError::runtime(err.to_string()))
    }

    fn commit(&self) -> Result<ResolvedPairConfig, CliError> {
        let resolved = self.resolve()?;
        self.write()?;
        Ok(resolved)
    }
}
