//! Unix-domain socket server and capability-enforced RPC dispatcher for `foreman-relayd`.
//!
//! Lane peers may invoke allowlisted GraphQL and GitHub CLI operations with valid capabilities.
//! The founder peer may invoke only `relay.ping` and `relay.restart`.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STD};
use foreman_github::RateLimitGovernor;
use foreman_ipc::privilege::BoundUnixSocket;
use foreman_ipc::server::{
    BoxFuture as IpcBoxFuture, RpcAction, RpcConnection, RpcHandler, UnixRpcDaemonServer,
    UnixRpcServerConfig,
};
use foreman_ipc::{IpcError, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials};
use foreman_protocol::relay::{
    GH_EXEC_TIMEOUT_SECS, MAX_GH_OUTPUT_BYTES, MAX_GH_STDIN_BYTES, RelayGhResult,
};
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilityError, CapabilitySecret, ExpectedBinding, LaneAccount,
    MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES, PeerRole, RepoSlug, RestartAck, RpcError,
    RpcRequest, RpcResponse, verify_capability,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell, watch};
use uuid::Uuid;

use crate::allowlist::{AllowlistError, validate_graphql_request, validate_repo_slug};
use crate::broker_client::{BrokerClientError, BrokerLaneToken, BrokerTokenClient};
use crate::config::RelayConfig;
use crate::gh_allowlist;
use crate::gh_exec::{GhRunError, GhRunner, ProcessGhRunner};
use crate::peer::{Clock, SystemClock, is_connection_allowed, lane_account_for_role};
use crate::proxy::{GraphqlCall, ProxyError, ScrubbedResponse, UpstreamProxy, scrub_bytes};

pub use foreman_protocol::{ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_INVALID_PARAMS, ERR_UNKNOWN_OP};

const RESTART_OP: &str = "relay.restart";

/// Fallback lifetime for revocations synced without an explicit expiry.
pub use foreman_protocol::MAX_CAPABILITY_TTL_SECS as DEFAULT_REVOKED_CAP_TTL_SECS;

/// Canonical RPC error code returned when capability verification fails.
pub const ERR_UNAUTHORIZED_CAPABILITY: &str = "unauthorized_capability";

/// Canonical RPC error code returned when a capability token has been revoked.
pub const ERR_CAPABILITY_REVOKED: &str = "capability_revoked";

/// Canonical RPC error code returned when a request violates a relay allowlist.
pub const ERR_DISALLOWED_OPERATION: &str = "disallowed_operation";

/// Canonical RPC error code returned when the upstream GitHub proxy fails.
pub const ERR_UPSTREAM_ERROR: &str = "upstream_error";

/// Canonical RPC error code returned when a GraphQL request or response exceeds size caps.
pub const ERR_PAYLOAD_TOO_LARGE: &str = "payload_too_large";

/// Default maximum concurrent connections across all peers.
pub const DEFAULT_RELAY_MAX_CONNECTIONS: usize = 256;

/// Default maximum concurrent connections from a single UID.
pub const DEFAULT_RELAY_MAX_CONNECTIONS_PER_UID: usize = 128;

/// Default maximum outgoing RPC response frame size (16 MiB control frame ceiling).
pub const DEFAULT_RELAY_MAX_RESPONSE_FRAME_BYTES: usize = MAX_CONTROL_FRAME_BYTES;

/// Default maximum GraphQL upstream response body size (8 MiB raw).
pub const DEFAULT_MAX_GRAPHQL_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Default deadline for reading a single RPC frame before closing a stalled connection.
pub const DEFAULT_RELAY_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Default deadline for writing a single RPC response frame before closing a stalled connection.
pub const DEFAULT_RELAY_FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Resource limits protecting `foreman-relayd` against stalled peers and OOMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayServerLimits {
    pub max_connections: usize,
    pub max_connections_per_uid: usize,
    pub max_request_frame_bytes: usize,
    pub max_response_frame_bytes: usize,
    pub max_graphql_response_bytes: usize,
    pub frame_read_timeout: Duration,
    pub frame_write_timeout: Duration,
}

impl Default for RelayServerLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_RELAY_MAX_CONNECTIONS,
            max_connections_per_uid: DEFAULT_RELAY_MAX_CONNECTIONS_PER_UID,
            max_request_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
            max_response_frame_bytes: DEFAULT_RELAY_MAX_RESPONSE_FRAME_BYTES,
            max_graphql_response_bytes: DEFAULT_MAX_GRAPHQL_RESPONSE_BYTES,
            frame_read_timeout: DEFAULT_RELAY_FRAME_READ_TIMEOUT,
            frame_write_timeout: DEFAULT_RELAY_FRAME_WRITE_TIMEOUT,
        }
    }
}

#[derive(Clone)]
struct CapabilityKeyState {
    generation: Option<Uuid>,
    secret: CapabilitySecret,
}

/// Consolidated atomic capability verification key + TTL-pruned revocation cache.
struct CapabilityCacheState {
    key: Option<CapabilityKeyState>,
    revoked_caps: HashMap<Uuid, i64>,
}

impl CapabilityCacheState {
    fn prune_expired(&mut self, now_unix: i64) {
        self.revoked_caps.retain(|_, exp_unix| *exp_unix > now_unix);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphqlParams {
    capability: SecretString,
    repo: String,
    #[serde(default)]
    issue: Option<u64>,
    #[serde(default)]
    attempt_id: Option<Uuid>,
    query: String,
    #[serde(default)]
    variables: Option<Value>,
    #[serde(default)]
    operation_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GhParams {
    capability: SecretString,
    repo: Option<String>,
    issue: Option<u64>,
    attempt_id: Option<Uuid>,
    argv: Vec<String>,
    stdin_b64: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPullRequest {
    number: u64,
    head_ref_name: String,
    is_cross_repository: bool,
}

impl fmt::Debug for GraphqlParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphqlParams")
            .field("capability", &"[REDACTED]")
            .field("repo", &self.repo)
            .field("issue", &self.issue)
            .field("attempt_id", &self.attempt_id)
            .field("query", &self.query)
            .field("variables", &self.variables)
            .field("operation_name", &self.operation_name)
            .finish()
    }
}

fn parse_rpc_params<T: DeserializeOwned>(params: Value, label: &str) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, format!("invalid {label} params: {err}")))
}

/// Core stateful service serving `foreman-relayd` RPC requests.
pub struct RelayService {
    config: RelayConfig,
    limits: RelayServerLimits,
    cap_state: RwLock<CapabilityCacheState>,
    broker_client: Arc<dyn BrokerTokenClient>,
    proxy: UpstreamProxy,
    repo_ids: Mutex<HashMap<String, Arc<OnceCell<String>>>>,
    gh_runner: Arc<dyn GhRunner>,
    clock: Arc<dyn Clock>,
}

impl RelayService {
    pub fn new(
        config: RelayConfig,
        capability_secret: Option<CapabilitySecret>,
        broker_client: Arc<dyn BrokerTokenClient>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ProxyError> {
        Self::with_limits_and_governor(
            config,
            capability_secret.map(|secret| (secret, None)),
            broker_client,
            clock,
            (
                RelayServerLimits::default(),
                Arc::new(RateLimitGovernor::default()),
            ),
        )
    }

    pub fn with_limits_and_governor(
        config: RelayConfig,
        capability: Option<(CapabilitySecret, Option<Uuid>)>,
        broker_client: Arc<dyn BrokerTokenClient>,
        clock: Arc<dyn Clock>,
        (limits, governor): (RelayServerLimits, Arc<RateLimitGovernor>),
    ) -> Result<Self, ProxyError> {
        let proxy = UpstreamProxy::with_governor(config.api_base_url.clone(), governor)?;
        let gh_runner = Arc::new(ProcessGhRunner::new(config.gh_bin.as_deref()));
        let key = capability.map(|(secret, generation)| CapabilityKeyState { generation, secret });
        Ok(Self {
            config,
            limits,
            cap_state: RwLock::new(CapabilityCacheState {
                key,
                revoked_caps: HashMap::new(),
            }),
            broker_client,
            proxy,
            repo_ids: Mutex::default(),
            gh_runner,
            clock,
        })
    }

    pub fn with_system_clock(
        config: RelayConfig,
        capability_secret: Option<CapabilitySecret>,
        broker_client: Arc<dyn BrokerTokenClient>,
    ) -> Result<Self, ProxyError> {
        Self::new(
            config,
            capability_secret,
            broker_client,
            Arc::new(SystemClock),
        )
    }

    pub fn config(&self) -> &RelayConfig {
        &self.config
    }

    pub fn with_gh_runner(mut self, runner: Arc<dyn GhRunner>) -> Self {
        self.gh_runner = runner;
        self
    }

    pub const fn limits(&self) -> RelayServerLimits {
        self.limits
    }

    pub fn governor(&self) -> &Arc<RateLimitGovernor> {
        self.proxy.governor()
    }

    /// Returns the currently synced broker generation UUID, if known.
    pub fn broker_generation(&self) -> Option<Uuid> {
        self.cap_state
            .read()
            .ok()
            .and_then(|g| g.key.as_ref().and_then(|s| s.generation))
    }

    /// Returns the current number of cached revoked capability IDs.
    pub fn revoked_cache_len(&self) -> usize {
        self.cap_state
            .read()
            .map(|g| g.revoked_caps.len())
            .unwrap_or(0)
    }

    /// Atomically pulls the ephemeral per-boot capability secret, broker generation, and
    /// revocation snapshot from `foreman-brokerd`, pruning expired revocations under a single lock.
    pub async fn sync_from_broker(&self) -> Result<Uuid, BrokerClientError> {
        let state = self.broker_client.sync_capability_state().await?;
        let new_gen = state.generation;
        let now_unix = self.clock.now_unix();
        let default_exp = now_unix.saturating_add(DEFAULT_REVOKED_CAP_TTL_SECS);

        let generation_changed = {
            let mut guard = self.cap_state.write().map_err(|_| {
                BrokerClientError::MalformedResponse("capability state lock poisoned".to_owned())
            })?;
            let prev_gen = guard.key.as_ref().and_then(|s| s.generation);
            let changed = prev_gen != Some(new_gen);
            guard.key = Some(CapabilityKeyState {
                generation: Some(new_gen),
                secret: state.secret,
            });
            if changed {
                guard.revoked_caps.clear();
            } else {
                guard.prune_expired(now_unix);
            }
            for cap_id in state.revoked_cap_ids {
                guard.revoked_caps.entry(cap_id).or_insert(default_exp);
            }
            changed
        };

        if generation_changed {
            tracing::info!(generation = %new_gen, "synced capability key for broker generation");
        }
        Ok(new_gen)
    }

    /// Marks `cap_id` revoked immediately in local in-memory state with default 24h TTL.
    pub fn revoke_local(&self, cap_id: Uuid) {
        let exp_unix = self
            .clock
            .now_unix()
            .saturating_add(DEFAULT_REVOKED_CAP_TTL_SECS);
        self.revoke_local_with_exp(cap_id, exp_unix);
    }

    /// Marks `cap_id` revoked immediately until `exp_unix`, pruning expired entries.
    pub fn revoke_local_with_exp(&self, cap_id: Uuid, exp_unix: i64) {
        let now_unix = self.clock.now_unix();
        if let Ok(mut guard) = self.cap_state.write() {
            guard.prune_expired(now_unix);
            if exp_unix > now_unix {
                guard
                    .revoked_caps
                    .entry(cap_id)
                    .and_modify(|cur| *cur = (*cur).max(exp_unix))
                    .or_insert(exp_unix);
            }
        }
    }

    /// Dispatches a single decoded [`RpcRequest`] for in-process callers expecting one response.
    pub async fn handle_request(
        &self,
        peer_role: Option<PeerRole>,
        req: RpcRequest,
    ) -> RpcResponse {
        let Some(role) = peer_role.filter(|r| is_connection_allowed(Some(*r))) else {
            return RpcResponse::err(
                req.id,
                RpcError::new(ERR_FORBIDDEN, "caller is not authorized to access relay"),
            );
        };

        let op_name = match req.validate() {
            Ok(op) => op.to_owned(),
            Err(err) => return RpcResponse::err(req.id, err),
        };

        if op_name == "relay.ping" {
            return self.handle_ping(req.id, role);
        }
        if op_name == RESTART_OP {
            return match RestartAck::authorize(Some(role), RESTART_OP, req.params) {
                Ok(ack) => RpcResponse::ok(req.id, json!(ack)),
                Err(err) => RpcResponse::err(req.id, err),
            };
        }

        let Some(account) = lane_account_for_role(Some(role)) else {
            return RpcResponse::err(
                req.id,
                RpcError::new(
                    ERR_FORBIDDEN,
                    "only foreman-lane and foreman-routed accounts may invoke relay operations",
                ),
            );
        };

        match op_name.as_str() {
            "relay.graphql" => self.handle_graphql(req.id, account, req.params).await,
            "relay.gh" => match self.execute_gh(account, req.params).await {
                Ok(result) => RpcResponse::ok(req.id, json!(result)),
                Err(err) => RpcResponse::err(req.id, err),
            },
            other => RpcResponse::err(
                req.id,
                RpcError::new(ERR_UNKNOWN_OP, format!("unknown relay op: {other}")),
            ),
        }
    }

    fn handle_ping(&self, id: Uuid, role: PeerRole) -> RpcResponse {
        let (loaded, generation) = self
            .cap_state
            .read()
            .map(|g| match g.key.as_ref() {
                Some(s) => (true, s.generation),
                None => (false, None),
            })
            .unwrap_or((false, None));

        let mut body = json!({
            "status": "ok",
            "role": role.as_str(),
            "capability_secret_loaded": loaded,
            "broker_generation": generation,
            "pid": std::process::id(),
            "restart_supported": true,
        });
        if let Some(account) = lane_account_for_role(Some(role))
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("account".to_owned(), json!(account.as_str()));
        }
        RpcResponse::ok(id, body)
    }

    fn current_key_state(&self) -> Result<CapabilityKeyState, RpcError> {
        let guard = self.cap_state.read().map_err(|_| {
            RpcError::new(
                ERR_UNAUTHORIZED_CAPABILITY,
                "capability secret lock poisoned",
            )
        })?;
        guard.key.clone().ok_or_else(|| {
            RpcError::new(
                ERR_UNAUTHORIZED_CAPABILITY,
                "relay capability secret is not initialized",
            )
        })
    }

    fn verify_with_state(
        &self,
        state: &CapabilityKeyState,
        token: &str,
        binding: ExpectedBinding<'_>,
    ) -> Result<CapClaims, CapabilityError> {
        let now_unix = self.clock.now_unix();
        let saw_expired = std::sync::atomic::AtomicBool::new(false);
        let res = verify_capability(&state.secret, token, now_unix, binding, |cap_id| {
            self.cap_state
                .read()
                .map(|g| match g.revoked_caps.get(&cap_id) {
                    Some(&exp) if exp > now_unix => true,
                    Some(_) => {
                        saw_expired.store(true, std::sync::atomic::Ordering::Relaxed);
                        false
                    }
                    None => false,
                })
                .unwrap_or(true)
        });
        if saw_expired.load(std::sync::atomic::Ordering::Relaxed)
            && let Ok(mut guard) = self.cap_state.write()
        {
            guard.prune_expired(now_unix);
        }
        res
    }

    async fn verify_request_capability(
        &self,
        token: &str,
        binding: ExpectedBinding<'_>,
    ) -> Result<CapClaims, RpcError> {
        if token.trim().is_empty() {
            return Err(RpcError::new(
                ERR_UNAUTHORIZED_CAPABILITY,
                "missing capability token",
            ));
        }

        let mut key_state = self.current_key_state()?;
        let mut claims = match self.verify_with_state(&key_state, token, binding) {
            Ok(claims) => claims,
            Err(CapabilityError::InvalidSignature) if self.config.verify_revocation_with_broker => {
                let prev_gen = key_state.generation;
                let new_gen = self.sync_from_broker().await.map_err(|err| {
                    tracing::error!(error = %err, "broker secret re-sync failed; failing closed");
                    RpcError::new(
                        ERR_BROKER_ERROR,
                        "unable to verify broker capability generation",
                    )
                })?;
                if Some(new_gen) == prev_gen {
                    return Err(map_capability_error(CapabilityError::InvalidSignature));
                }
                key_state = self.current_key_state()?;
                self.verify_with_state(&key_state, token, binding)
                    .map_err(map_capability_error)?
            }
            Err(err) => return Err(map_capability_error(err)),
        };

        if self.config.verify_revocation_with_broker {
            claims = self
                .verify_broker_revocation(token, binding, key_state.generation, claims)
                .await?;
        }
        Ok(claims)
    }

    async fn verify_broker_revocation(
        &self,
        token: &str,
        binding: ExpectedBinding<'_>,
        generation: Option<Uuid>,
        mut claims: CapClaims,
    ) -> Result<CapClaims, RpcError> {
        let check = self
            .broker_client
            .is_revoked(claims.cap_id)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "broker revocation check failed; failing closed");
                RpcError::new(
                    ERR_BROKER_ERROR,
                    "unable to verify capability revocation status with broker",
                )
            })?;

        let revoked = if generation == Some(check.generation) {
            check.revoked
        } else {
            let synced_gen = self.sync_from_broker().await.map_err(|err| {
                tracing::error!(error = %err, "broker generation re-sync failed; failing closed");
                RpcError::new(
                    ERR_BROKER_ERROR,
                    "unable to re-sync capability secret after broker restart",
                )
            })?;
            claims = self
                .verify_with_state(&self.current_key_state()?, token, binding)
                .map_err(map_capability_error)?;
            let recheck = self.broker_client.is_revoked(claims.cap_id).await.map_err(|err| {
                tracing::error!(error = %err, "broker revocation recheck failed; failing closed");
                RpcError::new(ERR_BROKER_ERROR, "unable to verify capability revocation status with broker")
            })?;
            if recheck.generation != synced_gen {
                return Err(RpcError::new(
                    ERR_UNAUTHORIZED_CAPABILITY,
                    "broker generation changed during capability verification",
                ));
            }
            recheck.revoked
        };
        if revoked {
            self.revoke_local_with_exp(claims.cap_id, claims.exp_unix);
            return Err(RpcError::new(
                ERR_CAPABILITY_REVOKED,
                format!("capability token {} has been revoked", claims.cap_id),
            ));
        }
        Ok(claims)
    }

    async fn fetch_lane_token(&self, repo: &str) -> Result<BrokerLaneToken, RpcError> {
        self.broker_client
            .fetch_lane_token(repo)
            .await
            .map_err(|err| {
                tracing::error!(repo, error = %err, "broker lane_token fetch failed");
                RpcError::new(ERR_BROKER_ERROR, err.to_string())
            })
    }

    async fn execute_gh(
        &self,
        account: LaneAccount,
        params: Value,
    ) -> Result<RelayGhResult, RpcError> {
        let parsed: GhParams = parse_rpc_params(params, "gh")?;
        let aud = CapabilityAudience::Relay;
        let binding = if let Some(repo) = &parsed.repo {
            validate_repo_slug(repo)
                .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, err.to_string()))?;
            ExpectedBinding::Repo { aud, repo, account }
        } else {
            ExpectedBinding::Peer { aud, account }
        };
        let claims = self
            .verify_request_capability(parsed.capability.expose_secret(), binding)
            .await?;
        if parsed.issue.is_some_and(|issue| issue != claims.issue)
            || parsed
                .attempt_id
                .is_some_and(|attempt| attempt != claims.attempt_id)
        {
            return Err(RpcError::new(
                ERR_UNAUTHORIZED_CAPABILITY,
                "gh request does not match the lane binding",
            ));
        }
        let repo = RepoSlug::parse(&claims.repo).map_err(|_| {
            RpcError::new(
                ERR_UNAUTHORIZED_CAPABILITY,
                "invalid lane repository binding",
            )
        })?;
        let command = gh_allowlist::validate(&parsed.argv, &repo)
            .map_err(|error| RpcError::new(ERR_DISALLOWED_OPERATION, error))?;
        let stdin = decode_gh_stdin(parsed.stdin_b64.as_deref())?;
        let lane_token = self.fetch_lane_token(repo.as_str()).await?;
        let deadline = Instant::now() + Duration::from_secs(GH_EXEC_TIMEOUT_SECS);
        let argv = if let Some(selector) = command.ready_selector {
            let number = self
                .verify_ready_target(&claims, &selector, &lane_token.token, deadline)
                .await?;
            vec![
                "pr".to_owned(),
                "ready".to_owned(),
                number.to_string(),
                "--repo".to_owned(),
                claims.repo,
            ]
        } else {
            command.argv
        };
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| map_gh_run_error(GhRunError::TimedOut))?;
        let result = self
            .gh_runner
            .run(&argv, stdin, &lane_token.token, timeout)
            .await
            .map_err(map_gh_run_error)?;
        let stdout = scrub_bytes(&result.stdout, &lane_token.token);
        let stderr = scrub_bytes(&result.stderr, &lane_token.token);
        if stdout.len() > MAX_GH_OUTPUT_BYTES || stderr.len() > MAX_GH_OUTPUT_BYTES {
            return Err(map_gh_run_error(GhRunError::OutputTooLarge));
        }
        Ok(RelayGhResult {
            exit_code: result.exit_code,
            stdout_b64: BASE64_STD.encode(stdout),
            stderr_b64: BASE64_STD.encode(stderr),
        })
    }

    async fn verify_ready_target(
        &self,
        claims: &CapClaims,
        selector: &str,
        token: &SecretString,
        deadline: Instant,
    ) -> Result<u64, RpcError> {
        if claims.issue == 0 {
            return Err(RpcError::new(
                ERR_DISALLOWED_OPERATION,
                "gh pr ready requires a bound lane issue",
            ));
        }
        let lookup = [
            "pr",
            "view",
            selector,
            "--repo",
            &claims.repo,
            "--json",
            "number,headRefName,isCrossRepository",
        ]
        .map(str::to_owned);
        let refusal = || {
            RpcError::new(
                ERR_DISALLOWED_OPERATION,
                "gh pr ready could not verify ownership of the pull request",
            )
        };
        let output = self
            .gh_runner
            .run(
                &lookup,
                Vec::new(),
                token,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await
            .map_err(|_| refusal())?;
        if output.exit_code != 0 {
            return Err(refusal());
        }
        let pull: GhPullRequest = serde_json::from_slice(&output.stdout).map_err(|_| refusal())?;
        if pull.number == 0
            || pull.is_cross_repository
            || !is_issue_branch(&pull.head_ref_name, claims.issue)
        {
            return Err(refusal());
        }
        Ok(pull.number)
    }

    async fn handle_graphql(&self, id: Uuid, account: LaneAccount, params: Value) -> RpcResponse {
        match self.execute_graphql(account, params).await {
            Ok(resp) => RpcResponse::ok(id, encode_scrubbed_response(resp)),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn execute_graphql(
        &self,
        account: LaneAccount,
        params: Value,
    ) -> Result<ScrubbedResponse, RpcError> {
        let parsed: GraphqlParams = parse_rpc_params(params, "graphql")?;
        validate_repo_slug(&parsed.repo)
            .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, err.to_string()))?;
        let binding = match (parsed.issue, parsed.attempt_id) {
            (Some(issue), Some(attempt_id)) => ExpectedBinding::Lane {
                aud: CapabilityAudience::Relay,
                repo: &parsed.repo,
                issue,
                attempt_id,
                account,
            },
            (None, None) => ExpectedBinding::Repo {
                aud: CapabilityAudience::Relay,
                repo: &parsed.repo,
                account,
            },
            _ => {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    "`issue` and `attempt_id` must be supplied together or both omitted",
                ));
            }
        };
        let claims = self
            .verify_request_capability(parsed.capability.expose_secret(), binding)
            .await?;
        let validated_gql = validate_graphql_request(
            &claims.repo,
            &parsed.query,
            parsed.variables.as_ref(),
            &self.config.protected_branches,
        )
        .map_err(|err| {
            tracing::warn!(repo = %claims.repo, error = %err, "relay refused disallowed GraphQL call");
            let code = match err {
                AllowlistError::PayloadTooLarge(_) => ERR_PAYLOAD_TOO_LARGE,
                _ => ERR_DISALLOWED_OPERATION,
            };
            RpcError::new(code, err.to_string())
        })?;

        let lane_token = self.fetch_lane_token(&claims.repo).await?;
        if let Some(requested_repo_id) = &validated_gql.create_ref_repo_id {
            let bound_repo_id = self.bound_repo_id(&claims.repo, &lane_token).await?;
            if requested_repo_id != &bound_repo_id {
                return Err(RpcError::new(
                    ERR_DISALLOWED_OPERATION,
                    "createRef repositoryId does not match the lane repository",
                ));
            }
        }
        self.proxy
            .forward_graphql(
                GraphqlCall {
                    query: &parsed.query,
                    variables: parsed.variables.as_ref(),
                    operation_name: parsed.operation_name.as_deref(),
                    is_mutation: validated_gql.is_mutation,
                },
                (&lane_token.token, lane_token.installation_id),
                self.limits.max_graphql_response_bytes,
            )
            .await
            .map_err(map_proxy_error)
    }

    async fn bound_repo_id(
        &self,
        repo: &str,
        lane_token: &BrokerLaneToken,
    ) -> Result<String, RpcError> {
        let cell = self
            .repo_ids
            .lock()
            .await
            .entry(repo.to_ascii_lowercase())
            .or_default()
            .clone();
        cell.get_or_try_init(|| async {
            const QUERY: &str = "query RelayRepositoryId($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id } }";
            let refusal = || RpcError::new(
                ERR_DISALLOWED_OPERATION,
                "unable to verify createRef repositoryId against the lane repository",
            );
            let (owner, name) = validate_repo_slug(repo).map_err(|_| refusal())?;
            let variables = json!({ "owner": owner, "name": name });
            let response = self.proxy.forward_graphql(
                GraphqlCall {
                    query: QUERY,
                    variables: Some(&variables),
                    operation_name: Some("RelayRepositoryId"),
                    is_mutation: false,
                },
                (&lane_token.token, lane_token.installation_id),
                self.limits.max_graphql_response_bytes,
            ).await.map_err(|_| refusal())?;
            if !(200..300).contains(&response.status) {
                return Err(refusal());
            }
            let body: Value = serde_json::from_slice(&response.body).map_err(|_| refusal())?;
            if body.get("errors").is_some_and(|errors| {
                !errors.as_array().is_some_and(Vec::is_empty)
            }) {
                return Err(refusal());
            }
            body.pointer("/data/repository/id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(refusal)
        }).await.cloned()
    }
}

fn is_issue_branch(branch: &str, issue: u64) -> bool {
    let Some((kind, suffix)) = branch.split_once('/') else {
        return false;
    };
    let Some((number, slug)) = suffix.split_once('-') else {
        return false;
    };
    !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && number == issue.to_string()
        && !slug.is_empty()
        && !slug.contains('/')
}

fn decode_gh_stdin(encoded: Option<&str>) -> Result<Vec<u8>, RpcError> {
    let oversized = || RpcError::new(ERR_PAYLOAD_TOO_LARGE, "relay gh stdin exceeds 1 MiB");
    let Some(encoded) = encoded else {
        return Ok(Vec::new());
    };
    if encoded.len() > MAX_GH_STDIN_BYTES.div_ceil(3) * 4 {
        return Err(oversized());
    }
    let decoded = BASE64_STD
        .decode(encoded)
        .map_err(|_| RpcError::new(ERR_INVALID_PARAMS, "relay gh stdin_b64 is invalid base64"))?;
    if decoded.len() > MAX_GH_STDIN_BYTES {
        return Err(oversized());
    }
    Ok(decoded)
}

fn map_gh_run_error(error: GhRunError) -> RpcError {
    let code = if matches!(error, GhRunError::OutputTooLarge) {
        ERR_PAYLOAD_TOO_LARGE
    } else {
        ERR_UPSTREAM_ERROR
    };
    RpcError::new(code, error.to_string())
}

fn map_capability_error(err: CapabilityError) -> RpcError {
    match err {
        CapabilityError::Revoked { .. } => RpcError::new(ERR_CAPABILITY_REVOKED, err.to_string()),
        other => RpcError::new(ERR_UNAUTHORIZED_CAPABILITY, other.to_string()),
    }
}

fn map_proxy_error(err: ProxyError) -> RpcError {
    match err {
        ProxyError::ResponseTooLarge { .. } => {
            RpcError::new(ERR_PAYLOAD_TOO_LARGE, err.to_string())
        }
        other => RpcError::new(ERR_UPSTREAM_ERROR, other.to_string()),
    }
}

fn encode_scrubbed_response(resp: ScrubbedResponse) -> Value {
    match serde_json::from_slice::<Value>(&resp.body) {
        Ok(json_body) => json!({
            "status": resp.status,
            "headers": resp.headers,
            "body": json_body,
        }),
        Err(_) => {
            let has_escaping_controls = resp
                .body
                .iter()
                .any(|&b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) || b == 0x7f);
            if !has_escaping_controls && let Ok(text) = String::from_utf8(resp.body.clone()) {
                return json!({
                    "status": resp.status,
                    "headers": resp.headers,
                    "body_text": text,
                });
            }
            json!({
                "status": resp.status,
                "headers": resp.headers,
                "body_b64": BASE64_STD.encode(&resp.body),
            })
        }
    }
}

fn ipc_err_to_io(err: IpcError) -> io::Error {
    match err {
        IpcError::Io(e) | IpcError::IoPath { source: e, .. } => e,
        other => io::Error::other(other),
    }
}

struct RelayRpcHandler {
    service: Arc<RelayService>,
}

impl RpcHandler for RelayRpcHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        if is_connection_allowed(role) {
            Ok(())
        } else {
            Err(RpcError::new(
                ERR_FORBIDDEN,
                "caller is not authorized to access relay",
            ))
        }
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        _conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        let restart = req.op() == Some(RESTART_OP);
        Box::pin(async move {
            RpcAction::respond_to(restart, self.service.handle_request(role, req).await)
        })
    }
}

/// Bound Unix-domain socket server for `foreman-relayd` powered by `foreman_ipc`.
pub struct RelayServer {
    socket_path: PathBuf,
    server: UnixRpcDaemonServer,
    service: Arc<RelayService>,
    authenticator: Arc<dyn PeerAuthenticator>,
}

impl RelayServer {
    /// Binds `foreman-relayd` on `socket_path` with an explicit [`PeerAuthenticator`] and
    /// limits inherited from `service.limits()`.
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        service: Arc<RelayService>,
        authenticator: Arc<dyn PeerAuthenticator>,
        socket_mode: u32,
    ) -> io::Result<Self> {
        let limits = service.limits();
        Self::bind_with_limits(socket_path, service, authenticator, socket_mode, limits)
    }

    /// Binds `foreman-relayd` with pinned parent validation, `flock` stale-socket guard,
    /// RAII cleanup, and explicit [`RelayServerLimits`].
    pub fn bind_with_limits(
        socket_path: impl Into<PathBuf>,
        service: Arc<RelayService>,
        authenticator: Arc<dyn PeerAuthenticator>,
        socket_mode: u32,
        limits: RelayServerLimits,
    ) -> io::Result<Self> {
        let socket_path = socket_path.into();
        let create_parent = socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty() && !p.exists())
            .map(|_| 0o755);
        let server =
            UnixRpcDaemonServer::bind(&socket_path, socket_mode, create_parent, limits.into())
                .map_err(ipc_err_to_io)?;
        Ok(Self {
            socket_path,
            server,
            service,
            authenticator,
        })
    }

    /// Binds `foreman-relayd` using the default OS kernel credential authenticator.
    pub fn bind_os(
        socket_path: impl Into<PathBuf>,
        service: Arc<RelayService>,
        socket_mode: u32,
    ) -> io::Result<Self> {
        Self::bind(
            socket_path,
            service,
            Arc::new(OsPeerAuthenticator),
            socket_mode,
        )
    }

    /// Wraps a pre-bound [`BoundUnixSocket`] (bound synchronously before dropping root privileges).
    pub fn from_bound_os(bound: BoundUnixSocket, service: Arc<RelayService>) -> io::Result<Self> {
        let limits = service.limits();
        let socket_path = bound.path().to_path_buf();
        Ok(Self {
            socket_path,
            server: UnixRpcDaemonServer::new(bound, limits.into()),
            service,
            authenticator: Arc::new(OsPeerAuthenticator),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn service(&self) -> &Arc<RelayService> {
        &self.service
    }

    pub async fn serve(self, shutdown: watch::Receiver<bool>) -> io::Result<()> {
        self.server
            .serve_with_authenticator(
                Arc::new(RelayRpcHandler {
                    service: self.service,
                }),
                self.authenticator,
                shutdown,
            )
            .await
            .map_err(ipc_err_to_io)
    }
}

impl From<RelayServerLimits> for UnixRpcServerConfig {
    fn from(limits: RelayServerLimits) -> Self {
        UnixRpcServerConfig {
            max_connections: limits.max_connections,
            max_connections_per_uid: limits.max_connections_per_uid,
            max_request_frame_bytes: limits.max_request_frame_bytes,
            max_response_frame_bytes: limits.max_response_frame_bytes,
            read_timeout: limits.frame_read_timeout,
            write_timeout: limits.frame_write_timeout,
            ..UnixRpcServerConfig::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_debug_redacts_graphql_params() {
        const TOKEN: &str = "fixture-relay-capability";
        let params: GraphqlParams = parse_rpc_params(
            json!({ "capability": TOKEN, "repo": "example/repo", "query": "{ viewer { login } }" }),
            "graphql",
        )
        .unwrap();
        let debug = format!("{params:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(TOKEN));
    }
}
