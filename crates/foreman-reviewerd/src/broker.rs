//! `broker.sock` v1 framed JSON-RPC client for `PeerRole::Reviewer`,
//! backed by [`foreman_ipc::UnixRpcPool`] with direct zeroized `SecretString` deserialization.

use std::collections::HashMap;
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
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_BROKER_RPC_TIMEOUT: Duration = Duration::from_secs(15);

pub struct BrokerReviewerToken {
    pub token: SecretString,
    pub expires_at: String,
    pub cached: bool,
}

impl fmt::Debug for BrokerReviewerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerReviewerToken")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("cached", &self.cached)
            .finish()
    }
}

pub struct BrokerReviewerCredentials {
    pub env: HashMap<String, SecretString>,
}

impl fmt::Debug for BrokerReviewerCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
        keys.sort_unstable();
        f.debug_struct("BrokerReviewerCredentials")
            .field("env_keys", &keys)
            .finish()
    }
}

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

pub trait ReviewerBrokerClient: CapabilityBroker {
    fn ping(&self) -> BoxFuture<'_, Result<BrokerPingStatus, BrokerClientError>>;
    fn reviewer_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerReviewerToken, BrokerClientError>>;
    fn reviewer_credential(
        &self,
    ) -> BoxFuture<'_, Result<BrokerReviewerCredentials, BrokerClientError>>;
}

pub struct UnixReviewerBrokerClient {
    rpc: BrokerRpcClient,
}

impl UnixReviewerBrokerClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self::with_options(socket_path, DEFAULT_BROKER_RPC_TIMEOUT, None)
    }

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
}

impl CapabilityBroker for UnixReviewerBrokerClient {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.rpc.sync_capability_state()
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.rpc.is_revoked(cap_id)
    }
}

impl ReviewerBrokerClient for UnixReviewerBrokerClient {
    fn ping(&self) -> BoxFuture<'_, Result<BrokerPingStatus, BrokerClientError>> {
        Box::pin(async move {
            let wire = self.rpc.ping_as::<String, String>().await?;
            let generation = Uuid::parse_str(&wire.generation).map_err(|_| {
                BrokerClientError::MalformedResponse("invalid `generation` UUID".to_owned())
            })?;
            if wire.role != "reviewer" {
                return Err(BrokerClientError::MalformedResponse(format!(
                    "broker authenticated unexpected peer role {:?}, expected \"reviewer\"",
                    wire.role
                )));
            }
            Ok(BrokerPingStatus {
                status: wire.status,
                generation,
                role: wire.role,
                workflow_claims_supported: wire.workflow_claims_supported,
            })
        })
    }

    fn reviewer_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerReviewerToken, BrokerClientError>> {
        #[derive(Deserialize)]
        struct WireToken {
            token: SecretString,
            #[serde(default)]
            expires_at: String,
            #[serde(default)]
            cached: bool,
        }
        Box::pin(async move {
            let wire: WireToken = self
                .rpc
                .call_typed_idempotent("broker.reviewer_token", json!({ "repo": repo }))
                .await?;
            let raw = wire.token.expose_secret();
            if raw.is_empty() || raw.contains(['\r', '\n', '\0']) {
                return Err(BrokerClientError::MalformedResponse(
                    "broker.reviewer_token returned invalid token".to_owned(),
                ));
            }
            Ok(BrokerReviewerToken {
                token: wire.token,
                expires_at: wire.expires_at,
                cached: wire.cached,
            })
        })
    }

    fn reviewer_credential(
        &self,
    ) -> BoxFuture<'_, Result<BrokerReviewerCredentials, BrokerClientError>> {
        #[derive(Deserialize)]
        struct WireCreds {
            env: HashMap<String, SecretString>,
        }
        Box::pin(async move {
            let wire: WireCreds = self
                .rpc
                .call_typed_idempotent("broker.reviewer_credential", Value::Null)
                .await?;
            for (k, v) in &wire.env {
                if k.is_empty()
                    || k.contains(['=', '\0', '\r', '\n'])
                    || v.expose_secret().contains('\0')
                {
                    return Err(BrokerClientError::MalformedResponse(format!(
                        "env {k:?} contains invalid characters"
                    )));
                }
            }
            Ok(BrokerReviewerCredentials { env: wire.env })
        })
    }
}
