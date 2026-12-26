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
    ImplementerLaunch, build_implementer_env, build_implementer_invocation, driver_for,
};
use foreman_host_config::hosts::{HOST_DESCRIPTORS, host_descriptor};
use foreman_host_config::models::{find_model, validate_harness_model_effort};
use foreman_host_config::pair_config::{self, ConfigLayer, PairConfigLayers};
use foreman_host_config::roles::{Role, RoleChoice, RolesError, read_roles, single_harness_choice};
use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, TrustedFilePolicy, current_euid, normalize_lexical, read_trusted_bytes,
};
use foreman_protocol::observability::GenerationRole;
use foreman_protocol::{HarnessKind, LaneAccount, LaneResumeReason, is_valid_session_id};
use foreman_runtime::seatbelt::{LANE_TOOLCHAIN_CACHES, verify_cache_account, verify_cache_root};
use foreman_runtime::{PrivilegeStrategy, SandboxPolicy, SessionRole};
use foreman_store::LaneRoleSelection;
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
pub(crate) use foreman_host_config::hosts::OPENROUTER_KEY_ENV;
pub use foreman_host_config::pair_config::MAX_PAIR_CONFIG_BYTES;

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

pub(crate) struct LaneRoleChoices {
    configured: Result<ConfiguredLaneRoles, RolesError>,
    recorded: Option<(LaneRole, RoleChoice)>,
}

struct ConfiguredLaneRoles {
    implementer: Result<BTreeMap<HarnessKind, RoleChoice>, RolesError>,
    designer: Result<RoleChoice, RolesError>,
}

impl LaneRoleChoices {
    pub(crate) fn for_launch(cfg: &DaemonConfig) -> ForemandResult<Self> {
        let choices = Self::read(cfg, None);
        choices
            .configured
            .as_ref()
            .map_err(|err| cfg_err(err.to_string()))?;
        Ok(choices)
    }

    pub(crate) fn for_resume(
        cfg: &DaemonConfig,
        role: LaneRole,
        recorded: Option<&LaneRoleSelection>,
    ) -> Self {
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

    fn read(cfg: &DaemonConfig, recorded: Option<(LaneRole, RoleChoice)>) -> Self {
        Self {
            configured: read_roles(&cfg.roles_file_path, cfg.roles_file_owner_uid()).map(|file| {
                ConfiguredLaneRoles {
                    implementer: file.implementer_choices(),
                    designer: file.choice(Role::Designer),
                }
            }),
            recorded,
        }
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
    /// Metered OpenRouter quota-exhaustion fallback (`foreman-routed`).
    RoutedFallback { fallback: ImplementerFallback },
}

impl LaneRouteTarget {
    pub const fn harness(&self) -> HarnessKind {
        match self {
            Self::Primary { harness, .. } => *harness,
            Self::RoutedFallback { fallback } => fallback.harness,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Primary { model, .. } => model,
            Self::RoutedFallback { fallback } => &fallback.model,
        }
    }

    pub fn effort(&self) -> Option<&str> {
        match self {
            Self::Primary { effort, .. } => effort.as_deref(),
            Self::RoutedFallback { fallback } => fallback.effort.as_deref(),
        }
    }

    pub fn provider(&self) -> Option<&str> {
        match self {
            Self::Primary { .. } => None,
            Self::RoutedFallback { fallback } => Some(fallback.provider.as_str()),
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
        recorded: Option<&'a RoleChoice>,
        roles_path: &'a Path,
    },
    Designer(&'a RoleChoice),
}

impl<'a> ResolvedRoleSelection<'a> {
    pub(crate) fn selection_for_launch(
        &self,
        target: &LaneRouteTarget,
        order: &[RouteEntry],
    ) -> ForemandResult<LaneRoleSelection> {
        let (harness, model, effort) = match target {
            LaneRouteTarget::Primary {
                harness,
                model,
                effort,
            } => (*harness, model, effort),
            LaneRouteTarget::RoutedFallback { .. } => {
                let choice = self.default_primary(order)?;
                (choice.harness, &choice.model, &choice.effort)
            }
        };
        Ok(LaneRoleSelection {
            harness,
            model: Some(model.clone()),
            effort: effort.clone(),
        })
    }

    pub(crate) fn default_primary(&self, order: &[RouteEntry]) -> ForemandResult<&'a RoleChoice> {
        match self {
            Self::Designer(choice)
            | Self::Implementer {
                recorded: Some(choice),
                ..
            } => Ok(choice),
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

fn is_valid_fallback_model_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

fn validate_fallback_entry(fb: &ImplementerFallback) -> ForemandResult<()> {
    let invalid = |reason| {
        cfg_err(format!(
            ".github/foreman.yml implementer fallback {:?}: {reason}",
            fb.name
        ))
    };
    if !fb.provider.eq_ignore_ascii_case("openrouter") {
        return Err(invalid(format!(
            "unsupported provider {:?} (only 'openrouter' is supported)",
            fb.provider
        )));
    }
    let host = host_descriptor(fb.harness);
    let Some(openrouter) = host.openrouter else {
        return Err(invalid(format!(
            "provider 'openrouter' is not supported for harness '{}'",
            host.id
        )));
    };
    if !is_valid_fallback_model_slug(&fb.model) {
        return Err(invalid(format!("invalid model identifier {:?}", fb.model)));
    }
    if let Some(ref eff) = fb.effort {
        if eff.is_empty() || eff.trim() != eff {
            return Err(invalid(format!("invalid effort {eff:?}")));
        }
        validate_harness_model_effort(fb.harness, &fb.model, Some(eff))
            .map_err(|err| invalid(format!("incompatible model/effort: {err}")))?;
    }
    if openrouter.token_env.is_none()
        && (fb.context_window_tokens.is_some()
            || fb.auto_compact_window_tokens.is_some()
            || fb.max_output_tokens.is_some())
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
    Ok(())
}

fn build_primary_target(choice: &RoleChoice) -> LaneRouteTarget {
    LaneRouteTarget::Primary {
        harness: choice.harness,
        model: choice.model.clone(),
        effort: choice.effort.clone(),
    }
}

enum FallbackPickError {
    NoneDeclared,
    AllExhausted { retry_at: i64 },
    Invalid(ForemandError),
}

fn earliest_reset_for<'a>(
    exhausted: &HashMap<String, Option<i64>>,
    routes: impl IntoIterator<Item = &'a str>,
    now_unix: i64,
) -> i64 {
    let mut earliest: Option<i64> = None;
    for route in routes {
        if let Some(Some(ts)) = exhausted.get(&route.trim().to_ascii_lowercase()) {
            earliest = Some(earliest.map_or(*ts, |cur| cur.min(*ts)));
        }
    }
    earliest.unwrap_or_else(|| now_unix.saturating_add(60))
}

struct RouteCapacity<'a> {
    fallbacks: &'a [ImplementerFallback],
    exhausted_routes: &'a HashMap<String, Option<i64>>,
    now_unix: i64,
}

impl RouteCapacity<'_> {
    fn is_exhausted(&self, route: &str) -> bool {
        self.exhausted_routes
            .contains_key(&route.trim().to_ascii_lowercase())
    }

    fn exhausted_error(&self) -> FallbackPickError {
        let routes =
            std::iter::once("openrouter").chain(self.fallbacks.iter().map(|fb| fb.name.as_str()));
        FallbackPickError::AllExhausted {
            retry_at: earliest_reset_for(self.exhausted_routes, routes, self.now_unix),
        }
    }

    fn pick_fallback(
        &self,
        preferred_name: Option<&str>,
    ) -> Result<(ImplementerFallback, bool), FallbackPickError> {
        let preferred = preferred_name
            .map(|name| {
                let matched = self
                    .fallbacks
                    .iter()
                    .find(|fb| fb.name.eq_ignore_ascii_case(name))
                    .ok_or(FallbackPickError::NoneDeclared)?;
                validate_fallback_entry(matched).map_err(FallbackPickError::Invalid)?;
                Ok(matched)
            })
            .transpose()?;
        if self.fallbacks.is_empty() {
            return Err(FallbackPickError::NoneDeclared);
        }
        if self.is_exhausted("openrouter") {
            return Err(self.exhausted_error());
        }
        if let Some(preferred) = preferred
            && !self.is_exhausted(&preferred.name)
        {
            return Ok((preferred.clone(), false));
        }

        let mut routes = self
            .fallbacks
            .iter()
            .filter(|fb| fb.provider.eq_ignore_ascii_case("openrouter"));
        let available = routes.clone().find(|fb| {
            preferred.is_none_or(|entry| !fb.name.eq_ignore_ascii_case(&entry.name))
                && !self.is_exhausted(&fb.name)
        });
        let Some(fb) = available else {
            return Err(if preferred.is_some() || routes.next().is_some() {
                self.exhausted_error()
            } else {
                FallbackPickError::NoneDeclared
            });
        };
        validate_fallback_entry(fb).map_err(FallbackPickError::Invalid)?;
        let failed_over = preferred.is_some()
            || self
                .fallbacks
                .iter()
                .take_while(|other| !other.name.eq_ignore_ascii_case(&fb.name))
                .any(|other| {
                    other.provider.eq_ignore_ascii_case("openrouter")
                        && self.is_exhausted(&other.name)
                });
        Ok((fb.clone(), failed_over))
    }
}

pub struct NativeRouteRequest<'a> {
    pub requested_route: &'a str,
    pub requested_account: LaneAccount,
    pub required_account: Option<LaneAccount>,
    pub role_sel: &'a ResolvedRoleSelection<'a>,
    pub foreman_cfg: &'a ForemanConfig,
    pub failover_order: &'a [RouteEntry],
    pub exhausted_routes: &'a HashMap<String, Option<i64>>,
    pub now_unix: i64,
}

impl NativeRouteRequest<'_> {
    /// Resolves designer routes within the configured primary harness and applies implementer
    /// failover in configuration order. Exhausted capacity includes the earliest retry time.
    pub fn resolve(&self) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        let norm = self.requested_route.trim().to_ascii_lowercase();
        let capacity = RouteCapacity {
            fallbacks: self
                .foreman_cfg
                .implementer
                .fallbacks
                .as_deref()
                .unwrap_or(&[]),
            exhausted_routes: self.exhausted_routes,
            now_unix: self.now_unix,
        };
        if let ResolvedRoleSelection::Designer(choice) = self.role_sel {
            return self.resolve_designer(choice, &norm, &capacity);
        }
        let is_default = matches!(norm.as_str(), "default" | "primary");
        let harness = norm.parse::<HarnessKind>();
        let named_fallback = !is_default
            && harness.is_err()
            && self.foreman_cfg.implementer.named_fallback(&norm).is_some();
        if norm == "openrouter"
            || named_fallback
            || self.requested_account == LaneAccount::Routed
            || self.required_account == Some(LaneAccount::Routed)
        {
            return self.resolve_explicit_fallback(&norm, &capacity);
        }
        let preferred = if is_default {
            self.role_sel.default_primary(self.failover_order)?
        } else {
            let harness = harness.map_err(|_| {
                cfg_err(format!(
                    "unsupported implementer route {:?}; use a harness from the roles file or a fallback from .github/foreman.yml",
                    self.requested_route
                ))
            })?;
            self.role_sel
                .primary_choice(harness)
                .ok_or_else(|| self.role_sel.missing_primary(harness.as_str()))?
        };
        if !capacity.is_exhausted(preferred.harness.as_str()) {
            return Ok(primary_route(preferred, false));
        }
        self.resolve_failover(preferred.harness, &capacity)
    }

    fn resolve_designer(
        &self,
        choice: &RoleChoice,
        norm: &str,
        capacity: &RouteCapacity<'_>,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        if self.requested_account == LaneAccount::Routed
            || self.required_account == Some(LaneAccount::Routed)
        {
            return Err(cfg_err(
                "designer lanes only support primary subscription routes, not routed OpenRouter fallbacks",
            ));
        }
        let harness_name = choice.harness.as_str();
        if norm != "default" && norm != "primary" && norm != harness_name {
            return Err(cfg_err(format!(
                "designer lanes must use configured designer harness {:?}, not route {:?}",
                harness_name, self.requested_route
            )));
        }
        if capacity.is_exhausted(harness_name) {
            return Err(ForemandError::ConcurrencyLimit {
                message: format!(
                    "no designer capacity: primary route {:?} is exhausted",
                    harness_name
                ),
                retry_at: Some(earliest_reset_for(
                    self.exhausted_routes,
                    [harness_name],
                    self.now_unix,
                )),
            });
        }
        Ok(primary_route(choice, false))
    }

    fn resolve_explicit_fallback(
        &self,
        norm: &str,
        capacity: &RouteCapacity<'_>,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        if self.required_account == Some(LaneAccount::Primary) {
            return Err(cfg_err(format!(
                "cannot resume primary lane on routed fallback {:?}",
                self.requested_route
            )));
        }
        let preferred = (!matches!(norm, "default" | "openrouter")).then_some(norm);
        match capacity.pick_fallback(preferred) {
            Ok((fb, failed_over)) => self.configured_fallback(fb, failed_over),
            Err(FallbackPickError::Invalid(err)) => Err(err),
            Err(FallbackPickError::NoneDeclared) => Err(cfg_err(format!(
                "routed lane {:?} requires a matching implementer.fallbacks[] entry in .github/foreman.yml",
                self.requested_route
            ))),
            Err(FallbackPickError::AllExhausted { retry_at }) => {
                Err(ForemandError::ConcurrencyLimit {
                    message: format!(
                        "all configured routed fallbacks are exhausted (requested {:?})",
                        self.requested_route
                    ),
                    retry_at: Some(retry_at),
                })
            }
        }
    }

    fn resolve_failover(
        &self,
        preferred: HarnessKind,
        capacity: &RouteCapacity<'_>,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        let routes = self
            .failover_order
            .iter()
            .filter(|entry| self.required_account.is_none_or(|acc| entry.account == acc));
        let mut reset_keys = vec![preferred.as_str()];
        let mut missing = Vec::new();
        for entry in routes {
            let route = entry.route.trim();
            match entry.account {
                LaneAccount::Primary => {
                    if let Some(harness) = primary_harness(entry) {
                        let name = harness.as_str();
                        match self.role_sel.primary_choice(harness) {
                            Some(choice) if !capacity.is_exhausted(name) => {
                                return Ok(primary_route(choice, true));
                            }
                            Some(_) => reset_keys.push(name),
                            None if !capacity.is_exhausted(name) => missing.push(name),
                            None => {}
                        }
                    }
                }
                LaneAccount::Routed => {
                    if capacity.is_exhausted(route) {
                        reset_keys.push(route);
                        continue;
                    }
                    let preferred = (!route.eq_ignore_ascii_case("openrouter")).then_some(route);
                    match capacity.pick_fallback(preferred) {
                        Ok((fb, _)) => return self.configured_fallback(fb, true),
                        Err(FallbackPickError::Invalid(err)) => return Err(err),
                        Err(
                            FallbackPickError::NoneDeclared
                            | FallbackPickError::AllExhausted { .. },
                        ) => {}
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Err(self.role_sel.missing_primary(&missing.join(", ")));
        }
        if self.required_account != Some(LaneAccount::Primary) {
            reset_keys.push("openrouter");
            reset_keys.extend(capacity.fallbacks.iter().map(|fb| fb.name.as_str()));
        }
        let retry_at = earliest_reset_for(self.exhausted_routes, reset_keys, self.now_unix);
        Err(ForemandError::ConcurrencyLimit {
            message: format!(
                "all configured routes are exhausted (requested {:?})",
                self.requested_route
            ),
            retry_at: Some(retry_at),
        })
    }

    fn configured_fallback(
        &self,
        fallback: ImplementerFallback,
        failed_over: bool,
    ) -> ForemandResult<(ResolvedRoute, LaneRouteTarget)> {
        self.role_sel.default_primary(self.failover_order)?;
        Ok(routed_route(fallback, failed_over))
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

fn routed_route(
    fallback: ImplementerFallback,
    failed_over: bool,
) -> (ResolvedRoute, LaneRouteTarget) {
    (
        ResolvedRoute {
            route: fallback.name.clone(),
            account: LaneAccount::Routed,
            failed_over,
        },
        LaneRouteTarget::RoutedFallback { fallback },
    )
}

/// Resolves the concrete [`LaneRouteTarget`] for `resolved_route` (enforcing clean separation
/// between `LaneAccount::Primary` subscription routes and `LaneAccount::Routed` OpenRouter
/// fallbacks declared in `.github/foreman.yml`).
pub fn resolve_route_target(
    resolved_route: &ResolvedRoute,
    role_sel: &ResolvedRoleSelection<'_>,
    foreman_cfg: &ForemanConfig,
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
            let implementer = &foreman_cfg.implementer;
            let matched = implementer.named_fallback(&route_norm)
                .or_else(|| implementer.fallback_for_route(&route_norm))
                .ok_or_else(|| {
                    cfg_err(format!(
                        "routed lane {:?} requires a matching implementer.fallbacks[] entry in .github/foreman.yml",
                        resolved_route.route
                    ))
                })?;
            validate_fallback_entry(matched)?;
            Ok(LaneRouteTarget::RoutedFallback {
                fallback: matched.clone(),
            })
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
        LaneRouteTarget::RoutedFallback { fallback } => PairLauncherImplementer {
            provider: Some(fallback.provider.clone()),
            model: fallback.model.clone(),
            effort: fallback.effort.clone(),
            resolved_model: Some(fallback.model.clone()),
        },
    };

    PairLauncherFile {
        config,
        implementer: Some(implementer),
        visual_qa_disabled: daemon_cfg.visual_qa.is_disabled(),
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
    let (LaneRouteTarget::RoutedFallback { fallback }, Some(openrouter)) =
        (target, host.openrouter)
    else {
        return env;
    };
    let (key, url) = openrouter.base_url;
    env.insert(key.to_owned(), url.to_owned());
    env.extend(openrouter.fixed_env.iter().map(pairs));
    env.extend(
        openrouter
            .model_env_keys
            .iter()
            .map(|&key| (key.to_owned(), fallback.model.clone())),
    );
    if let Some(keys) = openrouter.token_env {
        for (key, tokens) in [
            (keys.context_window, fallback.context_window_tokens),
            (
                keys.auto_compact_window,
                fallback.auto_compact_window_tokens,
            ),
            (keys.max_output, fallback.max_output_tokens),
        ] {
            if let Some(tokens) = tokens {
                env.insert(key.to_owned(), tokens.to_string());
            }
        }
    }
    env
}

/// Keys `target` may take from its own lane account's model credential file, each with the
/// variable its harness reads.
pub(crate) fn model_credentials(target: &LaneRouteTarget) -> Vec<(&'static str, &'static str)> {
    let host = host_descriptor(target.harness());
    match target {
        LaneRouteTarget::Primary { .. } => host
            .credential_env
            .iter()
            .map(|&name| (name, name))
            .collect(),
        LaneRouteTarget::RoutedFallback { .. } => host
            .openrouter
            .into_iter()
            .map(|route| route.credential_env)
            .collect(),
    }
}

/// Applies route-owned environment and passwd-derived paths to a scrubbed lane environment.
/// Restricted lanes use `paths.lane_home` for `PATH` even when `sudo -H` supplies `HOME`.
pub fn build_native_lane_env(
    mut base_env: BTreeMap<String, String>,
    route_name: &str,
    target: &LaneRouteTarget,
    privilege: &PrivilegeStrategy,
    mut paths: NativeLaneEnvPaths<'_>,
) -> BTreeMap<String, String> {
    if !matches!(privilege, PrivilegeStrategy::CurrentUser)
        && let Some(home) = paths.lane_home
    {
        prepend_lane_bin(&mut base_env, home);
    }
    if matches!(privilege, PrivilegeStrategy::SudoOnce { .. }) {
        paths.lane_home = None;
    }
    build_implementer_env(base_env, route_name, build_route_env(target), paths)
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
            prompt
        }
    };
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

        validate_invocation_target(&target)?;
        let openrouter = match &target {
            LaneRouteTarget::Primary { .. } => None,
            LaneRouteTarget::RoutedFallback { .. } => host_descriptor(harness).openrouter.as_ref(),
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
        })
    }
}

fn validate_invocation_target(target: &LaneRouteTarget) -> ForemandResult<()> {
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
        LaneRouteTarget::RoutedFallback { fallback } => {
            validate_fallback_entry(fallback)?;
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
            let mut fallback = ImplementerFallback {
                name: "test-route".to_owned(),
                provider: "openrouter".to_owned(),
                harness,
                model: "acme/model".to_owned(),
                effort: None,
                min_credits_usd: None,
                context_window_tokens: None,
                auto_compact_window_tokens: None,
                max_output_tokens: None,
            };
            assert_eq!(
                validate_fallback_entry(&fallback).is_ok(),
                credential.is_some(),
                "{harness}"
            );
            fallback.context_window_tokens = Some(100_000);
            fallback.auto_compact_window_tokens = Some(80_000);
            fallback.max_output_tokens = Some(4_096);
            assert_eq!(
                validate_fallback_entry(&fallback).is_ok(),
                window_supported,
                "{harness}"
            );
            let target = LaneRouteTarget::RoutedFallback { fallback };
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
