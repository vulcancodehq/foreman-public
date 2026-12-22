//! Broker client trait and pooled Unix-socket adapter (`foreman_ipc::UnixRpcPool`) used by
//! `foreman-relayd` to obtain repository-scoped lane tokens and synchronize capability state.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use foreman_ipc::{BrokerRpcClient, IpcError};
use foreman_protocol::CapabilitySecret;
pub use foreman_protocol::DEFAULT_BROKER_MAX_FRAME_BYTES as BROKER_MAX_FRAME_BYTES;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroize;

/// Heap-allocated `Send` future alias used by dyn-compatible async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default per-RPC timeout when talking to `foreman-brokerd`.
pub const DEFAULT_BROKER_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Installation token fetched from `foreman-brokerd` (`broker.lane_token`).
#[derive(Debug)]
pub struct BrokerLaneToken {
    pub token: SecretString,
    pub expires_at: String,
    pub installation_id: Option<u64>,
}

/// Capability verification key, broker generation, and revocation snapshot synced from
/// `foreman-brokerd`.
#[derive(Debug)]
pub struct CapabilitySyncState {
    pub generation: Uuid,
    pub secret: CapabilitySecret,
    pub revocation_version: u64,
    pub revoked_cap_ids: Vec<Uuid>,
}

/// Revocation status and current broker generation returned by `broker.capability.is_revoked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevocationCheck {
    pub generation: Uuid,
    pub revoked: bool,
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
pub trait BrokerTokenClient: Send + Sync {
    fn fetch_lane_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>>;

    fn sync_capability_state(
        &self,
    ) -> BoxFuture<'_, Result<CapabilitySyncState, BrokerClientError>>;

    fn is_revoked(&self, cap_id: Uuid)
    -> BoxFuture<'_, Result<RevocationCheck, BrokerClientError>>;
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
}

#[derive(Deserialize)]
struct WireLaneToken {
    token: SecretString,
    #[serde(default)]
    expires_at: String,
    #[serde(default)]
    installation_id: Option<u64>,
}

#[derive(Deserialize)]
struct WireSyncSecret {
    generation: Uuid,
    secret_b64: SecretString,
    #[serde(default)]
    revocation_version: u64,
}

#[derive(Deserialize)]
struct WireRevocationsPage {
    generation: Uuid,
    #[serde(default)]
    revocation_version: Option<u64>,
    revocations: Vec<Uuid>,
    #[serde(default)]
    next_cursor: Option<usize>,
}

#[derive(Deserialize)]
struct WireIsRevoked {
    generation: Uuid,
    revoked: bool,
}

impl BrokerTokenClient for UnixBrokerClient {
    fn fetch_lane_token<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        Box::pin(async move {
            let wire: WireLaneToken = self
                .rpc
                .call_typed_idempotent("broker.lane_token", json!({ "repo": repo }))
                .await?;
            let raw = wire.token.expose_secret();
            if raw.is_empty() || raw.contains(['\r', '\n', '\0']) {
                return Err(BrokerClientError::MalformedResponse(
                    "broker.lane_token response missing valid token".to_owned(),
                ));
            }
            Ok(BrokerLaneToken {
                token: wire.token,
                expires_at: wire.expires_at,
                installation_id: wire.installation_id,
            })
        })
    }

    fn sync_capability_state(
        &self,
    ) -> BoxFuture<'_, Result<CapabilitySyncState, BrokerClientError>> {
        Box::pin(async move {
            const PAGE_LIMIT: usize = 500;
            const MAX_GENERATION_RETRIES: usize = 3;

            'outer: for _ in 0..MAX_GENERATION_RETRIES {
                let sync: WireSyncSecret = self
                    .rpc
                    .call_typed_idempotent("broker.capability.sync_secret", Value::Null)
                    .await?;
                let mut raw = URL_SAFE_NO_PAD
                    .decode(sync.secret_b64.expose_secret())
                    .map_err(|_| {
                        BrokerClientError::MalformedResponse(
                            "invalid base64 in secret_b64".to_owned(),
                        )
                    })?;
                let secret = CapabilitySecret::from_slice(&raw).map_err(|_| {
                    raw.zeroize();
                    BrokerClientError::MalformedResponse(
                        "invalid capability secret length".to_owned(),
                    )
                })?;
                raw.zeroize();

                let mut revocation_version = sync.revocation_version;
                let mut revoked_cap_ids = Vec::new();
                let mut cursor = 0usize;

                loop {
                    let page: WireRevocationsPage = self
                        .rpc
                        .call_typed_idempotent(
                            "broker.capability.revocations",
                            json!({ "cursor": cursor, "limit": PAGE_LIMIT }),
                        )
                        .await?;
                    if page.generation != sync.generation {
                        continue 'outer;
                    }
                    if let Some(v) = page.revocation_version {
                        revocation_version = v;
                    }
                    revoked_cap_ids.extend(page.revocations);

                    match page.next_cursor {
                        Some(next) if next > cursor => cursor = next,
                        Some(_) => {
                            return Err(BrokerClientError::MalformedResponse(
                                "revocations `next_cursor` did not advance".to_owned(),
                            ));
                        }
                        None => break,
                    }
                }

                return Ok(CapabilitySyncState {
                    generation: sync.generation,
                    secret,
                    revocation_version,
                    revoked_cap_ids,
                });
            }

            Err(BrokerClientError::MalformedResponse(
                "broker generation changed repeatedly during revocation sync".to_owned(),
            ))
        })
    }

    fn is_revoked(
        &self,
        cap_id: Uuid,
    ) -> BoxFuture<'_, Result<RevocationCheck, BrokerClientError>> {
        Box::pin(async move {
            let wire: WireIsRevoked = self
                .rpc
                .call_typed_idempotent("broker.capability.is_revoked", json!({ "cap_id": cap_id }))
                .await?;
            Ok(RevocationCheck {
                generation: wire.generation,
                revoked: wire.revoked,
            })
        })
    }
}
