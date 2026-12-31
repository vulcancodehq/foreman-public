//! Configuration schema and fail-closed validation for `foreman-brokerd`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use foreman_protocol::{BROKER_SOCKET, PeerRole};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::peer::{PeerMapError, UidRoleMap};
use crate::policy::{
    PermissionLevel, control_plane_permissions, qa_evidence_read_permissions,
    qa_evidence_write_permissions, qa_permissions, reviewer_permissions, validate_lane_permissions,
    validate_repo_slug, workflow_merge_permissions, workflow_push_permissions,
};
use crate::secrets::{
    BrokerSecrets, SecretLoadError, load_private_secret_file, load_reviewer_credential_file,
};
use crate::traits::TokenKind;

/// Default token reuse safety margin (10 minutes before GitHub expiry).
pub const DEFAULT_TOKEN_CACHE_MARGIN_SECS: i64 = 600;

/// Default config path relative to the broker user's home directory.
pub const DEFAULT_BROKERD_CONFIG_REL: &str = ".config/foreman-broker/brokerd.json";

/// Resolves the default `foreman-brokerd` configuration file path under `home`.
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(DEFAULT_BROKERD_CONFIG_REL)
}

/// GitHub App configuration held by `foreman-brokerd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub app_id: u64,
    /// Map from lowercase GitHub owner/org login to numeric installation ID.
    pub installation_ids: BTreeMap<String, u64>,
    pub key_path: PathBuf,
}

fn lookup_installation_id(ids: &BTreeMap<String, u64>, repo: &str) -> Option<u64> {
    let owner = repo.split('/').next()?.to_ascii_lowercase();
    ids.get(&owner).copied()
}

impl AppConfig {
    /// Looks up the installation ID for an `owner/name` repository slug.
    pub fn installation_id_for(&self, repo: &str) -> Option<u64> {
        lookup_installation_id(&self.installation_ids, repo)
    }
}

/// Only the control-plane App can opt in to organization Projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPlaneAppConfig {
    pub app_id: u64,
    pub installation_ids: BTreeMap<String, u64>,
    pub key_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_projects: Option<PermissionLevel>,
}

/// Lanes App configuration including its bounded permission set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanesAppConfig {
    pub app_id: u64,
    pub installation_ids: BTreeMap<String, u64>,
    pub key_path: PathBuf,
    pub permissions: BTreeMap<String, PermissionLevel>,
}

impl LanesAppConfig {
    pub fn installation_id_for(&self, repo: &str) -> Option<u64> {
        lookup_installation_id(&self.installation_ids, repo)
    }
}

/// On-disk JSON configuration file for `foreman-brokerd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerFileConfig {
    pub founder_user: String,
    pub lane_user: String,
    #[serde(default)]
    pub routed_user: Option<String>,
    pub relay_user: String,
    pub reviewer_user: String,
    #[serde(default)]
    pub qa_user: Option<String>,
    #[serde(default)]
    pub diagnostic_user: Option<String>,
    #[serde(default)]
    pub broker_user: Option<String>,
    pub repositories: Vec<String>,
    pub lanes_app: LanesAppConfig,
    pub reviewer_app: AppConfig,
    #[serde(default)]
    pub control_plane_app: Option<ControlPlaneAppConfig>,
    #[serde(default)]
    pub qa_app: Option<AppConfig>,
    #[serde(default)]
    pub evidence_app: Option<AppConfig>,
    #[serde(default)]
    pub qa_evidence_repository: Option<String>,
    #[serde(default)]
    pub workflow_app: Option<AppConfig>,
    pub reviewer_credential_path: PathBuf,
    #[serde(default = "default_socket_path")]
    pub socket_path: PathBuf,
    #[serde(default = "default_cache_margin_secs")]
    pub token_cache_margin_secs: i64,
}

fn default_socket_path() -> PathBuf {
    PathBuf::from(BROKER_SOCKET)
}

const fn default_cache_margin_secs() -> i64 {
    DEFAULT_TOKEN_CACHE_MARGIN_SECS
}

/// Errors returned while loading or validating `foreman-brokerd` configuration.
#[derive(Debug, Error)]
pub enum BrokerConfigError {
    #[error("failed to load configuration file: {0}")]
    SecretLoad(#[from] SecretLoadError),

    #[error("invalid JSON in broker configuration: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid peer UID mapping: {0}")]
    PeerMap(#[from] PeerMapError),

    #[error("invalid broker configuration: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub socket_path: PathBuf,
    pub repositories: Vec<String>,
    pub lanes_app: LanesAppConfig,
    pub reviewer_app: AppConfig,
    pub control_plane_app: Option<ControlPlaneAppConfig>,
    pub qa_app: Option<AppConfig>,
    pub evidence_app: Option<AppConfig>,
    pub qa_evidence_repository: Option<String>,
    pub workflow_app: Option<AppConfig>,
    pub reviewer_credential_path: PathBuf,
    pub uid_map: UidRoleMap,
    pub token_cache_margin_secs: i64,
}

impl BrokerConfig {
    /// Loads and validates a private mode-0600 `brokerd.json` file, resolving OS usernames to UIDs.
    pub fn load_from_file(
        path: &Path,
        expected_uid: Option<u32>,
        broker_home: Option<&Path>,
    ) -> Result<Self, BrokerConfigError> {
        let raw = load_private_secret_file(path, expected_uid, broker_home)?;
        let parsed: BrokerFileConfig = serde_json::from_slice(raw.as_bytes())?;
        Self::from_file_config(parsed)
    }

    /// Resolves OS users in a parsed [`BrokerFileConfig`] and validates all invariants.
    pub fn from_file_config(file: BrokerFileConfig) -> Result<Self, BrokerConfigError> {
        let uid_map = foreman_ipc::build_uid_role_map([
            (Some(file.founder_user.as_str()), PeerRole::Founder),
            (Some(file.lane_user.as_str()), PeerRole::LanePrimary),
            (file.routed_user.as_deref(), PeerRole::LaneRouted),
            (Some(file.relay_user.as_str()), PeerRole::Relay),
            (Some(file.reviewer_user.as_str()), PeerRole::Reviewer),
            (file.qa_user.as_deref(), PeerRole::Qa),
            (file.diagnostic_user.as_deref(), PeerRole::Diagnostic),
            (file.broker_user.as_deref(), PeerRole::Broker),
        ])?;

        Self {
            socket_path: file.socket_path,
            repositories: file.repositories,
            lanes_app: file.lanes_app,
            reviewer_app: file.reviewer_app,
            control_plane_app: file.control_plane_app,
            qa_app: file.qa_app,
            evidence_app: file.evidence_app,
            qa_evidence_repository: file.qa_evidence_repository,
            workflow_app: file.workflow_app,
            reviewer_credential_path: file.reviewer_credential_path,
            uid_map,
            token_cache_margin_secs: file.token_cache_margin_secs,
        }
        .validate()
    }

    /// Validate the complete set of Apps and normalize repository slugs to lowercase.
    pub fn validate(mut self) -> Result<Self, BrokerConfigError> {
        if self.repositories.is_empty() {
            return Err(BrokerConfigError::Invalid(
                "repositories allowlist must not be empty".to_owned(),
            ));
        }

        let mut normalized_repos = Vec::with_capacity(self.repositories.len());
        let mut seen = HashSet::new();
        for repo in &self.repositories {
            let norm = validate_repo_slug(repo).map_err(BrokerConfigError::Invalid)?;
            if seen.insert(norm.clone()) {
                normalized_repos.push(norm);
            }
        }
        self.repositories = normalized_repos;

        if self.lanes_app.app_id == 0 || self.reviewer_app.app_id == 0 {
            return Err(BrokerConfigError::Invalid(
                "lanes_app.app_id and reviewer_app.app_id must be positive".to_owned(),
            ));
        }
        if self.lanes_app.app_id == self.reviewer_app.app_id {
            return Err(BrokerConfigError::Invalid(
                "lanes_app.app_id and reviewer_app.app_id must differ".to_owned(),
            ));
        }

        validate_lane_permissions(&self.lanes_app.permissions)
            .map_err(BrokerConfigError::Invalid)?;

        let mut app_ids = HashSet::from([self.lanes_app.app_id, self.reviewer_app.app_id]);

        if let Some(ref qa) = self.qa_app {
            if qa.app_id == 0 {
                return Err(BrokerConfigError::Invalid(
                    "qa_app.app_id must be positive".to_owned(),
                ));
            }
            if !app_ids.insert(qa.app_id) {
                return Err(BrokerConfigError::Invalid(
                    "qa_app.app_id must differ from lanes_app and reviewer_app".to_owned(),
                ));
            }
        }

        self.validate_evidence_app(&mut app_ids)?;

        let control_plane = self
            .control_plane_app
            .as_ref()
            .map(|app| ("control_plane_app", app.app_id, &app.installation_ids));
        let workflow = self
            .workflow_app
            .as_ref()
            .map(|app| ("workflow_app", app.app_id, &app.installation_ids));
        for (name, app_id, installation_ids) in control_plane.into_iter().chain(workflow) {
            if app_id == 0 || !app_ids.insert(app_id) {
                return Err(BrokerConfigError::Invalid(format!(
                    "{name}.app_id must be positive and distinct from all other Apps"
                )));
            }
            if installation_ids.iter().any(|(owner, id)| {
                *id == 0
                    || owner.is_empty()
                    || owner.len() > 39
                    || owner.starts_with('-')
                    || owner.ends_with('-')
                    || owner.contains("--")
                    || !owner
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            }) {
                return Err(BrokerConfigError::Invalid(format!(
                    "{name} requires lowercase GitHub owners and positive installation IDs"
                )));
            }
        }

        if self.token_cache_margin_secs < 0 {
            return Err(BrokerConfigError::Invalid(
                "token_cache_margin_secs must be non-negative".to_owned(),
            ));
        }

        Ok(self)
    }

    /// Applies optional CLI overrides without clobbering config-file values when flags are omitted.
    pub fn apply_cli_overrides(&mut self, cli_socket: Option<PathBuf>) {
        if let Some(socket) = cli_socket {
            self.socket_path = socket;
        } else if self.socket_path.as_os_str().is_empty() {
            self.socket_path = PathBuf::from(BROKER_SOCKET);
        }
    }

    /// Returns `true` if `repo` (case-insensitive) is in the configured product allowlist.
    pub fn is_repo_allowed(&self, repo: &str) -> bool {
        self.repositories
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(repo))
    }

    pub(crate) fn is_token_kind_configured(&self, kind: TokenKind) -> Result<(), &'static str> {
        match kind {
            TokenKind::ControlPlane => self
                .control_plane_app
                .as_ref()
                .map(|_| ())
                .ok_or("control_plane_app is not configured"),
            TokenKind::Lane | TokenKind::Reviewer => Ok(()),
            TokenKind::Qa => self
                .qa_app
                .as_ref()
                .map(|_| ())
                .ok_or("qa_app is not configured"),
            TokenKind::QaEvidenceWrite | TokenKind::QaEvidenceRead => (self.evidence_app.is_some()
                && self.qa_evidence_repository.is_some())
            .then_some(())
            .ok_or("evidence_app is not configured"),
            TokenKind::WorkflowPush | TokenKind::WorkflowMerge => self
                .workflow_app
                .as_ref()
                .map(|_| ())
                .ok_or("workflow_app is not configured"),
        }
    }

    fn validate_evidence_app(
        &mut self,
        app_ids: &mut HashSet<u64>,
    ) -> Result<(), BrokerConfigError> {
        match (&self.evidence_app, &self.qa_evidence_repository) {
            (Some(ev), Some(ev_repo)) => {
                if self.qa_app.is_none() {
                    return Err(BrokerConfigError::Invalid(
                        "evidence_app requires qa_app".to_owned(),
                    ));
                }
                if ev.app_id == 0 || !app_ids.insert(ev.app_id) {
                    return Err(BrokerConfigError::Invalid(
                        "evidence_app.app_id must be positive and distinct from all other Apps"
                            .to_owned(),
                    ));
                }
                let norm_ev = validate_repo_slug(ev_repo).map_err(BrokerConfigError::Invalid)?;
                if self.repositories.iter().any(|r| r == &norm_ev) {
                    return Err(BrokerConfigError::Invalid(
                        "qa_evidence_repository must be separate from product repositories"
                            .to_owned(),
                    ));
                }
                self.qa_evidence_repository = Some(norm_ev);
            }
            (None, None) => {}
            _ => {
                return Err(BrokerConfigError::Invalid(
                    "evidence_app and qa_evidence_repository must be set together".to_owned(),
                ));
            }
        }

        Ok(())
    }

    /// Resolves App identity, installation ID, target repo, and permission map for a token
    /// request, keeping product-repo allowlist and `qa_evidence_repository` strictly separate.
    pub(crate) fn resolve_app(
        &self,
        kind: TokenKind,
        repo: &str,
    ) -> Result<ResolvedApp, ResolveAppError> {
        self.is_token_kind_configured(kind)
            .map_err(|msg| ResolveAppError::NotConfigured(msg.to_owned()))?;
        if !matches!(kind, TokenKind::QaEvidenceWrite | TokenKind::QaEvidenceRead)
            && !self.is_repo_allowed(repo)
        {
            return Err(ResolveAppError::RepoNotAllowed(format!(
                "repository {repo} is not in the broker allowlist"
            )));
        }
        let (app_name, app_id, installation_id, permissions) = match kind {
            TokenKind::ControlPlane => {
                let app = self.control_plane_app.as_ref().ok_or_else(|| {
                    ResolveAppError::NotConfigured("control_plane_app is not configured".to_owned())
                })?;
                (
                    "control_plane_app",
                    app.app_id,
                    lookup_installation_id(&app.installation_ids, repo),
                    control_plane_permissions(app.organization_projects),
                )
            }
            TokenKind::Lane => (
                "lanes_app",
                self.lanes_app.app_id,
                self.lanes_app.installation_id_for(repo),
                self.lanes_app.permissions.clone(),
            ),
            TokenKind::Reviewer => (
                "reviewer_app",
                self.reviewer_app.app_id,
                self.reviewer_app.installation_id_for(repo),
                reviewer_permissions(),
            ),
            TokenKind::Qa => {
                let qa = self.qa_app.as_ref().ok_or_else(|| {
                    ResolveAppError::NotConfigured("qa_app is not configured".to_owned())
                })?;
                (
                    "qa_app",
                    qa.app_id,
                    qa.installation_id_for(repo),
                    qa_permissions(),
                )
            }
            TokenKind::QaEvidenceWrite | TokenKind::QaEvidenceRead => {
                return self.resolve_evidence_app(repo, kind);
            }
            TokenKind::WorkflowPush | TokenKind::WorkflowMerge => {
                let app = self.workflow_app.as_ref().ok_or_else(|| {
                    ResolveAppError::NotConfigured("workflow_app is not configured".to_owned())
                })?;
                (
                    "workflow_app",
                    app.app_id,
                    app.installation_id_for(repo),
                    if kind == TokenKind::WorkflowMerge {
                        workflow_merge_permissions()
                    } else {
                        workflow_push_permissions()
                    },
                )
            }
        };
        let target_repo = repo.to_owned();
        let installation_id = installation_id.ok_or_else(|| {
            ResolveAppError::NotConfigured(format!(
                "no {app_name} installation_id configured for repository owner"
            ))
        })?;
        Ok(ResolvedApp {
            app_name,
            app_id,
            installation_id,
            target_repo,
            permissions,
        })
    }

    fn resolve_evidence_app(
        &self,
        repo: &str,
        kind: TokenKind,
    ) -> Result<ResolvedApp, ResolveAppError> {
        let (Some(app), Some(configured_repo)) = (&self.evidence_app, &self.qa_evidence_repository)
        else {
            return Err(ResolveAppError::NotConfigured(
                "evidence_app is not configured".to_owned(),
            ));
        };
        if !repo.eq_ignore_ascii_case(configured_repo) {
            return Err(ResolveAppError::RepoNotAllowed(
                "repository does not match configured qa_evidence_repository".to_owned(),
            ));
        }
        let installation_id = app.installation_id_for(configured_repo).ok_or_else(|| {
            ResolveAppError::NotConfigured(
                "no evidence_app installation_id configured for repository owner".to_owned(),
            )
        })?;
        let permissions = if kind == TokenKind::QaEvidenceWrite {
            qa_evidence_write_permissions()
        } else {
            qa_evidence_read_permissions()
        };
        Ok(ResolvedApp {
            app_name: "evidence_app",
            app_id: app.app_id,
            installation_id,
            target_repo: configured_repo.clone(),
            permissions,
        })
    }

    /// Loads all configured App PEM keys and reviewer credential into `mlock`-protected memory
    /// alongside a fresh ephemeral per-boot 256-bit capability secret.
    pub fn load_secrets(
        &self,
        expected_uid: Option<u32>,
        broker_home: Option<&Path>,
    ) -> Result<BrokerSecrets, SecretLoadError> {
        let mut secrets = BrokerSecrets::try_generate()
            .map_err(|source| SecretLoadError::CapabilityAllocationFailed { source })?;
        secrets.lanes_app_pem = Some(load_private_secret_file(
            &self.lanes_app.key_path,
            expected_uid,
            broker_home,
        )?);
        secrets.reviewer_app_pem = Some(load_private_secret_file(
            &self.reviewer_app.key_path,
            expected_uid,
            broker_home,
        )?);
        if let Some(ref qa) = self.qa_app {
            secrets.qa_app_pem = Some(load_private_secret_file(
                &qa.key_path,
                expected_uid,
                broker_home,
            )?);
        }
        if let Some(ref ev) = self.evidence_app {
            secrets.evidence_app_pem = Some(load_private_secret_file(
                &ev.key_path,
                expected_uid,
                broker_home,
            )?);
        }
        if let Some(ref workflow) = self.workflow_app {
            secrets.workflow_app_pem = Some(load_private_secret_file(
                &workflow.key_path,
                expected_uid,
                broker_home,
            )?);
        }
        secrets.reviewer_credential_env = load_reviewer_credential_file(
            &self.reviewer_credential_path,
            expected_uid,
            broker_home,
        )?;
        let pem = self
            .control_plane_app
            .as_ref()
            .map(|app| load_private_secret_file(&app.key_path, expected_uid, broker_home))
            .transpose()?;
        Ok(secrets.with_control_plane_pem(pem))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedApp {
    pub app_name: &'static str,
    pub app_id: u64,
    pub installation_id: u64,
    pub target_repo: String,
    pub permissions: BTreeMap<String, PermissionLevel>,
}

#[derive(Debug)]
pub(crate) enum ResolveAppError {
    NotConfigured(String),
    RepoNotAllowed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::default_lane_permissions;

    #[test]
    fn cli_overrides_and_default_config_path() {
        let mk = |socket_path: &str| BrokerConfig {
            socket_path: PathBuf::from(socket_path),
            repositories: vec!["vulcancodehq/foreman".to_owned()],
            lanes_app: LanesAppConfig {
                app_id: 1,
                installation_ids: BTreeMap::from([("vulcancodehq".to_owned(), 10)]),
                key_path: PathBuf::from("/tmp/lanes.pem"),
                permissions: default_lane_permissions(),
            },
            reviewer_app: AppConfig {
                app_id: 2,
                installation_ids: BTreeMap::from([("vulcancodehq".to_owned(), 10)]),
                key_path: PathBuf::from("/tmp/reviewer.pem"),
            },
            control_plane_app: None,
            qa_app: None,
            evidence_app: None,
            qa_evidence_repository: None,
            workflow_app: None,
            reviewer_credential_path: PathBuf::from("/tmp/reviewer.json"),
            uid_map: UidRoleMap::new(),
            token_cache_margin_secs: DEFAULT_TOKEN_CACHE_MARGIN_SECS,
        };
        for (initial, cli_override, expected) in [
            ("/custom/run/broker.sock", None, "/custom/run/broker.sock"),
            (
                "/custom/run/broker.sock",
                Some("/override/broker.sock"),
                "/override/broker.sock",
            ),
            ("", None, BROKER_SOCKET),
        ] {
            let mut cfg = mk(initial);
            cfg.apply_cli_overrides(cli_override.map(PathBuf::from));
            assert_eq!(cfg.socket_path, PathBuf::from(expected));
        }

        let path = default_config_path(Path::new("/var/lib/foreman-broker"));
        assert_eq!(
            path,
            PathBuf::from("/var/lib/foreman-broker/.config/foreman-broker/brokerd.json")
        );
    }
}
