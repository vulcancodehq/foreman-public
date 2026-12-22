//! Take-out-of-mutex pooled async Unix-domain socket RPC client with direct zeroized deserialization.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_protocol::{
    FrameReader, PROTOCOL_VERSION, ProtocolError, RpcError, RpcRequest, write_json_frame,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::error::IpcError;
use crate::peer::verify_peer_uid;

/// Retry policy for a pooled RPC call after writing the request frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPolicy {
    /// Never retry once a request frame write has been attempted (default; safe for mutations).
    Never,
    /// Retry once on a fresh connection if a reused pooled connection returns EOF/reset.
    Idempotent,
}

/// Configuration for [`UnixRpcPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnixRpcPoolConfig {
    pub max_idle: usize,
    /// Connections idle for this long are dropped instead of reused; zero disables reuse. Keep it
    /// below the server's read timeout.
    pub idle_ttl: Duration,
    pub max_write_frame_bytes: usize,
    pub max_read_frame_bytes: usize,
    pub timeout: Duration,
    pub expected_peer_uid: Option<u32>,
}

impl Default for UnixRpcPoolConfig {
    fn default() -> Self {
        Self {
            max_idle: 8,
            idle_ttl: Duration::from_secs(3),
            max_write_frame_bytes: 256 * 1024,
            max_read_frame_bytes: 256 * 1024,
            timeout: Duration::from_secs(15),
            expected_peer_uid: None,
        }
    }
}

struct PooledConn {
    stream: UnixStream,
    reader: FrameReader,
}

struct IdleConn {
    conn: PooledConn,
    since: Instant,
}

impl IdleConn {
    fn is_expired(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.since) >= ttl
    }
}

struct PoolInner {
    socket_path: PathBuf,
    config: UnixRpcPoolConfig,
    idle: Mutex<Vec<IdleConn>>,
}

fn deserialize_present<'de, T, D>(d: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "R: Deserialize<'de>"))]
struct WireResp<R> {
    v: u32,
    id: Uuid,
    ok: bool,
    #[serde(default, deserialize_with = "deserialize_present")]
    result: Option<R>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    done: Option<bool>,
    #[serde(default)]
    error: Option<RpcError>,
}

fn validate_wire_response<R>(
    resp: WireResp<R>,
    expected_id: Uuid,
) -> Result<Result<R, RpcError>, IpcError> {
    if resp.v != PROTOCOL_VERSION {
        return Err(IpcError::UnsupportedVersion {
            got: resp.v,
            expected: PROTOCOL_VERSION,
        });
    }
    if resp.id != expected_id {
        return Err(IpcError::MismatchedId {
            expected: expected_id,
            actual: resp.id,
        });
    }
    if resp.stream == Some(true) {
        return Err(IpcError::UnexpectedStream);
    }
    if resp.done.is_some() {
        return Err(IpcError::MalformedResponse(
            "non-streaming response included `done`".to_owned(),
        ));
    }
    if resp.ok {
        if resp.error.is_some() {
            return Err(IpcError::MalformedResponse(
                "ok=true response included `error`".to_owned(),
            ));
        }
        resp.result
            .map(Ok)
            .ok_or_else(|| IpcError::MalformedResponse("missing `result`".to_owned()))
    } else {
        if resp.result.is_some() || resp.stream.is_some() {
            return Err(IpcError::MalformedResponse(
                "ok=false response included `result` or `stream`".to_owned(),
            ));
        }
        resp.error
            .map(Err)
            .ok_or_else(|| IpcError::MalformedResponse("missing `error`".to_owned()))
    }
}

/// Clone-cheap pooled async Unix-domain socket RPC client.
#[derive(Clone)]
pub struct UnixRpcPool {
    inner: Arc<PoolInner>,
}

impl UnixRpcPool {
    /// Creates a new connection pool targeting `socket_path`.
    pub fn new(socket_path: PathBuf, config: UnixRpcPoolConfig) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                socket_path,
                config,
                idle: Mutex::new(Vec::with_capacity(config.max_idle.min(16))),
            }),
        }
    }

    /// Returns the configured socket path.
    pub fn socket_path(&self) -> &Path {
        &self.inner.socket_path
    }

    /// Returns the pool configuration.
    pub fn config(&self) -> UnixRpcPoolConfig {
        self.inner.config
    }

    fn pop_live_idle(&self) -> Option<PooledConn> {
        loop {
            let idle = self
                .inner
                .idle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop()?;
            if idle.is_expired(Instant::now(), self.inner.config.idle_ttl) {
                continue;
            }
            let conn = idle.conn;
            let mut probe = [0u8; 1];
            // Only `WouldBlock` means the peer is still open and has sent no unsolicited bytes.
            if matches!(conn.stream.try_read(&mut probe), Err(e) if e.kind() == ErrorKind::WouldBlock)
            {
                return Some(conn);
            }
        }
    }

    fn return_idle(&self, conn: PooledConn) {
        let UnixRpcPoolConfig {
            max_idle, idle_ttl, ..
        } = self.inner.config;
        if max_idle == 0 || idle_ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
        let expired: Vec<_> = idle
            .extract_if(.., |entry| entry.is_expired(now, idle_ttl))
            .collect();
        if idle.len() < max_idle {
            idle.push(IdleConn { conn, since: now });
        }
        drop(idle);
        drop(expired);
    }

    async fn connect_fresh(&self) -> Result<PooledConn, IpcError> {
        let stream = UnixStream::connect(&self.inner.socket_path)
            .await
            .map_err(|source| IpcError::Connect {
                path: self.inner.socket_path.clone(),
                source,
            })?;
        if let Some(expected_uid) = self.inner.config.expected_peer_uid {
            verify_peer_uid(&stream, expected_uid)?;
        }
        Ok(PooledConn {
            stream,
            reader: FrameReader::new(),
        })
    }

    async fn exchange<R: DeserializeOwned>(
        &self,
        mut conn: PooledConn,
        req: &RpcRequest,
    ) -> Result<R, (IpcError, bool)> {
        let cfg = self.inner.config;
        if let Err(err) = write_json_frame(&mut conn.stream, req, cfg.max_write_frame_bytes).await {
            let stale = is_stale_error(&err);
            return Err((err.into(), stale));
        }
        let mut raw = match conn
            .reader
            .read_frame(&mut conn.stream, cfg.max_read_frame_bytes)
            .await
        {
            Ok(Some(raw)) => raw,
            Ok(None) => return Err((IpcError::UnexpectedEof, true)),
            Err(err) => {
                let stale = is_stale_error(&err);
                return Err((err.into(), stale));
            }
        };

        let parsed: Result<WireResp<R>, _> = serde_json::from_slice(&raw);
        raw.zeroize();
        let resp = parsed.map_err(|e| (IpcError::from(e), false))?;

        let result = validate_wire_response(resp, req.id).map_err(|err| (err, false))?;
        self.return_idle(conn);
        result.map_err(|err| (IpcError::from_rpc_error(err), false))
    }

    /// Sends a unary RPC call with explicit timeout and [`RetryPolicy`], deserializing directly
    /// from wire bytes into `R` and zeroizing the raw frame buffer immediately afterward.
    pub async fn call_typed_with_options<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
        retry: RetryPolicy,
    ) -> Result<R, IpcError> {
        let req = RpcRequest::new(op, params);
        let fut = async {
            if let Some(pooled) = self.pop_live_idle() {
                match self.exchange::<R>(pooled, &req).await {
                    Ok(val) => return Ok(val),
                    Err((_, true)) if retry == RetryPolicy::Idempotent => {}
                    Err((err, _)) => return Err(err),
                }
            }
            let fresh = self.connect_fresh().await?;
            self.exchange::<R>(fresh, &req)
                .await
                .map_err(|(err, _)| err)
        };
        match Instant::now().checked_add(timeout) {
            Some(deadline) => timeout_at(deadline, fut)
                .await
                .map_err(|_| IpcError::Timeout(timeout))?,
            None => fut.await,
        }
    }

    /// Sends a non-idempotent unary RPC call and returns its JSON result.
    pub async fn call(&self, op: &str, params: Value) -> Result<Value, IpcError> {
        self.call_typed_with_options(op, params, self.inner.config.timeout, RetryPolicy::Never)
            .await
    }

    /// Sends a non-idempotent unary RPC call with a per-call timeout.
    pub async fn call_with_timeout(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, IpcError> {
        self.call_typed_with_options(op, params, timeout, RetryPolicy::Never)
            .await
    }

    /// Sends an idempotent unary RPC call (retrying once on pooled EOF/reset).
    pub async fn call_idempotent(&self, op: &str, params: Value) -> Result<Value, IpcError> {
        self.call_typed_with_options(
            op,
            params,
            self.inner.config.timeout,
            RetryPolicy::Idempotent,
        )
        .await
    }

    /// Sends a non-idempotent unary RPC call and deserializes the result directly into `R`.
    pub async fn call_typed<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<R, IpcError> {
        self.call_typed_with_options(op, params, self.inner.config.timeout, RetryPolicy::Never)
            .await
    }

    /// Sends a non-idempotent unary RPC call with a per-call timeout and deserializes into `R`.
    pub async fn call_typed_with_timeout<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<R, IpcError> {
        self.call_typed_with_options(op, params, timeout, RetryPolicy::Never)
            .await
    }

    /// Sends an idempotent unary RPC call (retrying once on pooled EOF/reset) and deserializes into `R`.
    pub async fn call_typed_idempotent<R: DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<R, IpcError> {
        self.call_typed_with_options(
            op,
            params,
            self.inner.config.timeout,
            RetryPolicy::Idempotent,
        )
        .await
    }
}

fn is_stale_error(err: &ProtocolError) -> bool {
    matches!(
        err,
        ProtocolError::Io(e) if matches!(
            e.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionAborted
                | ErrorKind::WriteZero
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn returning_a_connection_keeps_only_reusable_ones() {
        let ttl = UnixRpcPoolConfig::default().idle_ttl;
        let within_ttl = ttl - Duration::from_millis(1);
        for (case, idle_ttl, gap, idle_ages) in [
            ("reuse disabled", Duration::ZERO, Duration::ZERO, vec![]),
            (
                "reusable",
                ttl,
                within_ttl,
                vec![within_ttl, Duration::ZERO],
            ),
            ("expired", ttl, ttl, vec![Duration::ZERO]),
        ] {
            let pool = UnixRpcPool::new(
                PathBuf::new(),
                UnixRpcPoolConfig {
                    idle_ttl,
                    ..Default::default()
                },
            );
            let (older, newer) = UnixStream::pair().unwrap();
            let [older, newer] = [older, newer].map(|stream| PooledConn {
                stream,
                reader: FrameReader::new(),
            });
            pool.return_idle(older);
            tokio::time::advance(gap).await;
            pool.return_idle(newer);

            let idle = pool.inner.idle.lock().unwrap();
            let ages: Vec<_> = idle.iter().map(|entry| entry.since.elapsed()).collect();
            assert_eq!(ages, idle_ages, "{case}");
        }
    }
}
