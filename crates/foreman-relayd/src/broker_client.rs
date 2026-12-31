//! Broker client trait and pooled Unix-socket adapter (`foreman_ipc::UnixRpcPool`) used by
//! `foreman-relayd` to obtain repository-scoped lane tokens and synchronize capability state.

use std::path::PathBuf;
use std::time::Duration;

pub use foreman_ipc::{BoxFuture, CapabilityBroker, CapabilitySyncState, RevocationCheck};
use foreman_ipc::{BrokerRpcClient, IpcError};
pub use foreman_protocol::DEFAULT_BROKER_MAX_FRAME_BYTES as BROKER_MAX_FRAME_BYTES;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

/// Default per-RPC timeout when talking to `foreman-brokerd`.
pub const DEFAULT_BROKER_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Installation token fetched from `foreman-brokerd`.
#[derive(Debug)]
pub struct BrokerLaneToken {
    pub token: SecretString,
    pub expires_at: String,
    pub installation_id: Option<u64>,
}

/// Errors returned while communicating with `foreman-brokerd`.
#[derive(Debug, Error)]
pub enum BrokerClientError {
    #[error("broker Unix socket I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("broker protocol error: {0}")]
    Protocol(#[from] foreman_protocol::ProtocolError),

    #[error("broker peer UID mismatch: expected {expected}, got {actual}")]
    PeerUidMismatch { expected: u32, actual: u32 },

    #[error("broker RPC timed out after {0:?}")]
    Timeout(Duration),

    #[error("broker returned RPC error ({code}): {message}")]
    Rpc { code: String, message: String },

    #[error("broker returned malformed response: {0}")]
    MalformedResponse(String),
}

impl From<IpcError> for BrokerClientError {
    fn from(err: IpcError) -> Self {
        match err {
            IpcError::Io(e)
            | IpcError::Connect { source: e, .. }
            | IpcError::IoPath { source: e, .. } => Self::Io(e),
            IpcError::Protocol(e) => Self::Protocol(e),
            IpcError::PeerUidMismatch { expected, actual } => {
                Self::PeerUidMismatch { expected, actual }
            }
            IpcError::Timeout(d) => Self::Timeout(d),
            IpcError::Remote { code, message, .. } => Self::Rpc { code, message },
            other => Self::MalformedResponse(other.to_string()),
        }
    }
}

/// Async client interface from `foreman-relayd` to `foreman-brokerd`.
pub trait BrokerTokenClient: CapabilityBroker {
    fn fetch_lane_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>>;

    /// Fetches the token that may write workflow files.
    fn fetch_workflow_push_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>>;

    /// Fetches the token that may merge a pull request that changes workflow files.
    fn fetch_workflow_merge_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>>;
}

/// Production pooled Unix-socket RPC client backed by [`foreman_ipc::UnixRpcPool`].
#[derive(Clone)]
pub struct UnixBrokerClient {
    rpc: BrokerRpcClient,
}

impl UnixBrokerClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self::with_options(socket_path, DEFAULT_BROKER_RPC_TIMEOUT, None)
    }

    pub fn with_options(
        socket_path: impl Into<PathBuf>,
        timeout: Duration,
        expected_broker_uid: Option<u32>,
    ) -> Self {
        Self {
            rpc: BrokerRpcClient::new(socket_path, timeout, expected_broker_uid),
        }
    }

    /// Sends `broker.ping` over the pooled connection and returns the broker generation UUID.
    pub async fn ping(&self) -> Result<Uuid, BrokerClientError> {
        let wire = self.rpc.ping_as::<Uuid, Option<IgnoredAny>>().await?;
        Ok(wire.generation)
    }

    async fn fetch_token(
        &self,
        op: &str,
        repo: &str,
    ) -> Result<BrokerLaneToken, BrokerClientError> {
        let wire: WireLaneToken = self
            .rpc
            .call_typed_idempotent(op, json!({ "repo": repo }))
            .await?;
        let raw = wire.token.expose_secret();
        if raw.is_empty() || raw.contains(['\r', '\n', '\0']) {
            return Err(BrokerClientError::MalformedResponse(format!(
                "{op} response missing valid token"
            )));
        }
        Ok(BrokerLaneToken {
            token: wire.token,
            expires_at: wire.expires_at,
            installation_id: wire.installation_id,
        })
    }
}

#[derive(Deserialize)]
struct WireLaneToken {
    token: SecretString,
    #[serde(default)]
    expires_at: String,
    #[serde(default)]
    installation_id: Option<u64>,
}

impl BrokerTokenClient for UnixBrokerClient {
    fn fetch_lane_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        Box::pin(self.fetch_token("broker.lane_token", repo))
    }

    fn fetch_workflow_push_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        Box::pin(self.fetch_token("broker.workflow_push_token", repo))
    }

    fn fetch_workflow_merge_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        Box::pin(self.fetch_token("broker.workflow_merge_token", repo))
    }
}

impl CapabilityBroker for UnixBrokerClient {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.rpc.sync_capability_state()
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.rpc.is_revoked(cap_id)
    }
}
