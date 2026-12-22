use std::path::PathBuf;
use std::time::Duration;

use foreman_protocol::{BrokerPingStatus, DEFAULT_BROKER_MAX_FRAME_BYTES};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{IpcError, UnixRpcPool, UnixRpcPoolConfig};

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
