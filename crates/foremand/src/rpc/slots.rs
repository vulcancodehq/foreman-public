use std::time::Duration;

use foreman_ipc::{RpcAction, RpcConnection};
use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, ERR_SHUTTING_DOWN, RpcError, RpcResponse, SlotAcquireParams,
    SlotHeartbeatParams, SlotKind, SlotLeaseView, SlotReleaseParams, SlotStatusParams,
    parse_empty_params,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, broadcast::error::RecvError, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::lane::{CapabilityLifetime, LanePeer, capability_repo, check_requested_repo};
use super::{map_err, parse, recv_revocation, respond, to_rpc_json, unknown_op};
use crate::core::DaemonCore;
use crate::error::{ERR_FORBIDDEN, ERR_INVALID_PARAMS};
use crate::scheduler::{MAX_SLOT_WAIT_TIMEOUT_MS, SlotAcquireStep, SlotLeaseRequest};

struct LaneSlotAuth<'a> {
    peer: LanePeer<'a>,
    token: &'a str,
    lifetime: CapabilityLifetime,
}

struct SlotAcquireRequest<'a> {
    id: Uuid,
    kind: SlotKind,
    holder_id: String,
    repo: Option<String>,
    lease_ttl_secs: Option<u64>,
    wait_timeout_ms: Option<u64>,
    lane: Option<LaneSlotAuth<'a>>,
}

impl<'a> SlotAcquireRequest<'a> {
    async fn from_params(
        id: Uuid,
        p: &'a mut SlotAcquireParams,
        lane: Option<LanePeer<'a>>,
    ) -> Result<Self, RpcError> {
        let (holder_id, repo, lane) = match lane {
            Some(peer) => {
                let token = slot_capability(p.capability.as_deref())?;
                let claims = peer.verify_capability(token).await?;
                let repo = capability_repo(&claims)?;
                let holder_id = claims.attempt_id.to_string();
                if let Some(requested) = &p.holder_id
                    && requested.trim() != holder_id
                {
                    return Err(RpcError::new(
                        ERR_FORBIDDEN,
                        "capability attempt_id does not match requested holder_id",
                    ));
                }
                check_requested_repo(&repo, p.repo.as_deref())?;
                let lifetime = CapabilityLifetime::from(&claims);
                (
                    holder_id,
                    Some(repo),
                    Some(LaneSlotAuth {
                        peer,
                        token,
                        lifetime,
                    }),
                )
            }
            None => (
                p.holder_id.take().unwrap_or_else(|| "founder".to_owned()),
                p.repo.take(),
                None,
            ),
        };
        Ok(Self {
            id,
            kind: p.kind,
            holder_id,
            repo,
            lease_ttl_secs: p.lease_ttl_secs,
            wait_timeout_ms: p.wait_timeout_ms,
            lane,
        })
    }

    fn wait_deadline(&self) -> Result<Option<Instant>, RpcError> {
        if let Some(ms) = self.wait_timeout_ms
            && ms > MAX_SLOT_WAIT_TIMEOUT_MS
        {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("wait_timeout_ms must be <= {MAX_SLOT_WAIT_TIMEOUT_MS}"),
            ));
        }
        Ok(self
            .wait_timeout_ms
            .filter(|&ms| ms > 0)
            .map(|ms| Instant::now() + Duration::from_millis(ms)))
    }

    async fn check_authority(&self, shutdown: &watch::Receiver<bool>) -> Result<(), RpcError> {
        if *shutdown.borrow() {
            return Err(shutdown_error());
        }
        if let Some(auth) = &self.lane {
            auth.peer.verify_capability(auth.token).await?;
        }
        Ok(())
    }

    async fn acquire(&self, core: &DaemonCore, conn: &mut RpcConnection) -> RpcAction {
        let deadline = match self.wait_deadline() {
            Ok(deadline) => deadline,
            Err(err) => return respond(self.id, Err(err)),
        };
        let max_per_holder = self
            .lane
            .as_ref()
            .map(|_| core.governor.config().max_builds_per_lane);
        let cap = self.lane.as_ref().map(|auth| auth.lifetime);
        let mut wait = SlotWait {
            shutdown: conn.shutdown_rx(),
            revocations: cap.map(|_| core.subscribe_revocations()),
        };
        loop {
            if let Err(err) = self.check_authority(&wait.shutdown).await {
                return close_with_error(conn, self.id, err).await;
            }

            // Tokio only delivers notify_waiters() to futures created before the notification.
            let notified = core.governor.slot_notify().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let step = core
                .governor
                .try_acquire_slot_once(SlotLeaseRequest {
                    kind: self.kind,
                    holder_id: &self.holder_id,
                    repo: self.repo.as_deref(),
                    lease_ttl_secs: self.lease_ttl_secs,
                    max_per_holder,
                })
                .await;
            match step {
                Ok(SlotAcquireStep::Acquired(lease)) => {
                    return self.send_lease(core, conn, &wait.shutdown, lease).await;
                }
                Err(err) => {
                    return send_slot_response(conn, RpcResponse::err(self.id, map_err(err))).await;
                }
                Ok(SlotAcquireStep::Busy { message, retry_at }) => {
                    let now = Instant::now();
                    let Some(deadline) = deadline.filter(|&at| now < at) else {
                        let err = RpcError::with_retry_at(ERR_CONCURRENCY_LIMIT, message, retry_at);
                        return send_slot_response(conn, RpcResponse::err(self.id, err)).await;
                    };
                    let until =
                        slot_wake_deadline(deadline, now, core.clock.now_unix(), retry_at, cap);
                    let wake = {
                        let _waiter = core.governor.register_slot_waiter();
                        wait.wake(conn, notified.as_mut(), until, cap).await
                    };
                    match wake {
                        SlotWake::Retry => {}
                        SlotWake::PeerClosed => return RpcAction::Close,
                        SlotWake::Error(err) => return close_with_error(conn, self.id, err).await,
                    }
                }
            }
        }
    }

    async fn send_lease(
        &self,
        core: &DaemonCore,
        conn: &mut RpcConnection,
        shutdown: &watch::Receiver<bool>,
        lease: SlotLeaseView,
    ) -> RpcAction {
        if let Err(err) = self.check_authority(shutdown).await {
            core.governor.rollback_acquired_slot(&lease.lease_id).await;
            return close_with_error(conn, self.id, err).await;
        }
        let value = match to_rpc_json(&lease) {
            Ok(value) => value,
            Err(err) => {
                core.governor.rollback_acquired_slot(&lease.lease_id).await;
                return send_slot_response(conn, RpcResponse::err(self.id, map_err(err))).await;
            }
        };
        let action = send_slot_response(conn, RpcResponse::ok(self.id, value)).await;
        if matches!(action, RpcAction::Close) {
            core.governor.rollback_acquired_slot(&lease.lease_id).await;
        }
        action
    }
}

struct SlotWait {
    shutdown: watch::Receiver<bool>,
    revocations: Option<broadcast::Receiver<Uuid>>,
}

enum SlotWake {
    Retry,
    PeerClosed,
    Error(RpcError),
}

impl SlotWait {
    async fn wake(
        &mut self,
        conn: &mut RpcConnection,
        notified: impl Future<Output = ()>,
        until: Instant,
        cap: Option<CapabilityLifetime>,
    ) -> SlotWake {
        tokio::select! {
            biased;
            changed = self.shutdown.changed() => {
                if changed.is_err() || *self.shutdown.borrow() {
                    SlotWake::Error(shutdown_error())
                } else {
                    SlotWake::Retry
                }
            }
            () = conn.wait_closed() => SlotWake::PeerClosed,
            rev = recv_revocation(&mut self.revocations) => {
                match rev {
                    Ok(id) if cap.is_some_and(|cap| cap.id == id) => {
                        SlotWake::Error(RpcError::new(ERR_FORBIDDEN, "lane capability revoked"))
                    }
                    Err(RecvError::Closed) => SlotWake::Error(shutdown_error()),
                    _ => SlotWake::Retry,
                }
            }
            () = notified => SlotWake::Retry,
            () = tokio::time::sleep_until(until) => SlotWake::Retry,
        }
    }
}

fn slot_wake_deadline(
    deadline: Instant,
    now: Instant,
    now_unix: i64,
    retry_at: i64,
    cap: Option<CapabilityLifetime>,
) -> Instant {
    let lease_wait = Duration::from_secs(retry_at.saturating_sub(now_unix).max(1) as u64);
    let at = deadline.min(now + lease_wait);
    cap.map_or(at, |cap| at.min(now + cap.remaining(now_unix)))
}

fn shutdown_error() -> RpcError {
    RpcError::new(ERR_SHUTTING_DOWN, "daemon is shutting down")
}

async fn send_slot_response(conn: &mut RpcConnection, response: RpcResponse) -> RpcAction {
    if conn.send_response(&response).await.is_ok() {
        RpcAction::Streamed
    } else {
        RpcAction::Close
    }
}

async fn close_with_error(conn: &mut RpcConnection, id: Uuid, err: RpcError) -> RpcAction {
    let _ = conn.send_response(&RpcResponse::err(id, err)).await;
    RpcAction::Close
}

pub(super) async fn handle_slot_acquire_conn(
    id: Uuid,
    params: Value,
    core: &DaemonCore,
    conn: &mut RpcConnection,
    lane: Option<LanePeer<'_>>,
) -> RpcAction {
    let mut params = match parse(params) {
        Ok(params) => params,
        Err(err) => return respond(id, Err(err)),
    };
    match SlotAcquireRequest::from_params(id, &mut params, lane).await {
        Ok(req) => req.acquire(core, conn).await,
        Err(err) => respond(id, Err(err)),
    }
}

fn slot_capability<T>(token: Option<T>) -> Result<T, RpcError> {
    token.ok_or_else(|| {
        RpcError::new(
            ERR_FORBIDDEN,
            "lane socket slot operation requires `capability`",
        )
    })
}

async fn slot_holder(
    lane: Option<LanePeer<'_>>,
    capability: Option<&str>,
) -> Result<Option<String>, RpcError> {
    let Some(lane) = lane else {
        return Ok(None);
    };
    let claims = lane.verify_capability(slot_capability(capability)?).await?;
    Ok(Some(claims.attempt_id.to_string()))
}

pub(super) async fn handle_slot_unary(
    core: &DaemonCore,
    op: &str,
    params: Value,
    lane: Option<LanePeer<'_>>,
) -> Result<Value, RpcError> {
    match op {
        "slot.release" => {
            let p: SlotReleaseParams = parse(params)?;
            let holder = slot_holder(lane, p.capability.as_deref()).await?;
            let lease = core
                .governor
                .release_slot(&p.lease_id, holder.as_deref())
                .await
                .map_err(map_err)?;
            to_rpc_json(lease).map_err(map_err)
        }
        "slot.heartbeat" => {
            let p: SlotHeartbeatParams = parse(params)?;
            let holder = slot_holder(lane, p.capability.as_deref()).await?;
            let lease = core
                .governor
                .heartbeat_slot(&p.lease_id, holder.as_deref(), p.lease_ttl_secs)
                .await
                .map_err(map_err)?;
            to_rpc_json(lease).map_err(map_err)
        }
        "slot.status" => {
            let p: SlotStatusParams = parse(params)?;
            let holder = slot_holder(lane, p.capability.as_deref()).await?;
            let mut status = core
                .governor
                .slot_status(p.kind.unwrap_or(SlotKind::Build))
                .await
                .map_err(map_err)?;
            if let Some(holder) = holder {
                status.leases.retain(|lease| lease.holder_id == holder);
            }
            to_rpc_json(status).map_err(map_err)
        }
        _ => Err(unknown_op(op)),
    }
}

pub(super) async fn handle_governor_unary(
    core: &DaemonCore,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match op {
        "quota.set" => {
            let quota = core
                .governor
                .set_repo_quota(parse(params)?)
                .await
                .map_err(map_err)?;
            to_rpc_json(quota).map_err(map_err)
        }
        "quota.list" => {
            parse_empty_params(params, "quota.list")?;
            let quotas = core.governor.list_repo_quotas().await.map_err(map_err)?;
            Ok(json!({ "quotas": quotas }))
        }
        "route.exhaust" => {
            let rec = core
                .governor
                .report_route_exhaustion(parse(params)?)
                .await
                .map_err(map_err)?;
            to_rpc_json(rec).map_err(map_err)
        }
        _ => Err(unknown_op(op)),
    }
}
