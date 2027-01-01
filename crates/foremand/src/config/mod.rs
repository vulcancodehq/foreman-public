use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use foreman_contract::check::{CheckError, CheckPublicKey};
use foreman_host_config::providers::{PROVIDERS_FILE_PATH, ProviderRegistry, read_providers};
use foreman_host_config::roles::ROLES_FILE_PATH;
use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, TrustedFileError, TrustedFilePolicy, current_euid, normalize_lexical,
    read_trusted_bytes,
};
use foreman_protocol::observability::LANE_LOG_DIR;
use foreman_protocol::{
    BROKER_SOCKET, FOREMAND_SOCKET_FILENAME, HarnessKind, LaneAccount, RepoSlug,
};
use foreman_runtime::seatbelt::validate_cache_root_path;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize};

use crate::broker::{DEFAULT_LANE_CAP_TTL_SECS, MAX_CAPABILITY_TTL_SECS};
use crate::error::{ForemandError, ForemandResult};
use crate::harness::OPEN_WEIGHTS_ROUTE;

mod dirs;
mod identity;

#[cfg(test)]
mod tests;

pub use dirs::default_state_dir;
pub(crate) use dirs::map_ipc_dir_err;
pub use identity::{LaneIdentityPolicy, UidGidIdentity};

pub const DEFAULT_WEBHOOK_PORT: u16 = 7432;
pub const DEFAULT_WEBHOOK_PATH: &str = "/foreman/webhooks";
pub const DEFAULT_WEBHOOK_MAX_BODY_BYTES: usize = 1_048_576;
pub const DEFAULT_CATCHUP_SILENCE_SECS: u64 = 60;
pub const DEFAULT_SYNC_TICK_SECS: u64 = 15;
pub const DEFAULT_REVOCATION_RETRY_SECS: u64 = 5;
pub const DEFAULT_MAX_RPC_CONNECTIONS: usize = 64;
pub const DEFAULT_RPC_READ_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_RPC_WRITE_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_EVENT_BROADCAST_CAPACITY: usize = 1024;
pub const DEFAULT_STOP_GRACE_SECS: u64 = 10;
pub const DEFAULT_LANE_LOG_DRAIN_MS: u64 = 250;
pub const DEFAULT_PRIMARY_LANE_USER: &str = "foreman-lane";
pub const DEFAULT_ROUTED_LANE_USER: &str = "foreman-routed";
const MIN_LANE_CAP_TTL_SECS: i64 = 60;
pub const DEFAULT_MAX_LANES: u32 = 30;
pub const DEFAULT_MAX_ACTIVE_CODING: u32 = 14;
pub const DEFAULT_MAX_BUILDS: u32 = 3;
pub const DEFAULT_MAX_BUILDS_PER_LANE: u32 = 1;
pub const DEFAULT_BUILD_LEASE_TTL_SECS: u64 = 120;
pub const MIN_BUILD_LEASE_TTL_SECS: u64 = 10;
pub const MAX_BUILD_LEASE_TTL_SECS: u64 = 600;
pub const DEFAULT_PRESSURE_POLL_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteEntry {
    pub route: String,
    pub account: LaneAccount,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GovernorConfig {
    pub max_lanes: u32,
    pub max_active_coding: u32,
    pub max_builds: u32,
    pub max_builds_per_lane: u32,
    pub build_lease_ttl_secs: u64,
    pub pressure_poll_interval_secs: u64,
    pub cpu_load_warn_per_core: f64,
    pub cpu_load_critical_per_core: f64,
    pub cpu_load_recovery_ratio: f64,
    pub cpu_load_confirm_polls: u32,
    pub route_failover_order: Vec<RouteEntry>,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            max_lanes: DEFAULT_MAX_LANES,
            max_active_coding: DEFAULT_MAX_ACTIVE_CODING,
            max_builds: DEFAULT_MAX_BUILDS,
            max_builds_per_lane: DEFAULT_MAX_BUILDS_PER_LANE,
            build_lease_ttl_secs: DEFAULT_BUILD_LEASE_TTL_SECS,
            pressure_poll_interval_secs: DEFAULT_PRESSURE_POLL_INTERVAL_SECS,
            cpu_load_warn_per_core: 2.5,
            cpu_load_critical_per_core: 3.5,
            cpu_load_recovery_ratio: 0.8,
            cpu_load_confirm_polls: 3,
            route_failover_order: vec![
                RouteEntry {
                    route: "claude".to_owned(),
                    account: LaneAccount::Primary,
                },
                RouteEntry {
                    route: "codex".to_owned(),
                    account: LaneAccount::Primary,
                },
                RouteEntry {
                    route: "agy".to_owned(),
                    account: LaneAccount::Primary,
                },
                RouteEntry {
                    route: OPEN_WEIGHTS_ROUTE.to_owned(),
                    account: LaneAccount::Routed,
                },
            ],
        }
    }
}

impl GovernorConfig {
    /// Clamps a requested or configured build lease TTL into `MIN..=MAX` bounds (`10..=600s`).
    pub fn effective_lease_ttl_secs(&self, requested: Option<u64>) -> u64 {
        requested
            .unwrap_or(self.build_lease_ttl_secs)
            .clamp(MIN_BUILD_LEASE_TTL_SECS, MAX_BUILD_LEASE_TTL_SECS)
    }

    pub fn validate(&self) -> ForemandResult<()> {
        if self.max_lanes == 0
            || self.max_active_coding == 0
            || self.max_builds == 0
            || self.max_builds_per_lane == 0
        {
            return Err(cfg_err(
                "governor.max_lanes, max_active_coding, max_builds, and max_builds_per_lane must be > 0",
            ));
        }
        if self.max_active_coding > self.max_lanes {
            return Err(cfg_err(format!(
                "governor.max_active_coding ({}) must be <= governor.max_lanes ({})",
                self.max_active_coding, self.max_lanes
            )));
        }
        if self.build_lease_ttl_secs < MIN_BUILD_LEASE_TTL_SECS
            || self.build_lease_ttl_secs > MAX_BUILD_LEASE_TTL_SECS
        {
            return Err(cfg_err(format!(
                "governor.build_lease_ttl_secs must be in {MIN_BUILD_LEASE_TTL_SECS}..={MAX_BUILD_LEASE_TTL_SECS}"
            )));
        }
        if self.pressure_poll_interval_secs == 0 {
            return Err(cfg_err(
                "governor.pressure_poll_interval_secs must be greater than zero",
            ));
        }
        if !(0.0 < self.cpu_load_warn_per_core
            && self.cpu_load_warn_per_core < self.cpu_load_critical_per_core
            && self.cpu_load_critical_per_core.is_finite())
        {
            return Err(cfg_err(
                "governor CPU load thresholds must be finite and satisfy 0 < cpu_load_warn_per_core < cpu_load_critical_per_core",
            ));
        }
        if !(0.0 < self.cpu_load_recovery_ratio && self.cpu_load_recovery_ratio < 1.0) {
            return Err(cfg_err(
                "governor.cpu_load_recovery_ratio must be strictly between zero and one",
            ));
        }
        if !(2..=60).contains(&self.cpu_load_confirm_polls) {
            return Err(cfg_err("governor.cpu_load_confirm_polls must be in 2..=60"));
        }
        for entry in &self.route_failover_order {
            if entry.route.trim().is_empty() {
                return Err(cfg_err(
                    "governor.route_failover_order entries must have non-empty route names",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceProvisioningMode {
    #[default]
    GitCow,
    #[cfg_attr(not(any(test, feature = "test-support")), serde(skip_deserializing))]
    EmptyDirForTests,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeHandlingMode {
    #[default]
    QueueForResume,
    AutoSpawn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeThreadPolicy {
    /// Continues the recorded conversation whenever the route is compatible.
    #[default]
    ReuseCompatible,
    /// Starts a new conversation when a conflict, failed check or requested change wakes a lane
    /// that has a pull request and no uncommitted work.
    FreshOnCleanCheckpoint,
}

/// Opt-in protective label scope for PR-only armed-PR notices. Empty (default) protects every
/// armed open pull request in each repository.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(untagged)]
pub enum PrOnlyProtectLabels {
    Global(Vec<String>),
    PerRepo(BTreeMap<String, Vec<String>>),
    #[default]
    None,
}

impl PrOnlyProtectLabels {
    pub fn labels_for(&self, repo: &str) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Global(labels) => dedup_labels(labels.iter().map(String::as_str)),
            Self::PerRepo(map) => repo_labels_for(map, repo),
        }
    }
}

/// Whether this host schedules and publishes configured `pr_check` Check Runs, read from the
/// boolean `disable_pr_check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(from = "bool")]
pub enum PrCheckMode {
    #[default]
    Enabled,
    Disabled,
}

impl From<bool> for PrCheckMode {
    fn from(disabled: bool) -> Self {
        if disabled {
            Self::Disabled
        } else {
            Self::Enabled
        }
    }
}

impl PrCheckMode {
    pub const fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }
}

/// Scope of pull-request Visual QA reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualQaScope {
    /// Reconcile Visual QA for every open pull request in tracked repositories.
    #[default]
    Repo,
    /// Reconcile Visual QA only for pull requests positively owned by a local lane.
    /// Refused if any tracked repository requires a Visual QA check to merge.
    OwnedLanes,
}

/// Whether this host runs `foreman-qad`, read from the boolean `disable_visual_qa`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(from = "bool")]
pub enum VisualQaMode {
    #[default]
    Enabled,
    Disabled,
}

impl From<bool> for VisualQaMode {
    fn from(disabled: bool) -> Self {
        if disabled {
            Self::Disabled
        } else {
            Self::Enabled
        }
    }
}

impl VisualQaMode {
    pub const fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    pub bind_addr: SocketAddr,
    pub path: String,
    pub secret: Option<SecretString>,
    pub max_body_bytes: usize,
    pub catchup_silence_secs: u64,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_WEBHOOK_PORT),
            path: DEFAULT_WEBHOOK_PATH.to_owned(),
            secret: None,
            max_body_bytes: DEFAULT_WEBHOOK_MAX_BODY_BYTES,
            catchup_silence_secs: DEFAULT_CATCHUP_SILENCE_SECS,
        }
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("bind_addr", &self.bind_addr)
            .field("path", &self.path)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("max_body_bytes", &self.max_body_bytes)
            .field("catchup_silence_secs", &self.catchup_silence_secs)
            .finish()
    }
}

impl WebhookConfig {
    pub fn validate(&self) -> ForemandResult<()> {
        if !self.bind_addr.ip().is_loopback() {
            return Err(ForemandError::NonLoopbackWebhookBind {
                addr: self.bind_addr,
            });
        }
        if self.path.is_empty() || !self.path.starts_with('/') {
            return Err(cfg_err("webhook.path must start with '/'"));
        }
        if self
            .secret
            .as_ref()
            .is_some_and(|s| s.expose_secret().trim().is_empty())
        {
            return Err(cfg_err(
                "webhook.secret must not be empty or whitespace-only",
            ));
        }
        if self.max_body_bytes == 0 || self.catchup_silence_secs == 0 {
            return Err(cfg_err("webhook limits must be greater than zero"));
        }
        Ok(())
    }
}

fn de_duration_secs<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    Ok(Duration::from_secs(u64::deserialize(d)?))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    /// Optional dedicated capability-authenticated lane socket (e.g. `/var/run/foreman/foremand-lane.sock`).
    pub lane_socket_path: Option<PathBuf>,
    /// Additional numeric UIDs permitted to connect to `lane_socket_path` (in addition to `<founder>`
    /// and any OS users resolved from `lane_identity`).
    pub lane_uids: Vec<u32>,
    #[serde(default = "default_lane_capability_ttl_secs")]
    pub lane_capability_ttl_secs: i64,
    /// Optional expected broker peer UID verified on every connection to `broker_socket_path`.
    pub expected_broker_uid: Option<u32>,
    pub db_path: PathBuf,
    pub workspace_provision_helper: Option<PathBuf>,
    pub mirrors_root: PathBuf,
    pub bases_root: PathBuf,
    pub workspaces_root: PathBuf,
    pub trash_root: PathBuf,
    pub caches_root: Option<PathBuf>,
    pub webhook: WebhookConfig,
    pub lane_identity: LaneIdentityPolicy,
    pub workspace_provisioning: WorkspaceProvisioningMode,
    pub wake_handling: WakeHandlingMode,
    #[serde(default)]
    pub resume_thread_policy: ResumeThreadPolicy,
    #[serde(rename = "sync_tick_secs", deserialize_with = "de_duration_secs")]
    pub sync_tick_interval: Duration,
    #[serde(
        rename = "revocation_retry_secs",
        deserialize_with = "de_duration_secs"
    )]
    pub revocation_retry_interval: Duration,
    pub max_rpc_connections: usize,
    #[serde(
        rename = "rpc_read_timeout_secs",
        deserialize_with = "de_duration_secs"
    )]
    pub rpc_read_timeout: Duration,
    #[serde(
        rename = "rpc_write_timeout_secs",
        deserialize_with = "de_duration_secs"
    )]
    pub rpc_write_timeout: Duration,
    pub event_broadcast_capacity: usize,
    #[serde(
        rename = "default_stop_grace_secs",
        deserialize_with = "de_duration_secs"
    )]
    pub default_stop_grace: Duration,
    pub broker_socket_path: PathBuf,
    /// Optional explicit executable override replacing the native Rust implementer harness
    /// launcher (`claude` / `codex` / `agy`). When `None` (default), `foremand` resolves Pair
    /// config and spawns the configured AI harness directly.
    #[serde(default)]
    pub default_lane_program: Option<PathBuf>,
    #[serde(default)]
    pub default_lane_args: Vec<String>,
    pub default_lane_env: BTreeMap<String, String>,
    /// System-wide read-only Pair role config path (default `/etc/pair/config.json`).
    #[serde(default = "default_pair_system_config_path")]
    pub pair_system_config_path: PathBuf,
    /// Optional explicit user Pair config path overriding `$XDG_CONFIG_HOME/pair/config.json`
    /// / `$HOME/.config/pair/config.json`.
    #[serde(default)]
    pub pair_user_config_path: Option<PathBuf>,
    #[serde(skip)]
    pub roles_file_path: PathBuf,
    #[serde(skip)]
    pub providers_file_path: PathBuf,
    /// Private directory of the scrubbed per-attempt output logs. `foreman logs` reads the same
    /// fixed path, so it is not configurable.
    #[serde(skip)]
    pub lane_logs_dir: PathBuf,
    /// Time that the log of an ended lane process gets to finish.
    #[serde(skip)]
    pub lane_log_drain: Duration,
    /// Optional per-harness executable path overrides (e.g. `agy: /usr/local/bin/agy`).
    #[serde(default)]
    pub harness_commands: BTreeMap<HarnessKind, PathBuf>,
    /// When `true`, graceful daemon shutdown terminates live lanes and marks them `Exited`
    /// before revoking their capabilities. When `false` (default), live lanes remain detached
    /// with active capabilities intact so a restarted `foremand` reattaches seamlessly.
    pub stop_running_lanes_on_shutdown: bool,
    /// When `true` on macOS, wraps each spawned lane in a per-lane Seatbelt (`sandbox-exec`)
    /// write-fence limiting filesystem writes to the lane's workspace and private `tmpdir`.
    #[serde(default)]
    pub seatbelt_write_fence: bool,
    /// PR-only mode: never merges a pull request or arms auto-merge, and starts lanes only while
    /// `foreman-relayd` confirms that it runs with `--pr-only`.
    #[serde(default)]
    pub disable_auto_merge: bool,
    /// Runs without `foreman-qad`: schedules, polls and publishes no Visual QA.
    #[serde(default, rename = "disable_visual_qa")]
    pub visual_qa: VisualQaMode,
    /// Scope of pull-request Visual QA reconciliation (`repo` or `owned_lanes`).
    #[serde(default)]
    pub visual_qa_scope: VisualQaScope,
    /// Disables configured PR diagnostic checks (`pr_check`): schedules, retries, and publishes no
    /// Check Runs for `pr_check`.
    #[serde(default, rename = "disable_pr_check")]
    pub pr_check: PrCheckMode,
    /// Per-repository labels excluded by default from planning, refinement, launch, and automatic
    /// reconciliation/resume pickups unless explicitly overridden by a goal selector.
    #[serde(default)]
    pub default_exclude_labels: BTreeMap<String, Vec<String>>,
    /// Opt-in protective labels for PR-only armed-PR alerts (either a flat list or a per-repo map).
    /// Empty (default) protects every armed open PR in the repository.
    #[serde(default)]
    pub pr_only_protect_labels: PrOnlyProtectLabels,
    /// The founder's public key for scheduled observation checks (`ed25519:<base64url>`), printed
    /// by `foreman check keygen`. Without it, every `check.*` operation is refused.
    #[serde(default)]
    pub check_founder_public_key: Option<String>,
    /// Global resource governor, build semaphore, and cross-repo quota router settings.
    pub governor: GovernorConfig,
}

fn host_file_owner_uid(path: &Path) -> u32 {
    let path = normalize_lexical(path);
    if path.starts_with("/etc/foreman") || path.starts_with("/private/etc/foreman") {
        0
    } else {
        current_euid()
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self::from_root(&default_state_dir(), DEFAULT_WEBHOOK_PORT)
    }
}

impl DaemonConfig {
    pub fn in_dir(root: &Path) -> Self {
        let mut cfg = Self::from_root(root, 0);
        cfg.pair_system_config_path = root.join("etc/pair/config.json");
        cfg.pair_user_config_path = Some(root.join("config/pair/config.json"));
        cfg.roles_file_path = root.join("etc/foreman/roles.json");
        cfg.providers_file_path = root.join("etc/foreman/providers.json");
        cfg.lane_logs_dir = root.join(LANE_LOG_DIR);
        cfg
    }

    pub(crate) fn roles_file_owner_uid(&self) -> u32 {
        host_file_owner_uid(&self.roles_file_path)
    }

    pub(crate) fn read_providers(&self) -> ForemandResult<ProviderRegistry> {
        let path = &self.providers_file_path;
        read_providers(path, host_file_owner_uid(path)).map_err(|err| cfg_err(err.to_string()))
    }

    fn from_root(root: &Path, webhook_port: u16) -> Self {
        let control = root.join("control");
        let git = root.join("git");
        let mut default_lane_env = BTreeMap::new();
        default_lane_env.insert("PATH".to_owned(), DEFAULT_LAUNCHD_PATH.to_owned());
        Self {
            socket_path: control.join(FOREMAND_SOCKET_FILENAME),
            lane_socket_path: None,
            lane_uids: Vec::new(),
            lane_capability_ttl_secs: default_lane_capability_ttl_secs(),
            expected_broker_uid: None,
            db_path: control.join("state.db"),
            workspace_provision_helper: None,
            mirrors_root: git.clone(),
            bases_root: git,
            workspaces_root: root.join("workspaces"),
            trash_root: root.join("trash"),
            caches_root: None,
            webhook: WebhookConfig {
                bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), webhook_port),
                ..Default::default()
            },
            lane_identity: LaneIdentityPolicy::default(),
            workspace_provisioning: WorkspaceProvisioningMode::default(),
            wake_handling: WakeHandlingMode::default(),
            resume_thread_policy: ResumeThreadPolicy::default(),
            sync_tick_interval: Duration::from_secs(DEFAULT_SYNC_TICK_SECS),
            revocation_retry_interval: Duration::from_secs(DEFAULT_REVOCATION_RETRY_SECS),
            max_rpc_connections: DEFAULT_MAX_RPC_CONNECTIONS,
            rpc_read_timeout: Duration::from_secs(DEFAULT_RPC_READ_TIMEOUT_SECS),
            rpc_write_timeout: Duration::from_secs(DEFAULT_RPC_WRITE_TIMEOUT_SECS),
            event_broadcast_capacity: DEFAULT_EVENT_BROADCAST_CAPACITY,
            default_stop_grace: Duration::from_secs(DEFAULT_STOP_GRACE_SECS),
            broker_socket_path: PathBuf::from(BROKER_SOCKET),
            default_lane_program: None,
            default_lane_args: Vec::new(),
            default_lane_env,
            pair_system_config_path: default_pair_system_config_path(),
            pair_user_config_path: None,
            roles_file_path: PathBuf::from(ROLES_FILE_PATH),
            providers_file_path: PathBuf::from(PROVIDERS_FILE_PATH),
            lane_logs_dir: std::env::home_dir()
                .unwrap_or_else(|| root.to_owned())
                .join(LANE_LOG_DIR),
            lane_log_drain: Duration::from_millis(DEFAULT_LANE_LOG_DRAIN_MS),
            harness_commands: BTreeMap::new(),
            stop_running_lanes_on_shutdown: false,
            seatbelt_write_fence: false,
            disable_auto_merge: false,
            visual_qa: VisualQaMode::default(),
            visual_qa_scope: VisualQaScope::default(),
            pr_check: PrCheckMode::default(),
            default_exclude_labels: BTreeMap::new(),
            pr_only_protect_labels: PrOnlyProtectLabels::None,
            check_founder_public_key: None,
            governor: GovernorConfig::default(),
        }
    }

    pub fn from_yaml_str(yaml: &str) -> ForemandResult<Self> {
        let cfg: Self = serde_yaml_ng::from_str(yaml)?;
        #[cfg(not(any(test, feature = "test-support")))]
        cfg.validate_production_policy()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Rejects test-only lane identity and workspace provisioning bypasses in production configs.
    pub fn validate_production_policy(&self) -> ForemandResult<()> {
        if matches!(
            self.lane_identity,
            LaneIdentityPolicy::UnsafeCurrentUserForTests
        ) {
            return Err(cfg_err(
                "lane_identity.mode `unsafe_current_user_for_tests` is forbidden in production configuration",
            ));
        }
        if matches!(
            self.workspace_provisioning,
            WorkspaceProvisioningMode::EmptyDirForTests
        ) {
            return Err(cfg_err(
                "workspace_provisioning `empty_dir_for_tests` is forbidden in production configuration",
            ));
        }
        Ok(())
    }

    pub fn from_file(path: &Path) -> ForemandResult<Self> {
        let policy = TrustedFilePolicy::system(current_euid())
            .allow_root_owner(true)
            .require_parent_owner(false)
            .max_bytes(1024 * 1024);
        let raw = read_trusted_bytes(path, &policy)
            .map_err(|err| match err {
                TrustedFileError::Io { path, source } => ForemandError::IoPath { path, source },
                other => cfg_err(other.to_string()),
            })?
            .ok_or_else(|| cfg_err(format!("missing config file {}", path.display())))?;
        let yaml = String::from_utf8(raw)
            .map_err(|_| cfg_err(format!("config file {} is not valid UTF-8", path.display())))?;
        Self::from_yaml_str(&yaml)
    }

    pub fn validate(&self) -> ForemandResult<()> {
        self.validate_directories()?;
        if let Some(root) = self.caches_root.as_deref() {
            self.validate_caches_root(root)?;
        }
        if self.max_rpc_connections == 0
            || self.event_broadcast_capacity == 0
            || self.rpc_read_timeout.is_zero()
            || self.rpc_write_timeout.is_zero()
            || self.sync_tick_interval.is_zero()
            || self.revocation_retry_interval.is_zero()
        {
            return Err(cfg_err(
                "RPC limits, broadcast capacity, and intervals must be non-zero",
            ));
        }
        if !(MIN_LANE_CAP_TTL_SECS..=MAX_CAPABILITY_TTL_SECS)
            .contains(&self.lane_capability_ttl_secs)
        {
            return Err(cfg_err(format!(
                "lane_capability_ttl_secs must be in {MIN_LANE_CAP_TTL_SECS}..={MAX_CAPABILITY_TTL_SECS}"
            )));
        }
        self.validate_lane_commands()?;
        self.validate_repo_label_map("default_exclude_labels", &self.default_exclude_labels)?;
        self.validate_pr_only_protect_labels()?;
        if let Some(key) = &self.check_founder_public_key {
            key.parse::<CheckPublicKey>().map_err(|error: CheckError| {
                cfg_err(format!("check_founder_public_key: {error}"))
            })?;
        }
        #[cfg(not(target_os = "macos"))]
        if self.seatbelt_write_fence {
            return Err(cfg_err("seatbelt_write_fence is only supported on macOS"));
        }
        self.lane_identity.validate()?;
        self.governor.validate()?;
        self.webhook.validate()
    }

    fn validate_caches_root(&self, root: &Path) -> ForemandResult<()> {
        validate_cache_root_path(root).map_err(|err| cfg_err(err.to_string()))?;
        for path in [
            &self.workspaces_root,
            &self.trash_root,
            &self.mirrors_root,
            &self.bases_root,
            &self.socket_path,
            &self.db_path,
        ]
        .into_iter()
        .chain(self.lane_socket_path.as_ref())
        {
            let path = normalize_lexical(path);
            if root.starts_with(&path) || path.starts_with(root) {
                return Err(cfg_err(format!(
                    "caches_root must be disjoint from {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn default_exclude_labels_for(&self, repo: &str) -> Vec<String> {
        repo_labels_for(&self.default_exclude_labels, repo)
    }

    pub fn pr_only_protect_labels_for(&self, repo: &str) -> Vec<String> {
        self.pr_only_protect_labels.labels_for(repo)
    }

    fn validate_pr_only_protect_labels(&self) -> ForemandResult<()> {
        match &self.pr_only_protect_labels {
            PrOnlyProtectLabels::None => Ok(()),
            PrOnlyProtectLabels::Global(labels) => {
                validate_label_list("pr_only_protect_labels entries", labels)
            }
            PrOnlyProtectLabels::PerRepo(map) => {
                self.validate_repo_label_map("pr_only_protect_labels", map)
            }
        }
    }

    fn validate_repo_label_map(
        &self,
        field: &str,
        map: &BTreeMap<String, Vec<String>>,
    ) -> ForemandResult<()> {
        let mut seen = BTreeSet::new();
        for (repo, labels) in map {
            let slug = RepoSlug::parse(repo).map_err(|err| {
                cfg_err(format!("{field} key {repo:?} is not a valid repo: {err}"))
            })?;
            let canonical = slug.canonical_key();
            if !seen.insert(canonical.clone()) {
                return Err(cfg_err(format!(
                    "{field} contains duplicate repository {canonical}"
                )));
            }
            validate_label_list(&format!("{field}.{repo} labels"), labels)?;
        }
        Ok(())
    }

    fn validate_lane_commands(&self) -> ForemandResult<()> {
        if let Some(ref h) = self.workspace_provision_helper {
            validate_clean_abs_path("workspace_provision_helper", h)?;
        }
        if let Some(ref prog) = self.default_lane_program
            && (prog.as_os_str().is_empty() || prog.as_os_str().as_bytes().contains(&0))
        {
            return Err(cfg_err(
                "default_lane_program must be non-empty and free of NUL bytes",
            ));
        }
        validate_clean_abs_path("pair_system_config_path", &self.pair_system_config_path)?;
        validate_clean_abs_path("roles_file_path", &self.roles_file_path)?;
        validate_clean_abs_path("providers_file_path", &self.providers_file_path)?;
        if let Some(ref user_cfg) = self.pair_user_config_path {
            validate_clean_abs_path("pair_user_config_path", user_cfg)?;
        }
        for (harness, cmd_path) in &self.harness_commands {
            validate_clean_abs_path(&format!("harness_commands.{harness}"), cmd_path)?;
        }
        Ok(())
    }
}

fn default_lane_capability_ttl_secs() -> i64 {
    DEFAULT_LANE_CAP_TTL_SECS
}

fn default_pair_system_config_path() -> PathBuf {
    PathBuf::from("/etc/pair/config.json")
}

fn validate_clean_abs_path(label: &str, path: &Path) -> ForemandResult<()> {
    let raw_bytes = path.as_os_str().as_bytes();
    let has_dot_seg = raw_bytes
        .split(|&b| b == b'/')
        .any(|seg| seg == b"." || seg == b"..");
    let bad_comp = path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    if !path.is_absolute() || has_dot_seg || bad_comp || raw_bytes.contains(&0) {
        return Err(cfg_err(format!(
            "{label} must be a clean absolute path without '.', '..' or NUL"
        )));
    }
    Ok(())
}

fn cfg_err(reason: impl Into<String>) -> ForemandError {
    ForemandError::InvalidConfig {
        reason: reason.into(),
    }
}

fn validate_label_list(subject: &str, labels: &[String]) -> ForemandResult<()> {
    if labels
        .iter()
        .any(|label| label.trim().is_empty() || label.len() > 256)
    {
        return Err(cfg_err(format!(
            "{subject} must be non-empty strings of at most 256 bytes"
        )));
    }
    Ok(())
}

fn dedup_labels<'a>(configured: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut labels = Vec::new();
    for label in configured {
        let trimmed = label.trim();
        if !trimmed.is_empty()
            && !labels
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            labels.push(trimmed.to_owned());
        }
    }
    labels
}

pub(crate) fn repo_labels_for(map: &BTreeMap<String, Vec<String>>, repo: &str) -> Vec<String> {
    let canonical = |name: &str| {
        RepoSlug::parse(name)
            .map(|slug| slug.canonical_key())
            .unwrap_or_else(|_| name.to_ascii_lowercase())
    };
    let target = canonical(repo);
    dedup_labels(
        map.iter()
            .filter(|(key, _)| canonical(key) == target)
            .flat_map(|(_, configured)| configured.iter().map(String::as_str)),
    )
}
