use std::ops::ControlFlow;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_ipc::RpcConnection;
use foreman_protocol::{EventsSubscribeParams, RpcError, RpcResponse, WatchEvent};
use foreman_store::{EventRecord, GLOBAL_EVENT_REPO};
use serde_json::{Value, json};
use tokio::sync::{broadcast, broadcast::error::RecvError, watch};
use tokio::time::Instant;
use tracing::warn;
use uuid::Uuid;

use super::lane::CapabilityLifetime;
use super::{parse, recv_revocation, to_rpc_json};
use crate::core::{DaemonCore, PersistedWatchEvent};
use crate::error::{ERR_INVALID_PARAMS, ForemandError};
use crate::peer::Clock;

const EVENT_REPLAY_BATCH_SIZE: usize = 512;
const WALL_CLOCK_CHECK: Duration = Duration::from_secs(1);

struct StreamCursor<'a> {
    id: Uuid,
    core: &'a DaemonCore,
    cap: Option<CapabilityLifetime>,
    repo_filter: Option<String>,
    limit: Option<usize>,
    last_seq: i64,
    sent: usize,
    done: Option<&'static str>,
}

impl StreamCursor<'_> {
    async fn send_done(&mut self, conn: &mut RpcConnection, reason: &'static str) {
        self.done = Some(reason);
        let _ = conn
            .send_done(
                self.id,
                json!({ "last_seq": self.last_seq, "sent": self.sent, "reason": reason }),
            )
            .await;
    }

    async fn send_error(&self, conn: &mut RpcConnection, err: ForemandError) -> ControlFlow<()> {
        let _ = conn
            .send_response(&RpcResponse::err(self.id, err.to_rpc_error()))
            .await;
        ControlFlow::Break(())
    }

    fn cap_failure(&self) -> Option<&'static str> {
        let cap = self.cap?;
        if self.core.is_cap_revoked_locally(cap.id) {
            Some("capability_revoked")
        } else if self.core.clock.now_unix() >= cap.expires_at {
            Some("capability_expired")
        } else {
            None
        }
    }

    async fn send_item(
        &mut self,
        conn: &mut RpcConnection,
        ev: &PersistedWatchEvent,
    ) -> ControlFlow<()> {
        if let Some(reason) = self.cap_failure() {
            self.send_done(conn, reason).await;
            return ControlFlow::Break(());
        }
        self.last_seq = ev.seq;
        if self.repo_filter.is_some()
            && ev.repo == GLOBAL_EVENT_REPO
            && matches!(ev.event, WatchEvent::HostPressureChanged { .. })
        {
            return ControlFlow::Continue(());
        }
        let value = match to_rpc_json(ev) {
            Ok(value) => value,
            Err(err) => return self.send_error(conn, err).await,
        };
        if conn.send_chunk(self.id, value).await.is_err() {
            return ControlFlow::Break(());
        }
        self.sent += 1;
        if self.limit.is_some_and(|l| self.sent >= l) {
            self.send_done(conn, "limit_reached").await;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    async fn replay(&mut self, conn: &mut RpcConnection) -> ControlFlow<()> {
        loop {
            let rem = self
                .limit
                .map(|l| l.saturating_sub(self.sent))
                .unwrap_or(EVENT_REPLAY_BATCH_SIZE)
                .min(EVENT_REPLAY_BATCH_SIZE);
            if rem == 0 {
                self.send_done(conn, "limit_reached").await;
                return ControlFlow::Break(());
            }
            let batch = match self
                .core
                .store
                .query_events_since(self.repo_filter.as_deref(), self.last_seq, rem)
                .await
            {
                Ok(rows) => rows,
                Err(err) => return self.send_error(conn, err.into()).await,
            };
            let fetched = batch.len();
            for row in batch {
                let seq = row.seq;
                let Some(event) = readable_event(row) else {
                    self.last_seq = seq;
                    continue;
                };
                self.send_item(conn, &event).await?;
            }
            if fetched < rem {
                return ControlFlow::Continue(());
            }
        }
    }

    async fn follow(&mut self, conn: &mut RpcConnection, mut wait: EventWait) -> ControlFlow<()> {
        loop {
            if self.sent > 0 {
                wait.start_batch_window();
            }
            match wait.next(conn, self).await {
                EventWake::Done(reason) => {
                    let reason = self.cap_failure().unwrap_or(reason);
                    self.send_done(conn, reason).await;
                    return ControlFlow::Break(());
                }
                EventWake::PeerClosed => return ControlFlow::Break(()),
                EventWake::Event(Ok(ev)) => {
                    let in_scope = self.repo_filter.as_deref().is_none_or(|r| {
                        ev.repo.eq_ignore_ascii_case(r) || ev.repo == GLOBAL_EVENT_REPO
                    });
                    if ev.seq > self.last_seq && in_scope {
                        self.send_item(conn, &ev).await?;
                    }
                }
                EventWake::Event(Err(RecvError::Lagged(_))) => self.replay(conn).await?,
                EventWake::Event(Err(RecvError::Closed)) => {
                    self.send_done(conn, "closed").await;
                    return ControlFlow::Break(());
                }
            }
        }
    }
}

fn readable_event(row: EventRecord) -> Option<PersistedWatchEvent> {
    let event = serde_json::from_str(&row.payload_json)
        .inspect_err(
            |error| warn!(seq = row.seq, %error, "skipping an unreadable event during replay"),
        )
        .ok()?;
    Some(PersistedWatchEvent {
        seq: row.seq,
        repo: row.repo,
        event,
    })
}

/// Passes when either clock reaches it. macOS stops the monotonic clock while the host sleeps,
/// and the wall clock can be set backwards.
#[derive(Clone, Copy)]
struct Deadline {
    monotonic: Instant,
    wall_unix: i64,
}

impl Deadline {
    /// Allows one more wall second because `now_unix` drops the fraction of the current one.
    fn after_secs(clock: &dyn Clock, secs: u64) -> Self {
        let wall_secs = i64::try_from(secs).unwrap_or(i64::MAX).saturating_add(1);
        Self {
            monotonic: Instant::now() + Duration::from_secs(secs),
            wall_unix: clock.now_unix().saturating_add(wall_secs),
        }
    }

    async fn passed(deadline: Option<Self>, clock: &dyn Clock) {
        let Some(Self {
            monotonic,
            wall_unix,
        }) = deadline
        else {
            return std::future::pending().await;
        };
        while Instant::now() < monotonic && clock.now_unix() < wall_unix {
            tokio::time::sleep_until(monotonic.min(Instant::now() + WALL_CLOCK_CHECK)).await;
        }
    }
}

struct EventWait {
    events: broadcast::Receiver<PersistedWatchEvent>,
    revocations: Option<broadcast::Receiver<Uuid>>,
    shutdown: watch::Receiver<bool>,
    cap_expiry: Option<Deadline>,
    idle: Option<Deadline>,
    batch: Option<Instant>,
    batch_window_ms: Option<u64>,
}

enum EventWake {
    Done(&'static str),
    PeerClosed,
    Event(Result<PersistedWatchEvent, RecvError>),
}

impl EventWait {
    fn start_batch_window(&mut self) {
        self.idle = None;
        if let Some(ms) = self.batch_window_ms.take() {
            self.batch = Some(Instant::now() + Duration::from_millis(ms));
        }
    }

    async fn next(&mut self, conn: &mut RpcConnection, cursor: &StreamCursor<'_>) -> EventWake {
        let clock = cursor.core.clock.as_ref();
        loop {
            let next = tokio::select! {
                biased;
                changed = self.shutdown.changed() => {
                    if changed.is_err() || *self.shutdown.borrow() {
                        EventWake::Done("shutdown")
                    } else {
                        continue;
                    }
                }
                () = conn.wait_closed() => EventWake::PeerClosed,
                () = Deadline::passed(self.cap_expiry, clock) => EventWake::Done("capability_expired"),
                rev = recv_revocation(&mut self.revocations) => {
                    let Some(cap) = cursor.cap else { continue };
                    let revoked = match rev {
                        Ok(id) => id == cap.id,
                        Err(RecvError::Lagged(_)) => cursor.core.is_cap_revoked_locally(cap.id),
                        Err(RecvError::Closed) => false,
                    };
                    if !revoked {
                        continue;
                    }
                    EventWake::Done("capability_revoked")
                }
                () = wait_until(self.batch) => EventWake::Done("batch_complete"),
                () = Deadline::passed(self.idle, clock) => EventWake::Done("heartbeat_timeout"),
                recv = self.events.recv() => EventWake::Event(recv),
            };
            return next;
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        None => std::future::pending().await,
        Some(at) if at > Instant::now() => tokio::time::sleep_until(at).await,
        Some(_) => (),
    }
}

pub(super) async fn handle_events_subscribe_conn(
    id: Uuid,
    params: EventsSubscribeParams,
    core: &DaemonCore,
    capability: Option<CapabilityLifetime>,
    conn: &mut RpcConnection,
) {
    // Tokio broadcast receivers only see messages sent after subscribing.
    let events = core.subscribe_events();
    let revocations = capability.map(|_| core.subscribe_revocations());
    let mut cursor = StreamCursor {
        id,
        core,
        cap: capability,
        repo_filter: params.repo,
        limit: params.limit,
        last_seq: i64::try_from(params.since_seq.unwrap_or(0)).unwrap_or(i64::MAX),
        sent: 0,
        done: None,
    };
    if let Some(reason) = cursor.cap_failure() {
        cursor.send_done(conn, reason).await;
        return;
    }
    let idle = params
        .max_wait_secs
        .map(|secs| Deadline::after_secs(core.clock.as_ref(), secs));
    if cursor.replay(conn).await.is_break() {
        return;
    }

    let mut shutdown = conn.shutdown_rx();
    if *shutdown.borrow_and_update() {
        cursor.send_done(conn, "shutdown").await;
        return;
    }
    let cap_expiry = capability.map(|cap| Deadline {
        monotonic: Instant::now() + cap.remaining(core.clock.now_unix()),
        wall_unix: cap.expires_at,
    });
    let _ = cursor
        .follow(
            conn,
            EventWait {
                events,
                revocations,
                shutdown,
                cap_expiry,
                idle,
                batch: None,
                batch_window_ms: params.batch_window_ms,
            },
        )
        .await;
    if let (None, Some(repo), Some(reason @ ("heartbeat_timeout" | "batch_complete"))) =
        (capability, &cursor.repo_filter, cursor.done)
    {
        let expired_empty = reason == "heartbeat_timeout";
        core.record_wake_admission(repo, expired_empty).await;
    }
}

pub(super) fn parse_subscribe_params(params: Value) -> Result<EventsSubscribeParams, RpcError> {
    let mut p: EventsSubscribeParams = parse(params)?;
    for (field, value, range) in [
        (
            "batch_window_ms",
            p.batch_window_ms,
            EventsSubscribeParams::BATCH_MS,
        ),
        (
            "max_wait_secs",
            p.max_wait_secs,
            EventsSubscribeParams::WAIT_SECS,
        ),
    ] {
        if value.is_some_and(|v| !range.contains(&v)) {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("{field} must be in {range:?}"),
            ));
        }
    }
    if let Some(repo) = &mut p.repo {
        *repo = RepoSlug::parse(repo)
            .map_err(|e| RpcError::new(ERR_INVALID_PARAMS, e.to_string()))?
            .canonical()
            .as_str()
            .to_owned();
    }
    Ok(p)
}
