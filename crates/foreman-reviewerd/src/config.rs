//! Strict isolated configuration loading for `foreman-reviewerd`.
//!
//! Loads the trusted system configuration and a private user layer that excludes host authority
//! fields. Resolves the primary reviewer from the trusted roles file at job admission.

use std::collections::HashSet;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use foreman_host_config::models::{reviewer_attribution, validate_harness_model_effort};
use foreman_host_config::pair_config::{LeftoverRoleKey, read_config_with_leftover_keys};
pub use foreman_host_config::roles::ReviewerEffort;
use foreman_host_config::roles::{ROLES_FILE_PATH, Role, RolesError, read_roles};
use foreman_ipc::peer::{SidecarPeerUidError, resolve_configured_sidecar_expected_peer_uid};
use foreman_ipc::{
    HttpUrlError, TrustedFileError, TrustedFilePolicy, build_uid_role_map, current_euid,
    map_trusted_file_error, parse_http_url, validate_model_id,
};
use foreman_protocol::{BROKER_SOCKET, HarnessKind, PeerRole, REVIEWER_SOCKET, SocketEndpoint};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use url::Url;

use crate::history::ABSOLUTE_BLOAT_LINES;
use crate::peer::{PeerMapError, UidRoleMap};
use crate::store::PRIMARY_REVIEWER;

pub const SYSTEM_CONFIG_PATH: &str = "/etc/pair/reviewerd.json";
pub const USER_CONFIG_REL: &str = ".config/pair/config.json";
pub const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";
pub const DEFAULT_GITHUB_GIT_BASE_URL: &str = "https://github.com";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewerProfile {
    pub reviewer_id: String,
    pub backend: HarnessKind,
    pub model: String,
    pub effort: ReviewerEffort,
}

impl ReviewerProfile {
    pub(crate) fn attribution(&self) -> String {
        reviewer_attribution(&self.model, self.effort.as_str())
    }
}

/// How a review that selects a mode runs: one reviewer, two concern reviewers and a verifier, or
/// whichever the PR's labels and size call for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    #[default]
    Single,
    Split,
    Auto,
}

fn null_as_zero<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Option::deserialize(deserializer).map(|lines| Some(lines.unwrap_or_default()))
}

/// Full system configuration layer loaded ONLY from root-owned `/etc/pair/reviewerd.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairConfigLayer {
    #[serde(default)]
    pub backend: Option<HarnessKind>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<ReviewerEffort>,
    #[serde(default)]
    pub panel: Vec<ReviewerProfile>,
    /// Replaces `panel` for a pull request that changes workflow files. Empty: `panel` applies.
    #[serde(default)]
    pub workflow_panel: Vec<ReviewerProfile>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub max_exchanges: Option<u32>,
    /// Caps the reviews and discussions of one pull request, over every loop and reviewer.
    #[serde(default)]
    pub pr_job_allowance: Option<u32>,
    /// Caps the reviews and discussions of each reviewer on one pull request, over every loop.
    #[serde(default)]
    pub pr_track_job_allowance: Option<u32>,
    /// Hands a loop back once blocking findings recur on this many consecutive heads. At least 2;
    /// unset, recurrence only warns.
    #[serde(default)]
    pub oscillation_hand_back_heads: Option<u32>,
    /// Hands a loop back once the PR grew by this many changed lines since the loop's first
    /// whole-PR review. Unset: 600. `0` or `null` turns it off.
    #[serde(default, deserialize_with = "null_as_zero")]
    pub bloat_hand_back_lines: Option<u64>,
    #[serde(default)]
    pub max_concurrent_per_repo: Option<usize>,
    #[serde(default)]
    pub max_concurrent_total: Option<usize>,
    #[serde(default)]
    pub max_concurrent_sessions: Option<usize>,
    #[serde(default)]
    pub socket_path: Option<PathBuf>,
    #[serde(default)]
    pub broker_socket_path: Option<PathBuf>,
    #[serde(default)]
    pub broker_uid: Option<u32>,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub git_base_url: Option<String>,
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub lane_user: Option<String>,
    #[serde(default)]
    pub routed_user: Option<String>,
    #[serde(default)]
    pub founder_user: Option<String>,
    #[serde(default)]
    pub performance_app_id: Option<u64>,
    #[serde(default)]
    pub backend_timeout_secs: Option<u64>,
    #[serde(default)]
    pub backend_command: Option<PathBuf>,
    #[serde(default)]
    pub review_mode: Option<ReviewMode>,
    #[serde(default)]
    pub split_min_lines: Option<NonZeroU64>,
    /// Lets an `auto` review split because of the paths it changes. Unset: true.
    #[serde(default)]
    pub auto_split_risk_floors: Option<bool>,
}

/// Restricted user configuration layer loaded from `~/.config/pair/config.json`.
///
/// Explicitly excludes ALL security-sensitive / host-authority fields (`socket_path`,
/// `broker_socket_path`, `broker_uid`, `api_base_url`, `git_base_url`, `state_dir`,
/// `lane_user`, `routed_user`, `founder_user`, `performance_app_id`, `backend_command`)
/// so a compromised reviewer account can NEVER inject executable paths, endpoints, or peers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPairConfigLayer {
    #[serde(default)]
    pub backend: Option<HarnessKind>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<ReviewerEffort>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub max_exchanges: Option<u32>,
    #[serde(default)]
    pub max_concurrent_per_repo: Option<usize>,
    #[serde(default)]
    pub max_concurrent_total: Option<usize>,
    #[serde(default)]
    pub max_concurrent_sessions: Option<usize>,
    #[serde(default)]
    pub backend_timeout_secs: Option<u64>,
}

#[derive(Debug, Error)]
pub enum ReviewerConfigError {
    #[error("failed to read reviewer config {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("config path {path} failed security validation: {reason}")]
    UnsafePath { path: PathBuf, reason: &'static str },
    #[error("invalid JSON in reviewer config {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid peer UID mapping: {0}")]
    PeerMap(#[from] PeerMapError),
    #[error("invalid URL {url:?}: {source}")]
    InvalidUrl {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("invalid reviewer configuration: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct ReviewerConfig {
    pub secondary_panel: Vec<ReviewerProfile>,
    pub workflow_panel: Vec<ReviewerProfile>,
    pub command_backend: HarnessKind,
    pub leftover_role_keys: Vec<LeftoverRoleKey>,
    pub roles_path: PathBuf,
    pub roles_owner_uid: u32,
    pub max_rounds: u32,
    pub max_exchanges: u32,
    pub pr_job_allowance: Option<u32>,
    pub pr_track_job_allowance: Option<u32>,
    pub oscillation_hand_back_heads: Option<u32>,
    pub bloat_hand_back_lines: Option<u64>,
    pub max_concurrent_per_repo: usize,
    pub max_concurrent_total: usize,
    pub max_concurrent_sessions: usize,
    pub socket_path: PathBuf,
    pub broker_socket_path: PathBuf,
    pub expected_broker_uid: Option<u32>,
    pub api_base_url: Url,
    pub git_base_url: Url,
    pub state_dir: PathBuf,
    pub reviewer_home: PathBuf,
    pub uid_map: UidRoleMap,
    pub performance_app_id: Option<u64>,
    pub backend_timeout_secs: u64,
    pub backend_command: Option<PathBuf>,
    pub review_mode: ReviewMode,
    /// The changed lines from which an `auto` review splits.
    pub split_min_lines: Option<NonZeroU64>,
    pub auto_split_risk_floors: bool,
}

#[derive(Debug)]
pub(crate) struct RolesFileIssue {
    pub state: &'static str,
    pub message: String,
}

impl From<RolesError> for RolesFileIssue {
    fn from(error: RolesError) -> Self {
        Self {
            state: error.file_state(),
            message: error.to_string(),
        }
    }
}

impl ReviewerConfig {
    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("reviewerd.db")
    }

    pub fn user_config_path(home: &Path) -> PathBuf {
        home.join(USER_CONFIG_REL)
    }

    pub fn load_production(
        system_path_override: Option<&Path>,
        reviewer_home: &Path,
    ) -> Result<Self, ReviewerConfigError> {
        let system_path = system_path_override.unwrap_or_else(|| Path::new(SYSTEM_CONFIG_PATH));
        let user_path = Self::user_config_path(reviewer_home);
        let euid = current_euid();
        Self::load_from_paths(
            (system_path, 0),
            Some((&user_path, euid)),
            reviewer_home,
            (Path::new(ROLES_FILE_PATH), 0),
        )
    }

    pub fn load_from_paths(
        (system_path, expected_system_uid): (&Path, u32),
        user_config: Option<(&Path, u32)>,
        reviewer_home: &Path,
        (roles_path, roles_owner_uid): (&Path, u32),
    ) -> Result<Self, ReviewerConfigError> {
        let (system_layer, mut leftovers) = read_config_with_leftover_keys(
            system_path,
            &TrustedFilePolicy::system(expected_system_uid),
            &["model", "effort"],
        )
        .map_err(map_trusted_err)?
        .ok_or_else(|| ReviewerConfigError::Invalid("system config is missing".to_owned()))?;
        let user_layer = match user_config {
            Some((path, expected_user_uid)) => read_config_with_leftover_keys(
                path,
                &TrustedFilePolicy::private_user(expected_user_uid).optional(true),
                &["backend", "model", "effort"],
            )
            .map_err(map_trusted_err)?
            .map(|(layer, keys)| {
                leftovers.extend(keys);
                layer
            }),
            None => None,
        };
        let mut config = Self::from_layers(system_layer, user_layer, reviewer_home)?;
        config.roles_path = roles_path.to_path_buf();
        config.roles_owner_uid = roles_owner_uid;
        config.leftover_role_keys = leftovers;
        Ok(config)
    }

    /// The default roles path is in `reviewer_home`. The roles reader checks the
    /// ownership and permissions of its directory chain even when the file is absent.
    pub fn from_layers(
        sys: PairConfigLayer,
        user: Option<UserPairConfigLayer>,
        reviewer_home: &Path,
    ) -> Result<Self, ReviewerConfigError> {
        Self::resolve_layers(sys, user, reviewer_home)?.validate()
    }

    fn resolve_layers(
        sys: PairConfigLayer,
        user: Option<UserPairConfigLayer>,
        reviewer_home: &Path,
    ) -> Result<Self, ReviewerConfigError> {
        let usr = user.unwrap_or_default();
        let api_raw = sys
            .api_base_url
            .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE_URL.to_owned());
        let git_raw = sys
            .git_base_url
            .unwrap_or_else(|| DEFAULT_GITHUB_GIT_BASE_URL.to_owned());

        let uid_map = build_uid_role_map([
            (sys.lane_user.as_deref(), PeerRole::LanePrimary),
            (sys.routed_user.as_deref(), PeerRole::LaneRouted),
            (sys.founder_user.as_deref(), PeerRole::Founder),
        ])?;

        let max_concurrent_total = usr
            .max_concurrent_total
            .or(sys.max_concurrent_total)
            .unwrap_or(8);
        Ok(Self {
            secondary_panel: sys.panel,
            workflow_panel: sys.workflow_panel,
            command_backend: sys.backend.unwrap_or(HarnessKind::Codex),
            leftover_role_keys: Vec::new(),
            roles_path: reviewer_home.join("roles.json"),
            roles_owner_uid: current_euid(),
            max_rounds: usr.max_rounds.or(sys.max_rounds).unwrap_or(5),
            max_exchanges: usr.max_exchanges.or(sys.max_exchanges).unwrap_or(3),
            pr_job_allowance: sys.pr_job_allowance,
            pr_track_job_allowance: sys.pr_track_job_allowance,
            oscillation_hand_back_heads: sys.oscillation_hand_back_heads,
            bloat_hand_back_lines: Some(sys.bloat_hand_back_lines.unwrap_or(ABSOLUTE_BLOAT_LINES))
                .filter(|&lines| lines > 0),
            max_concurrent_per_repo: usr
                .max_concurrent_per_repo
                .or(sys.max_concurrent_per_repo)
                .unwrap_or(2),
            max_concurrent_total,
            max_concurrent_sessions: usr
                .max_concurrent_sessions
                .or(sys.max_concurrent_sessions)
                .unwrap_or(max_concurrent_total),
            socket_path: sys
                .socket_path
                .unwrap_or_else(|| PathBuf::from(REVIEWER_SOCKET)),
            broker_socket_path: sys
                .broker_socket_path
                .unwrap_or_else(|| PathBuf::from(BROKER_SOCKET)),
            expected_broker_uid: sys.broker_uid,
            api_base_url: config_url(&api_raw, false)?,
            git_base_url: config_url(&git_raw, true)?,
            state_dir: sys
                .state_dir
                .unwrap_or_else(|| reviewer_home.join(".local/state/foreman-reviewerd")),
            reviewer_home: reviewer_home.to_path_buf(),
            uid_map,
            performance_app_id: sys.performance_app_id,
            backend_timeout_secs: usr
                .backend_timeout_secs
                .or(sys.backend_timeout_secs)
                .unwrap_or(900),
            backend_command: sys.backend_command,
            review_mode: sys.review_mode.unwrap_or_default(),
            split_min_lines: sys.split_min_lines,
            auto_split_risk_floors: sys.auto_split_risk_floors.unwrap_or(true),
        })
    }

    /// The secondary reviewers that a comparison requires.
    pub(crate) fn required_secondaries(&self, workflow_files: bool) -> &[ReviewerProfile] {
        if workflow_files && !self.workflow_panel.is_empty() {
            &self.workflow_panel
        } else {
            &self.secondary_panel
        }
    }

    /// The secondary reviewers that any comparison can require, each once.
    pub(crate) fn all_secondaries(&self) -> impl Iterator<Item = &ReviewerProfile> {
        let workflow_only = self
            .workflow_panel
            .iter()
            .filter(|profile| !self.secondary_panel.contains(profile));
        self.secondary_panel.iter().chain(workflow_only)
    }

    /// The reviews that a pull request with workflow files needs, or 0 without a `workflow_panel`.
    pub(crate) fn workflow_panel_tracks(&self) -> usize {
        match self.workflow_panel.len() {
            0 => 0,
            secondaries => secondaries + 1,
        }
    }

    pub(crate) fn select_reviewer(
        &self,
        secondary: Option<&ReviewerProfile>,
    ) -> Result<ReviewerProfile, RolesFileIssue> {
        let primary = self.read_primary_role()?;
        Ok(secondary.cloned().unwrap_or(primary))
    }

    fn read_primary_role(&self) -> Result<ReviewerProfile, RolesError> {
        let plan = read_roles(&self.roles_path, self.roles_owner_uid)?
            .resolve_role_plan(Role::Reviewer)?;
        let invalid = |reason: &str| RolesError::Invalid {
            path: self.roles_path.clone(),
            reason: reason.to_owned(),
        };
        let [profile] = plan
            .profiles
            .try_into()
            .map_err(|_| invalid("expected one primary reviewer"))?;
        if profile.profile_id != PRIMARY_REVIEWER {
            return Err(invalid("missing primary reviewer"));
        }
        let effort = profile
            .reviewer_effort()
            .ok_or_else(|| invalid("invalid effort for primary reviewer"))?;
        Ok(ReviewerProfile {
            reviewer_id: profile.profile_id,
            backend: profile.harness,
            model: profile.model,
            effort,
        })
    }

    pub fn validate(self) -> Result<Self, ReviewerConfigError> {
        for panel in [&self.secondary_panel, &self.workflow_panel] {
            let mut ids = HashSet::from([PRIMARY_REVIEWER]);
            for profile in panel {
                let id = profile.reviewer_id.as_str();
                if !foreman_protocol::validate_id(id) || !ids.insert(id) {
                    return Err(ReviewerConfigError::Invalid(format!(
                        "invalid or duplicate reviewer ID {id:?}"
                    )));
                }
                validate_backend_model_effort(profile.backend, &profile.model, profile.effort)
                    .map_err(ReviewerConfigError::Invalid)?;
            }
        }
        let mut ids = HashSet::new();
        if let Some(profile) = self
            .all_secondaries()
            .find(|profile| !ids.insert(&profile.reviewer_id))
        {
            return Err(ReviewerConfigError::Invalid(format!(
                "reviewer ID {:?} has different profiles in panel and workflow_panel",
                profile.reviewer_id
            )));
        }
        if self.max_rounds == 0
            || self.max_exchanges == 0
            || self.pr_job_allowance == Some(0)
            || self.pr_track_job_allowance == Some(0)
            || self.max_concurrent_per_repo == 0
            || self.max_concurrent_total == 0
            || self.max_concurrent_sessions == 0
            || self.backend_timeout_secs == 0
        {
            return Err(ReviewerConfigError::Invalid(
                "limits and timeouts must be >= 1".to_owned(),
            ));
        }
        if self
            .oscillation_hand_back_heads
            .is_some_and(|heads| heads < 2)
        {
            return Err(ReviewerConfigError::Invalid(
                "oscillation_hand_back_heads must be >= 2".to_owned(),
            ));
        }
        if self.max_concurrent_sessions > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(ReviewerConfigError::Invalid(format!(
                "max_concurrent_sessions must be <= {}",
                tokio::sync::Semaphore::MAX_PERMITS
            )));
        }
        if !matches!(self.api_base_url.scheme(), "https" | "http")
            || !matches!(self.git_base_url.scheme(), "https" | "http" | "file")
        {
            return Err(ReviewerConfigError::Invalid(
                "unsupported scheme in api_base_url or git_base_url".to_owned(),
            ));
        }
        Ok(self)
    }

    pub fn apply_cli_overrides(
        &mut self,
        cli_socket: Option<PathBuf>,
        cli_broker_socket: Option<PathBuf>,
        cli_state_dir: Option<PathBuf>,
    ) {
        if let Some(s) = cli_socket {
            self.socket_path = s;
        }
        if let Some(b) = cli_broker_socket {
            self.broker_socket_path = b;
        }
        if let Some(d) = cli_state_dir {
            self.state_dir = d;
        }
    }

    pub fn resolve_broker_uid(&self) -> Result<Option<u32>, SidecarPeerUidError> {
        resolve_configured_sidecar_expected_peer_uid(
            &self.broker_socket_path,
            SocketEndpoint::Broker,
            self.expected_broker_uid,
        )
    }
}

fn config_url(raw: &str, allow_file: bool) -> Result<Url, ReviewerConfigError> {
    parse_http_url(raw, allow_file, false).map_err(|err| match err {
        HttpUrlError::Parse { url, source } => ReviewerConfigError::InvalidUrl { url, source },
        HttpUrlError::Unsupported { .. } => ReviewerConfigError::Invalid(
            "unsupported scheme in api_base_url or git_base_url".to_owned(),
        ),
    })
}

pub(crate) fn validate_backend_model_effort(
    backend: HarnessKind,
    model: &str,
    effort: ReviewerEffort,
) -> Result<(), String> {
    let trimmed_model = validate_model_id(model).map_err(str::to_owned)?;
    if trimmed_model != model {
        return Err("model must not contain leading or trailing whitespace".to_owned());
    }
    validate_harness_model_effort(backend, trimmed_model, Some(effort.as_str()))
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn map_trusted_err(err: TrustedFileError) -> ReviewerConfigError {
    map_trusted_file_error(
        err,
        |path, source| ReviewerConfigError::Io { path, source },
        |path, source| ReviewerConfigError::Json { path, source },
        |path, reason| ReviewerConfigError::UnsafePath { path, reason },
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;

    use super::*;

    const CLAUDE_ROLE: &[u8] = br#"{
        "version":1,"revision":3,"updated_at":"2026-12-15T00:00:00Z",
        "roles":{"reviewer":{"model":"opus","effort":"xhigh"}}
    }"#;

    #[test]
    fn legacy_reviewer_settings_do_not_prevent_startup() {
        let home = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let sys = home.path().join("reviewerd.json");
        let usr = home.path().join("user.json");
        let roles = home.path().join("roles.json");
        let uid = current_euid();
        let load = || {
            ReviewerConfig::load_from_paths(
                (&sys, uid),
                Some((&usr, uid)),
                home.path(),
                (&roles, uid),
            )
        };

        for (system, user) in [
            (
                r#"{"backend":"codex","model":"gpt-6.2-sol","effort":"high"}"#,
                r#"{"backend":"agy"}"#,
            ),
            (
                r#"{"backend":"agy","model":"gemini-4-carbon","effort":"high"}"#,
                r#"{"effort":"xhigh"}"#,
            ),
            (r#"{"backend":"codex","model":"opus"}"#, r#"{}"#),
        ] {
            fs::write(&sys, system).unwrap();
            fs::set_permissions(&sys, fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(&usr, user).unwrap();
            fs::set_permissions(&usr, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                load().unwrap().select_reviewer(None).unwrap_err().state,
                "missing"
            );

            fs::write(&roles, b"{").unwrap();
            fs::set_permissions(&roles, fs::Permissions::from_mode(0o644)).unwrap();
            let config = load().unwrap();
            let invalid = config.select_reviewer(None).unwrap_err();
            assert_eq!(invalid.state, "invalid");

            fs::write(&roles, CLAUDE_ROLE).unwrap();
            let profile = config.select_reviewer(None).unwrap();
            assert_eq!(
                (profile.backend, profile.model.as_str(), profile.effort),
                (HarnessKind::Claude, "opus", ReviewerEffort::Xhigh)
            );

            fs::remove_file(&roles).unwrap();
            let missing = config.select_reviewer(None).unwrap_err();
            assert_eq!(missing.state, "missing");
            assert!(missing.message.contains(roles.to_str().unwrap()));
            assert!(missing.message.contains("foreman roles set"));
        }
    }

    #[test]
    fn reviewer_config_rejects_invalid_and_duplicate_track_ids() {
        for ids in [
            ["secondary", "secondary"].as_slice(),
            &["bad id"],
            &[PRIMARY_REVIEWER],
        ] {
            let panel: Vec<_> = ids.iter().map(|id| codex_profile(id)).collect();
            for (panel, workflow_panel) in [(panel.clone(), vec![]), (vec![], panel)] {
                let config = with_panels(panel, workflow_panel);
                assert!(
                    matches!(config, Err(ReviewerConfigError::Invalid(_))),
                    "{ids:?}"
                );
            }
        }
    }

    fn codex_profile(id: &str) -> ReviewerProfile {
        ReviewerProfile {
            reviewer_id: id.into(),
            backend: HarnessKind::Codex,
            model: "gpt-6.2-sol".into(),
            effort: ReviewerEffort::High,
        }
    }

    fn with_panels(
        panel: Vec<ReviewerProfile>,
        workflow_panel: Vec<ReviewerProfile>,
    ) -> Result<ReviewerConfig, ReviewerConfigError> {
        let system = PairConfigLayer {
            panel,
            workflow_panel,
            ..PairConfigLayer::default()
        };
        ReviewerConfig::from_layers(system, None, Path::new("/reviewer"))
    }

    #[test]
    fn a_reviewer_in_both_panels_has_one_profile() {
        let [shared, extra] = ["shared", "extra"].map(codex_profile);
        let both = vec![shared.clone(), extra.clone()];
        let config = with_panels(vec![shared.clone()], both.clone()).unwrap();
        assert!(config.all_secondaries().eq(&both));
        assert_eq!(
            config.required_secondaries(false),
            std::slice::from_ref(&shared)
        );
        assert_eq!(config.required_secondaries(true), both);
        assert_eq!(config.workflow_panel_tracks(), 3);

        let unset = with_panels(vec![shared.clone()], vec![]).unwrap();
        assert_eq!(
            unset.required_secondaries(true),
            std::slice::from_ref(&shared)
        );
        assert_eq!(unset.workflow_panel_tracks(), 0);

        let weaker = ReviewerProfile {
            effort: ReviewerEffort::Low,
            ..shared.clone()
        };
        let refused = with_panels(vec![shared], vec![weaker]);
        assert!(matches!(refused, Err(ReviewerConfigError::Invalid(_))));
    }

    #[test]
    fn backend_session_limit_resolves_from_the_layered_job_limit() {
        use serde_json::json;
        use tokio::sync::Semaphore;

        for (system, user, expected) in [
            (json!({}), json!({}), Some((8, 8))),
            (
                json!({ "max_concurrent_total": 3 }),
                json!({ "max_concurrent_total": 5 }),
                Some((5, 5)),
            ),
            (
                json!({ "max_concurrent_sessions": 1 }),
                json!({ "max_concurrent_total": 5 }),
                Some((5, 1)),
            ),
            (
                json!({ "max_concurrent_sessions": 1 }),
                json!({ "max_concurrent_sessions": 9 }),
                Some((8, 9)),
            ),
            (json!({ "max_concurrent_sessions": 0 }), json!({}), None),
            (json!({}), json!({ "max_concurrent_sessions": 0 }), None),
            (json!({ "pr_track_job_allowance": 0 }), json!({}), None),
            (
                json!({ "pr_track_job_allowance": 1 }),
                json!({}),
                Some((8, 8)),
            ),
            (
                json!({ "max_concurrent_sessions": Semaphore::MAX_PERMITS + 1 }),
                json!({}),
                None,
            ),
        ] {
            let resolved = ReviewerConfig::from_layers(
                serde_json::from_value(system.clone()).unwrap(),
                Some(serde_json::from_value(user.clone()).unwrap()),
                Path::new("/reviewer"),
            );
            match expected {
                Some((jobs, sessions)) => {
                    let config = resolved.unwrap();
                    assert_eq!(config.max_concurrent_total, jobs);
                    assert_eq!(config.max_concurrent_sessions, sessions);
                }
                None => assert!(
                    matches!(resolved, Err(ReviewerConfigError::Invalid(_))),
                    "system {system}, user {user}",
                ),
            }
        }
    }

    #[test]
    fn loop_hand_backs_and_the_risk_floor_split_are_system_only() {
        let home = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let uid = current_euid();
        let load = |system: &str, user: &str| {
            let [sys, usr] = [("sys.json", system, 0o644), ("usr.json", user, 0o600)].map(
                |(name, content, mode)| {
                    let path = home.path().join(name);
                    fs::write(&path, content).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                    path
                },
            );
            let roles = home.path().join("roles.json");
            ReviewerConfig::load_from_paths(
                (&sys, uid),
                Some((&usr, uid)),
                home.path(),
                (&roles, uid),
            )
        };
        let limit = |heads: u32| format!(r#"{{"oscillation_hand_back_heads":{heads}}}"#);

        let unset = load("{}", "{}").unwrap();
        assert_eq!(unset.oscillation_hand_back_heads, None);
        for heads in [2, 3] {
            let config = load(&limit(heads), "{}").unwrap();
            assert_eq!(config.oscillation_hand_back_heads, Some(heads));
        }
        for heads in [0, 1] {
            let refused = load(&limit(heads), "{}");
            assert!(
                matches!(refused, Err(ReviewerConfigError::Invalid(_))),
                "{heads}"
            );
        }
        for (system, lines) in [
            ("{}", Some(600)),
            (r#"{"bloat_hand_back_lines":50}"#, Some(50)),
            (r#"{"bloat_hand_back_lines":0}"#, None),
            (r#"{"bloat_hand_back_lines":null}"#, None),
        ] {
            let config = load(system, "{}").unwrap();
            assert_eq!(config.bloat_hand_back_lines, lines, "{system}");
        }
        for (system, splits) in [
            (r#"{"review_mode":"auto"}"#, true),
            (r#"{"auto_split_risk_floors":true}"#, true),
            (r#"{"auto_split_risk_floors":false}"#, false),
        ] {
            let config = load(system, "{}").unwrap();
            assert_eq!(config.auto_split_risk_floors, splits, "{system}");
        }
        for user in [
            &limit(3),
            r#"{"bloat_hand_back_lines":50}"#,
            r#"{"auto_split_risk_floors":false}"#,
            r#"{"workflow_panel":[]}"#,
        ] {
            let refused = load("{}", user);
            assert!(matches!(refused, Err(ReviewerConfigError::Json { .. })));
        }
    }

    #[test]
    fn broker_peer_uid_uses_the_effective_socket() {
        let home = tempfile::TempDir::new().unwrap();
        let mut cfg =
            ReviewerConfig::from_layers(PairConfigLayer::default(), None, home.path()).unwrap();
        let default_uid = resolve_sidecar_expected_peer_uid(
            Path::new(BROKER_SOCKET),
            SocketEndpoint::Broker,
            None,
        );
        assert_eq!(cfg.resolve_broker_uid().ok(), default_uid.ok().map(Some));

        cfg.expected_broker_uid = Some(4321);
        assert_eq!(cfg.resolve_broker_uid().unwrap(), Some(4321));

        cfg.expected_broker_uid = None;
        cfg.apply_cli_overrides(None, Some(home.path().join("broker.sock")), None);
        assert_eq!(cfg.resolve_broker_uid().unwrap(), None);
    }
}
