//! Strict isolated configuration loading for `foreman-qad`.
//!
//! Reads root-owned `/etc/pair/qad.json` (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, regular file,
//! not group/world-writable, trusted ancestor chain) optionally layered with a restricted
//! [`UserQaConfigLayer`] from `~/.config/pair/qa.json` (mode `0600`, owned by `vulcan-qa`)
//! that can NEVER inject sockets, endpoints, identities, executables, or peer UIDs.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use foreman_host_config::pair_config::{LeftoverRoleKey, read_config_with_leftover_keys};
use foreman_host_config::roles::{ROLES_FILE_PATH, Role, RoleChoiceError, RolesError, read_roles};
use foreman_ipc::peer::{SidecarPeerUidError, resolve_configured_sidecar_expected_peer_uid};
use foreman_ipc::{
    HttpUrlError, IpcError, TrustedFileError, TrustedFilePolicy, build_uid_role_map, current_euid,
    map_trusted_file_error, parse_http_url, read_trusted_json_zeroized,
};
use foreman_protocol::{
    BROKER_SOCKET, DIAG_SOCKET, HarnessKind, PeerRole, QA_FOUNDER_SOCKET, QA_LANE_SOCKET,
    SocketEndpoint,
};
use foreman_qa::AppIdentities;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::diag_client::DEFAULT_DIAG_APP_ORIGIN;
use crate::peer::{PeerMapError, UidRoleMap};
use crate::vision_backend::VisionSelection;

pub const SYSTEM_CONFIG_PATH: &str = "/etc/pair/qad.json";
pub const USER_CONFIG_REL: &str = ".config/pair/qa.json";
pub const USER_CREDENTIALS_REL: &str = ".config/pair/qa-credentials.json";
pub const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";
pub const MAX_CONCURRENCY: usize = 64;
pub const MAX_VISION_TIMEOUT_SECS: u64 = 3600;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SystemQaConfigLayer {
    pub lane_socket_path: Option<PathBuf>,
    pub founder_socket_path: Option<PathBuf>,
    pub broker_socket_path: Option<PathBuf>,
    pub diag_socket_path: Option<PathBuf>,
    pub expected_broker_uid: Option<u32>,
    pub expected_diag_uid: Option<u32>,
    pub diag_app_origin: Option<String>,
    pub state_db_path: Option<PathBuf>,
    pub baselines_dir: Option<PathBuf>,
    pub vision_tmp_dir: Option<PathBuf>,
    pub api_base_url: Option<String>,
    pub evidence_repo: Option<String>,
    pub app_identities: Option<AppIdentities>,
    pub capture_concurrency: Option<usize>,
    pub vision_concurrency: Option<usize>,
    pub upload_concurrency: Option<usize>,
    pub vision_backend: Option<HarnessKind>,
    pub vision_model: Option<String>,
    pub vision_command: Option<PathBuf>,
    pub vision_timeout_secs: Option<u64>,
    pub lane_user: Option<String>,
    pub routed_user: Option<String>,
    pub founder_user: Option<String>,
    pub qa_user: Option<String>,
}

/// Restricted user configuration (`~/.config/pair/qa.json`): cannot set any system/security field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UserQaConfigLayer {
    pub capture_concurrency: Option<usize>,
    pub vision_concurrency: Option<usize>,
    pub upload_concurrency: Option<usize>,
    pub vision_backend: Option<HarnessKind>,
    pub vision_model: Option<String>,
    pub vision_timeout_secs: Option<u64>,
}

#[derive(Debug, Error)]
pub enum QadConfigError {
    #[error("failed to read QA config {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    #[error("config path {path} failed security validation: {reason}")]
    UnsafePath { path: PathBuf, reason: &'static str },
    #[error("invalid JSON in QA config {0}: {1}")]
    Json(PathBuf, #[source] serde_json::Error),
    #[error("invalid peer UID mapping: {0}")]
    PeerMap(#[from] PeerMapError),
    #[error("invalid URL {0:?}: {1}")]
    InvalidUrl(String, #[source] url::ParseError),
    #[error("invalid QA daemon configuration: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct QadConfig {
    pub lane_socket_path: PathBuf,
    pub founder_socket_path: PathBuf,
    pub broker_socket_path: PathBuf,
    pub diag_socket_path: PathBuf,
    pub expected_broker_uid: Option<u32>,
    pub expected_diag_uid: Option<u32>,
    pub diag_app_origin: String,
    pub state_db_path: PathBuf,
    pub baselines_dir: Option<PathBuf>,
    pub vision_tmp_dir: PathBuf,
    pub qa_home: PathBuf,
    pub api_base_url: Url,
    pub evidence_repo: String,
    pub app_identities: AppIdentities,
    pub capture_concurrency: usize,
    pub vision_concurrency: usize,
    pub upload_concurrency: usize,
    pub vision_command: Option<(HarnessKind, PathBuf)>,
    pub vision_timeout_secs: u64,
    pub roles_path: PathBuf,
    pub roles_owner_uid: u32,
    pub leftover_role_keys: Vec<LeftoverRoleKey>,
    pub lane_user: Option<String>,
    pub routed_user: Option<String>,
    pub founder_user: Option<String>,
    pub qa_user: Option<String>,
    pub uid_map: UidRoleMap,
}

fn inv(msg: impl Into<String>) -> QadConfigError {
    QadConfigError::Invalid(msg.into())
}

fn unsafe_path(path: &Path, reason: &'static str) -> QadConfigError {
    QadConfigError::UnsafePath {
        path: path.to_path_buf(),
        reason,
    }
}

/// Normalizes a socket path by rejecting `..` components, canonicalizing its parent if it exists,
/// and falling back to lexical normalization otherwise.
pub fn normalize_socket_path(path: &Path) -> Result<PathBuf, QadConfigError> {
    foreman_ipc::normalize_socket_path(path).map_err(|err| match err {
        IpcError::IoPath { path, source } => QadConfigError::Io(path, source),
        other => inv(other.to_string()),
    })
}

impl QadConfig {
    pub(crate) fn vision_selection(&self) -> Result<VisionSelection, RolesError> {
        let choice = read_roles(&self.roles_path, self.roles_owner_uid)?.choice(Role::Qa)?;
        match choice.harness {
            HarnessKind::Claude | HarnessKind::Codex => Ok(VisionSelection {
                backend: choice.harness,
                model: choice.model,
                effort: choice.effort,
            }),
            HarnessKind::Agy => Err(RolesError::InvalidRole {
                path: self.roles_path.clone(),
                role: Role::Qa,
                source: RoleChoiceError::Harness {
                    role: Role::Qa,
                    model: choice.model,
                    harness: choice.harness,
                },
            }),
        }
    }

    pub fn resolve_broker_uid(&self) -> Result<Option<u32>, SidecarPeerUidError> {
        resolve_configured_sidecar_expected_peer_uid(
            &self.broker_socket_path,
            SocketEndpoint::Broker,
            self.expected_broker_uid,
        )
    }

    pub fn resolve_diag_uid(&self) -> Result<Option<u32>, SidecarPeerUidError> {
        resolve_configured_sidecar_expected_peer_uid(
            &self.diag_socket_path,
            SocketEndpoint::Diag,
            self.expected_diag_uid,
        )
    }

    pub fn load_production(
        sys_override: Option<&Path>,
        qa_home: &Path,
    ) -> Result<Self, QadConfigError> {
        let sys = sys_override.unwrap_or_else(|| Path::new(SYSTEM_CONFIG_PATH));
        let usr = qa_home.join(USER_CONFIG_REL);
        Self::load_from_paths(sys, Some(&usr), 0, current_euid(), qa_home)
    }

    pub fn load_from_paths(
        system_path: &Path,
        user_path: Option<&Path>,
        expected_sys_uid: u32,
        expected_usr_uid: u32,
        qa_home: &Path,
    ) -> Result<Self, QadConfigError> {
        let (sys, mut leftovers) = read_config_with_leftover_keys(
            system_path,
            &TrustedFilePolicy::system(expected_sys_uid),
            &["vision_model"],
        )
        .map_err(map_trusted_err)?
        .ok_or_else(|| inv("system QA config is missing"))?;
        let usr = match user_path {
            Some(p) => read_config_with_leftover_keys(
                p,
                &TrustedFilePolicy::private_user(expected_usr_uid).optional(true),
                &["vision_backend", "vision_model"],
            )
            .map_err(map_trusted_err)?
            .map(|(layer, keys)| {
                leftovers.extend(keys);
                layer
            }),
            None => None,
        };
        let mut config = Self::from_layers(sys, usr, qa_home)?;
        config.leftover_role_keys = leftovers;
        Ok(config)
    }

    pub fn from_layers(
        sys: SystemQaConfigLayer,
        user: Option<UserQaConfigLayer>,
        qa_home: &Path,
    ) -> Result<Self, QadConfigError> {
        let u = user.unwrap_or_default();
        let sys_backend = sys.vision_backend.unwrap_or(HarnessKind::Claude);
        if sys_backend == HarnessKind::Agy {
            return Err(inv("vision backend requires Claude or Codex"));
        }
        let api_raw = sys
            .api_base_url
            .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE_URL.into());
        let ev_raw = sys
            .evidence_repo
            .ok_or_else(|| inv("`evidence_repo` required"))?;
        let app_identities = sys
            .app_identities
            .ok_or_else(|| inv("`app_identities` required"))?;

        let uid_map = build_uid_role_map([
            (sys.lane_user.as_deref(), PeerRole::LanePrimary),
            (sys.routed_user.as_deref(), PeerRole::LaneRouted),
            (sys.founder_user.as_deref(), PeerRole::Founder),
            (sys.qa_user.as_deref(), PeerRole::Qa),
        ])?;

        let pb = |o: Option<PathBuf>, d: &str| o.unwrap_or_else(|| PathBuf::from(d));
        let pick = |a: Option<usize>, b: Option<usize>, d| a.or(b).unwrap_or(d);
        let state_db = sys
            .state_db_path
            .unwrap_or_else(|| qa_home.join(".local/state/foreman-qad/qad.db"));
        let baselines_dir = sys
            .baselines_dir
            .or_else(|| state_db.parent().map(|p| p.join("baselines")));
        let vision_tmp_dir = sys.vision_tmp_dir.unwrap_or_else(|| qa_home.join("tmp"));
        let diag_app_origin = sys
            .diag_app_origin
            .unwrap_or_else(|| DEFAULT_DIAG_APP_ORIGIN.to_owned());
        let api_url = parse_http_url(&api_raw, false, false).map_err(|e| match e {
            HttpUrlError::Parse { url, source } => QadConfigError::InvalidUrl(url, source),
            HttpUrlError::Unsupported { .. } => inv("api_base_url scheme must be http or https"),
        })?;
        let v_timeout = u
            .vision_timeout_secs
            .or(sys.vision_timeout_secs)
            .unwrap_or(300);
        Self {
            lane_socket_path: pb(sys.lane_socket_path, QA_LANE_SOCKET),
            founder_socket_path: pb(sys.founder_socket_path, QA_FOUNDER_SOCKET),
            broker_socket_path: pb(sys.broker_socket_path, BROKER_SOCKET),
            diag_socket_path: pb(sys.diag_socket_path, DIAG_SOCKET),
            expected_broker_uid: sys.expected_broker_uid,
            expected_diag_uid: sys.expected_diag_uid,
            diag_app_origin,
            state_db_path: state_db,
            baselines_dir,
            vision_tmp_dir,
            qa_home: qa_home.to_path_buf(),
            api_base_url: api_url,
            evidence_repo: validate_repo_slug(&ev_raw)?,
            app_identities,
            capture_concurrency: pick(u.capture_concurrency, sys.capture_concurrency, 2),
            vision_concurrency: pick(u.vision_concurrency, sys.vision_concurrency, 4),
            upload_concurrency: pick(u.upload_concurrency, sys.upload_concurrency, 8),
            vision_command: sys.vision_command.map(|path| (sys_backend, path)),
            vision_timeout_secs: v_timeout,
            roles_path: ROLES_FILE_PATH.into(),
            roles_owner_uid: 0,
            leftover_role_keys: Vec::new(),
            lane_user: sys.lane_user,
            routed_user: sys.routed_user,
            founder_user: sys.founder_user,
            qa_user: sys.qa_user,
            uid_map,
        }
        .validate()
    }

    pub fn validate(self) -> Result<Self, QadConfigError> {
        self.app_identities
            .validate()
            .map_err(|e| inv(e.to_string()))?;
        let mut seen = HashSet::new();
        for sock in [
            &self.lane_socket_path,
            &self.founder_socket_path,
            &self.broker_socket_path,
            &self.diag_socket_path,
        ] {
            let norm = normalize_socket_path(sock)?;
            if !seen.insert(norm) {
                return Err(inv(
                    "lane, founder, broker, and diag sockets must be pairwise distinct",
                ));
            }
        }
        for c in [
            self.capture_concurrency,
            self.vision_concurrency,
            self.upload_concurrency,
        ] {
            if c == 0 || c > MAX_CONCURRENCY {
                return Err(inv(format!(
                    "concurrency limits must be 1..={MAX_CONCURRENCY}"
                )));
            }
        }
        if self.vision_timeout_secs == 0 || self.vision_timeout_secs > MAX_VISION_TIMEOUT_SECS {
            return Err(inv(format!(
                "vision_timeout_secs must be 1..={MAX_VISION_TIMEOUT_SECS}"
            )));
        }
        if !matches!(self.api_base_url.scheme(), "https" | "http") {
            return Err(inv("api_base_url scheme must be http or https"));
        }
        parse_http_url(&self.diag_app_origin, false, true).map_err(|e| match e {
            HttpUrlError::Parse { url, source } => QadConfigError::InvalidUrl(url, source),
            HttpUrlError::Unsupported { .. } => {
                inv("diag_app_origin must be an http(s) origin with a host")
            }
        })?;
        Ok(self)
    }
}

pub fn validate_repo_slug(repo: &str) -> Result<String, QadConfigError> {
    foreman_protocol::RepoSlug::parse(repo)
        .map(|s| s.canonical_key())
        .map_err(|e| inv(e.to_string()))
}

/// Reads optional `0600`/`0400` private vision credentials JSON (`{ "KEY": "secret" }`) owned by
/// `expected_uid` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, trusted parent chain, and zeroized
/// raw JSON buffer.
pub fn load_private_credentials(
    path: &Path,
    expected_uid: u32,
) -> Result<HashMap<String, SecretString>, QadConfigError> {
    Ok(read_trusted_json_zeroized(
        path,
        &TrustedFilePolicy::private_user(expected_uid).optional(true),
    )
    .map_err(map_trusted_err)?
    .unwrap_or_default())
}

fn map_trusted_err(err: TrustedFileError) -> QadConfigError {
    map_trusted_file_error(
        err,
        QadConfigError::Io,
        QadConfigError::Json,
        |path, reason| unsafe_path(&path, reason),
    )
}

#[cfg(test)]
mod tests {
    use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;

    use super::*;

    #[test]
    fn sidecar_peer_uids_use_the_effective_sockets() {
        let home = tempfile::TempDir::new().unwrap();
        let sys = SystemQaConfigLayer {
            evidence_repo: Some("example/evidence".to_owned()),
            app_identities: Some(AppIdentities {
                qa_app_id: 1,
                reviewer_app_id: 2,
                foreman_app_id: 3,
            }),
            ..Default::default()
        };
        let mut cfg = QadConfig::from_layers(sys, None, home.path()).unwrap();
        for (endpoint, path, resolved) in [
            (
                SocketEndpoint::Broker,
                BROKER_SOCKET,
                cfg.resolve_broker_uid(),
            ),
            (SocketEndpoint::Diag, DIAG_SOCKET, cfg.resolve_diag_uid()),
        ] {
            let default_uid = resolve_sidecar_expected_peer_uid(Path::new(path), endpoint, None);
            assert_eq!(resolved.ok(), default_uid.ok().map(Some));
        }

        cfg.expected_broker_uid = Some(4321);
        cfg.expected_diag_uid = Some(4322);
        assert_eq!(cfg.resolve_broker_uid().unwrap(), Some(4321));
        assert_eq!(cfg.resolve_diag_uid().unwrap(), Some(4322));

        cfg.expected_broker_uid = None;
        cfg.expected_diag_uid = None;
        cfg.broker_socket_path = home.path().join("broker.sock");
        cfg.diag_socket_path = home.path().join("diag.sock");
        assert_eq!(cfg.resolve_broker_uid().unwrap(), None);
        assert_eq!(cfg.resolve_diag_uid().unwrap(), None);
    }
}
