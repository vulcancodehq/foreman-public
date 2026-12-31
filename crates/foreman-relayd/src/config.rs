//! Configuration schema and fail-closed validation for `foreman-relayd`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::{fmt, io};

use foreman_contract::workflow_gate::WorkflowHostRepoPolicy;
use foreman_ipc::peer::{SidecarPeerUidError, resolve_configured_sidecar_expected_peer_uid};
use foreman_ipc::{
    HttpUrlError, TrustedFilePolicy, build_uid_role_map, current_euid, map_trusted_file_error,
    parse_http_url, read_trusted_json,
};
use foreman_protocol::relay::RelayWorkflowRepoPolicy;
use foreman_protocol::{
    BROKER_SOCKET, PeerRole, RELAY_SOCKET, RepoSlug, SocketEndpoint, is_workflow_grant_path,
};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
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
    #[serde(default = "default_protected_branches")]
    pub protected_branches: Vec<String>,
    #[serde(default = "default_true")]
    pub verify_revocation_with_broker: bool,
    #[serde(default)]
    pub workflows: RelayWorkflowsFileConfig,
}

/// Host policy for publishing workflow files, disabled by default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayWorkflowsFileConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "unique_repos")]
    pub repos: BTreeMap<String, RelayWorkflowRepoFileConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayWorkflowRepoFileConfig {
    pub allow_tier1: Vec<String>,
    pub allow_tier2: Vec<String>,
    pub deny: Vec<String>,
    pub allowed_hosted_runners: Vec<String>,
}

pub(crate) fn is_exact_workflow_path(path: &str) -> bool {
    is_workflow_grant_path(path) && !path.contains(['*', '?', '[', ']', '{', '}'])
}

fn unique_repos<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, RelayWorkflowRepoFileConfig>, D::Error> {
    struct UniqueRepos;

    impl<'de> Visitor<'de> for UniqueRepos {
        type Value = BTreeMap<String, RelayWorkflowRepoFileConfig>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of unique repositories")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut repos = BTreeMap::new();
            while let Some((repo, entry)) = map.next_entry()? {
                if repos.insert(repo, entry).is_some() {
                    return Err(A::Error::custom("a workflows repository is repeated"));
                }
            }
            Ok(repos)
        }
    }

    deserializer.deserialize_map(UniqueRepos)
}

/// Validated workflow policies by repository. Empty when workflow publication is disabled.
#[derive(Debug, Clone, Default)]
pub struct RelayWorkflowsConfig(BTreeMap<String, WorkflowHostRepoPolicy>);

impl RelayWorkflowsConfig {
    pub fn from_file_config(file: RelayWorkflowsFileConfig) -> Result<Self, RelayConfigError> {
        if !file.enabled {
            return Ok(Self::default());
        }
        let invalid = |reason: String| Err(RelayConfigError::Invalid(reason));
        if file.repos.is_empty() {
            return invalid("workflows is enabled without any repository".to_owned());
        }
        let mut seen = HashSet::new();
        let mut repos = BTreeMap::new();
        for (repo, entry) in file.repos {
            if RepoSlug::parse(&repo).is_err() || !seen.insert(repo.to_ascii_lowercase()) {
                return invalid(format!(
                    "workflows repository {repo:?} is repeated or is not an owner/repo slug"
                ));
            }
            if entry.allow_tier1.is_empty() && entry.allow_tier2.is_empty() {
                return invalid(format!("workflows for {repo} allows no path"));
            }
            for paths in [&entry.allow_tier1, &entry.allow_tier2, &entry.deny] {
                let mut seen = HashSet::new();
                if let Some(path) = paths
                    .iter()
                    .find(|path| !is_exact_workflow_path(path) || !seen.insert(*path))
                {
                    return invalid(format!(
                        "workflows path {path:?} for {repo} is repeated or is not \
                         an exact .github/workflows/<file>.yml or .yaml"
                    ));
                }
            }
            let runners = &entry.allowed_hosted_runners;
            if (runners.is_empty() && !entry.allow_tier1.is_empty())
                || runners.iter().any(|name| {
                    name.is_empty() || name.contains(|c: char| c.is_whitespace() || c.is_control())
                })
            {
                return invalid(format!(
                    "workflows for {repo} needs valid allowed_hosted_runners names"
                ));
            }
            repos.insert(
                repo,
                WorkflowHostRepoPolicy {
                    allow_tier1: entry.allow_tier1,
                    allow_tier2: entry.allow_tier2,
                    deny: entry.deny,
                    allowed_hosted_runners: entry.allowed_hosted_runners,
                },
            );
        }
        Ok(Self(repos))
    }

    pub fn repo(&self, repo: &str) -> Option<&WorkflowHostRepoPolicy> {
        let mut repos = self.0.iter();
        repos
            .find(|(name, _)| name.eq_ignore_ascii_case(repo))
            .map(|(_, policy)| policy)
    }

    pub fn summary(&self) -> BTreeMap<String, RelayWorkflowRepoPolicy> {
        let summarize = |policy: &WorkflowHostRepoPolicy| RelayWorkflowRepoPolicy {
            allow_tier1: policy.allow_tier1.clone(),
            allow_tier2: policy.allow_tier2.clone(),
            deny: policy.deny.clone(),
        };
        let repos = self.0.iter();
        repos
            .map(|(repo, policy)| (repo.clone(), summarize(policy)))
            .collect()
    }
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
    pub workflows: RelayWorkflowsConfig,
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
            workflows: RelayWorkflowsConfig::from_file_config(file.workflows)?,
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
    fn file_config_defaults_to_github_and_refuses_unknown_keys() {
        let file: RelayFileConfig =
            serde_json::from_value(serde_json::json!({ "lane_user": "root" })).unwrap();
        assert!(!file.pr_only);
        let config = RelayConfig::from_file_config(file).unwrap();
        assert_eq!(
            config.api_base_url,
            Url::parse(DEFAULT_GITHUB_API_BASE_URL).unwrap()
        );

        let unknown =
            serde_json::json!({ "lane_user": "root", "git_base_url": "https://github.com" });
        assert!(serde_json::from_value::<RelayFileConfig>(unknown).is_err());
    }

    #[test]
    fn workflow_policy_is_off_by_default_and_fails_closed() {
        const CI: &str = ".github/workflows/ci.yml";
        let load_raw = |workflows: &str| {
            let file = format!(r#"{{ "lane_user": "root", "workflows": {workflows} }}"#);
            let file = serde_json::from_str::<RelayFileConfig>(&file).ok()?;
            RelayConfig::from_file_config(file).ok()
        };
        let load = |workflows: serde_json::Value| load_raw(&workflows.to_string());
        let valid = serde_json::json!({
            "allow_tier1": [CI], "deny": [CI], "allowed_hosted_runners": ["ubuntu-24.04"]
        });
        let repos = |name: &str, field: &str, value: serde_json::Value| {
            let mut entry = valid.clone();
            entry[field] = value;
            serde_json::json!({ "enabled": true, "repos": { name: entry } })
        };
        for disabled in [
            serde_json::json!({}),
            serde_json::json!({ "enabled": false, "repos": { "*": {} } }),
        ] {
            assert!(load(disabled).unwrap().workflows.summary().is_empty());
        }
        let config = load(repos("Acme/App", "allow_tier2", serde_json::json!([]))).unwrap();
        assert!(config.workflows.repo("acme/app").is_some());
        assert!(config.workflows.repo("acme/other").is_none());
        let denies = format!(r#""deny": ["{CI}"]"#);
        let allows = format!(r#""allow_tier2": ["{CI}"]"#);
        for (entries, accepted) in [
            (format!(r#""a/b": {{ {allows}, {denies} }}"#), true),
            (
                format!(r#""a/b": {{ {allows}, {denies} }}, "a/b": {{ {allows} }}"#),
                false,
            ),
            (
                format!(r#""a/b": {{ {allows}, {denies} }}, "A/b": {{ {allows} }}"#),
                false,
            ),
            (
                format!(r#""a/b": {{ {allows}, {denies}, "deny": [] }}"#),
                false,
            ),
        ] {
            let workflows = format!(r#"{{ "enabled": true, "repos": {{ {entries} }} }}"#);
            assert_eq!(load_raw(&workflows).is_some(), accepted, "{entries}");
        }
        for (names, accepted) in [(["A/B", "c/d"], true), (["A/B", "a/b"], false)] {
            let entry = RelayWorkflowRepoFileConfig {
                allow_tier2: vec![CI.to_owned()],
                ..Default::default()
            };
            let file = RelayWorkflowsFileConfig {
                enabled: true,
                repos: names.map(|name| (name.to_owned(), entry.clone())).into(),
            };
            let config = RelayWorkflowsConfig::from_file_config(file);
            assert_eq!(config.is_ok(), accepted, "{names:?}");
        }
        for (field, name) in ["allow_tier1", "allow_tier2", "deny"]
            .into_iter()
            .flat_map(|field| ["*", "c?", "[c]i", "{ci,cd}"].map(|name| (field, name)))
        {
            let path = format!(".github/workflows/{name}.yml");
            let policy = repos("acme/app", field, serde_json::json!([path]));
            assert!(load(policy).is_none(), "{field} {path}");
        }
        for refused in [
            serde_json::json!({ "enabled": true }),
            serde_json::json!({ "enabled": true, "wildcard": true }),
            serde_json::json!({ "enabled": true, "repos": { "acme/app": {} } }),
            repos("*", "deny", serde_json::json!([])),
            repos("acme/*", "deny", serde_json::json!([])),
            repos("acme/app", "allow", serde_json::json!([CI])),
            repos("acme/app", "allow_tier1", serde_json::json!([CI, CI])),
            repos(
                "acme/app",
                "allow_tier2",
                serde_json::json!([".GITHUB/WORKFLOWS/ci.yml"]),
            ),
            repos(
                "acme/app",
                "deny",
                serde_json::json!([".github/workflows/../ci.yml"]),
            ),
            repos("acme/app", "allowed_hosted_runners", serde_json::json!([])),
            repos(
                "acme/app",
                "allowed_hosted_runners",
                serde_json::json!([""]),
            ),
        ] {
            assert!(load(refused.clone()).is_none(), "{refused}");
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
            workflows: RelayWorkflowsConfig::default(),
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
