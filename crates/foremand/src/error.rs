//! Structured error types for `foremand` with zero secret leakage.

use std::net::SocketAddr;
use std::path::PathBuf;

use foreman_git::GitError;
use foreman_github::GitHubError;
pub use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_NOT_FOUND,
    ERR_OUTSIDE_GOAL, ERR_PR_ONLY, ERR_UNKNOWN_OP,
};
use foreman_protocol::{LaneState, ProtocolError, RepoSlugError, RpcError};
use foreman_runtime::RuntimeError;
use foreman_store::StoreError;
use thiserror::Error;

pub const ERR_NOT_IMPLEMENTED: &str = "not_implemented";
pub const ERR_CONFLICT: &str = "conflict";
pub const ERR_INVALID_STATE: &str = "invalid_state";
pub const ERR_UNAVAILABLE: &str = "unavailable";

#[derive(Debug, Error)]
pub enum ForemandError {
    #[error("invalid daemon configuration: {reason}")]
    InvalidConfig { reason: String },
    #[error("webhook bind address {addr} is not loopback")]
    NonLoopbackWebhookBind { addr: SocketAddr },
    #[error("socket {path} is already held by another foremand instance")]
    SocketInUse { path: PathBuf },
    #[error("lane identity violation: {reason}")]
    LaneIdentity { reason: String },
    #[error("workspace provisioning failed: {reason}")]
    WorkspaceProvision { reason: String },
    #[error(transparent)]
    WorkspaceEntryExists(Box<ForemandError>),
    #[error("launch failed for {repo}:\n{failures}")]
    LaunchFailed { repo: String, failures: String },
    #[error("not found: {entity} {key}")]
    NotFound { entity: &'static str, key: String },
    #[error("invalid parameters: {0}")]
    InvalidParams(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("{0}")]
    OutsideGoal(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Refused because `disable_auto_merge` is set.
    #[error("PR-only mode: {0}")]
    PrOnly(String),
    #[error("concurrency limit: {message}")]
    ConcurrencyLimit {
        message: String,
        retry_at: Option<i64>,
    },
    #[error("operation {op:?} is not implemented")]
    NotImplemented { op: String },
    #[error("invalid lane transition for {attempt_id}: {from} -> {to}")]
    InvalidLaneState {
        attempt_id: String,
        from: LaneState,
        to: LaneState,
    },
    #[error("capability broker unavailable: {0}")]
    BrokerUnavailable(String),
    #[error("capability broker error: {0}")]
    Broker(String),
    #[error("planning error: {0}")]
    Plan(String),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("git error: {0}")]
    Git(#[from] GitError),
    #[error("github error: {0}")]
    GitHub(#[from] GitHubError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("I/O error at {path}: {source}")]
    IoPath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    SerdeJson(#[from] serde_json::Error),
    #[error("YAML parse error: {0}")]
    SerdeYaml(#[from] serde_yaml_ng::Error),
    #[error("task join error: {0}")]
    TaskJoin(String),
}

impl ForemandError {
    /// Returns `true` when the failure is transient and safe to retry (e.g. broker not up yet).
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::BrokerUnavailable(_))
    }

    /// Converts this error into a bounded wire [`RpcError`] without leaking secrets.
    pub fn to_rpc_error(&self) -> RpcError {
        match self {
            Self::InvalidParams(m) | Self::Plan(m) => RpcError::new(ERR_INVALID_PARAMS, m.clone()),
            Self::InvalidConfig { reason } => RpcError::new(ERR_INVALID_PARAMS, reason.clone()),
            Self::LaneIdentity { reason } => RpcError::new(ERR_FORBIDDEN, reason.clone()),
            Self::SocketInUse { path } => {
                RpcError::new(ERR_CONFLICT, format!("socket {} is in use", path.display()))
            }
            Self::NotFound { entity, key } | Self::Store(StoreError::NotFound { entity, key }) => {
                RpcError::new(ERR_NOT_FOUND, format!("{entity} {key} not found"))
            }
            Self::Conflict(m) => RpcError::new(ERR_CONFLICT, m.clone()),
            Self::Store(err @ StoreError::LaneProcessRecorded { .. }) => {
                RpcError::new(ERR_CONFLICT, err.to_string())
            }
            Self::OutsideGoal(m) => RpcError::new(ERR_OUTSIDE_GOAL, m.clone()),
            Self::PrOnly(m) => RpcError::new(ERR_PR_ONLY, m.clone()),
            Self::Forbidden(m) => RpcError::new(ERR_FORBIDDEN, m.clone()),
            Self::ConcurrencyLimit { message, retry_at } => match retry_at {
                Some(ts) => RpcError::with_retry_at(ERR_CONCURRENCY_LIMIT, message.clone(), *ts),
                None => RpcError::new(ERR_CONCURRENCY_LIMIT, message.clone()),
            },
            Self::NotImplemented { op } => RpcError::new(
                ERR_NOT_IMPLEMENTED,
                format!("operation {op} not implemented"),
            ),
            Self::BrokerUnavailable(m) => RpcError::new(ERR_UNAVAILABLE, m.clone()),
            Self::InvalidLaneState {
                attempt_id,
                from,
                to,
            }
            | Self::Store(StoreError::InvalidLaneTransition {
                attempt_id,
                from,
                to,
            }) => RpcError::new(
                ERR_INVALID_STATE,
                format!("cannot transition {attempt_id}: {from} -> {to}"),
            ),
            Self::Git(GitError::InvalidRepoSlug { .. } | GitError::InvalidSha { .. }) => {
                RpcError::new(ERR_INVALID_PARAMS, self.to_string())
            }
            other => RpcError::new(ERR_INTERNAL, other.to_string()),
        }
    }
}

impl From<RepoSlugError> for ForemandError {
    fn from(err: RepoSlugError) -> Self {
        Self::Git(err.into())
    }
}

pub type ForemandResult<T> = Result<T, ForemandError>;
