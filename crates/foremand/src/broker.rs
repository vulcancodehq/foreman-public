//! Capability broker client abstraction for minting and revoking per-lane tokens
//! and querying broker health and rate-limit snapshots.
//!
//! Missing or unreachable broker sockets return retryable [`ForemandError::BrokerUnavailable`].

use std::fmt;
use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_github::InstallationToken;
use foreman_ipc::{BrokerRpcClient, IpcError};
#[cfg(any(test, feature = "test-support"))]
use foreman_ipc::{Clock, SystemClock};
#[cfg(any(test, feature = "test-support"))]
use foreman_protocol::{BrokerPingGeneration, BrokerPingStatus, CapabilitySecret, sign_capability};
pub use foreman_protocol::{
    BrokerPingResult, DEFAULT_BROKER_MAX_FRAME_BYTES, MAX_CAPABILITY_TTL_SECS,
};
use foreman_protocol::{CapClaims, CapabilityAudience, LaneAccount, ProtocolError};
use foreman_runtime::BoxFuture;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ForemandError, ForemandResult};

/// Default per-lane capability token TTL (4 hours).
pub const DEFAULT_LANE_CAP_TTL_SECS: i64 = 14_400;

#[derive(Clone)]
pub struct MintedLaneCapability {
    pub cap_id: Uuid,
    pub token: SecretString,
    pub claims: CapClaims,
}

impl fmt::Debug for MintedLaneCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedLaneCapability")
            .field("cap_id", &self.cap_id)
            .field("token", &"[REDACTED]")
            .field("claims", &self.claims)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct MintLaneCapRequest {
    pub aud: CapabilityAudience,
    pub repo: String,
    pub issue: u64,
    pub attempt_id: Uuid,
    pub account: LaneAccount,
    pub ttl_secs: i64,
}

pub trait BrokerClient: Send + Sync {
    fn control_plane_token<'a>(
        &'a self,
        repo: &'a str,
        _rejected_token_sha256: Option<[u8; 32]>,
    ) -> BoxFuture<'a, ForemandResult<InstallationToken>> {
        Box::pin(async move {
            Err(ForemandError::Broker(format!(
                "no control-plane credentials for {repo}"
            )))
        })
    }

    fn mint_capability(
        &self,
        req: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>>;
    fn revoke_capability(
        &self,
        cap_id: Uuid,
        exp_unix: Option<i64>,
    ) -> BoxFuture<'_, ForemandResult<bool>>;
    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>>;
    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<Value>>;
}

#[derive(Debug, Deserialize)]
struct WireMintedCap {
    token: SecretString,
    claims: CapClaims,
}

#[derive(Debug, Deserialize)]
struct WireRevokeResult {
    revoked: bool,
}

/// Production pooled Unix-socket client talking `foreman-protocol` JSON-RPC to `foreman-brokerd`.
#[derive(Clone)]
pub struct UnixBrokerClient {
    rpc: BrokerRpcClient,
}

impl fmt::Debug for UnixBrokerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixBrokerClient").finish_non_exhaustive()
    }
}

impl UnixBrokerClient {
    pub fn new(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self::with_expected_uid(socket_path, timeout, None)
    }

    /// Creates a pooled broker client verifying the peer UID (`LOCAL_PEERCRED` / `SO_PEERCRED`)
    /// when `expected_broker_uid` is configured.
    pub fn with_expected_uid(
        socket_path: impl Into<PathBuf>,
        timeout: Duration,
        expected_broker_uid: Option<u32>,
    ) -> Self {
        Self {
            rpc: BrokerRpcClient::new(socket_path, timeout, expected_broker_uid),
        }
    }
}

fn map_broker_ipc_err(err: IpcError) -> ForemandError {
    match err {
        IpcError::Connect { path, source } => {
            ForemandError::BrokerUnavailable(format!("connect {}: {source}", path.display()))
        }
        IpcError::Timeout(dur) => {
            ForemandError::BrokerUnavailable(format!("broker RPC timed out after {dur:?}"))
        }
        IpcError::UnexpectedEof => {
            ForemandError::BrokerUnavailable("broker closed connection".to_owned())
        }
        IpcError::Io(e) => ForemandError::BrokerUnavailable(format!("broker transport I/O: {e}")),
        IpcError::Protocol(ProtocolError::Io(e)) => {
            ForemandError::BrokerUnavailable(format!("broker transport I/O: {e}"))
        }
        IpcError::Protocol(ProtocolError::TruncatedFrame { .. }) => {
            ForemandError::BrokerUnavailable("broker truncated frame".to_owned())
        }
        IpcError::Protocol(other) => ForemandError::Protocol(other),
        IpcError::Remote { code, message, .. } => {
            ForemandError::Broker(format!("{code}: {message}"))
        }
        other => ForemandError::Broker(other.to_string()),
    }
}

impl BrokerClient for UnixBrokerClient {
    fn control_plane_token<'a>(
        &'a self,
        repo: &'a str,
        rejected_token_sha256: Option<[u8; 32]>,
    ) -> BoxFuture<'a, ForemandResult<InstallationToken>> {
        Box::pin(async move {
            let params = match rejected_token_sha256 {
                Some(digest) => {
                    json!({"repo": repo, "force_refresh": true, "rejected_token_sha256": digest})
                }
                None => json!({"repo": repo}),
            };
            self.rpc
                .call_typed_idempotent("broker.control_plane_token", params)
                .await
                .map_err(|err| {
                    // Never include raw broker replies or deserialization errors in sync reports.
                    let reason = match err {
                        IpcError::Remote { code, .. } if code == "not_configured" => {
                            "App or owner installation not configured"
                        }
                        IpcError::Remote { code, .. } if code == "repo_not_allowed" => {
                            "repository outside broker allowlist"
                        }
                        IpcError::Remote { code, .. } if code == "forbidden" => {
                            "broker refused caller"
                        }
                        IpcError::Remote { .. } => "installation token issuance failed",
                        _ => {
                            return ForemandError::BrokerUnavailable(format!(
                                "control-plane credentials for {repo} unavailable"
                            ));
                        }
                    };
                    ForemandError::Broker(format!("control-plane credentials for {repo}: {reason}"))
                })
        })
    }

    fn mint_capability(
        &self,
        req: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>> {
        Box::pin(async move {
            let p = json!({
                "aud": req.aud, "repo": req.repo, "issue": req.issue,
                "attempt_id": req.attempt_id, "account": req.account, "ttl_secs": req.ttl_secs,
            });
            let m: WireMintedCap = self
                .rpc
                .call_typed("broker.capability.mint", p)
                .await
                .map_err(map_broker_ipc_err)?;
            Ok(MintedLaneCapability {
                cap_id: m.claims.cap_id,
                token: m.token,
                claims: m.claims,
            })
        })
    }

    fn revoke_capability(
        &self,
        cap_id: Uuid,
        exp_unix: Option<i64>,
    ) -> BoxFuture<'_, ForemandResult<bool>> {
        Box::pin(async move {
            let res: WireRevokeResult = self
                .rpc
                .call_typed_idempotent(
                    "broker.capability.revoke",
                    json!({ "cap_id": cap_id, "exp_unix": exp_unix }),
                )
                .await
                .map_err(map_broker_ipc_err)?;
            Ok(res.revoked)
        })
    }

    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>> {
        Box::pin(async move {
            self.rpc
                .call_typed_idempotent("broker.ping", json!({}))
                .await
                .map_err(map_broker_ipc_err)
        })
    }

    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<Value>> {
        Box::pin(async move {
            self.rpc
                .call_typed_idempotent("broker.rate_limit.snapshot", json!({}))
                .await
                .map_err(map_broker_ipc_err)
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub struct InMemoryBrokerClient {
    secret: CapabilitySecret,
    clock: Arc<dyn Clock>,
    minted: Mutex<Vec<CapClaims>>,
    revoked: Mutex<Vec<Uuid>>,
}

#[cfg(any(test, feature = "test-support"))]
impl fmt::Debug for InMemoryBrokerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryBrokerClient")
            .field("minted", &self.minted)
            .field("revoked", &self.revoked)
            .finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Default for InMemoryBrokerClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl InMemoryBrokerClient {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Self {
            secret: CapabilitySecret::new(key),
            clock,
            minted: Mutex::new(Vec::new()),
            revoked: Mutex::new(Vec::new()),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl BrokerClient for InMemoryBrokerClient {
    fn mint_capability(
        &self,
        req: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>> {
        Box::pin(async move {
            let cap_id = Uuid::new_v4();
            let claims = CapClaims {
                cap_id,
                aud: req.aud,
                repo: req.repo,
                issue: req.issue,
                attempt_id: req.attempt_id,
                account: req.account,
                exp_unix: self.clock.now_unix().saturating_add(req.ttl_secs.max(1)),
            };
            let token = sign_capability(&self.secret, &claims)
                .map_err(|e| ForemandError::Broker(e.to_string()))?;
            self.minted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(claims.clone());
            Ok(MintedLaneCapability {
                cap_id,
                token: SecretString::from(token),
                claims,
            })
        })
    }

    fn revoke_capability(
        &self,
        cap_id: Uuid,
        _exp_unix: Option<i64>,
    ) -> BoxFuture<'_, ForemandResult<bool>> {
        Box::pin(async move {
            let mut g = self.revoked.lock().unwrap_or_else(|e| e.into_inner());
            if !g.contains(&cap_id) {
                g.push(cap_id);
            }
            Ok(true)
        })
    }

    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>> {
        Box::pin(async {
            Ok(BrokerPingResult {
                ping: BrokerPingStatus {
                    status: "ok".to_owned(),
                    generation: BrokerPingGeneration::Number(1.into()),
                    role: "founder".to_owned(),
                },
                telemetry: Default::default(),
            })
        })
    }

    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<Value>> {
        Box::pin(async move { Ok(json!({ "collected_at_unix": 0, "buckets": [] })) })
    }
}

#[cfg(test)]
mod tests {
    use foreman_test_support::MockUnixRpcServer;

    use super::*;

    #[test]
    fn ping_preserves_broker_status_and_telemetry() {
        let wire = json!({
            "status": "degraded",
            "generation": 1,
            "role": "founder",
            "control_plane_app_configured": false,
        });
        let reply = wire.clone();
        let server = MockUnixRpcServer::start("broker.sock", move |op, params| {
            assert_eq!(op, "broker.ping");
            assert_eq!(params, &json!({}));
            Ok(reply.clone())
        });
        let client = UnixBrokerClient::new(&server.socket_path, Duration::MAX);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ping = rt.block_on(client.ping()).unwrap();
        assert_eq!(serde_json::to_value(ping).unwrap(), wire);
    }
}
