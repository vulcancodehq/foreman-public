//! `broker.sock` v1 framed JSON-RPC client for `PeerRole::Qa`,
//! backed by [`foreman_ipc::UnixRpcPool`] with direct zeroized `SecretString` deserialization.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub use foreman_ipc::{BoxFuture, CapabilityBroker, CapabilitySyncState, RevocationCheck};
use foreman_ipc::{BrokerRpcClient, IpcError, UnixRpcPool, UnixRpcPoolConfig};
pub use foreman_protocol::{
    BrokerPingStatus, DEFAULT_BROKER_MAX_FRAME_BYTES as BROKER_MAX_FRAME_BYTES,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

pub type BrokerResult<T> = Result<T, BrokerClientError>;
pub const DEFAULT_BROKER_RPC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
pub struct BrokerToken {
    pub token: SecretString,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub app_id: Option<u64>,
    #[serde(default)]
    pub app_slug: Option<String>,
}

impl BrokerToken {
    pub(crate) fn app_slug_for(&self, app_id: u64) -> Option<&str> {
        self.app_slug
            .as_deref()
            .filter(|_| self.app_id == Some(app_id))
    }
}

impl fmt::Debug for BrokerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerToken")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("cached", &self.cached)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum BrokerClientError {
    #[error("Unix socket I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] foreman_protocol::ProtocolError),
    #[error("peer UID mismatch: expected {expected}, got {actual}")]
    PeerUidMismatch { expected: u32, actual: u32 },
    #[error("RPC timed out after {0:?}")]
    Timeout(Duration),
    #[error("RPC error ({code}): {message}")]
    Rpc { code: String, message: String },
    #[error("malformed response: {0}")]
    MalformedResponse(String),
}

impl BrokerClientError {
    pub(crate) fn is_qa_app_unconfigured(&self) -> bool {
        let Self::Rpc { code, message } = self else {
            return false;
        };
        match code.as_str() {
            "repo_not_allowed" => true,
            "not_configured" => matches!(
                message.as_str(),
                "qa_app is not configured"
                    | "no qa_app installation_id configured for repository owner"
            ),
            "token_issue_failed" => message
                .strip_prefix(
                    "upstream GitHub token minting failed (status Some(422)): GitHub API error (HTTP 422): ",
                )
                .is_some_and(|reason| {
                    let reason = reason.trim().trim_end_matches('.');
                    reason.eq_ignore_ascii_case("repository not accessible")
                        || reason.eq_ignore_ascii_case(
                            "There is at least one repository that does not exist or is not accessible to the parent installation",
                        )
                }),
            _ => false,
        }
    }
}

impl From<IpcError> for BrokerClientError {
    fn from(err: IpcError) -> Self {
        match err {
            IpcError::PeerUidMismatch { expected, actual } => {
                Self::PeerUidMismatch { expected, actual }
            }
            IpcError::Timeout(d) => Self::Timeout(d),
            IpcError::Remote { code, message, .. } => Self::Rpc { code, message },
            IpcError::Protocol(p) => Self::Protocol(p),
            IpcError::Io(e) | IpcError::Connect { source: e, .. } => Self::Io(e),
            other => Self::MalformedResponse(other.to_string()),
        }
    }
}

pub trait QaBrokerClient: CapabilityBroker {
    fn ping(&self) -> BoxFuture<'_, BrokerResult<BrokerPingStatus>>;
    fn qa_token<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, BrokerResult<BrokerToken>>;
    fn qa_evidence_token<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, BrokerResult<BrokerToken>>;
    fn qa_evidence_read_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, BrokerResult<BrokerToken>>;
}

pub struct UnixQaBrokerClient {
    rpc: BrokerRpcClient,
}

impl UnixQaBrokerClient {
    pub fn with_options(
        socket_path: impl Into<PathBuf>,
        timeout: Duration,
        expected_broker_uid: Option<u32>,
    ) -> Self {
        let cfg = UnixRpcPoolConfig {
            max_idle: 4,
            max_write_frame_bytes: BROKER_MAX_FRAME_BYTES,
            max_read_frame_bytes: BROKER_MAX_FRAME_BYTES,
            timeout,
            expected_peer_uid: expected_broker_uid,
            ..UnixRpcPoolConfig::default()
        };
        Self {
            rpc: BrokerRpcClient::from_pool(UnixRpcPool::new(socket_path.into(), cfg)),
        }
    }

    async fn request_token(&self, op: &'static str, repo: &str) -> BrokerResult<BrokerToken> {
        let tok: BrokerToken = self
            .rpc
            .call_typed_idempotent(op, json!({ "repo": repo }))
            .await?;
        let raw = tok.token.expose_secret();
        if raw.is_empty() || raw.contains(['\r', '\n', '\0']) {
            return Err(BrokerClientError::MalformedResponse(format!(
                "{op} invalid token"
            )));
        }
        Ok(tok)
    }
}

impl CapabilityBroker for UnixQaBrokerClient {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.rpc.sync_capability_state()
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.rpc.is_revoked(cap_id)
    }
}

impl QaBrokerClient for UnixQaBrokerClient {
    fn ping(&self) -> BoxFuture<'_, BrokerResult<BrokerPingStatus>> {
        Box::pin(async move {
            let st = self.rpc.ping().await?;
            if st.role != "qa" {
                return Err(BrokerClientError::MalformedResponse(format!(
                    "unexpected broker.ping status={:?} role={:?}",
                    st.status, st.role
                )));
            }
            Ok(st)
        })
    }

    fn qa_token<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async move { self.request_token("broker.qa_token", repo).await })
    }
    fn qa_evidence_token<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async move { self.request_token("broker.qa_evidence_token", repo).await })
    }
    fn qa_evidence_read_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async move {
            self.request_token("broker.qa_evidence_read_token", repo)
                .await
        })
    }
}
