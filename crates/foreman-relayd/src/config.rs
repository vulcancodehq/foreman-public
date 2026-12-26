//! Configuration schema and fail-closed validation for `foreman-relayd`.

use std::io;
use std::path::{Path, PathBuf};

use foreman_ipc::peer::{SidecarPeerUidError, resolve_configured_sidecar_expected_peer_uid};
use foreman_ipc::{
    HttpUrlError, TrustedFilePolicy, build_uid_role_map, current_euid, map_trusted_file_error,
    parse_http_url, read_trusted_json,
};
use foreman_protocol::{BROKER_SOCKET, PeerRole, RELAY_SOCKET, SocketEndpoint};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::peer::{PeerMapError, UidRoleMap, resolve_username_uid};
use crate::proxy::DEFAULT_GITHUB_API_BASE_URL;

/// Default protected branches that lanes cannot push, force-push, or delete directly.
pub fn default_protected_branches() -> Vec<String> {
    vec!["main".to_owned(), "master".to_owned()]
}

/// Default relative path under the relay user's home directory for `foreman-relayd` config.
pub const DEFAULT_RELAYD_CONFIG_REL: &str = ".config/foreman-relay/relayd.json";

/// Resolves the default `foreman-relayd` configuration file path under `home`.
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(DEFAULT_RELAYD_CONFIG_REL)
}

/// On-disk JSON configuration file for `foreman-relayd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayFileConfig {
    pub lane_user: String,
    #[serde(default)]
    pub routed_user: Option<String>,
    #[serde(default)]
    pub founder_user: Option<String>,
    #[serde(default)]
    pub broker_user: Option<String>,
    #[serde(default = "default_relay_socket")]
    pub socket_path: PathBuf,
    #[serde(default = "default_broker_socket")]
    pub broker_socket_path: PathBuf,
    #[serde(default = "default_api_base")]
    pub api_base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_bin: Option<PathBuf>,
    /// Refuses every lane request that merges a pull request or arms auto-merge.
    #[serde(default)]
    pub pr_only: bool,
    #[serde(default, rename = "git_base_url", skip_serializing)]
    _legacy_git_base_url: Option<String>,
    #[serde(default = "default_protected_branches")]
    pub protected_branches: Vec<String>,
    #[serde(default = "default_true")]
    pub verify_revocation_with_broker: bool,
}

fn default_relay_socket() -> PathBuf {
    PathBuf::from(RELAY_SOCKET)
}

fn default_broker_socket() -> PathBuf {
    PathBuf::from(BROKER_SOCKET)
}

fn default_api_base() -> String {
    DEFAULT_GITHUB_API_BASE_URL.to_owned()
}

const fn default_true() -> bool {
    true
}

/// Errors produced when loading or validating `foreman-relayd` configuration.
#[derive(Debug, Error)]
pub enum RelayConfigError {
    #[error("failed to read relay configuration file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("relay configuration file {path} has unsafe permissions or ownership: {reason}")]
    UnsafeFile { path: PathBuf, reason: &'static str },

    #[error("invalid JSON in relay configuration: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid peer UID mapping: {0}")]
    PeerMap(#[from] PeerMapError),

    #[error("invalid relay URL {url:?}: {source}")]
    InvalidUrl {
        url: String,
        #[source]
        source: url::ParseError,
    },

    #[error("invalid relay configuration: {0}")]
    Invalid(String),
}

/// Validated runtime configuration for `foreman-relayd`.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub socket_path: PathBuf,
    pub broker_socket_path: PathBuf,
    pub expected_broker_uid: Option<u32>,
    pub api_base_url: Url,
    pub gh_bin: Option<PathBuf>,
    pub uid_map: UidRoleMap,
    pub protected_branches: Vec<String>,
    pub verify_revocation_with_broker: bool,
}

impl RelayFileConfig {
    /// Loads a private mode-0600/0400 `relayd.json` file with descriptor-pinned parent-chain
    /// validation and `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
    pub fn load(path: &Path, expected_uid: Option<u32>) -> Result<Self, RelayConfigError> {
        let expected = expected_uid.unwrap_or_else(current_euid);
        let policy = TrustedFilePolicy::private_user(expected)
            .allow_root_owner(true)
            .max_bytes(1024 * 1024);
        read_trusted_json(path, &policy)
            .map_err(|error| {
                map_trusted_file_error(
                    error,
                    |path, source| RelayConfigError::Io { path, source },
                    |_, source| RelayConfigError::Json(source),
                    |path, reason| RelayConfigError::UnsafeFile { path, reason },
                )
            })?
            .ok_or_else(|| {
                RelayConfigError::Invalid("mandatory relay config is missing".to_owned())
            })
    }
}

impl RelayConfig {
    pub fn from_file_config(file: RelayFileConfig) -> Result<Self, RelayConfigError> {
        let uid_map = build_uid_role_map([
            (Some(file.lane_user.as_str()), PeerRole::LanePrimary),
            (file.routed_user.as_deref(), PeerRole::LaneRouted),
            (file.founder_user.as_deref(), PeerRole::Founder),
        ])?;
        let expected_broker_uid = file
            .broker_user
            .as_deref()
            .map(resolve_username_uid)
            .transpose()?;

        let map_url = |raw: &str, field: &str| {
            parse_http_url(raw, false, false).map_err(|err| match err {
                HttpUrlError::Parse { url, source } => RelayConfigError::InvalidUrl { url, source },
                HttpUrlError::Unsupported { .. } => {
                    RelayConfigError::Invalid(format!("{field} must use http or https scheme"))
                }
            })
        };
        let api_base_url = map_url(&file.api_base_url, "api_base_url")?;

        let cfg = Self {
            socket_path: file.socket_path,
            broker_socket_path: file.broker_socket_path,
            expected_broker_uid,
            api_base_url,
            gh_bin: file.gh_bin,
            uid_map,
            protected_branches: file.protected_branches,
            verify_revocation_with_broker: file.verify_revocation_with_broker,
        };
        cfg.validate()
    }

    pub fn validate(self) -> Result<Self, RelayConfigError> {
        if self.gh_bin.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err(RelayConfigError::Invalid(
                "gh_bin must be an absolute path".to_owned(),
            ));
        }
        if !matches!(self.api_base_url.scheme(), "https" | "http") {
            return Err(RelayConfigError::Invalid(
                "api_base_url must use http or https scheme".to_owned(),
            ));
        }
        Ok(self)
    }

    pub fn resolve_broker_uid(&self) -> Result<Option<u32>, SidecarPeerUidError> {
        resolve_configured_sidecar_expected_peer_uid(
            &self.broker_socket_path,
            SocketEndpoint::Broker,
            self.expected_broker_uid,
        )
    }

    /// Applies optional CLI overrides without clobbering config-file paths when flags are omitted.
    pub fn apply_cli_overrides(
        &mut self,
        cli_socket: Option<PathBuf>,
        cli_broker_socket: Option<PathBuf>,
    ) {
        if let Some(socket) = cli_socket {
            self.socket_path = socket;
        } else if self.socket_path.as_os_str().is_empty() {
            self.socket_path = PathBuf::from(RELAY_SOCKET);
        }

        if let Some(broker_socket) = cli_broker_socket {
            self.broker_socket_path = broker_socket;
        } else if self.broker_socket_path.as_os_str().is_empty() {
            self.broker_socket_path = PathBuf::from(BROKER_SOCKET);
        }
    }
}

#[cfg(test)]
mod tests {
    use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;

    use super::*;

    #[test]
    fn file_config_accepts_and_drops_the_legacy_git_base_url() {
        let current = serde_json::json!({ "lane_user": "root" });
        let legacy =
            serde_json::json!({ "lane_user": "root", "git_base_url": "https://github.com" });
        for json in [current, legacy] {
            let file: RelayFileConfig = serde_json::from_value(json).unwrap();
            let serialized = serde_json::to_value(&file).unwrap();
            assert!(serialized.get("git_base_url").is_none());
            assert!(!file.pr_only);
            let config = RelayConfig::from_file_config(file).unwrap();
            assert_eq!(
                config.api_base_url,
                Url::parse(DEFAULT_GITHUB_API_BASE_URL).unwrap()
            );
        }
    }

    #[test]
    fn cli_overrides_and_default_config_path() {
        let mk = |socket_path: &str, broker_socket_path: &str| RelayConfig {
            socket_path: PathBuf::from(socket_path),
            broker_socket_path: PathBuf::from(broker_socket_path),
            expected_broker_uid: None,
            api_base_url: Url::parse(DEFAULT_GITHUB_API_BASE_URL).unwrap(),
            gh_bin: None,
            uid_map: UidRoleMap::new(),
            protected_branches: default_protected_branches(),
            verify_revocation_with_broker: true,
        };
        for (init_s, init_b, ov_s, ov_b, exp_s, exp_b) in [
            (
                "/custom/run/relay.sock",
                "/custom/run/broker.sock",
                None,
                None,
                "/custom/run/relay.sock",
                "/custom/run/broker.sock",
            ),
            (
                "/custom/run/relay.sock",
                "/custom/run/broker.sock",
                Some("/cli/relay.sock"),
                Some("/cli/broker.sock"),
                "/cli/relay.sock",
                "/cli/broker.sock",
            ),
            ("", "", None, None, RELAY_SOCKET, BROKER_SOCKET),
        ] {
            let mut cfg = mk(init_s, init_b);
            cfg.apply_cli_overrides(ov_s.map(PathBuf::from), ov_b.map(PathBuf::from));
            assert_eq!(cfg.socket_path, PathBuf::from(exp_s));
            assert_eq!(cfg.broker_socket_path, PathBuf::from(exp_b));
        }

        let path = default_config_path(Path::new("/var/lib/foreman-relay"));
        assert_eq!(
            path,
            PathBuf::from("/var/lib/foreman-relay/.config/foreman-relay/relayd.json")
        );
    }

    #[test]
    fn broker_peer_uid_uses_the_effective_socket() {
        let file = serde_json::from_value(serde_json::json!({ "lane_user": "root" })).unwrap();
        let mut cfg = RelayConfig::from_file_config(file).unwrap();
        let default_uid = resolve_sidecar_expected_peer_uid(
            Path::new(BROKER_SOCKET),
            SocketEndpoint::Broker,
            None,
        );
        assert_eq!(cfg.resolve_broker_uid().ok(), default_uid.ok().map(Some));

        cfg.expected_broker_uid = Some(4321);
        assert_eq!(cfg.resolve_broker_uid().unwrap(), Some(4321));

        let dir = tempfile::TempDir::new().unwrap();
        cfg.expected_broker_uid = None;
        cfg.apply_cli_overrides(None, Some(dir.path().join("broker.sock")));
        assert_eq!(cfg.resolve_broker_uid().unwrap(), None);
    }
}
