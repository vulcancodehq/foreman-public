use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_ipc::{
    BoxFuture as IpcBoxFuture, PeerAuthenticator, PeerCredentials, RpcAction, RpcConnection,
    RpcHandler, serve_unix_rpc_with_authenticator,
};
use foreman_protocol::{
    CapClaims, EventsSubscribeParams, RpcError, RpcRequest, parse_empty_params,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::events::{handle_events_subscribe_conn, parse_subscribe_params};
use super::founder::pr_status_json;
use super::slots::{handle_slot_acquire_conn, handle_slot_unary};
use super::{
    lane_ipc_server_config, map_err, map_serve_result, parse, respond, to_rpc_json,
    wait_for_shutdown,
};
use crate::core::DaemonCore;
use crate::error::{ERR_FORBIDDEN, ERR_INVALID_PARAMS, ERR_NOT_IMPLEMENTED, ForemandResult};
use crate::lifecycle::LaneLifecycle;
use crate::peer::{BoundUnixListener, LanePeerPolicy, bind_lane_unix_listener};

struct LaneRpcHandler {
    core: Arc<DaemonCore>,
    lane_policy: LanePeerPolicy,
    lifecycle: Option<Arc<LaneLifecycle>>,
}

impl RpcHandler for LaneRpcHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        if self.lane_policy.is_allowed(peer) {
            Ok(())
        } else {
            Err(RpcError::new(
                ERR_FORBIDDEN,
                format!("peer uid {} is not authorized for lane socket", peer.uid),
            ))
        }
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        mut req: RpcRequest,
        conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        Box::pin(async move {
            let params = req.params.take();
            let op = req.op().unwrap_or("");
            let lane = LanePeer {
                core: &self.core,
                peer,
                founder_uid: self.lane_policy.founder_uid(),
            };
            let result = match op {
                "ping" => handle_ping(&self.core, params),
                "status" => handle_status(lane, self.lifecycle.as_ref(), params).await,
                "pr.status" => handle_pr_status(lane, params).await,
                "events.subscribe" => match lane.subscribe_params(params).await {
                    Ok((params, capability)) => {
                        handle_events_subscribe_conn(
                            req.id,
                            params,
                            &self.core,
                            Some(capability),
                            conn,
                        )
                        .await;
                        return RpcAction::Close;
                    }
                    Err(err) => Err(err),
                },
                "lane.park_armed" => handle_park_armed(lane, self.lifecycle.as_ref(), params).await,
                "slot.acquire" => {
                    return handle_slot_acquire_conn(req.id, params, lane.core, conn, Some(lane))
                        .await;
                }
                "slot.release" | "slot.heartbeat" | "slot.status" => {
                    handle_slot_unary(lane.core, op, params, Some(lane)).await
                }
                other => Err(RpcError::new(
                    ERR_FORBIDDEN,
                    format!("operation {other:?} is forbidden on foremand-lane socket"),
                )),
            };
            respond(req.id, result)
        })
    }
}

/// Lane-facing Unix socket server with per-operation capability verification.
pub struct LaneRpcServer {
    socket_path: PathBuf,
    bound: BoundUnixListener,
    core: Arc<DaemonCore>,
    authenticator: Arc<dyn PeerAuthenticator>,
    lane_policy: LanePeerPolicy,
    lifecycle: Option<Arc<LaneLifecycle>>,
}

impl LaneRpcServer {
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        core: Arc<DaemonCore>,
        authenticator: Arc<dyn PeerAuthenticator>,
        lane_policy: LanePeerPolicy,
    ) -> ForemandResult<Self> {
        let socket_path = socket_path.into();
        let bound = bind_lane_unix_listener(&socket_path)?;
        Ok(Self::from_bound(
            socket_path,
            bound,
            core,
            authenticator,
            lane_policy,
        ))
    }

    pub fn from_bound(
        socket_path: impl Into<PathBuf>,
        bound: BoundUnixListener,
        core: Arc<DaemonCore>,
        authenticator: Arc<dyn PeerAuthenticator>,
        lane_policy: LanePeerPolicy,
    ) -> Self {
        Self {
            socket_path: socket_path.into(),
            bound,
            core,
            authenticator,
            lane_policy,
            lifecycle: None,
        }
    }

    pub fn with_lifecycle(mut self, lifecycle: Arc<LaneLifecycle>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn serve(self, shutdown: watch::Receiver<bool>) -> io::Result<()> {
        let (listener, _cleanup) = self.bound.into_parts();
        let cfg = lane_ipc_server_config(&self.core.config);
        let handler = Arc::new(LaneRpcHandler {
            core: self.core,
            lane_policy: self.lane_policy,
            lifecycle: self.lifecycle,
        });
        let res = serve_unix_rpc_with_authenticator(
            listener,
            cfg,
            handler,
            self.authenticator,
            wait_for_shutdown(shutdown),
        )
        .await;
        drop(_cleanup);
        map_serve_result(res)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneStatusParams {
    capability: SecretString,
    #[serde(default)]
    repo: Option<String>,
}

impl fmt::Debug for LaneStatusParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaneStatusParams")
            .field("capability", &"[REDACTED]")
            .field("repo", &self.repo)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanePrStatusParams {
    capability: SecretString,
    #[serde(default)]
    repo: Option<String>,
    pr: u64,
}

impl fmt::Debug for LanePrStatusParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LanePrStatusParams")
            .field("capability", &"[REDACTED]")
            .field("repo", &self.repo)
            .field("pr", &self.pr)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneParkArmedParams {
    capability: SecretString,
    #[serde(default)]
    attempt_id: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    issue: Option<u64>,
    pr_number: u64,
}

impl fmt::Debug for LaneParkArmedParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaneParkArmedParams")
            .field("capability", &"[REDACTED]")
            .field("attempt_id", &self.attempt_id)
            .field("repo", &self.repo)
            .field("issue", &self.issue)
            .field("pr_number", &self.pr_number)
            .finish()
    }
}

#[derive(Clone, Copy)]
pub(super) struct LanePeer<'a> {
    core: &'a DaemonCore,
    peer: PeerCredentials,
    founder_uid: u32,
}

impl LanePeer<'_> {
    pub(super) async fn verify_capability(&self, token: &str) -> Result<CapClaims, RpcError> {
        self.core
            .verify_lane_capability(token, self.peer, self.founder_uid)
            .await
    }

    async fn subscribe_params(
        &self,
        mut params: Value,
    ) -> Result<(EventsSubscribeParams, CapabilityLifetime), RpcError> {
        let capability = params
            .as_object_mut()
            .and_then(|p| p.remove("capability"))
            .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "missing capability"))?;
        let token = capability
            .as_str()
            .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "invalid capability"))?;
        let mut p = parse_subscribe_params(params)?;
        let claims = self.verify_capability(token).await?;
        let bound_repo = capability_repo(&claims)?;
        if let Some(requested) = &p.repo {
            check_repo_binding(&bound_repo, requested, requested)?;
        }
        p.repo = Some(bound_repo);
        Ok((p, CapabilityLifetime::from(&claims)))
    }
}

#[derive(Clone, Copy)]
pub(super) struct CapabilityLifetime {
    pub(super) id: Uuid,
    pub(super) expires_at: i64,
}

impl From<&CapClaims> for CapabilityLifetime {
    fn from(claims: &CapClaims) -> Self {
        Self {
            id: claims.cap_id,
            expires_at: claims.exp_unix,
        }
    }
}

impl CapabilityLifetime {
    pub(super) fn remaining(self, now_unix: i64) -> Duration {
        Duration::from_secs(self.expires_at.saturating_sub(now_unix).max(0) as u64)
    }
}

pub(super) fn capability_repo(claims: &CapClaims) -> Result<String, RpcError> {
    let slug = RepoSlug::parse(&claims.repo)
        .map_err(|e| RpcError::new(ERR_FORBIDDEN, format!("invalid capability repo: {e}")))?;
    Ok(slug.canonical().as_str().to_owned())
}

fn check_repo_binding(bound_repo: &str, canonical: &str, requested: &str) -> Result<(), RpcError> {
    if !canonical.eq_ignore_ascii_case(bound_repo) {
        return Err(RpcError::new(
            ERR_FORBIDDEN,
            format!("capability is bound to repo {bound_repo}, not {requested}"),
        ));
    }
    Ok(())
}

pub(super) fn check_requested_repo(
    bound_repo: &str,
    requested: Option<&str>,
) -> Result<(), RpcError> {
    if let Some(raw) = requested {
        let slug =
            RepoSlug::parse(raw).map_err(|e| RpcError::new(ERR_INVALID_PARAMS, e.to_string()))?;
        check_repo_binding(bound_repo, slug.canonical().as_str(), raw)?;
    }
    Ok(())
}

fn handle_ping(core: &DaemonCore, params: Value) -> Result<Value, RpcError> {
    parse_empty_params(params, "ping")?;
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "uptime_secs": core.uptime_secs(),
        "role": "lane",
    }))
}

async fn handle_status(
    lane: LanePeer<'_>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: LaneStatusParams = parse(params)?;
    let claims = lane.verify_capability(p.capability.expose_secret()).await?;
    let bound_repo = capability_repo(&claims)?;
    check_requested_repo(&bound_repo, p.repo.as_deref())?;
    let event_cursor = lane
        .core
        .latest_event_cursor_for_repo(Some(&bound_repo))
        .await
        .map_err(map_err)?;
    let mut status = json!({
        "repo": bound_repo,
        "event_cursor": event_cursor,
    });
    if let Some(lifecycle) = lifecycle
        && let Some(occupancy) = lifecycle
            .live_occupancy(claims.attempt_id, claims.cap_id)
            .await
    {
        status["occupancy"] = json!(occupancy);
    }
    Ok(status)
}

async fn handle_pr_status(lane: LanePeer<'_>, params: Value) -> Result<Value, RpcError> {
    let p: LanePrStatusParams = parse(params)?;
    let claims = lane.verify_capability(p.capability.expose_secret()).await?;
    let bound_repo = capability_repo(&claims)?;
    check_requested_repo(&bound_repo, p.repo.as_deref())?;
    let attempt_id = claims.attempt_id.to_string();
    let snapshot = lane
        .core
        .store
        .load_pull_status_snapshot_tx(&bound_repo, p.pr, Some(&attempt_id))
        .await
        .map_err(|err| map_err(err.into()))?;
    let record = snapshot
        .lane
        .as_ref()
        .ok_or_else(|| RpcError::new(ERR_FORBIDDEN, "capability has no lane record"))?;
    if let Some(bound_pr) = record.pr_number
        && bound_pr != p.pr
    {
        return Err(RpcError::new(
            ERR_FORBIDDEN,
            format!("lane is bound to PR #{bound_pr}, not #{}", p.pr),
        ));
    }
    pr_status_json(&bound_repo, p.pr, snapshot, lane.core.reviewer_app_id()).map_err(map_err)
}

async fn handle_park_armed(
    lane: LanePeer<'_>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: LaneParkArmedParams = parse(params)?;
    let auth = lane
        .core
        .verify_lane_capability_for_park_armed(
            p.capability.expose_secret(),
            lane.peer,
            lane.founder_uid,
            p.pr_number,
        )
        .await?;
    let claims = auth.claims();
    let bound_repo = capability_repo(claims)?;
    if let Some(raw_aid) = &p.attempt_id {
        let parsed = Uuid::parse_str(raw_aid.trim())
            .map_err(|_| RpcError::new(ERR_INVALID_PARAMS, "invalid attempt_id UUID"))?;
        if parsed != claims.attempt_id {
            return Err(RpcError::new(
                ERR_FORBIDDEN,
                "capability attempt_id does not match requested attempt_id",
            ));
        }
    }
    check_requested_repo(&bound_repo, p.repo.as_deref())?;
    if let Some(issue) = p.issue
        && issue != claims.issue
    {
        return Err(RpcError::new(
            ERR_FORBIDDEN,
            format!(
                "capability is bound to issue #{}, not #{issue}",
                claims.issue
            ),
        ));
    }

    let lc = lifecycle.ok_or_else(|| {
        RpcError::new(
            ERR_NOT_IMPLEMENTED,
            "lifecycle op lane.park_armed not wired",
        )
    })?;
    let res = lc
        .park_lane_armed_with_capability(auth, p.pr_number)
        .await
        .map_err(map_err)?;
    to_rpc_json(res).map_err(map_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_debug_redacts_lane_params() {
        const TOKEN: &str = "fixture-lane-capability";
        let status: LaneStatusParams = parse(json!({ "capability": TOKEN })).unwrap();
        let park: LaneParkArmedParams =
            parse(json!({ "capability": TOKEN, "pr_number": 1 })).unwrap();
        let pr: LanePrStatusParams = parse(json!({ "capability": TOKEN, "pr": 1 })).unwrap();
        for debug in [
            format!("{status:?}"),
            format!("{park:?}"),
            format!("{pr:?}"),
        ] {
            assert!(debug.contains("[REDACTED]"));
            assert!(!debug.contains(TOKEN));
        }
    }
}
