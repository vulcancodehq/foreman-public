use std::path::PathBuf;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use foreman_protocol::{BrokerPingStatus, CapabilitySecret, DEFAULT_BROKER_MAX_FRAME_BYTES};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::capability_verifier::{CapabilityBroker, CapabilitySyncState, RevocationCheck};
use crate::{BoxFuture, IpcError, UnixRpcPool, UnixRpcPoolConfig};

const REVOCATION_PAGE_LIMIT: usize = 500;
const MAX_GENERATION_RETRIES: usize = 3;

/// Pooled broker RPC transport. Uses the broker frame limit for requests and responses.
#[derive(Clone)]
pub struct BrokerRpcClient {
    pool: UnixRpcPool,
}

impl BrokerRpcClient {
    pub fn new(
        path: impl Into<PathBuf>,
        timeout: Duration,
        expected_peer_uid: Option<u32>,
    ) -> Self {
        Self::from_pool(UnixRpcPool::new(
            path.into(),
            UnixRpcPoolConfig {
                max_read_frame_bytes: DEFAULT_BROKER_MAX_FRAME_BYTES,
                max_write_frame_bytes: DEFAULT_BROKER_MAX_FRAME_BYTES,
                timeout,
                expected_peer_uid,
                ..UnixRpcPoolConfig::default()
            },
        ))
    }

    pub fn from_pool(pool: UnixRpcPool) -> Self {
        Self { pool }
    }

    pub async fn ping(&self) -> Result<BrokerPingStatus, IpcError> {
        self.ping_as().await
    }

    /// Reads a ping for a caller with a different wire representation of generation or role.
    pub async fn ping_as<G, R>(&self) -> Result<BrokerPingStatus<G, R>, IpcError>
    where
        G: DeserializeOwned,
        R: DeserializeOwned,
    {
        let ping: BrokerPingStatus<G, R> = self
            .call_typed_idempotent("broker.ping", Value::Null)
            .await?;
        if ping.status != "ok" {
            return Err(IpcError::MalformedResponse(format!(
                "unexpected broker.ping status {:?}",
                ping.status
            )));
        }
        Ok(ping)
    }

    /// Sends a typed call with no replay after a write has been attempted.
    pub async fn call_typed<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<R, IpcError> {
        self.pool.call_typed(op, params).await
    }

    /// A reused connection that fails with EOF or reset can be retried once on a fresh socket.
    pub async fn call_typed_idempotent<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<R, IpcError> {
        self.pool.call_typed_idempotent(op, params).await
    }
}

#[derive(Deserialize)]
struct WireSyncSecret {
    generation: Uuid,
    secret_b64: SecretString,
}

#[derive(Deserialize)]
struct WireRevocationsPage {
    generation: Uuid,
    revocations: Vec<Uuid>,
    #[serde(default)]
    next_cursor: Option<usize>,
}

fn decode_capability_secret(encoded: &SecretString) -> Result<CapabilitySecret, IpcError> {
    let raw = URL_SAFE_NO_PAD
        .decode(encoded.expose_secret())
        .map(Zeroizing::new)
        .map_err(|_| IpcError::MalformedResponse("invalid base64 in secret_b64".to_owned()))?;
    CapabilitySecret::from_slice(&raw)
        .map_err(|_| IpcError::MalformedResponse("invalid capability secret length".to_owned()))
}

impl BrokerRpcClient {
    async fn revocations_unless_restarted(
        &self,
        generation: Uuid,
    ) -> Result<Option<Vec<Uuid>>, IpcError> {
        let mut revoked = Vec::new();
        let mut cursor = 0usize;
        loop {
            let page: WireRevocationsPage = self
                .call_typed_idempotent(
                    "broker.capability.revocations",
                    json!({ "cursor": cursor, "limit": REVOCATION_PAGE_LIMIT }),
                )
                .await?;
            if page.generation != generation {
                return Ok(None);
            }
            revoked.extend(page.revocations);
            match page.next_cursor {
                Some(next) if next > cursor => cursor = next,
                Some(_) => {
                    return Err(IpcError::MalformedResponse(
                        "revocations `next_cursor` did not advance".to_owned(),
                    ));
                }
                None => return Ok(Some(revoked)),
            }
        }
    }
}

impl CapabilityBroker for BrokerRpcClient {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        Box::pin(async move {
            for _ in 0..MAX_GENERATION_RETRIES {
                let sync: WireSyncSecret = self
                    .call_typed_idempotent("broker.capability.sync_secret", Value::Null)
                    .await?;
                let secret = decode_capability_secret(&sync.secret_b64)?;
                if let Some(revoked_cap_ids) =
                    self.revocations_unless_restarted(sync.generation).await?
                {
                    return Ok(CapabilitySyncState {
                        generation: sync.generation,
                        secret,
                        revoked_cap_ids,
                    });
                }
            }
            Err(IpcError::MalformedResponse(
                "broker generation changed repeatedly during revocation sync".to_owned(),
            ))
        })
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        Box::pin(async move {
            self.call_typed_idempotent("broker.capability.is_revoked", json!({ "cap_id": cap_id }))
                .await
        })
    }
}
