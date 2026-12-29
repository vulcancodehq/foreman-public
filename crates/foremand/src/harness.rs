use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use foreman_contract::config::{
    ForemanConfig, ImplementerFallback, PairConfigSection, expected_pair_config,
};
use foreman_contract::planner::state::design_for;
use foreman_harness::{
    AmbientLaneEnv, ClaudeProviderRoute, ImplementerLaunch, build_implementer_env,
    build_implementer_invocation, driver_for,
};
use foreman_host_config::hosts::{HOST_DESCRIPTORS, host_descriptor};
use foreman_host_config::models::{find_model, validate_harness_model_effort};
use foreman_host_config::pair_config::{self, ConfigLayer, PairConfigLayers};
use foreman_host_config::providers::{ProviderConfig, ProviderRegistry};
use foreman_host_config::roles::{
    ProviderRoleEntry, ProviderRoute, ProviderRouteSource, Role, RoleChoice, RolesError,
    fallback_provider, provider_routes, read_roles, select_provider_route, single_harness_choice,
};
use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, TrustedFilePolicy, current_euid, normalize_lexical, read_trusted_bytes,
};
use foreman_protocol::observability::GenerationRole;
use foreman_protocol::{HarnessKind, LaneAccount, LaneResumeReason, is_valid_session_id};
use foreman_runtime::seatbelt::{LANE_TOOLCHAIN_CACHES, verify_cache_account, verify_cache_root};
use foreman_runtime::{PrivilegeStrategy, SandboxPolicy, SessionRole};
use foreman_store::{LaneRecord, LaneRoleSelection};
use nix::unistd::User;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{DaemonConfig, LaneIdentityPolicy, RouteEntry};
use crate::error::{ForemandError, ForemandResult};
use crate::scheduler::ResolvedRoute;

pub(crate) use foreman_harness::ended_not_logged_in;
pub use foreman_harness::{
    AGY_SEATBELT_SETTINGS_JSON, FOREMAN_RESULT_ENV, NativeLaneEnvPaths, PAIR_LAUNCHER_ENV,
    ThreadIdStreamScanner, parse_stream_thread_id_line,
};
pub use foreman_host_config::pair_config::MAX_PAIR_CONFIG_BYTES;
pub(crate) use foreman_host_config::roles::{
    OPEN_WEIGHTS_ROUTE, ROUTED_GROUP_ALIASES, is_routed_group_alias,
};

pub const PAIR_LAUNCHER_FILENAME: &str = "pair-launcher.json";
pub const FOREMAN_RESULT_FILENAME: &str = "foreman-result.json";

const MAX_CONFLICT_FILES_IN_PROMPT: usize = 32;

fn cfg_err(reason: impl Into<String>) -> ForemandError {
    ForemandError::InvalidConfig {
        reason: reason.into(),
    }
}

/// Role executed by a lane, derived from the issue body (`design_for`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LaneRole {
    Implementer,
    Designer,
}

impl LaneRole {
    const ALL: [Self; 2] = [Self::Implementer, Self::Designer];

    /// Selects `Designer` when `issue_body` declares a `design` block, otherwise `Implementer`.
    pub fn from_issue_body(body: Option<&str>) -> Self {
        if body.and_then(design_for).is_some() {
            Self::Designer
        } else {
            Self::Implementer
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implementer => "implementer",
            Self::Designer => "designer",
        }
    }

    pub(crate) const fn session_role(self) -> SessionRole {
        match self {
            Self::Implementer => SessionRole::Implementer,
            Self::Designer => SessionRole::Designer,
        }
    }

    pub(crate) const fn generation_role(self) -> GenerationRole {
        match self {
            Self::Implementer => GenerationRole::Implementer,
            Self::Designer => GenerationRole::Designer,
        }
    }

    fn pair_keys(self) -> [&'static str; 2] {
        match self {
            Self::Implementer => ["implementer_model", "implementer_effort"],
            Self::Designer => ["designer_model", "designer_effort"],
        }
    }

    pub(crate) fn skill(self, config: &ForemanConfig) -> &str {
        match self {
            Self::Implementer => &config.implementer.skill,
            Self::Designer => config
                .design
                .as_ref()
                .map_or("pair:design", |design| design.skill.as_str()),
        }
    }
}

/// Host role and provider choices, read once for a whole launch batch or resume.
pub(crate) struct LaneRoleChoices {
    pub(crate) providers: ProviderRegistry,
    configured: Result<ConfiguredLaneRoles, RolesError>,
    recorded: Option<(LaneRole, RoleChoice)>,
}

struct ConfiguredLaneRoles {
    implementer: Result<BTreeMap<HarnessKind, RoleChoice>, RolesError>,
    provider_routes: Result<BTreeMap<String, ProviderRoleEntry>, RolesError>,
    designer: Result<RoleChoice, RolesError>,
}

impl LaneRoleChoices {
    pub(crate) fn for_launch(cfg: &DaemonConfig) -> ForemandResult<Self> {
        let choices = Self::read(cfg, None)?;
        choices
            .configured
            .as_ref()
            .map_err(|err| cfg_err(err.to_string()))?;
        Ok(choices)
    }

    /// Reuses the selection of a primary lane only, because Pair refuses models outside its
    /// catalogue in the launcher's `config`.
    pub(crate) fn for_resume(
        cfg: &DaemonConfig,
        role: LaneRole,
        lane: &LaneRecord,
    ) -> ForemandResult<Self> {
        let recorded = lane
            .role_selection
            .as_ref()
            .filter(|_| lane.account == LaneAccount::Primary);
        Self::read(
            cfg,
            recorded.and_then(|choice| {
                Some((
                    role,
                    RoleChoice {
                        harness: choice.harness,
                        model: choice.model.clone()?,
                        effort: choice.effort.clone(),
                    },
                ))
            }),
        )
    }

    fn read(cfg: &DaemonConfig, recorded: Option<(LaneRole, RoleChoice)>) -> ForemandResult<Self> {
        Ok(Self {
            providers: cfg.read_providers()?,
            configured: read_roles(&cfg.roles_file_path, cfg.roles_file_owner_uid()).map(|file| {
                ConfiguredLaneRoles {
                    implementer: file.implementer_choices(),
                    provider_routes: file.implementer_provider_routes(),
                    designer: file.choice(Role::Designer),
                }
            }),
            recorded,
        })
    }

    pub(crate) fn resolve<'a>(
        &'a self,
        role: LaneRole,
        roles_path: &'a Path,
    ) -> ForemandResult<ResolvedRoleSelection<'a>> {
        let recorded = self
            .recorded
            .as_ref()
            .filter(|(stored_role, _)| *stored_role == role)
            .map(|(_, choice)| choice);
        let configured = self.configured.as_ref();
        match role {
            LaneRole::Implementer => Ok(ResolvedRoleSelection::Implementer {
                choices: configured.and_then(|roles| roles.implementer.as_ref()),
                provider_routes: configured.and_then(|roles| roles.provider_routes.as_ref()),
                recorded,
                roles_path,
            }),
            LaneRole::Designer => recorded
                .map_or_else(|| configured.and_then(|roles| roles.designer.as_ref()), Ok)
                .map(ResolvedRoleSelection::Designer)
                .map_err(|err| cfg_err(err.to_string())),
        }
    }

    pub(crate) fn launcher_config(
        &self,
        roles_path: &Path,
        order: &[RouteEntry],
    ) -> BTreeMap<String, Value> {
        LaneRole::ALL
            .into_iter()
            .flat_map(|role| {
                let [model_key, effort_key] = role.pair_keys();
                let selection = self.resolve(role, roles_path);
                let choice = selection
                    .as_ref()
                    .ok()
                    .and_then(|sel| sel.default_primary(order).ok());
                [
                    (
                        model_key.to_owned(),
                        json!(choice.map(|sel| sel.model.as_str())),
                    ),
                    (
                        effort_key.to_owned(),
                        json!(choice.and_then(|sel| sel.effort.as_deref())),
                    ),
                ]
            })
            .collect()
    }
}

/// Discriminated target execution route resolved for a native implementer/designer lane.
#[derive(Debug, Clone, PartialEq)]
pub enum LaneRouteTarget {
    /// Primary subscription-backed execution (`foreman-lane`).
    Primary {
        harness: HarnessKind,
        model: String,
        effort: Option<String>,
    },
    /// Host route or repository fallback on an API-key provider (`foreman-routed`).
    ProviderRoute {
        route: ProviderRoute,
        provider: ProviderConfig,
    },
}

impl LaneRouteTarget {
    pub const fn harness(&self) -> HarnessKind {
        match self {
            Self::Primary { harness, .. } => *harness,
            Self::ProviderRoute { route, .. } => route.harness,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Primary { model, .. } => model,
            Self::ProviderRoute { route, .. } => &route.entry.model,
        }
    }

    pub fn effort(&self) -> Option<&str> {
        match self {
            Self::Primary { effort, .. } => effort.as_deref(),
            Self::ProviderRoute { route, .. } => route.entry.effort.as_deref(),
        }
    }

    pub fn provider(&self) -> Option<&str> {
        match self {
            Self::Primary { .. } => None,
            Self::ProviderRoute { route, .. } => Some(route.entry.provider.as_str()),
        }
    }

    /// The selection stored with the lane. It omits a provider's model, which no reader may treat
    /// as a native choice. The lane generation records that model.
    pub(crate) fn role_selection(&self) -> LaneRoleSelection {
        let (model, effort) = match self {
            Self::Primary { model, effort, .. } => (Some(model.clone()), effort.clone()),
            Self::ProviderRoute { .. } => (None, None),
        };
        LaneRoleSelection {
            harness: self.harness(),
            model,
            effort,
        }
    }
}

/// Discriminated lifecycle invocation mode for a lane process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneInvocationMode {
    Launch,
    Resume {
        reason: LaneResumeReason,
        thread_id: Option<String>,
        pr_number: Option<u64>,
        conflicting_files: Vec<String>,
        resume_note: Option<String>,
    },
}

/// Source of repository `.pair.json` consulted during Pair config resolution.
#[derive(Debug, Clone, Copy)]
pub enum RepoPairSource<'a> {
    None,
    CheckoutDir(&'a Path),
    RawBytes {
        source_label: &'a str,
        bytes: &'a [u8],
    },
}

/// Layered Pair configuration resolved for Foreman implementer/designer lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPairLayers {
    pub auto_merge: String,
    pub post_as: String,
    pub implementer_attribution: String,
    pub evidence_repeat: Option<String>,
    pub sources: BTreeMap<String, String>,
    launcher_roles: BTreeMap<String, Value>,
}

/// Choices for a native lane. The recorded choice only applies to its own harness.
pub enum ResolvedRoleSelection<'a> {
    Implementer {
        choices: Result<&'a BTreeMap<HarnessKind, RoleChoice>, &'a RolesError>,
        provider_routes: Result<&'a BTreeMap<String, ProviderRoleEntry>, &'a RolesError>,
        recorded: Option<&'a RoleChoice>,
        roles_path: &'a Path,
    },
    Designer(&'a RoleChoice),
}

impl<'a> ResolvedRoleSelection<'a> {
    pub(crate) fn default_primary(&self, order: &[RouteEntry]) -> ForemandResult<&'a RoleChoice> {
        match self {
            Self::Designer(choice)
            | Self::Implementer {
                recorded: Some(choice),
                ..
            } => Ok(choice),
            Self::Implementer {
                choices: Err(RolesError::Unset { .. }),
                provider_routes: Ok(routes),
                roles_path,
                ..
            } if !routes.is_empty() => Err(cfg_err(format!(
                "roles file {} sets no native primary implementer",
                roles_path.display()
            ))),
            Self::Implementer {
                choices,
                roles_path,
                ..
            } => {
                let choices = choices.map_err(|err| cfg_err(err.to_string()))?;
                single_harness_choice(choices).or_else(|| {
                    order.iter()
                        .filter_map(primary_harness)
                        .find_map(|harness| choices.get(&harness))
                }).ok_or_else(|| cfg_err(format!(
                    "governor.route_failover_order names no primary implementer harness configured in roles file {}",
                    roles_path.display()
                )))
            }
        }
    }

    fn primary_choice(&self, harness: HarnessKind) -> Option<&'a RoleChoice> {
        match self {
            Self::Designer(choice) => Some(*choice).filter(|choice| choice.harness == harness),
            Self::Implementer {
                choices, recorded, ..
            } => recorded
                .filter(|choice| choice.harness == harness)
                .or_else(|| choices.ok()?.get(&harness)),
        }
    }

    fn host_routes(&self) -> ForemandResult<&'a BTreeMap<String, ProviderRoleEntry>> {
        match self {
            Self::Designer(_) => Err(cfg_err("designer lanes do not support provider routes")),
            Self::Implementer {
                provider_routes, ..
            } => provider_routes.map_err(|err| cfg_err(err.to_string())),
        }
    }

    fn is_provider_only(&self) -> bool {
        matches!(
            self,
            Self::Implementer { choices: Err(RolesError::Unset { .. }), provider_routes: Ok(routes), .. }
                if !routes.is_empty()
        )
    }

    fn unordered_routes(&self) -> ForemandError {
        let path = match self {
            Self::Implementer { roles_path, .. } => roles_path.display().to_string(),
            Self::Designer(_) => String::new(),
        };
        cfg_err(format!(
            "governor.route_failover_order names no implementer route configured in roles file {path}"
        ))
    }

    fn missing_primary(&self, harnesses: &str) -> ForemandError {
        match self {
            Self::Implementer {
                choices: Err(err), ..
            } if !matches!(err, RolesError::Unset { .. }) => cfg_err(err.to_string()),
            Self::Implementer { roles_path, .. } => cfg_err(format!(
                "roles file {} does not set implementer for {harnesses}",
                roles_path.display()
            )),
            Self::Designer(choice) => cfg_err(format!(
                "designer lanes must use configured designer harness {:?}, not {harnesses}",
                choice.harness.as_str()
            )),
        }
    }
}

fn primary_harness(entry: &RouteEntry) -> Option<HarnessKind> {
    (entry.account == LaneAccount::Primary)
        .then(|| entry.route.trim().to_ascii_lowercase().parse().ok())
        .flatten()
}

/// Serializable `PAIR_LAUNCHER_FILE` `implementer` section matching `crates/pair-cli/src/local/config_cmd.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairLauncherImplementer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    pub effort: Option<String>,
    pub resolved_model: Option<String>,
}

/// Serializable `PAIR_LAUNCHER_FILE` payload matching `crates/pair-cli/src/local/config_cmd.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairLauncherFile {
    pub config: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implementer: Option<PairLauncherImplementer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub visual_qa_disabled: bool,
    /// Hint for `pair merge-plan`; the reviewer recomputes the trusted value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_identity: Option<String>,
}

/// Complete spawn parameters produced for a native AI harness invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeHarnessInvocation {
    pub harness: HarnessKind,
    pub target: LaneRouteTarget,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub stdin_bytes: Option<Vec<u8>>,
    pub launcher_file: PairLauncherFile,
    pub route_env: BTreeMap<String, String>,
    /// Every configured provider's key name, removed from the lane's ambient environment.
    pub provider_credential_keys: Vec<String>,
}

fn is_system_etc_pair_path(path: &Path) -> bool {
    let norm = normalize_lexical(path);
    norm.starts_with(Path::new("/etc/pair")) || norm.starts_with(Path::new("/private/etc/pair"))
}

fn system_config_policy(path: &Path) -> TrustedFilePolicy<'static> {
    let root_only = is_system_etc_pair_path(path);
    TrustedFilePolicy::system(if root_only { 0 } else { current_euid() })
        .allow_root_owner(true)
        .require_parent_owner(root_only)
        .optional(true)
        .max_bytes(MAX_PAIR_CONFIG_BYTES)
}

fn read_trusted_pair_config(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
    label: &str,
) -> ForemandResult<Option<Map<String, Value>>> {
    read_trusted_bytes(path, policy)
        .map_err(|err| cfg_err(format!("untrusted {label} {}: {err}", path.display())))?
        .map(|bytes| {
            pair_config::parse_config(&path.to_string_lossy(), &bytes)
                .map_err(|err| cfg_err(err.to_string()))
        })
        .transpose()
}

fn foreman_pair_config(section: &PairConfigSection) -> Map<String, Value> {
    let mut values: Map<_, _> = [
        ("auto_merge", section.auto_merge.map(|mode| mode.as_str())),
        ("post_as", section.post_as.map(|identity| identity.as_str())),
        ("evidence_repeat", section.evidence_repeat.as_deref()),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key.to_owned(), json!(value))))
    .collect();
    values.extend(section.extra.clone());
    values
}

fn read_repo_pair_layer(
    source: RepoPairSource<'_>,
) -> ForemandResult<Option<(String, Map<String, Value>)>> {
    match source {
        RepoPairSource::None => Ok(None),
        RepoPairSource::CheckoutDir(dir) => pair_config::read_repo_config(dir)
            .map(|repo| repo.map(|repo| (repo.path.display().to_string(), repo.values)))
            .map_err(|err| cfg_err(err.to_string())),
        RepoPairSource::RawBytes {
            source_label,
            bytes,
        } => pair_config::parse_config(source_label, bytes)
            .map(|values| Some((source_label.to_owned(), values)))
            .map_err(|err| cfg_err(err.to_string())),
    }
}

pub fn resolve_pair_config_layers(
    system_path: &Path,
    user_path: Option<&Path>,
    repo_dir: Option<&Path>,
    foreman_cfg: &ForemanConfig,
) -> ForemandResult<ResolvedPairLayers> {
    let repo_source = match repo_dir {
        Some(dir) => RepoPairSource::CheckoutDir(dir),
        None => RepoPairSource::None,
    };
    resolve_pair_config_layers_with_source(system_path, user_path, repo_source, foreman_cfg)
}

pub fn resolve_pair_config_layers_with_source(
    system_path: &Path,
    user_path: Option<&Path>,
    repo_source: RepoPairSource<'_>,
    foreman_cfg: &ForemanConfig,
) -> ForemandResult<ResolvedPairLayers> {
    resolve_lane_pair_config(
        system_path,
        user_path,
        repo_source,
        foreman_cfg,
        BTreeMap::new(),
    )
}

pub(crate) fn resolve_lane_pair_config(
    system_path: &Path,
    user_path: Option<&Path>,
    repo_source: RepoPairSource<'_>,
    foreman_cfg: &ForemanConfig,
    launcher_roles: BTreeMap<String, Value>,
) -> ForemandResult<ResolvedPairLayers> {
    let system = read_trusted_pair_config(
        system_path,
        &system_config_policy(system_path),
        "system Pair config",
    )?;
    let system_source = system_path.to_string_lossy();
    let user_path = resolve_user_pair_path(user_path)?;
    let user_policy = TrustedFilePolicy::system(current_euid())
        .require_parent_owner(false)
        .optional(true)
        .max_bytes(MAX_PAIR_CONFIG_BYTES);
    let user = user_path
        .as_deref()
        .map(|path| read_trusted_pair_config(path, &user_policy, "user Pair config"))
        .transpose()?
        .flatten();
    let user_source = user
        .as_ref()
        .and(user_path.as_deref())
        .map(|path| path.display().to_string());
    let repo = read_repo_pair_layer(repo_source)?;
    let foreman = foreman_cfg.pair.as_ref().map(foreman_pair_config);
    let resolved = pair_config::resolve_pair_config(
        user_path
            .as_deref()
            .unwrap_or_else(|| Path::new("config.json")),
        PairConfigLayers {
            system: system.as_ref().map(|values| ConfigLayer {
                source: &system_source,
                values,
            }),
            user: user_source
                .as_deref()
                .zip(user.as_ref())
                .map(|(source, values)| ConfigLayer { source, values }),
            repo: repo
                .as_ref()
                .map(|(source, values)| ConfigLayer { source, values }),
            foreman_yml: foreman.as_ref().map(|values| ConfigLayer {
                source: ".github/foreman.yml#pair",
                values,
            }),
            ..Default::default()
        },
    )
    .map_err(|err| cfg_err(err.to_string()))?;

    project_pair_layers(resolved, launcher_roles)
}

fn resolve_user_pair_path(user_path: Option<&Path>) -> ForemandResult<Option<PathBuf>> {
    let user_path = match user_path {
        Some(path) => Some(path.to_path_buf()),
        None => pair_config::user_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(|err| cfg_err(err.to_string()))?,
    };
    if user_path.as_deref().is_some_and(is_system_etc_pair_path) {
        return Err(cfg_err("user Pair config path must not target /etc/pair"));
    }
    Ok(user_path)
}

fn project_pair_layers(
    resolved: pair_config::ResolvedPairConfig,
    launcher_roles: BTreeMap<String, Value>,
) -> ForemandResult<ResolvedPairLayers> {
    let sources: BTreeMap<_, _> = resolved
        .sources
        .into_iter()
        .filter(|(key, source)| {
            source != "default"
                && matches!(
                    key.as_str(),
                    "auto_merge" | "post_as" | "implementer_attribution" | "evidence_repeat"
                )
        })
        .collect();
    let value = |key| {
        resolved
            .config
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let required = |key| value(key).ok_or_else(|| cfg_err(format!("missing effective {key}")));

    Ok(ResolvedPairLayers {
        auto_merge: required("auto_merge")?,
        post_as: required("post_as")?,
        implementer_attribution: required("implementer_attribution")?,
        evidence_repeat: sources
            .get("evidence_repeat")
            .and_then(|_| value("evidence_repeat")),
        sources,
        launcher_roles,
    })
}

fn repo_fallback(fallback: &ImplementerFallback) -> ProviderRoute {
    ProviderRoute {
        name: fallback.name.clone(),
        source: ProviderRouteSource::RepoConfig,
        harness: fallback.harness,
        entry: ProviderRoleEntry {
            provider: fallback.provider.to_ascii_lowercase(),
            model: fallback.model.clone(),
            effort: fallback.effort.clone(),
            context_window_tokens: fallback.context_window_tokens,
            auto_compact_window_tokens: fallback.auto_compact_window_tokens,
            max_output_tokens: fallback.max_output_tokens,
        },
    }
}

/// Lists the provider routes, with host routes in the order that the failover order names them.
fn ordered_provider_routes(
    host: &BTreeMap<String, ProviderRoleEntry>,
    foreman_cfg: &ForemanConfig,
    failover_order: &[RouteEntry],
) -> Vec<ProviderRoute> {
    let fallbacks = foreman_cfg.implementer.fallbacks.iter().flatten();
    let mut routes = provider_routes(host, fallbacks.map(repo_fallback));
    let host_count = routes.iter().take_while(|route| route.is_host()).count();
    routes[..host_count].sort_by_key(|route| {
        failover_order
            .iter()
            .position(|entry| {
                entry.account == LaneAccount::Routed
                    && entry.route.trim().eq_ignore_ascii_case(&route.name)
            })
            .unwrap_or(usize::MAX)
    });
    routes
}

/// Validates a provider route and binds it to its provider in the host registry.
fn resolve_provider_route(
    route: &ProviderRoute,
    providers: &ProviderRegistry,
) -> ForemandResult<LaneRouteTarget> {
    let invalid = |reason: String| {
        let declared = match route.source {
            ProviderRouteSource::RolesFile => "roles file implementer route",
            ProviderRouteSource::RepoConfig => ".github/foreman.yml implementer fallback",
        };
        cfg_err(format!("{declared} {:?}: {reason}", route.name))
    };
    let entry = &route.entry;
    let provider = fallback_provider(
        providers,
        &entry.provider,
        route.harness,
        &entry.model,
        entry.effort.as_deref(),
    )
    .map_err(invalid)?;
    if host_descriptor(route.harness)
        .openrouter
        .is_none_or(|route| route.token_env.is_none())
        && (entry.context_window_tokens.is_some()
            || entry.auto_compact_window_tokens.is_some()
            || entry.max_output_tokens.is_some())
    {
        let supported = HOST_DESCRIPTORS
            .iter()
            .filter(|host| {
                host.openrouter
                    .is_some_and(|route| route.token_env.is_some())
            })
            .map(|host| format!("'{}'", host.id))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(invalid(format!(
            "token window limits are only supported for harness {supported}"
        )));
    }
    Ok(LaneRouteTarget::ProviderRoute {
        route: route.clone(),
        provider: provider.clone(),
    })
}

fn build_primary_target(choice: &RoleChoice) -> LaneRouteTarget {
    LaneRouteTarget::Primary {
        harness: choice.harness,
        model: choice.model.clone(),
        effort: choice.effort.clone(),
    }
}

/// Active exhaustion marks by lowercase key, each with its reset time if known.
pub(crate) type ExhaustionMarks = HashMap<String, Option<i64>>;

/// Returns `None` if no mark in `keys` is active, or else the time at which the last of them
/// resets. The inner value is `None` if any of the marks has no known reset.
pub(crate) fn blocked_until<'a>(
    marks: &ExhaustionMarks,
    keys: impl IntoIterator<Item = Cow<'a, str>>,
) -> Option<Option<i64>> {
    keys.into_iter()
        .filter_map(|key| marks.get(key.to_ascii_lowercase().as_str()).copied())
        .reduce(later_reset)
}

/// Combines the resets of two marks that both have to end. An unknown reset outlasts any time.
pub(crate) fn later_reset(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    a.zip(b).map(|(a, b)| a.max(b))
}

pub(crate) fn primary_blocked_until(marks: &ExhaustionMarks, route: &str) -> Option<Option<i64>> {
    blocked_until(marks, [Cow::from(route)])
}

/// A bare mark names a route, a provider or the whole group. `route:` and `provider:` marks
/// name only what their prefix says, so a route called `open-weights` can be marked alone.
pub(crate) fn provider_blocked_until(
    marks: &ExhaustionMarks,
    route: &ProviderRoute,
) -> Option<Option<i64>> {
    let (name, provider) = (route.name.as_str(), route.entry.provider.as_str());
    blocked_until(
        marks,
        ROUTED_GROUP_ALIASES.map(Cow::from).into_iter().chain([
            name.into(),
            provider.into(),
            format!("route:{name}").into(),
            format!("provider:{provider}").into(),
        ]),
    )
}

enum RoutePickError {
    /// `resets` is empty if there was no route to try.
    NoCapacity {
        resets: Vec<Option<i64>>,
    },
    Invalid(ForemandError),
}

fn earliest_reset(resets: impl IntoIterator<Item = Option<i64>>, now_unix: i64) -> i64 {
    resets
        .into_iter()
        .flatten()
        .min()
        .unwrap_or_else(|| now_unix.saturating_add(60))
}

pub struct NativeRouteRequest<'a> {
    pub requested_route: &'a str,
    pub requested_account: LaneAccount,
    pub required_account: Option<LaneAccount>,
    pub role_sel: &'a ResolvedRoleSelection<'a>,
    pub foreman_cfg: &'a ForemanConfig,
    pub failover_order: &'a [RouteEntry],
    pub providers: &'a ProviderRegistry,
    pub exhausted_routes: &'a HashMap<String, Option<i64>>,
    pub now_unix: i64,
}

impl NativeRouteRequest<'_> {
    /// Resolves designer routes within the configured primary harness and applies implementer
    /// failover in configuration order. Exhausted capacity includes the earliest retry time.
    pub fn resolve(&self) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        let norm = self.requested_route.trim().to_ascii_lowercase();
        let (natives, broken) = match self.role_sel {
            ResolvedRoleSelection::Designer(choice) => return self.resolve_designer(choice, &norm),
            ResolvedRoleSelection::Implementer { choices, .. } => match choices {
                Ok(choices) => (choices.len(), None),
                Err(RolesError::Unset { .. }) => (0, None),
                Err(err) => (0, Some(err)),
            },
        };
        if let (Some(err), None) = (broken, self.required_account) {
            return Err(cfg_err(err.to_string()));
        }
        let routes = self.provider_routes()?;
        let harness = norm.parse::<HarnessKind>();
        let is_default = matches!(norm.as_str(), "default" | "primary");
        if is_routed_group_alias(&norm)
            || (!is_default && harness.is_err() && select_provider_route(&routes, &norm).is_some())
            || self.requested_account == LaneAccount::Routed
            || self.required_account == Some(LaneAccount::Routed)
        {
            return self.resolve_explicit_provider(&routes, &norm);
        }
        if norm == "default" && self.required_account.is_none() {
            let host: Vec<_> = routes.iter().filter(|route| route.is_host()).collect();
            if natives + host.len() > 1 {
                return self.resolve_failover(&routes, Vec::new());
            }
            if let [sole] = host[..] {
                return self.resolve_host_route(&routes, sole);
            }
        }
        let preferred = if is_default {
            self.role_sel.default_primary(self.failover_order)?
        } else {
            let harness = harness.map_err(|_| {
                cfg_err(format!(
                    "unsupported implementer route {:?}; use a route from the roles file or a fallback from .github/foreman.yml",
                    self.requested_route
                ))
            })?;
            self.role_sel
                .primary_choice(harness)
                .ok_or_else(|| self.role_sel.missing_primary(harness.as_str()))?
        };
        match primary_blocked_until(self.exhausted_routes, preferred.harness.as_str()) {
            None => Ok(primary_route(preferred, false)),
            Some(reset) => self.resolve_failover(&routes, vec![reset]),
        }
    }

    /// The file that decides the requested route, for reporting a refusal.
    pub(crate) fn requested_source(&self) -> ProviderRouteSource {
        let norm = self.requested_route.trim().to_ascii_lowercase();
        if matches!(norm.as_str(), "default" | "primary") || norm.parse::<HarnessKind>().is_ok() {
            return ProviderRouteSource::RolesFile;
        }
        self.provider_routes()
            .map_or(ProviderRouteSource::RolesFile, |routes| {
                select_provider_route(&routes, &norm)
                    .map_or(ProviderRouteSource::RepoConfig, |route| route.source)
            })
    }

    /// A primary lane can resume from its recorded choice while the roles file is unusable.
    fn provider_routes(&self) -> ForemandResult<Vec<ProviderRoute>> {
        let none = BTreeMap::new();
        let host = match self.role_sel.host_routes() {
            Ok(host) => host,
            Err(_) if self.required_account == Some(LaneAccount::Primary) => &none,
            Err(err) => return Err(err),
        };
        Ok(ordered_provider_routes(
            host,
            self.foreman_cfg,
            self.failover_order,
        ))
    }

    /// Picks the first route with capacity. Skipping an exhausted one counts as a failover.
    fn pick_provider<'r>(
        &self,
        routes: impl IntoIterator<Item = &'r ProviderRoute>,
    ) -> Result<(ResolvedRoute, LaneRouteTarget), RoutePickError> {
        let mut resets = Vec::new();
        for route in routes {
            match provider_blocked_until(self.exhausted_routes, route) {
                Some(reset) => resets.push(reset),
                None => {
                    let target = resolve_provider_route(route, self.providers)
                        .map_err(RoutePickError::Invalid)?;
                    let resolved = ResolvedRoute {
                        route: route.name.clone(),
                        account: LaneAccount::Routed,
                        failed_over: !resets.is_empty(),
                    };
                    return Ok((resolved, target));
                }
            }
        }
        Err(RoutePickError::NoCapacity { resets })
    }

    fn resolve_designer(
        &self,
        choice: &RoleChoice,
        norm: &str,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        if self.requested_account == LaneAccount::Routed
            || self.required_account == Some(LaneAccount::Routed)
        {
            return Err(cfg_err(
                "designer lanes only support primary subscription routes, not routed fallbacks",
            ));
        }
        let harness_name = choice.harness.as_str();
        if norm != "default" && norm != "primary" && norm != harness_name {
            return Err(cfg_err(format!(
                "designer lanes must use configured designer harness {:?}, not route {:?}",
                harness_name, self.requested_route
            )));
        }
        if let Some(reset) = primary_blocked_until(self.exhausted_routes, harness_name) {
            return Err(ForemandError::ConcurrencyLimit {
                message: format!(
                    "no designer capacity: primary route {:?} is exhausted",
                    harness_name
                ),
                retry_at: Some(earliest_reset([reset], self.now_unix)),
            });
        }
        Ok(primary_route(choice, false))
    }

    /// Tries a host route, then the failover order, which can reach a native harness.
    fn resolve_host_route(
        &self,
        routes: &[ProviderRoute],
        host: &ProviderRoute,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        match self.pick_provider([host]) {
            Ok(picked) => Ok(picked),
            Err(RoutePickError::Invalid(err)) => Err(err),
            Err(RoutePickError::NoCapacity { resets }) => self.resolve_failover(routes, resets),
        }
    }

    /// Only a fresh request for a host route by name can leave the provider routes. A resume or a
    /// request for the routed account stays on them, and so does a fallback, a provider or an alias.
    fn resolve_explicit_provider(
        &self,
        routes: &[ProviderRoute],
        norm: &str,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        if self.required_account == Some(LaneAccount::Primary) {
            return Err(cfg_err(format!(
                "cannot resume primary lane on provider route {:?}",
                self.requested_route
            )));
        }
        let selected = if norm == "default" {
            routes.first()
        } else {
            select_provider_route(routes, norm)
        }
        .ok_or_else(|| undeclared_provider_route(self.requested_route))?;
        if self.required_account.is_none()
            && self.requested_account == LaneAccount::Primary
            && selected.is_host()
            && selected.name == norm
        {
            return self.resolve_host_route(routes, selected);
        }
        match self.pick_provider(selected_first(routes, Some(selected))) {
            Ok(picked) => Ok(picked),
            Err(RoutePickError::Invalid(err)) => Err(err),
            Err(RoutePickError::NoCapacity { resets }) => Err(ForemandError::ConcurrencyLimit {
                message: format!(
                    "all configured provider routes are exhausted (requested {:?})",
                    self.requested_route
                ),
                retry_at: Some(earliest_reset(resets, self.now_unix)),
            }),
        }
    }

    /// Walks the failover order. `resets` holds the routes already found exhausted. A request for
    /// `primary` stays on native harnesses and names none, so a missing one is not an error.
    fn resolve_failover(
        &self,
        routes: &[ProviderRoute],
        mut resets: Vec<Option<i64>>,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        let native_only = self.requested_route.trim().eq_ignore_ascii_case("primary");
        let account = self
            .required_account
            .or(native_only.then_some(LaneAccount::Primary));
        let entries = self
            .failover_order
            .iter()
            .filter(|entry| account.is_none_or(|account| entry.account == account));
        let mut missing = Vec::new();
        for entry in entries {
            match entry.account {
                LaneAccount::Primary => {
                    if let Some(harness) = primary_harness(entry) {
                        let name = harness.as_str();
                        let blocked = primary_blocked_until(self.exhausted_routes, name);
                        match (self.role_sel.primary_choice(harness), blocked) {
                            (Some(choice), None) => {
                                return Ok(primary_route(choice, !resets.is_empty()));
                            }
                            (Some(_), Some(reset)) => resets.push(reset),
                            (None, None) => missing.push(name),
                            (None, Some(_)) => {}
                        }
                    }
                }
                LaneAccount::Routed => {
                    match self.pick_provider(failover_entry_routes(routes, entry.route.trim())) {
                        Ok((mut route, target)) => {
                            route.failed_over |= !resets.is_empty();
                            return Ok((route, target));
                        }
                        Err(RoutePickError::Invalid(err)) => return Err(err),
                        Err(RoutePickError::NoCapacity { resets: routed }) => resets.extend(routed),
                    }
                }
            }
        }
        if resets.is_empty() {
            return Err(self.role_sel.unordered_routes());
        }
        if !missing.is_empty() && !native_only && !self.role_sel.is_provider_only() {
            return Err(self.role_sel.missing_primary(&missing.join(", ")));
        }
        Err(ForemandError::ConcurrencyLimit {
            message: format!(
                "all configured routes are exhausted (requested {:?})",
                self.requested_route
            ),
            retry_at: Some(earliest_reset(resets, self.now_unix)),
        })
    }
}

fn undeclared_provider_route(route: &str) -> ForemandError {
    cfg_err(format!(
        "routed lane {route:?} requires a matching implementer route in the roles file or implementer.fallbacks[] entry in .github/foreman.yml"
    ))
}

fn selected_first<'r>(
    routes: &'r [ProviderRoute],
    selected: Option<&'r ProviderRoute>,
) -> impl Iterator<Item = &'r ProviderRoute> {
    selected.into_iter().chain(
        routes
            .iter()
            .filter(move |route| selected.is_none_or(|selected| route.name != selected.name)),
    )
}

/// An entry that names a host route may use only that route, so its exhaustion moves on to the
/// next entry. Any other group entry may use every provider route, and any other entry only the
/// fallback of that name, or else the routes of that provider.
fn failover_entry_routes<'r>(routes: &'r [ProviderRoute], entry: &str) -> Vec<&'r ProviderRoute> {
    let is_group = is_routed_group_alias(entry);
    match select_provider_route(routes, entry) {
        Some(route) if route.name.eq_ignore_ascii_case(entry) && (route.is_host() || !is_group) => {
            vec![route]
        }
        selected if is_group => selected_first(routes, selected).collect(),
        _ => routes
            .iter()
            .filter(|route| route.entry.provider.eq_ignore_ascii_case(entry))
            .collect(),
    }
}

fn primary_route(choice: &RoleChoice, failed_over: bool) -> (ResolvedRoute, LaneRouteTarget) {
    (
        ResolvedRoute {
            route: choice.harness.as_str().to_owned(),
            account: LaneAccount::Primary,
            failed_over,
        },
        build_primary_target(choice),
    )
}

/// Resolves the concrete [`LaneRouteTarget`] for `resolved_route` (enforcing clean separation
/// between `LaneAccount::Primary` subscription routes and `LaneAccount::Routed`
/// provider routes).
pub fn resolve_route_target(
    resolved_route: &ResolvedRoute,
    role_sel: &ResolvedRoleSelection<'_>,
    foreman_cfg: &ForemanConfig,
    providers: &ProviderRegistry,
    failover_order: &[RouteEntry],
) -> ForemandResult<LaneRouteTarget> {
    let route_norm = resolved_route.route.trim().to_ascii_lowercase();
    match resolved_route.account {
        LaneAccount::Primary => {
            let choice = if matches!(route_norm.as_str(), "default" | "primary") {
                role_sel.default_primary(failover_order)?
            } else {
                let harness = route_norm.parse::<HarnessKind>().map_err(|_| {
                    cfg_err(format!(
                        "unsupported primary implementer route {:?}",
                        resolved_route.route
                    ))
                })?;
                role_sel
                    .primary_choice(harness)
                    .ok_or_else(|| role_sel.missing_primary(harness.as_str()))?
            };
            Ok(build_primary_target(choice))
        }
        LaneAccount::Routed => {
            let routes =
                ordered_provider_routes(role_sel.host_routes()?, foreman_cfg, failover_order);
            let matched = select_provider_route(&routes, &route_norm)
                .ok_or_else(|| undeclared_provider_route(&resolved_route.route))?;
            resolve_provider_route(matched, providers)
        }
    }
}

/// Infers the harness associated with a previously persisted `lanes.route` string so cross-harness
/// failover resumes never pass an incompatible thread/session ID to a different harness.
pub fn infer_route_harness(route: &str, foreman_cfg: &ForemanConfig) -> Option<HarnessKind> {
    let norm = route.trim().to_ascii_lowercase();
    if let Ok(h) = norm.parse::<HarnessKind>() {
        return Some(h);
    }
    let implementer = &foreman_cfg.implementer;
    implementer
        .named_fallback(&norm)
        .or_else(|| implementer.fallback_for_route(&norm))
        .map(|fb| fb.harness)
}

/// Carries the lane role choices and default-branch Pair policy into the launcher.
pub fn build_launcher_file(
    daemon_cfg: &DaemonConfig,
    foreman_cfg: &ForemanConfig,
    layers: &ResolvedPairLayers,
    role: LaneRole,
    target: &LaneRouteTarget,
) -> PairLauncherFile {
    let mut config = launcher_foreman_overrides(foreman_cfg);
    config.extend(layers.launcher_roles.clone());
    let expected = expected_pair_config(foreman_cfg);
    let auto_merge = if daemon_cfg.disable_auto_merge {
        "off"
    } else {
        expected.auto_merge.as_str()
    };
    config.insert("auto_merge".to_owned(), json!(auto_merge));
    if daemon_cfg.disable_auto_merge {
        config.insert("pr_only".to_owned(), json!(true));
    }
    if let Some(post_as) = expected.post_as {
        config.insert("post_as".to_owned(), json!(post_as.as_str()));
    }

    let implementer = match target {
        LaneRouteTarget::Primary {
            harness,
            model,
            effort,
        } => {
            if role == LaneRole::Implementer {
                let [model_key, effort_key] = role.pair_keys();
                for (key, value) in [(model_key, json!(model)), (effort_key, json!(effort))] {
                    if let Some(current) = config.get_mut(key) {
                        *current = value;
                    }
                }
            }
            PairLauncherImplementer {
                provider: None,
                model: model.clone(),
                effort: effort.clone(),
                resolved_model: driver_for(*harness)
                    .resolved_primary_model(model)
                    .map(str::to_owned),
            }
        }
        LaneRouteTarget::ProviderRoute { route, .. } => PairLauncherImplementer {
            provider: Some(route.entry.provider.clone()),
            model: route.entry.model.clone(),
            effort: route.entry.effort.clone(),
            resolved_model: Some(route.entry.model.clone()),
        },
    };

    PairLauncherFile {
        config,
        implementer: Some(implementer),
        visual_qa_disabled: daemon_cfg.visual_qa.is_disabled(),
        declaration_identity: None,
    }
}

fn launcher_foreman_overrides(foreman_cfg: &ForemanConfig) -> BTreeMap<String, Value> {
    let mut config = BTreeMap::new();
    if let Some(ref pair_sec) = foreman_cfg.pair {
        if let Some(am) = pair_sec.auto_merge {
            config.insert("auto_merge".to_owned(), json!(am.as_str()));
        }
        if let Some(pa) = pair_sec.post_as {
            config.insert("post_as".to_owned(), json!(pa.as_str()));
        }
        if let Some(ref er) = pair_sec.evidence_repeat {
            config.insert("evidence_repeat".to_owned(), json!(er));
        }
        for key in [
            "implementer_attribution",
            "max_rounds",
            "review_mode",
            "split_min_lines",
            "qa_wait_seconds",
        ] {
            if let Some(val) = pair_sec.extra.get(key) {
                config.insert(key.to_owned(), val.clone());
            }
        }
    }
    config
}

/// Returns non-secret overrides for headless operation and provider routing.
pub fn build_route_env(target: &LaneRouteTarget) -> BTreeMap<String, String> {
    let host = host_descriptor(target.harness());
    let pairs = |&(key, value): &(&str, &str)| (key.to_owned(), value.to_owned());
    let mut env: BTreeMap<_, _> = host.headless_runtime_env.iter().map(pairs).collect();
    let LaneRouteTarget::ProviderRoute { route, provider } = target else {
        return env;
    };
    if let Some(claude) = claude_route(route, provider) {
        env.extend(claude.env());
        return env;
    }
    let Some(openrouter) = host.openrouter else {
        return env;
    };
    let (key, url) = openrouter.base_url;
    env.insert(key.to_owned(), url.to_owned());
    env.extend(openrouter.fixed_env.iter().map(pairs));
    env
}

/// Claude Code uses the registry's wiring. Codex keeps its built-in OpenRouter descriptor.
fn claude_route<'a>(
    route: &'a ProviderRoute,
    provider: &'a ProviderConfig,
) -> Option<ClaudeProviderRoute<'a>> {
    (route.harness == HarnessKind::Claude).then_some(ClaudeProviderRoute {
        provider,
        model: &route.entry.model,
        context_window_tokens: route.entry.context_window_tokens,
        auto_compact_window_tokens: route.entry.auto_compact_window_tokens,
        max_output_tokens: route.entry.max_output_tokens,
    })
}

/// Keys `target` may take from its own lane account's model credential file, each with the
/// variable its harness reads.
pub(crate) fn model_credentials(target: &LaneRouteTarget) -> Vec<(&str, &'static str)> {
    let host = host_descriptor(target.harness());
    match target {
        LaneRouteTarget::Primary { .. } => host
            .credential_env
            .iter()
            .map(|&name| (name, name))
            .collect(),
        LaneRouteTarget::ProviderRoute { route, provider } => claude_route(route, provider)
            .map(|claude| claude.credential_env())
            .or_else(|| host.openrouter.map(|route| route.credential_env))
            .into_iter()
            .collect(),
    }
}

/// Applies route-owned environment and passwd-derived paths to a scrubbed lane environment.
/// Restricted lanes use `paths.lane_home` for `PATH` even when `sudo -H` supplies `HOME`.
pub fn build_native_lane_env<'a>(
    ambient: impl Into<AmbientLaneEnv<'a>>,
    route_name: &str,
    target: &LaneRouteTarget,
    privilege: &PrivilegeStrategy,
    mut paths: NativeLaneEnvPaths<'_>,
) -> BTreeMap<String, String> {
    let mut ambient = ambient.into();
    if !matches!(privilege, PrivilegeStrategy::CurrentUser)
        && let Some(home) = paths.lane_home
    {
        prepend_lane_bin(&mut ambient.vars, home);
    }
    if matches!(privilege, PrivilegeStrategy::SudoOnce { .. }) {
        paths.lane_home = None;
    }
    build_implementer_env(ambient, route_name, build_route_env(target), paths)
}

pub(crate) fn prepend_lane_bin(env: &mut BTreeMap<String, String>, home: &Path) {
    let bin = home.join(".local/bin");
    let bin = bin.to_string_lossy();
    let path = env.entry("PATH".to_owned()).or_default();
    if path.is_empty() {
        path.push_str(DEFAULT_LAUNCHD_PATH);
    }
    if path.split(':').next() != Some(bin.as_ref()) {
        path.insert(0, ':');
        path.insert_str(0, &bin);
    }
}

pub(crate) const HOMEBREW_RUSTUP_BIN: &str = "/opt/homebrew/opt/rustup/bin";

pub(crate) fn apply_lane_toolchain_env(
    env: &mut BTreeMap<String, String>,
    cache_dir: Option<&Path>,
    rustup_bin: Option<&Path>,
) {
    let cargo_bin = cache_dir.map(|dir| {
        for (subdir, keys) in LANE_TOOLCHAIN_CACHES {
            let path = dir.join(subdir);
            for key in keys {
                env.insert((*key).to_owned(), path.to_string_lossy().into_owned());
            }
        }
        dir.join("cargo/bin")
    });
    for bin in rustup_bin.into_iter().chain(cargo_bin.as_deref()) {
        let path = env.entry("PATH".to_owned()).or_default();
        if path.is_empty() {
            path.push_str(DEFAULT_LAUNCHD_PATH);
        }
        let bin = bin.to_string_lossy();
        if !path.split(':').any(|entry| entry == bin) {
            path.push(':');
            path.push_str(&bin);
        }
    }
}

pub(crate) fn resolve_lane_cache_directory(
    config: &DaemonConfig,
    account: LaneAccount,
    privilege: &PrivilegeStrategy,
) -> ForemandResult<Option<PathBuf>> {
    let Some(root) = config.caches_root.as_deref() else {
        return Ok(None);
    };
    let founder = current_euid();
    let (path, uid) = select_lane_cache_directory(
        LaneCacheContext {
            identity: &config.lane_identity,
            account,
            privilege,
            founder,
        },
        |name| Ok(lookup_lane_user(name)?.map(|user| (user.uid.as_raw(), user.dir))),
        || resolve_lane_home(privilege),
        || verify_cache_root(root, founder).map_err(ForemandError::from),
    )?;
    verify_cache_account(&path, uid)?;
    Ok(Some(path))
}

struct LaneCacheContext<'a> {
    identity: &'a LaneIdentityPolicy,
    account: LaneAccount,
    privilege: &'a PrivilegeStrategy,
    founder: u32,
}

fn select_lane_cache_directory(
    lane: LaneCacheContext<'_>,
    lookup_user: impl Fn(&str) -> ForemandResult<Option<(u32, PathBuf)>>,
    resolve_home: impl FnOnce() -> ForemandResult<PathBuf>,
    trusted_cache_root: impl FnOnce() -> ForemandResult<PathBuf>,
) -> ForemandResult<(PathBuf, u32)> {
    let single_account = lane.identity.single_account();
    let (uid, home, peer_uid) = match lane.privilege {
        PrivilegeStrategy::CurrentUser => (lane.founder, None, None),
        PrivilegeStrategy::DropUidGid { uid, .. } => (*uid, Some(resolve_home()?), None),
        PrivilegeStrategy::SudoOnce { target_user, .. } => {
            let (uid, home) =
                lookup_user(target_user)?.ok_or_else(|| missing_lane_user(target_user))?;
            let peer_uid = if single_account {
                None
            } else {
                lane.identity
                    .restricted_users()
                    .into_iter()
                    .find(|&peer| peer != target_user.as_str())
                    .map(lookup_user)
                    .transpose()?
                    .flatten()
                    .map(|(uid, _)| uid)
            };
            (uid, Some(home), peer_uid)
        }
    };
    let cache_account = if single_account {
        LaneAccount::Primary
    } else {
        lane.account
    };
    let path = trusted_cache_root()?.join(cache_account.as_str());
    if let Some(home) = home {
        let home = fs::canonicalize(&home).unwrap_or(home);
        verify_lane_cache_identity(uid, lane.founder, &home, &path, peer_uid)?;
    }
    Ok((path, uid))
}

fn verify_lane_cache_identity(
    uid: u32,
    founder: u32,
    home: &Path,
    path: &Path,
    peer_uid: Option<u32>,
) -> ForemandResult<()> {
    if uid == 0 || uid == founder {
        return Err(cfg_err(format!("forbidden lane cache uid {uid}")));
    }
    if path.starts_with(home) || home.starts_with(path) {
        return Err(cfg_err(format!(
            "lane cache directory {} overlaps the lane home",
            path.display()
        )));
    }
    if peer_uid == Some(uid) {
        return Err(cfg_err("caches_root requires distinct lane account UIDs"));
    }
    Ok(())
}

/// Encodes an Antigravity `--input-format stream-json` single-line NDJSON user prompt.
pub fn encode_agy_stream_json_prompt(prompt: &str) -> ForemandResult<Vec<u8>> {
    foreman_harness::encode_agy_stream_json_prompt(prompt).map_err(cfg_err)
}

/// The Contract §7 lane result, inlined because lanes cannot rely on the contract in other
/// repositories.
const LANE_RESULT_CONTRACT: &str = r#"

$FOREMAN_RESULT must hold one JSON object. Only `outcome` is required, and any other outcome or cause is invalid:
{
  "outcome": "merged|hand_back|ask_user|not_actionable|failed",
  "cause": "base_failure|lane_load|missing_environment|spec_gap|review_finding|founder_step|host_failure|other",
  "pr": 123,
  "rounds": 2,
  "followups": [456],
  "notes": "text",
  "questions": [{"owner": "coordinator|founder|investigation", "question": "text", "options": ["first", "second"], "recommendation": "text"}],
  "findings": ["text"]
}
Omit fields that do not apply, and `cause` when merged. `followups` holds issue numbers. Use at most 3 questions with 2 to 6 options each, and at most 20 findings."#;

/// Composes the deterministic launch or resume prompt delivered to the implementer/designer harness.
pub fn compose_lane_prompt(
    repo: &str,
    issue: u64,
    skill: &str,
    mode: &LaneInvocationMode,
    allocations: &BTreeMap<String, u64>,
) -> String {
    let mut prompt = match mode {
        LaneInvocationMode::Launch => format!(
            "Run {skill} for {repo}#{issue}. Follow repository rules, open or update the PR, \
             complete Pair review, and before exit write the Contract §7 JSON result to $FOREMAN_RESULT."
        ),
        LaneInvocationMode::Resume {
            reason,
            thread_id,
            pr_number,
            conflicting_files,
            resume_note,
        } => {
            let mut prompt = format!(
                "Foreman resumed {repo}#{issue} (reason: {}).",
                reason.as_str()
            );
            if let Some(pr) = pr_number {
                prompt.push_str(&format!(" Active PR: #{pr}."));
            }
            if !conflicting_files.is_empty() {
                let files: Vec<&str> = conflicting_files
                    .iter()
                    .take(MAX_CONFLICT_FILES_IN_PROMPT)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .collect();
                if !files.is_empty() {
                    prompt.push_str(" Conflicting files: ");
                    prompt.push_str(&files.join(", "));
                    prompt.push('.');
                }
            }
            if let (None, Some(pr)) = (thread_id, pr_number) {
                let _ = write!(
                    prompt,
                    " This is a new conversation on published work, so do not assume any memory of \
                     earlier work. Before you change anything: (1) fetch the head of PR #{pr}, inspect \
                     git status, and diff the local tree against that head. `pair push` creates commits \
                     through the GitHub API, so reconcile the local branch with the published head and \
                     keep any unpublished local commits. (2) Re-read the current body of issue #{issue}, \
                     including its dated decisions. (3) Check the PR on GitHub: \
                     `gh pr view {pr} --repo {repo} --json headRefOid,baseRefOid,reviewDecision,reviews,comments`, \
                     `gh pr checks {pr} --repo {repo}` and \
                     `gh api --paginate repos/{repo}/pulls/{pr}/comments` for findings that still need a fix or a \
                     reply. Then read the Pair and QA gates with \
                     `pair status-qa --repo {repo} --pr {pr} --head <headRefOid> --base <baseRefOid> --json`. \
                     Use `pair status --job <id>` or `pair result --job <id>` only if you find a job ID."
                );
            }
            prompt.push_str(&format!(
                " Continue {skill}, resolve the issue, and write the Contract §7 JSON result to $FOREMAN_RESULT."
            ));
            if let Some(note) = resume_note {
                let _ = write!(prompt, " Cycle note: {note}");
            }
            prompt
        }
    };
    prompt.push_str(LANE_RESULT_CONTRACT);
    if !allocations.is_empty() {
        prompt.push_str("\n\nAllocated resources:");
        for (name, number) in allocations {
            let _ = write!(prompt, "\n- {name}: {number}");
        }
    }
    prompt
}

pub struct NativeInvocationRequest<'a> {
    pub daemon_cfg: &'a DaemonConfig,
    pub foreman_cfg: &'a ForemanConfig,
    pub providers: &'a ProviderRegistry,
    pub layers: &'a ResolvedPairLayers,
    pub role: LaneRole,
    pub target: LaneRouteTarget,
    pub skill: &'a str,
    pub repo: &'a str,
    pub issue: u64,
    pub mode: &'a LaneInvocationMode,
    pub allocations: &'a BTreeMap<String, u64>,
}

impl NativeInvocationRequest<'_> {
    /// Builds the executable, arguments, optional NDJSON stdin, launcher file, and environment.
    pub fn build(self) -> ForemandResult<NativeHarnessInvocation> {
        let Self {
            daemon_cfg,
            foreman_cfg,
            providers,
            layers,
            role,
            target,
            skill,
            repo,
            issue,
            mode,
            allocations,
        } = self;
        let harness = target.harness();
        let resume_tid = match mode {
            LaneInvocationMode::Launch => None,
            LaneInvocationMode::Resume { thread_id, .. } => thread_id.as_deref(),
        };
        if let Some(tid) = resume_tid
            && !is_valid_session_id(tid)
        {
            return Err(cfg_err(format!(
                "invalid persisted harness thread_id {tid:?}"
            )));
        }
        let prompt = compose_lane_prompt(repo, issue, skill, mode, allocations);
        if prompt.contains('\0') {
            return Err(cfg_err("composed lane prompt contains NUL byte"));
        }

        let program = daemon_cfg
            .harness_commands
            .get(&harness)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(driver_for(harness).default_program()));

        validate_invocation_target(&target, providers)?;
        let openrouter = match &target {
            LaneRouteTarget::Primary { .. } => None,
            LaneRouteTarget::ProviderRoute { .. } => host_descriptor(harness).openrouter.as_ref(),
        };
        let (args, stdin_bytes) = build_implementer_invocation(
            harness,
            &ImplementerLaunch {
                model: target.model(),
                effort: target.effort(),
                resume_session_id: resume_tid,
                prompt: &prompt,
                openrouter,
            },
        )
        .map_err(cfg_err)?;

        let launcher_file = build_launcher_file(daemon_cfg, foreman_cfg, layers, role, &target);
        let route_env = build_route_env(&target);

        Ok(NativeHarnessInvocation {
            harness,
            target,
            program,
            args,
            stdin_bytes,
            launcher_file,
            route_env,
            provider_credential_keys: providers.credential_keys().map(str::to_owned).collect(),
        })
    }
}

fn validate_invocation_target(
    target: &LaneRouteTarget,
    providers: &ProviderRegistry,
) -> ForemandResult<()> {
    match target {
        LaneRouteTarget::Primary {
            harness: h,
            model: m,
            effort: e,
        } => {
            if find_model(m).is_none() {
                return Err(cfg_err(format!(
                    "unsupported primary {} model {m:?}",
                    h.as_str()
                )));
            }
            validate_harness_model_effort(*h, m, e.as_deref())
                .map_err(|err| cfg_err(format!("invalid {} model/effort: {err}", h.as_str())))?;
        }
        LaneRouteTarget::ProviderRoute { route, .. } => {
            resolve_provider_route(route, providers)?;
        }
    }
    Ok(())
}

/// Returns the harness's state directories relative to the lane home, for Seatbelt write fencing.
pub const fn harness_state_subpaths(harness: HarnessKind) -> &'static [&'static [&'static str]] {
    host_descriptor(harness).state_subpaths
}

fn lookup_lane_user(name: &str) -> ForemandResult<Option<User>> {
    User::from_name(name).map_err(|e| ForemandError::LaneIdentity {
        reason: format!("lookup OS user {name:?}: {e}"),
    })
}

fn required_lane_user(name: &str) -> ForemandResult<User> {
    lookup_lane_user(name)?.ok_or_else(|| missing_lane_user(name))
}

fn missing_lane_user(name: &str) -> ForemandError {
    ForemandError::LaneIdentity {
        reason: format!("lane OS user {name:?} does not exist"),
    }
}

/// Resolves the target lane OS account's home directory strictly from the OS passwd database
/// (never trusting caller `req.env["HOME"]`), and rejects founder's home on restricted accounts.
pub fn resolve_lane_home(privilege: &PrivilegeStrategy) -> ForemandResult<PathBuf> {
    let founder_home = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(current_euid()))
        .ok()
        .flatten()
        .map(|u| u.dir);
    let home = match privilege {
        PrivilegeStrategy::SudoOnce { target_user, .. } => required_lane_user(target_user)?.dir,
        PrivilegeStrategy::DropUidGid { uid, .. } => {
            let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(*uid))
                .map_err(|e| ForemandError::LaneIdentity {
                    reason: format!("lookup OS uid {uid}: {e}"),
                })?
                .ok_or_else(|| ForemandError::LaneIdentity {
                    reason: format!("lane OS uid {uid} does not exist"),
                })?;
            user.dir
        }
        PrivilegeStrategy::CurrentUser => founder_home
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .ok_or_else(|| ForemandError::LaneIdentity {
                reason: "unable to resolve home directory for current user".to_owned(),
            })?,
    };
    validate_lane_home_path(&home)?;
    if matches!(privilege, PrivilegeStrategy::CurrentUser) {
        return Ok(home);
    }
    if home.as_os_str().as_bytes().contains(&b':') {
        return Err(cfg_err("restricted lane home must not contain ':'"));
    }
    if let Some(ref fhome) = founder_home {
        let canon_lane = fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        let canon_founder = fs::canonicalize(fhome).unwrap_or_else(|_| fhome.clone());
        if canon_lane == canon_founder
            || canon_lane.starts_with(&canon_founder)
            || canon_founder.starts_with(&canon_lane)
        {
            return Err(ForemandError::LaneIdentity {
                reason: format!(
                    "restricted lane home {} must not overlap founder home {}",
                    home.display(),
                    fhome.display()
                ),
            });
        }
    }
    Ok(home)
}

fn validate_lane_home_path(home: &Path) -> ForemandResult<()> {
    let raw_bytes = home.as_os_str().as_bytes();
    if raw_bytes.is_empty() || raw_bytes.contains(&0) {
        return Err(cfg_err("lane home path must be non-empty and free of NUL"));
    }
    let raw_str = home
        .to_str()
        .ok_or_else(|| cfg_err("lane home path must be valid UTF-8"))?;
    if !home.is_absolute()
        || raw_str.split('/').any(|s| matches!(s, "." | ".."))
        || home
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || raw_str
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\')
    {
        return Err(cfg_err(format!(
            "unsafe lane home directory {}",
            home.display()
        )));
    }
    let trimmed = raw_str.trim_end_matches('/');
    if trimmed.is_empty() || home == Path::new("/") {
        return Err(cfg_err("lane home directory must not be '/'"));
    }
    Ok(())
}

/// Grants Seatbelt write access to the active harness's state directories under the lane home.
/// Refuses symlinks in those paths.
pub fn append_harness_sandbox_write_paths(
    policy: &mut SandboxPolicy,
    lane_home: &Path,
    harness: HarnessKind,
) -> ForemandResult<Vec<PathBuf>> {
    validate_lane_home_path(lane_home)?;
    validate_harness_directory(lane_home, "lane home")?;
    let canon_home = fs::canonicalize(lane_home).unwrap_or_else(|_| lane_home.to_path_buf());
    if canon_home == Path::new("/") {
        return Err(cfg_err("lane home resolves to '/'"));
    }
    let mut added = Vec::new();
    for subpath in harness_state_subpaths(harness) {
        let mut state_dir = lane_home.to_path_buf();
        for seg in *subpath {
            state_dir.push(seg);
            validate_harness_directory(&state_dir, "harness state path")?;
        }
        if let Ok(canon_state) = fs::canonicalize(&state_dir)
            && (canon_state == canon_home || !canon_state.starts_with(&canon_home))
        {
            return Err(cfg_err(format!(
                "harness state path {} escapes lane home {}",
                state_dir.display(),
                lane_home.display()
            )));
        }
        added.push(state_dir);
    }
    let orig_len = policy.extra_write_paths.len();
    policy.extra_write_paths.extend(added.iter().cloned());
    if let Err(err) = policy.validate() {
        policy.extra_write_paths.truncate(orig_len);
        return Err(err.into());
    }
    Ok(added)
}

/// Standard macOS TCC-protected subdirectories under a user home directory.
pub const LANE_TCC_PROTECTED_SUBDIRS: [&str; 6] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
];

/// Denies Seatbelt `file-read*` access to macOS TCC-protected directories under `lane_home`
/// and (when distinct from `lane_home`) to `founder_home`, skipping any path that overlaps a
/// configured writable path in `policy`.
pub fn append_lane_sandbox_read_denials(
    policy: &mut SandboxPolicy,
    lane_home: &Path,
    founder_home: Option<&Path>,
) -> ForemandResult<Vec<PathBuf>> {
    validate_lane_home_path(lane_home)?;
    let resolved_writable: Vec<PathBuf> = std::iter::once(&policy.workspace_path)
        .chain(std::iter::once(&policy.tmpdir))
        .chain(policy.session_dir.iter())
        .chain(policy.extra_write_paths.iter())
        .map(|p| resolve_existing_prefix(p))
        .collect();
    let overlaps_writable = |candidate: &Path| {
        let resolved = resolve_existing_prefix(candidate);
        resolved_writable
            .iter()
            .any(|w| w.starts_with(&resolved) || resolved.starts_with(w))
    };

    let mut added = Vec::new();
    for subdir in LANE_TCC_PROTECTED_SUBDIRS {
        let candidate = lane_home.join(subdir);
        if !overlaps_writable(&candidate) {
            added.push(candidate);
        }
    }
    if let Some(founder) = founder_home
        && validate_lane_home_path(founder).is_ok()
        && resolve_existing_prefix(founder) != resolve_existing_prefix(lane_home)
        && !overlaps_writable(founder)
    {
        added.push(founder.to_path_buf());
    }

    let orig_len = policy.deny_read_paths.len();
    policy.deny_read_paths.extend(added.iter().cloned());
    if let Err(err) = policy.validate() {
        policy.deny_read_paths.truncate(orig_len);
        return Err(err.into());
    }
    Ok(added)
}

fn resolve_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cursor = Some(path);
    while let Some(cur) = cursor {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut resolved = canon;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                cursor = cur.parent();
            }
            None => break,
        }
    }
    path.to_path_buf()
}

fn validate_harness_directory(path: &Path, label: &str) -> ForemandResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(cfg_err(format!(
                "{label} {} must not be a symlink",
                path.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(cfg_err(format!(
                "{label} {} must be a directory",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) => {}
        Err(source) => {
            return Err(ForemandError::IoPath {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

/// Exit-cause prefix of a lane whose model had no login. The issue's work never started, so the
/// attempt is not charged to it.
pub(crate) const NOT_LOGGED_IN_CAUSE: &str = "not_logged_in";

pub(crate) fn had_no_login(exit_cause: Option<&str>) -> bool {
    exit_cause.is_some_and(|cause| cause.starts_with(NOT_LOGGED_IN_CAUSE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UidGidIdentity;
    use crate::lifecycle::lane_result;

    #[test]
    fn lane_cache_selection_follows_configured_accounts() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("caches");
        let home = tmp.path().join("home");
        let founder = 1000;
        let primary_uid = 1001;

        for (routed_user, routed_uid, expected_dirs) in [
            ("lane", primary_uid, [Some("primary"), Some("primary")]),
            ("Lane", primary_uid, [Some("primary"), Some("primary")]),
            ("routed", 1002, [Some("primary"), Some("routed")]),
            ("routed", primary_uid, [None, None]),
        ] {
            let identity = LaneIdentityPolicy::RestrictedUsers {
                primary_user: "lane".to_owned(),
                routed_user: routed_user.to_owned(),
                signal_authority: Default::default(),
                wrapper_path: None,
            };
            let accounts = [
                (LaneAccount::Primary, "lane", primary_uid),
                (LaneAccount::Routed, routed_user, routed_uid),
            ];
            let lookup = |name: &str| {
                Ok(accounts
                    .iter()
                    .find(|(_, user, _)| *user == name)
                    .map(|(_, _, uid)| (*uid, home.clone())))
            };
            for ((account, user, uid), expected_dir) in accounts.into_iter().zip(expected_dirs) {
                let privilege = PrivilegeStrategy::SudoOnce {
                    target_user: user.to_owned(),
                    signal_authority: Default::default(),
                    wrapper_path: None,
                };
                let selected = select_lane_cache_directory(
                    LaneCacheContext {
                        identity: &identity,
                        account,
                        privilege: &privilege,
                        founder,
                    },
                    lookup,
                    || panic!("named identity resolved its home by UID"),
                    || Ok(cache_root.clone()),
                );
                if let Some(dir) = expected_dir {
                    assert_eq!(
                        selected.unwrap(),
                        (cache_root.join(dir), uid),
                        "{account:?} with routed user {routed_user} (uid {routed_uid})"
                    );
                } else {
                    assert!(
                        matches!(selected, Err(ForemandError::InvalidConfig { .. })),
                        "{account:?} with routed user {routed_user} (uid {routed_uid}): {selected:?}"
                    );
                }
            }
        }

        let primary = UidGidIdentity {
            uid: primary_uid,
            gid: 20,
            supplementary_gids: Vec::new(),
        };
        let routed = UidGidIdentity {
            gid: 21,
            ..primary.clone()
        };
        let identity = LaneIdentityPolicy::DropUidGid { primary, routed };
        for account in [LaneAccount::Primary, LaneAccount::Routed] {
            let privilege = identity
                .resolve_privilege_for_founder(account, founder)
                .unwrap();
            let selected = select_lane_cache_directory(
                LaneCacheContext {
                    identity: &identity,
                    account,
                    privilege: &privilege,
                    founder,
                },
                |_| panic!("numeric identity looked up a username"),
                || Ok(home.clone()),
                || Ok(cache_root.clone()),
            )
            .unwrap();
            assert_eq!(selected, (cache_root.join("primary"), primary_uid));
        }
    }

    #[test]
    fn restricted_lane_cache_refuses_shared_identities_and_home_overlap() {
        let founder = 1000;
        let lane = 1001;
        let peer = Some(1002);
        let home = "/users/lane";
        let cache = "/shared/caches/primary";
        for (uid, home, cache, peer, allowed) in [
            (0, home, cache, peer, false),
            (founder, home, cache, peer, false),
            (lane, home, "/users/lane/caches/primary", peer, false),
            (lane, "/shared/caches/primary/home", cache, peer, false),
            (lane, home, cache, Some(lane), false),
            (lane, home, cache, peer, true),
        ] {
            assert_eq!(
                verify_lane_cache_identity(uid, founder, Path::new(home), Path::new(cache), peer)
                    .is_ok(),
                allowed,
                "uid={uid}, home={home}, cache={cache}, peer={peer:?}"
            );
        }
    }

    #[test]
    fn launch_and_resume_prompts_inline_the_lane_result_contract() {
        let resume = |thread_id: Option<&str>| LaneInvocationMode::Resume {
            reason: LaneResumeReason::Manual,
            thread_id: thread_id.map(str::to_owned),
            pr_number: Some(9),
            conflicting_files: Vec::new(),
            resume_note: None,
        };
        for mode in [LaneInvocationMode::Launch, resume(None), resume(Some("t"))] {
            let prompt = compose_lane_prompt("acme/app", 7, "skill", &mode, &BTreeMap::new());
            let start = prompt.find('{').unwrap();
            let end = prompt.rfind('}').unwrap();
            let result: serde_json::Value = serde_json::from_str(&prompt[start..=end]).unwrap();
            let choices = |field: &str| -> Vec<_> {
                let text = result[field].as_str().unwrap();
                text.split('|').map(str::to_owned).collect()
            };
            assert_eq!(choices("outcome"), lane_result::OUTCOMES);
            assert_eq!(choices("cause"), lane_result::CAUSES);
            for field in [
                "pr",
                "rounds",
                "followups",
                "notes",
                "questions",
                "findings",
            ] {
                assert!(result.get(field).is_some(), "{field}");
            }
        }
    }

    #[test]
    fn a_resume_note_is_the_only_change_to_a_resume_prompt() {
        for thread_id in [None, Some("t".to_owned())] {
            let compose = |resume_note: Option<&str>| {
                let mode = LaneInvocationMode::Resume {
                    reason: LaneResumeReason::Manual,
                    thread_id: thread_id.clone(),
                    pr_number: Some(9),
                    conflicting_files: Vec::new(),
                    resume_note: resume_note.map(str::to_owned),
                };
                compose_lane_prompt("acme/app", 7, "skill", &mode, &BTreeMap::new())
            };
            let noted = compose(Some("cut the query count"));
            let note = " Cycle note: cut the query count";
            assert_eq!(noted.matches(note).count(), 1);
            assert_eq!(noted.replace(note, ""), compose(None));
        }
    }

    #[test]
    fn rust_toolchain_paths_preserve_lane_wrapper_precedence() {
        let home = Path::new("/lane/home");
        let cache_dir = Path::new("/lane/caches/primary");
        let rustup_bin = Path::new(HOMEBREW_RUSTUP_BIN);
        for rustup in [None, Some(rustup_bin)] {
            let mut env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
            prepend_lane_bin(&mut env, home);
            apply_lane_toolchain_env(&mut env, Some(cache_dir), rustup);
            let path: Vec<_> = std::env::split_paths(&env["PATH"]).collect();
            assert_eq!(path.first(), Some(&home.join(".local/bin")));
            assert_eq!(path.last(), Some(&cache_dir.join("cargo/bin")));
            assert_eq!(path.contains(&rustup_bin.to_path_buf()), rustup.is_some());
            let writable: Vec<_> = path.iter().filter(|p| p.starts_with(cache_dir)).collect();
            assert_eq!(writable, [&cache_dir.join("cargo/bin")]);
            for (key, subdir) in [
                ("GOPATH", "gopath"),
                ("GOLANGCI_LINT_CACHE", "golangci-lint"),
                ("XDG_CACHE_HOME", "xdg-cache"),
                ("npm_config_cache", "npm-cache"),
                ("PLAYWRIGHT_BROWSERS_PATH", "playwright"),
            ] {
                assert_eq!(Path::new(&env[key]), cache_dir.join(subdir));
            }
        }
    }

    #[test]
    fn openrouter_routes_enforce_capabilities_and_emit_only_provider_overrides() {
        let cases = [
            (
                HarnessKind::Claude,
                Some(("OPENROUTER_API_KEY", "ANTHROPIC_AUTH_TOKEN")),
                true,
                &[
                    ("ANTHROPIC_BASE_URL", "https://openrouter.ai/api"),
                    ("ANTHROPIC_API_KEY", ""),
                    ("ENABLE_TOOL_SEARCH", "false"),
                    ("ANTHROPIC_DEFAULT_OPUS_MODEL", "acme/model"),
                    ("ANTHROPIC_DEFAULT_FABLE_MODEL", "acme/model"),
                    ("ANTHROPIC_DEFAULT_SONNET_MODEL", "acme/model"),
                    ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "acme/model"),
                    ("CLAUDE_CODE_SUBAGENT_MODEL", "acme/model"),
                    ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "100000"),
                    ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "80000"),
                    ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "4096"),
                ][..],
            ),
            (
                HarnessKind::Codex,
                Some(("OPENROUTER_API_KEY", "CODEX_API_KEY")),
                false,
                &[("OPENAI_BASE_URL", "https://openrouter.ai/api/v1")],
            ),
            (
                HarnessKind::Agy,
                None,
                false,
                &[
                    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
                    ("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),
                ],
            ),
        ];
        for (harness, credential, window_supported, expected_env) in cases {
            let mut route = ProviderRoute {
                name: "test-route".to_owned(),
                source: ProviderRouteSource::RepoConfig,
                harness,
                entry: ProviderRoleEntry {
                    provider: "openrouter".to_owned(),
                    model: "acme/model".to_owned(),
                    effort: None,
                    context_window_tokens: None,
                    auto_compact_window_tokens: None,
                    max_output_tokens: None,
                },
            };
            let providers = ProviderRegistry::default();
            assert_eq!(
                resolve_provider_route(&route, &providers).is_ok(),
                credential.is_some(),
                "{harness}"
            );
            route.entry.context_window_tokens = Some(100_000);
            route.entry.auto_compact_window_tokens = Some(80_000);
            route.entry.max_output_tokens = Some(4_096);
            assert_eq!(
                resolve_provider_route(&route, &providers).is_ok(),
                window_supported,
                "{harness}"
            );
            let target = LaneRouteTarget::ProviderRoute {
                route,
                provider: providers.get("openrouter").unwrap().clone(),
            };
            let expected_env = expected_env
                .iter()
                .map(|&(key, value)| (key.to_owned(), value.to_owned()))
                .collect();
            assert_eq!(build_route_env(&target), expected_env, "{harness}");
            assert_eq!(
                model_credentials(&target).as_slice(),
                credential.as_slice(),
                "{harness}"
            );
        }
    }

    #[test]
    fn lane_roles_resolve_configured_and_default_skills() {
        let config = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [check]\n";
        for (extra, implementer, designer) in [
            ("", "pair:implement", "pair:design"),
            (
                "implementer:\n  skill: custom:build\ndesign:\n  skill: custom:design\n",
                "custom:build",
                "custom:design",
            ),
        ] {
            let parsed = foreman_contract::parse_config(&format!("{config}{extra}")).unwrap();
            assert_eq!(LaneRole::Implementer.skill(&parsed), implementer);
            assert_eq!(LaneRole::Designer.skill(&parsed), designer);
        }
    }

    #[test]
    fn system_pair_paths_require_root_ownership() {
        assert_eq!(
            system_config_policy(Path::new("/etc/pair/config.json")).expected_uid,
            0
        );
        assert!(is_system_etc_pair_path(Path::new(
            "/etc/pair/../pair/config.json"
        )));
        assert!(is_system_etc_pair_path(Path::new(
            "/private/etc/pair/config.json"
        )));
    }
}
