//! Unix-domain socket server and fail-closed RPC dispatcher for `foreman-brokerd`.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use foreman_github::{GitHubClient, GitHubError};
use foreman_ipc::privilege::BoundUnixSocket;
use foreman_ipc::server::{
    BoxFuture as IpcBoxFuture, RpcAction, RpcConnection, RpcHandler, UnixRpcDaemonServer,
    UnixRpcServerConfig,
};
use foreman_ipc::{IpcError, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials};
use foreman_protocol::{PeerRole, RestartAck, RpcError, RpcRequest, RpcResponse};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::capability::{
    CapabilityRegistry, CapabilityRegistryError, IsRevokedParams, MintCapabilityParams,
    RevocationsPageParams, RevokeCapabilityParams,
};
use crate::config::{BrokerConfig, ResolveAppError, ResolvedApp};
use crate::peer::{Clock, SystemClock};
use crate::policy::{
    BrokerOp, is_connection_allowed, is_op_allowed, qa_evidence_write_permissions, qa_permissions,
    reviewer_permissions, validate_repo_slug,
};
use crate::secrets::{BrokerSecrets, SecretBytes};
use crate::traits::{
    GitHubTokenIssuer, RateLimitReporter, TokenIssueError, TokenIssueRequest, TokenIssuer,
    TokenKind,
};

pub use foreman_protocol::{
    DEFAULT_BROKER_MAX_FRAME_BYTES, ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_UNKNOWN_OP,
};

/// Canonical RPC error code returned when a repository is not in the configured allowlist.
pub const ERR_REPO_NOT_ALLOWED: &str = "repo_not_allowed";

/// Canonical RPC error code returned when an optional App/issuer/secret is not configured.
pub const ERR_NOT_CONFIGURED: &str = "not_configured";

/// Canonical RPC error code returned when upstream token issuance fails.
pub const ERR_TOKEN_ISSUE_FAILED: &str = "token_issue_failed";

/// Canonical RPC error code returned on capability lifecycle errors.
pub const ERR_CAPABILITY_ERROR: &str = "capability_error";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoTokenParams {
    repo: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshableTokenParams {
    repo: String,
    #[serde(default)]
    force_refresh: bool,
    #[serde(default)]
    rejected_token_sha256: Option<[u8; 32]>,
}

#[derive(Serialize)]
struct TokenRpcResponse<'a> {
    token: &'a str,
    expires_at: String,
    cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    installation_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_slug: Option<String>,
}

/// Default maximum concurrent client connections across all peers.
pub const DEFAULT_BROKER_MAX_CONNECTIONS: usize = 64;

/// Default maximum concurrent connections from a single non-lane UID.
pub const DEFAULT_BROKER_MAX_CONNECTIONS_PER_UID: usize = 16;

/// Default maximum concurrent connections from a single lane UID (lanes may only call `broker.ping`).
pub const DEFAULT_BROKER_MAX_LANE_CONNECTIONS_PER_UID: usize = 16;

/// Default deadline for reading a single RPC frame before closing a stalled connection.
pub const DEFAULT_BROKER_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Default deadline for writing a single RPC response frame before closing a stalled connection.
pub const DEFAULT_BROKER_FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Resource limits protecting `foreman-brokerd` against stalled connections and memory DoS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokerServerLimits {
    pub max_connections: usize,
    pub max_connections_per_uid: usize,
    pub max_lane_connections_per_uid: usize,
    pub max_frame_bytes: usize,
    pub frame_read_timeout: Duration,
    pub frame_write_timeout: Duration,
}

impl Default for BrokerServerLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_BROKER_MAX_CONNECTIONS,
            max_connections_per_uid: DEFAULT_BROKER_MAX_CONNECTIONS_PER_UID,
            max_lane_connections_per_uid: DEFAULT_BROKER_MAX_LANE_CONNECTIONS_PER_UID,
            max_frame_bytes: DEFAULT_BROKER_MAX_FRAME_BYTES,
            frame_read_timeout: DEFAULT_BROKER_FRAME_READ_TIMEOUT,
            frame_write_timeout: DEFAULT_BROKER_FRAME_WRITE_TIMEOUT,
        }
    }
}

/// Connection totals of one peer UID since the broker started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectionStats {
    pub peak: usize,
    pub rejected: u64,
}

/// Core stateful service serving `foreman-brokerd` RPC requests.
pub struct BrokerService {
    generation: Uuid,
    config: BrokerConfig,
    secrets: BrokerSecrets,
    token_issuer: Arc<dyn TokenIssuer>,
    rate_limits: Arc<dyn RateLimitReporter>,
    clock: Arc<dyn Clock>,
    capabilities: CapabilityRegistry,
    connections: Mutex<HashMap<u32, ConnectionStats>>,
}

impl BrokerService {
    pub fn new(
        config: BrokerConfig,
        secrets: BrokerSecrets,
        token_issuer: Arc<dyn TokenIssuer>,
        rate_limits: Arc<dyn RateLimitReporter>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            generation: Uuid::new_v4(),
            config,
            secrets,
            token_issuer,
            rate_limits,
            clock,
            capabilities: CapabilityRegistry::new(),
            connections: Mutex::default(),
        }
    }

    /// Peak simultaneous connections and per-UID cap rejections of `uid`.
    pub fn connection_stats(&self, uid: u32) -> ConnectionStats {
        self.update_connections(uid, |stats| *stats)
    }

    fn update_connections<T>(&self, uid: u32, update: impl FnOnce(&mut ConnectionStats) -> T) -> T {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        update(connections.entry(uid).or_default())
    }

    fn role_name(&self, uid: u32) -> &'static str {
        self.config
            .uid_map
            .resolve(uid)
            .map_or("unmapped", PeerRole::as_str)
    }

    /// Creates a service backed by a [`foreman_github::GitHubClient`] with singleflight token
    /// caching across all Apps and live [`foreman_github::RateLimitGovernor`] telemetry.
    pub fn with_github(
        config: BrokerConfig,
        secrets: BrokerSecrets,
        github_client: Arc<GitHubClient>,
    ) -> Self {
        let refresh_margin =
            Duration::from_secs(u64::try_from(config.token_cache_margin_secs).unwrap_or(0));
        let issuer = Arc::new(GitHubTokenIssuer::new(github_client, refresh_margin));
        let rate_limits = issuer.rate_limit_reporter();
        Self::new(config, secrets, issuer, rate_limits, Arc::new(SystemClock))
    }

    /// Creates a production service backed by the default `api.github.com` [`GitHubClient`].
    pub fn with_defaults(
        config: BrokerConfig,
        secrets: BrokerSecrets,
    ) -> Result<Self, GitHubError> {
        let client = Arc::new(GitHubClient::builder().build()?);
        Ok(Self::with_github(config, secrets, client))
    }

    /// Per-boot generation UUID uniquely identifying this broker process and its ephemeral secret.
    pub const fn generation(&self) -> Uuid {
        self.generation
    }

    pub fn config(&self) -> &BrokerConfig {
        &self.config
    }

    pub fn capabilities(&self) -> &CapabilityRegistry {
        &self.capabilities
    }

    /// Dispatches a single decoded [`RpcRequest`] for a kernel-authenticated peer role.
    pub async fn handle_request(
        &self,
        peer_role: Option<PeerRole>,
        req: RpcRequest,
    ) -> RpcResponse {
        let (role, op) = match authorize_request(peer_role, &req) {
            Ok(authorized) => authorized,
            Err(error) => return RpcResponse::err(req.id, error),
        };

        match op {
            BrokerOp::Ping => self.handle_ping(req.id, role),
            BrokerOp::Restart => self.handle_restart(req.id, role, req.params),
            BrokerOp::ControlPlaneToken => {
                self.handle_token_request(req.id, req.params, TokenKind::ControlPlane)
                    .await
            }
            BrokerOp::LaneToken => {
                self.handle_token_request(req.id, req.params, TokenKind::Lane)
                    .await
            }
            BrokerOp::ReviewerToken => {
                self.handle_token_request(req.id, req.params, TokenKind::Reviewer)
                    .await
            }
            BrokerOp::ReviewerCredential => self.handle_reviewer_credential(req.id),
            BrokerOp::QaToken => {
                self.handle_token_request(req.id, req.params, TokenKind::Qa)
                    .await
            }
            BrokerOp::QaEvidenceToken => {
                self.handle_token_request(req.id, req.params, TokenKind::QaEvidenceWrite)
                    .await
            }
            BrokerOp::QaEvidenceReadToken => {
                self.handle_token_request(req.id, req.params, TokenKind::QaEvidenceRead)
                    .await
            }
            BrokerOp::WorkflowPushToken => {
                self.handle_token_request(req.id, req.params, TokenKind::WorkflowPush)
                    .await
            }
            BrokerOp::WorkflowMergeToken => {
                self.handle_token_request(req.id, req.params, TokenKind::WorkflowMerge)
                    .await
            }
            BrokerOp::CapabilityMint => self.handle_capability_mint(req.id, req.params),
            BrokerOp::CapabilityRevoke => self.handle_capability_revoke(req.id, req.params),
            BrokerOp::CapabilitySyncSecret => self.handle_capability_sync_secret(req.id),
            BrokerOp::CapabilityIsRevoked => self.handle_capability_is_revoked(req.id, req.params),
            BrokerOp::CapabilityRevocations => {
                self.handle_capability_revocations(req.id, req.params)
            }
            BrokerOp::RateLimitSnapshot => self.handle_rate_limit_snapshot(req.id).await,
        }
    }

    fn handle_restart(&self, id: Uuid, role: PeerRole, params: Value) -> RpcResponse {
        match RestartAck::authorize(Some(role), BrokerOp::Restart.as_str(), params) {
            Ok(ack) => serialize_result(
                id,
                RestartAck {
                    generation: Some(self.generation),
                    ..ack
                },
            ),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    fn handle_ping(&self, id: Uuid, role: PeerRole) -> RpcResponse {
        if !matches!(
            role,
            PeerRole::Founder | PeerRole::Relay | PeerRole::Reviewer | PeerRole::Qa
        ) {
            return RpcResponse::ok(
                id,
                json!({
                    "status": "ok",
                    "generation": self.generation,
                    "role": role.as_str(),
                }),
            );
        }
        let control_plane_app = self
            .config
            .control_plane_app
            .as_ref()
            .filter(|_| self.secrets.pem_for(TokenKind::ControlPlane).is_some());
        let mut status = json!({
            "status": "ok",
            "generation": self.generation,
            "role": role.as_str(),
            "workflow_claims_supported": true,
            "control_plane_app_configured": control_plane_app.is_some(),
            "control_plane_app_id": control_plane_app.map(|app| app.app_id),
            "reviewer_app_id": Some(self.config.reviewer_app.app_id).filter(|&id| id != 0),
            "repositories": self.config.repositories,
            "workflow_app_repos": self.workflow_app_repos(),
            "permissions": {
                "lane": self.config.lanes_app.permissions,
                "reviewer": reviewer_permissions(),
                "qa": self.config.qa_app.as_ref().map(|_| qa_permissions()),
                "evidence": self.config.evidence_app.as_ref().map(|_| qa_evidence_write_permissions()),
            },
            "secrets_loaded": {
                "lanes_key": self.secrets.lanes_app_pem.is_some(),
                "reviewer_key": self.secrets.reviewer_app_pem.is_some(),
                "qa_key": self.secrets.qa_app_pem.is_some(),
                "evidence_key": self.secrets.evidence_app_pem.is_some(),
                "reviewer_credential": !self.secrets.reviewer_credential_env.is_empty(),
                "capability_secret_mlocked": self.secrets.capability_secret.is_mlocked(),
            }
        });
        if role == PeerRole::Founder {
            status["pid"] = json!(std::process::id());
            status["restart_supported"] = json!(true);
        }
        RpcResponse::ok(id, status)
    }

    fn ready_app(
        &self,
        kind: TokenKind,
        repo: &str,
    ) -> Result<(ResolvedApp, &SecretBytes), RpcError> {
        let app = self.config.resolve_app(kind, repo).map_err(map_app_error)?;
        let pem = self.secrets.pem_for(kind).ok_or_else(|| {
            RpcError::new(
                ERR_NOT_CONFIGURED,
                format!("{} PEM key is not loaded", app.app_name),
            )
        })?;
        Ok((app, pem))
    }

    fn workflow_app_repos(&self) -> Vec<&str> {
        let mut repos: Vec<_> = self
            .config
            .repositories
            .iter()
            .map(String::as_str)
            .filter(|repo| self.ready_app(TokenKind::WorkflowPush, repo).is_ok())
            .collect();
        repos.sort_unstable();
        repos.dedup();
        repos
    }

    async fn handle_token_request(&self, id: Uuid, params: Value, kind: TokenKind) -> RpcResponse {
        if let Err(msg) = self.config.is_token_kind_configured(kind) {
            return RpcResponse::err(id, RpcError::new(ERR_NOT_CONFIGURED, msg));
        }
        let RefreshableTokenParams {
            repo,
            force_refresh,
            rejected_token_sha256,
        } = match parse_repo_param(kind, params) {
            Ok(parsed) => parsed,
            Err(err) => return RpcResponse::err(id, err),
        };
        let (app, pem) = match self.ready_app(kind, &repo) {
            Ok(ready) => ready,
            Err(error) => return RpcResponse::err(id, error),
        };
        let issued = self
            .token_issuer
            .issue_installation_token(TokenIssueRequest {
                kind,
                force_refresh,
                rejected_token_sha256,
                app_id: app.app_id,
                installation_id: app.installation_id,
                repo: &app.target_repo,
                product_allowlist: &self.config.repositories,
                permissions: &app.permissions,
                app_pem: pem.as_bytes(),
            })
            .await;

        token_response(id, kind, &repo, app.app_id, issued)
    }

    fn handle_reviewer_credential(&self, id: Uuid) -> RpcResponse {
        let Some(env) = self.secrets.reviewer_credential_map() else {
            return RpcResponse::err(
                id,
                RpcError::new(
                    ERR_INTERNAL,
                    "reviewer credential contains invalid UTF-8 bytes",
                ),
            );
        };
        RpcResponse::ok(id, json!({ "env": env }))
    }

    fn handle_capability_mint(&self, id: Uuid, params: Value) -> RpcResponse {
        let parsed: MintCapabilityParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::new(ERR_INVALID_PARAMS, format!("invalid mint params: {err}")),
                );
            }
        };

        if !parsed.workflow_grants.is_empty()
            && let Err(error) = self.ready_app(TokenKind::WorkflowPush, &parsed.repo)
        {
            return RpcResponse::err(id, error);
        }

        let secret = match self.secrets.capability_secret.to_capability_secret() {
            Ok(secret) => secret,
            Err(error) => {
                return RpcResponse::err(
                    id,
                    RpcError::new(ERR_CAPABILITY_ERROR, error.to_string()),
                );
            }
        };
        match self
            .capabilities
            .mint(&secret, parsed, self.clock.now_unix(), |r| {
                self.config.is_repo_allowed(r)
            }) {
            Ok(minted) => serialize_result(id, minted),
            Err(err) => RpcResponse::err(id, map_capability_err(err)),
        }
    }

    fn handle_capability_revoke(&self, id: Uuid, params: Value) -> RpcResponse {
        let parsed: RevokeCapabilityParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::new(ERR_INVALID_PARAMS, format!("invalid revoke params: {err}")),
                );
            }
        };

        match self
            .capabilities
            .revoke(parsed.cap_id, self.clock.now_unix(), parsed.exp_unix)
        {
            Ok(res) => serialize_result(id, res),
            Err(err) => RpcResponse::err(id, map_capability_err(err)),
        }
    }

    fn handle_capability_sync_secret(&self, id: Uuid) -> RpcResponse {
        self.capabilities.prune_expired(self.clock.now_unix());
        let secret_b64 = URL_SAFE_NO_PAD.encode(self.secrets.capability_secret.as_bytes());
        let revocation_version = match self.capabilities.revocation_version() {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, map_capability_err(err)),
        };

        RpcResponse::ok(
            id,
            json!({
                "generation": self.generation,
                "secret_b64": secret_b64,
                "revocation_version": revocation_version,
            }),
        )
    }

    fn handle_capability_is_revoked(&self, id: Uuid, params: Value) -> RpcResponse {
        let parsed: IsRevokedParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::new(
                        ERR_INVALID_PARAMS,
                        format!("invalid is_revoked params: {err}"),
                    ),
                );
            }
        };

        let revoked = self
            .capabilities
            .is_revoked(parsed.cap_id, self.clock.now_unix());
        RpcResponse::ok(
            id,
            json!({
                "generation": self.generation,
                "cap_id": parsed.cap_id,
                "revoked": revoked,
            }),
        )
    }

    fn handle_capability_revocations(&self, id: Uuid, params: Value) -> RpcResponse {
        let parsed: RevocationsPageParams = if params.is_null() {
            RevocationsPageParams {
                cursor: 0,
                limit: crate::capability::MAX_REVOCATIONS_PAGE_LIMIT,
            }
        } else {
            match serde_json::from_value(params) {
                Ok(p) => p,
                Err(err) => {
                    return RpcResponse::err(
                        id,
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("invalid revocations params: {err}"),
                        ),
                    );
                }
            }
        };

        match self
            .capabilities
            .revocations_page(parsed.cursor, parsed.limit, self.clock.now_unix())
        {
            Ok(page) => RpcResponse::ok(
                id,
                json!({
                    "generation": self.generation,
                    "revocation_version": page.revocation_version,
                    "revocations": page.revocations,
                    "next_cursor": page.next_cursor,
                }),
            ),
            Err(err) => RpcResponse::err(id, map_capability_err(err)),
        }
    }

    async fn handle_rate_limit_snapshot(&self, id: Uuid) -> RpcResponse {
        match self.rate_limits.snapshot().await {
            Ok(snapshot) => serialize_result(id, snapshot),
            Err(msg) => RpcResponse::err(id, RpcError::new("rate_limit_error", msg)),
        }
    }
}

fn map_app_error(error: ResolveAppError) -> RpcError {
    match error {
        ResolveAppError::NotConfigured(message) => RpcError::new(ERR_NOT_CONFIGURED, message),
        ResolveAppError::RepoNotAllowed(message) => RpcError::new(ERR_REPO_NOT_ALLOWED, message),
    }
}

fn is_qa_repo_inaccessible(kind: TokenKind, error: &TokenIssueError) -> bool {
    let (
        TokenKind::Qa,
        TokenIssueError::Upstream {
            status: Some(422),
            message,
        },
    ) = (kind, error)
    else {
        return false;
    };
    message
        .strip_prefix("GitHub API error (HTTP 422): ")
        .is_some_and(|reason| {
            let reason = reason.trim().trim_end_matches('.');
            reason.eq_ignore_ascii_case("repository not accessible")
                || reason.eq_ignore_ascii_case(
                    "There is at least one repository that does not exist or is not accessible to the parent installation",
                )
        })
}

fn log_qa_repo_inaccessible(repo: &str, message: &str) {
    tracing::debug!(kind = TokenKind::Qa.as_str(), repo, error = %message, "token minting failed");
}

fn token_response(
    id: Uuid,
    kind: TokenKind,
    repo: &str,
    app_id: u64,
    issued: Result<crate::traits::IssuedToken, TokenIssueError>,
) -> RpcResponse {
    let token = match issued {
        Ok(token) => token,
        Err(error) => {
            let message = match (kind, &error) {
                (TokenKind::ControlPlane, _) => "control-plane token minting failed".to_owned(),
                (
                    TokenKind::WorkflowPush | TokenKind::WorkflowMerge,
                    TokenIssueError::Upstream { status, .. },
                ) => format!("workflow token minting failed (status {status:?})"),
                _ => error.to_string(),
            };
            if is_qa_repo_inaccessible(kind, &error) {
                log_qa_repo_inaccessible(repo, &message);
            } else {
                tracing::error!(kind = kind.as_str(), repo, error = %message, "token minting failed");
            }
            return RpcResponse::err(id, RpcError::new(ERR_TOKEN_ISSUE_FAILED, message));
        }
    };
    serialize_result(
        id,
        TokenRpcResponse {
            token: token.token.expose_secret(),
            expires_at: token.expires_at.to_rfc3339(),
            cached: token.cached,
            installation_id: token.installation_id,
            app_id: token.app_slug.as_ref().map(|_| app_id),
            app_slug: token.app_slug,
        },
    )
}

fn authorize_request(
    peer: Option<PeerRole>,
    req: &RpcRequest,
) -> Result<(PeerRole, BrokerOp), RpcError> {
    let role = peer
        .filter(|role| is_connection_allowed(Some(*role)))
        .ok_or_else(|| RpcError::new(ERR_FORBIDDEN, "caller is not authorized to access broker"))?;
    let op_name = req.validate()?;
    let op = BrokerOp::parse(op_name)
        .ok_or_else(|| RpcError::new(ERR_UNKNOWN_OP, format!("unknown broker op: {op_name}")))?;
    if !is_op_allowed(role, op) {
        tracing::warn!(
            role = role.as_str(),
            op = op.as_str(),
            "broker refused unauthorized operation"
        );
        return Err(RpcError::new(
            ERR_FORBIDDEN,
            format!("role {} is not permitted to invoke {}", role, op.as_str()),
        ));
    }
    Ok((role, op))
}

fn serialize_result(id: Uuid, value: impl Serialize) -> RpcResponse {
    match serde_json::to_value(value) {
        Ok(value) => RpcResponse::ok(id, value),
        Err(_) => RpcResponse::err(
            id,
            RpcError::new(
                foreman_protocol::ERR_INTERNAL,
                "could not encode broker response",
            ),
        ),
    }
}

fn parse_repo_param(kind: TokenKind, params: Value) -> Result<RefreshableTokenParams, RpcError> {
    let mut request = if matches!(
        kind,
        TokenKind::ControlPlane | TokenKind::WorkflowPush | TokenKind::WorkflowMerge
    ) {
        if params
            .get("rejected_token_sha256")
            .is_some_and(Value::is_null)
        {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "null rejected token digest",
            ));
        }
        serde_json::from_value::<RefreshableTokenParams>(params)
    } else {
        serde_json::from_value::<RepoTokenParams>(params).map(|p| RefreshableTokenParams {
            repo: p.repo,
            force_refresh: false,
            rejected_token_sha256: None,
        })
    }
    .map_err(|_| RpcError::new(ERR_INVALID_PARAMS, "invalid repo params"))?;
    if request.rejected_token_sha256.is_some() && !request.force_refresh {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "rejected token digest requires force_refresh",
        ));
    }
    request.repo =
        validate_repo_slug(&request.repo).map_err(|msg| RpcError::new(ERR_INVALID_PARAMS, msg))?;
    Ok(request)
}

fn map_capability_err(err: CapabilityRegistryError) -> RpcError {
    match err {
        CapabilityRegistryError::InvalidParams(msg) => RpcError::new(ERR_INVALID_PARAMS, msg),
        CapabilityRegistryError::RepoNotAllowed(repo) => RpcError::new(
            ERR_REPO_NOT_ALLOWED,
            format!("repository {repo} is not in the broker allowlist"),
        ),
        other => RpcError::new(ERR_CAPABILITY_ERROR, other.to_string()),
    }
}

fn ipc_err_to_io(err: IpcError) -> io::Error {
    match err {
        IpcError::Io(e) | IpcError::IoPath { source: e, .. } => e,
        other => io::Error::other(other),
    }
}

struct BrokerRpcHandler {
    service: Arc<BrokerService>,
    limits: BrokerServerLimits,
}

impl RpcHandler for BrokerRpcHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        if is_connection_allowed(role) {
            Ok(())
        } else {
            Err(RpcError::new(
                ERR_FORBIDDEN,
                "caller is not authorized to access broker",
            ))
        }
    }

    fn max_connections_for_peer(&self, peer: PeerCredentials, default_max: usize) -> usize {
        match self.service.config().uid_map.resolve(peer.uid) {
            Some(PeerRole::LanePrimary | PeerRole::LaneRouted) => {
                self.limits.max_lane_connections_per_uid
            }
            _ => default_max,
        }
    }

    fn on_connection_admitted(&self, peer: PeerCredentials, active: usize) {
        let raised = self.service.update_connections(peer.uid, |stats| {
            let raised = active > stats.peak;
            stats.peak = stats.peak.max(active);
            raised
        });
        if raised {
            tracing::info!(
                uid = peer.uid,
                role = self.service.role_name(peer.uid),
                peak = active,
                "new peak of simultaneous broker connections"
            );
        }
    }

    fn on_connection_rejected(&self, peer: PeerCredentials, cap: usize) {
        let stats = self.service.update_connections(peer.uid, |stats| {
            stats.rejected += 1;
            *stats
        });
        tracing::warn!(
            uid = peer.uid,
            role = self.service.role_name(peer.uid),
            cap,
            peak = stats.peak,
            rejected = stats.rejected,
            "broker refused a connection at the per-UID cap"
        );
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        _conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        let restart = req.op() == Some(BrokerOp::Restart.as_str());
        Box::pin(async move {
            RpcAction::respond_to(restart, self.service.handle_request(role, req).await)
        })
    }
}

/// Bound Unix-domain socket server for `foreman-brokerd` powered by `foreman_ipc`.
pub struct BrokerServer {
    socket_path: PathBuf,
    server: UnixRpcDaemonServer,
    service: Arc<BrokerService>,
    authenticator: Arc<dyn PeerAuthenticator>,
    limits: BrokerServerLimits,
}

impl BrokerServer {
    /// Binds `foreman-brokerd` on `socket_path` with an explicit [`PeerAuthenticator`] and
    /// default [`BrokerServerLimits`].
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        service: Arc<BrokerService>,
        authenticator: Arc<dyn PeerAuthenticator>,
        socket_mode: u32,
    ) -> io::Result<Self> {
        Self::bind_with_limits(
            socket_path,
            service,
            authenticator,
            socket_mode,
            BrokerServerLimits::default(),
        )
    }

    /// Binds `foreman-brokerd` with pinned parent validation, `flock` stale-socket guard,
    /// RAII cleanup, and explicit [`BrokerServerLimits`].
    pub fn bind_with_limits(
        socket_path: impl Into<PathBuf>,
        service: Arc<BrokerService>,
        authenticator: Arc<dyn PeerAuthenticator>,
        socket_mode: u32,
        limits: BrokerServerLimits,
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
            limits,
        })
    }

    /// Binds `foreman-brokerd` with the default OS kernel credential authenticator.
    pub fn bind_os(
        socket_path: impl Into<PathBuf>,
        service: Arc<BrokerService>,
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
    pub fn from_bound_os(bound: BoundUnixSocket, service: Arc<BrokerService>) -> io::Result<Self> {
        let socket_path = bound.path().to_path_buf();
        Ok(Self {
            socket_path,
            server: UnixRpcDaemonServer::new(bound, BrokerServerLimits::default().into()),
            service,
            authenticator: Arc::new(OsPeerAuthenticator),
            limits: BrokerServerLimits::default(),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn service(&self) -> &Arc<BrokerService> {
        &self.service
    }

    pub async fn serve(self, shutdown: watch::Receiver<bool>) -> io::Result<()> {
        self.server
            .serve_with_authenticator(
                Arc::new(BrokerRpcHandler {
                    service: self.service,
                    limits: self.limits,
                }),
                self.authenticator,
                shutdown,
            )
            .await
            .map_err(ipc_err_to_io)
    }
}

impl From<BrokerServerLimits> for UnixRpcServerConfig {
    fn from(limits: BrokerServerLimits) -> Self {
        UnixRpcServerConfig {
            max_connections: limits.max_connections,
            max_connections_per_uid: limits.max_connections_per_uid,
            max_request_frame_bytes: limits.max_frame_bytes,
            max_response_frame_bytes: limits.max_frame_bytes,
            read_timeout: limits.frame_read_timeout,
            write_timeout: limits.frame_write_timeout,
            ..UnixRpcServerConfig::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata};

    use super::*;

    #[derive(Clone, Default)]
    struct LevelLog(Arc<Mutex<Vec<Level>>>);

    impl tracing::Subscriber for LevelLog {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "foreman_brokerd::server"
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn only_inaccessible_qa_repositories_are_logged_below_error() {
        const NOT_ACCESSIBLE: &str = "Repository not accessible";
        const NOT_IN_INSTALLATION: &str = "There is at least one repository that does not exist or is not accessible to the parent installation.";
        const NOT_GRANTED: &str = "The permissions requested are not granted to this installation.";

        for (kind, status, reason, level) in [
            (TokenKind::Qa, 422, NOT_ACCESSIBLE, Level::DEBUG),
            (TokenKind::Qa, 422, NOT_IN_INSTALLATION, Level::DEBUG),
            (TokenKind::Qa, 422, NOT_GRANTED, Level::ERROR),
            (TokenKind::Qa, 404, NOT_ACCESSIBLE, Level::ERROR),
            (TokenKind::Qa, 500, "Server Error", Level::ERROR),
            (TokenKind::Reviewer, 422, NOT_ACCESSIBLE, Level::ERROR),
            (TokenKind::Lane, 422, NOT_IN_INSTALLATION, Level::ERROR),
            (TokenKind::ControlPlane, 422, NOT_ACCESSIBLE, Level::ERROR),
            (TokenKind::QaEvidenceRead, 422, NOT_ACCESSIBLE, Level::ERROR),
            (TokenKind::WorkflowPush, 422, NOT_GRANTED, Level::ERROR),
            (TokenKind::WorkflowMerge, 500, NOT_ACCESSIBLE, Level::ERROR),
        ] {
            let issued = Err(TokenIssueError::Upstream {
                status: Some(status),
                message: GitHubError::Api {
                    status,
                    message: reason.to_owned(),
                    body: None,
                }
                .to_string(),
            });
            let log = LevelLog::default();
            let response = tracing::subscriber::with_default(log.clone(), || {
                token_response(Uuid::nil(), kind, "acme/widgets", 1, issued)
            });

            let message = match kind {
                TokenKind::ControlPlane => "control-plane token minting failed".to_owned(),
                TokenKind::WorkflowPush | TokenKind::WorkflowMerge => {
                    format!("workflow token minting failed (status Some({status}))")
                }
                _ => format!(
                    "upstream GitHub token minting failed (status Some({status})): GitHub API error (HTTP {status}): {reason}"
                ),
            };
            assert_eq!(
                response.error(),
                Some(&RpcError::new(ERR_TOKEN_ISSUE_FAILED, message))
            );
            assert_eq!(
                *log.0.lock().unwrap(),
                [level],
                "{kind:?} {status} {reason}"
            );
        }
    }
}
