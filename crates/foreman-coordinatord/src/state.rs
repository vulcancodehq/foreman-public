//! Durable state. Every transition is one transaction, so a crash leaves the state before or after
//! it.

mod checks;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use foreman_runtime::ProcessIdentity;
use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt, query_vec};
use foreman_store::{
    Migration, SchemaProfile, Store, StoreConfig, StoreError, StoreResult, u64_to_sql,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::inspect::Records;
use crate::notify::{Alert, AlertStatus, TELEGRAM};

pub(crate) use checks::{
    AcceptedResult, AdmittedCheck, CheckLedger, CheckRecords, Delivered, DeliveryState,
    Destination, Disposition, DueCheck, DueDelivery, DueFiling, FilingEnd, FilingState, NewCheck,
    PendingNote, ScanUpdate, SeenComment, Settlement, Suspension,
};

const SCHEMA: Migration = Migration::from_static(
    200,
    "coordinatord_state",
    include_str!("../migrations/0200_coordinator.sql"),
);
const CHECKS_SCHEMA: Migration = Migration::from_static(
    201,
    "scheduled_checks",
    include_str!("../migrations/0201_scheduled_checks.sql"),
);
const CHECK_FILING_SCHEMA: Migration = Migration::from_static(
    202,
    "check_failure_filing",
    include_str!("../migrations/0202_check_failure_filing.sql"),
);
const CURSOR: &str = "event_cursor";
const DRAINING: &str = "draining";
const DAY_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum WorkState {
    Active,
    /// A verified draft waits to be applied.
    Verified,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub key: String,
    pub issue: u64,
    pub state: WorkState,
    pub payload: String,
}

/// A draft whose exact bytes passed verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedDraft {
    pub markdown: String,
    pub sha256: String,
    pub revision: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum LaneJobState {
    /// The launch was requested. Whether it started is not known yet.
    Reserved,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneJob {
    pub id: i64,
    pub issue: u64,
    pub state: LaneJobState,
    /// Attempts of the issue before the launch. A higher one is this job's lane.
    pub baseline_attempt: u32,
    pub attempt_id: Option<String>,
    pub review_allowance: u32,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reservation {
    Granted(i64),
    /// Another job of the kind is open.
    Busy,
    Exhausted(Cap),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Cap {
    DailyWakes,
    IssueWakes,
    LaneAttempts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum HandoffState {
    ReadyForFounder,
    Held,
    Invalidated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counters {
    pub wakes_today: u32,
    pub open_judges: u32,
    pub open_lanes: u32,
    pub undelivered_alerts: u32,
    pub uncertain_alerts: u32,
    pub oldest_undelivered_at: Option<i64>,
    /// Issues that wait for the founder. The health adds one for an emergency stop.
    pub open_holds: u32,
}

#[derive(Clone)]
pub struct CoordinatorState {
    store: Store,
    sent: Arc<SentStatuses>,
}

/// The statuses of the alerts that are sent, or `None` for all.
type SentStatuses = Option<BTreeSet<AlertStatus>>;

fn meta(conn: &Connection, key: &str) -> StoreResult<Option<String>> {
    query_opt(
        conn,
        "SELECT value FROM coordinator_meta WHERE key = ?1",
        (key,),
        |row| Ok(row.get(0)?),
    )
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO coordinator_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        (key, value),
    )?;
    Ok(())
}

fn hold_key(issue: impl std::fmt::Display) -> String {
    format!("hold:{issue}")
}

/// Holds the issue of an alert that asks for the founder until a judge, a lane or a ready pull
/// request follows. The alert may be an old one, because the issue can wait again for the same
/// reason. The alerts of cycles hold nothing here, because `handoffs` holds their issues.
fn open_hold(conn: &Connection, alert: &Alert, now: i64) -> StoreResult<()> {
    let asks_founder = matches!(
        alert.status,
        AlertStatus::NeedsDecision | AlertStatus::BudgetExhausted | AlertStatus::UiQaRequired
    );
    let Some(issue) = alert.issue.filter(|_| asks_founder) else {
        return Ok(());
    };
    if alert.source_id.starts_with("extra_check_cycle:") {
        return Ok(());
    }
    let hold = Work {
        key: hold_key(issue),
        issue,
        state: WorkState::Active,
        payload: String::new(),
    };
    put_work(conn, &hold, now)
}

fn close_hold(conn: &Connection, issue: i64) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM pending_work WHERE work_key = ?1",
        (hold_key(issue),),
    )?;
    Ok(())
}

/// Records a new alert. One that is not sent counts as delivered at once.
fn enqueue(conn: &Connection, sent: &SentStatuses, alert: &Alert, now: i64) -> StoreResult<bool> {
    let is_sent = sent
        .as_ref()
        .is_none_or(|statuses| statuses.contains(&alert.status));
    let state = if is_sent { "pending" } else { "delivered" };
    let json = serde_json::to_string(alert).map_err(|error| StoreError::InvalidValue {
        field: "alert",
        detail: error.to_string(),
    })?;
    let added = conn.execute(
        "INSERT INTO delivery_ledger
             (source_id, occurrence, channel, alert_json, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT DO NOTHING",
        (
            &alert.source_id,
            &alert.occurrence,
            TELEGRAM,
            json,
            state,
            now,
        ),
    )?;
    Ok(added == 1)
}

fn drop_stale_ready_alerts(conn: &Connection) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM delivery_ledger
         WHERE state = 'pending'
           AND json_extract(alert_json, '$.status') = 'ready_for_founder'
           AND NOT EXISTS (
               SELECT 1 FROM handoffs
               WHERE handoffs.pr = json_extract(alert_json, '$.pr')
                 AND handoffs.head_sha = json_extract(alert_json, '$.head_sha')
                 AND handoffs.state = 'ready_for_founder')",
        (),
    )?;
    Ok(())
}

fn put_work(conn: &Connection, work: &Work, now: i64) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO pending_work (work_key, issue, state, payload_json, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (work_key) DO UPDATE
         SET state = excluded.state, payload_json = excluded.payload_json,
             updated_at = excluded.updated_at",
        (
            &work.key,
            u64_to_sql(work.issue, "issue")?,
            <&str>::from(work.state),
            &work.payload,
            now,
        ),
    )?;
    Ok(())
}

pub(crate) fn used(conn: &Connection, scope: &str, kind: &str) -> StoreResult<u32> {
    let found = query_opt(
        conn,
        "SELECT used FROM budgets WHERE scope = ?1 AND kind = ?2",
        (scope, kind),
        |row| row.get_u32(0, "used"),
    )?;
    Ok(found.unwrap_or(0))
}

fn spend(conn: &Connection, scope: &str, kind: &str) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO budgets (scope, kind, used) VALUES (?1, ?2, 1)
         ON CONFLICT (scope, kind) DO UPDATE SET used = used + 1",
        (scope, kind),
    )?;
    Ok(())
}

pub(crate) fn day_scope(now: i64) -> String {
    format!("day:{}", now.div_euclid(DAY_SECS))
}

fn issue_scope(issue: u64) -> String {
    format!("issue:{issue}")
}

fn lane_revision_key(job: i64) -> String {
    format!("lane_revision:{job}")
}

fn hand_back_key(attempt_id: &str) -> String {
    format!("hand_back:{attempt_id}")
}

fn latest_lane_job_id(conn: &Connection, attempt_id: &str) -> StoreResult<Option<i64>> {
    query_opt(
        conn,
        "SELECT id FROM job_reservations
         WHERE kind = 'lane' AND attempt_id = ?1
         ORDER BY id DESC LIMIT 1",
        (attempt_id,),
        |row| Ok(row.get(0)?),
    )
}

fn work_payload(conn: &Connection, key: &str) -> StoreResult<Option<String>> {
    query_opt(
        conn,
        "SELECT payload_json FROM pending_work WHERE work_key = ?1",
        (key,),
        |row| Ok(row.get(0)?),
    )
}

#[derive(Serialize, Deserialize)]
struct PendingCheck {
    first_seen_at: i64,
}

fn has_open(conn: &Connection, kind: &str) -> StoreResult<bool> {
    let open = query_opt(
        conn,
        "SELECT 1 FROM job_reservations WHERE kind = ?1 AND state <> 'released'",
        (kind,),
        |_| Ok(()),
    )?;
    Ok(open.is_some())
}

fn insert_job(
    conn: &Connection,
    (kind, issue): (&str, u64),
    (baseline, allowance): (u32, u32),
    now: i64,
) -> StoreResult<i64> {
    conn.execute(
        "INSERT INTO job_reservations
             (kind, issue, state, baseline_attempt, review_allowance, created_at, updated_at)
         VALUES (?1, ?2, 'reserved', ?3, ?4, ?5, ?5)",
        (kind, u64_to_sql(issue, "issue")?, baseline, allowance, now),
    )?;
    Ok(conn.last_insert_rowid())
}

fn release(conn: &Connection, job: i64, now: i64) -> StoreResult<()> {
    conn.execute(
        "UPDATE job_reservations SET state = 'released', updated_at = ?2 WHERE id = ?1",
        (job, now),
    )?;
    Ok(())
}

impl CoordinatorState {
    /// Alerts with a status outside `sent` are only recorded.
    pub fn open(path: &Path, sent: Option<BTreeSet<AlertStatus>>) -> StoreResult<Self> {
        let config = StoreConfig {
            extra_migrations: vec![SCHEMA, CHECKS_SCHEMA, CHECK_FILING_SCHEMA],
            reader_pool_size: 1,
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
        };
        Ok(Self {
            store: Store::open_with_config(path, config)?,
            sent: Arc::new(sent),
        })
    }

    pub async fn shutdown(&self) -> StoreResult<()> {
        self.store.shutdown().await
    }

    pub async fn cursor(&self) -> StoreResult<Option<u64>> {
        self.store
            .read(|conn| Ok(meta(conn, CURSOR)?.and_then(|raw| raw.parse().ok())))
            .await
    }

    pub async fn set_cursor(&self, cursor: u64) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| set_meta(tx, CURSOR, &cursor.to_string()))
            .await
    }

    pub async fn draining(&self) -> StoreResult<bool> {
        self.store
            .read(|conn| Ok(meta(conn, DRAINING)?.as_deref() == Some("true")))
            .await
    }

    pub async fn set_draining(&self, draining: bool) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| set_meta(tx, DRAINING, &draining.to_string()))
            .await
    }

    pub async fn work(&self, key: &str) -> StoreResult<Option<Work>> {
        let key = key.to_owned();
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT work_key, issue, state, payload_json FROM pending_work WHERE work_key = ?1",
                    (&key,),
                    |row| {
                        Ok(Work {
                            key: row.get(0)?,
                            issue: row.get_u64(1, "issue")?,
                            state: parse(&row.get::<_, String>(2)?, "pending_work.state")?,
                            payload: row.get(3)?,
                        })
                    },
                )
            })
            .await
    }

    /// When the check of `key` was first seen pending. Starts at `now` unless a readable start is
    /// already recorded.
    pub async fn check_pending_since(&self, key: String, issue: u64, now: i64) -> StoreResult<i64> {
        self.store
            .write_tx(move |tx| {
                let stored = query_opt(
                    tx,
                    "SELECT payload_json FROM pending_work
                     WHERE work_key = ?1 AND state = 'active'",
                    (&key,),
                    |row| Ok(row.get::<_, String>(0)?),
                )?;
                let since = stored
                    .and_then(|payload| serde_json::from_str::<PendingCheck>(&payload).ok())
                    .map(|check| check.first_seen_at)
                    .filter(|since| *since <= now);
                if let Some(since) = since {
                    return Ok(since);
                }
                let work = Work {
                    key,
                    issue,
                    state: WorkState::Active,
                    payload: serde_json::json!(PendingCheck { first_seen_at: now }).to_string(),
                };
                put_work(tx, &work, now)?;
                Ok(now)
            })
            .await
    }

    /// Ends the pending time of a check that completed, so a later rerun gets its full time.
    pub async fn end_pending_check(&self, key: String, now: i64) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE pending_work SET state = 'done', updated_at = ?2
                     WHERE work_key = ?1 AND state = 'active'",
                    (key, now),
                )?;
                Ok(())
            })
            .await
    }

    /// Records the outcome of related pieces of work together with the alert that they raise.
    pub async fn settle_work(
        &self,
        works: impl IntoIterator<Item = Work>,
        alert: Option<Alert>,
        now: i64,
    ) -> StoreResult<()> {
        let works: Vec<_> = works.into_iter().collect();
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                for work in &works {
                    put_work(tx, work, now)?;
                }
                if let Some(alert) = &alert {
                    open_hold(tx, alert, now)?;
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    pub async fn raise(&self, alert: Alert, now: i64) -> StoreResult<bool> {
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                open_hold(tx, &alert, now)?;
                enqueue(tx, sent.as_ref(), &alert, now)
            })
            .await
    }

    /// The wakes and the lane attempts that an issue used.
    pub async fn issue_spent(&self, issue: u64) -> StoreResult<(u32, u32)> {
        self.store
            .read(move |conn| {
                let scope = issue_scope(issue);
                Ok((used(conn, &scope, "wake")?, used(conn, &scope, "lane")?))
            })
            .await
    }

    /// Spends one wake of the daily and the issue's cap and opens the only judge job. Records
    /// `work` with it, and leaves the stored work unchanged if the wake is refused.
    pub async fn reserve_judge(
        &self,
        issue: u64,
        work: Option<Work>,
        (daily, per_issue): (u32, u32),
        now: i64,
    ) -> StoreResult<Reservation> {
        self.store
            .write_tx(move |tx| {
                if has_open(tx, "judge")? {
                    return Ok(Reservation::Busy);
                }
                let (day, scope) = (day_scope(now), issue_scope(issue));
                if used(tx, &scope, "wake")? >= per_issue {
                    return Ok(Reservation::Exhausted(Cap::IssueWakes));
                }
                if used(tx, &day, "wake")? >= daily {
                    return Ok(Reservation::Exhausted(Cap::DailyWakes));
                }
                spend(tx, &day, "wake")?;
                spend(tx, &scope, "wake")?;
                if let Some(work) = &work {
                    put_work(tx, work, now)?;
                }
                close_hold(tx, u64_to_sql(issue, "issue")?)?;
                insert_job(tx, ("judge", issue), (0, 0), now).map(Reservation::Granted)
            })
            .await
    }

    pub async fn judge_started(&self, job: i64, process: ProcessIdentity) -> StoreResult<()> {
        let json = serde_json::to_string(&[
            u64::from(process.pid),
            u64::from(process.pgid),
            process.start_time_ns,
        ])
        .unwrap_or_default();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE job_reservations SET state = 'running', process_json = ?2
                     WHERE id = ?1 AND state = 'reserved'",
                    (job, json),
                )?;
                Ok(())
            })
            .await
    }

    /// The judge jobs that a stopped daemon left open, with their processes if they had started.
    pub async fn open_judges(&self) -> StoreResult<Vec<(i64, Option<ProcessIdentity>)>> {
        self.store
            .read(|conn| {
                query_vec(
                    conn,
                    "SELECT id, process_json FROM job_reservations
                     WHERE kind = 'judge' AND state <> 'released'",
                    (),
                    |row| {
                        let process: Option<[u64; 3]> = row.get_opt_json(1)?;
                        let process = process.and_then(|[pid, pgid, start_time_ns]| {
                            Some(ProcessIdentity {
                                pid: pid.try_into().ok()?,
                                pgid: pgid.try_into().ok()?,
                                start_time_ns,
                            })
                        });
                        Ok((row.get(0)?, process))
                    },
                )
            })
            .await
    }

    /// Spends one lane attempt and opens the only lane job before the launch is requested. The
    /// issue's handoffs end, because the lane may change their pull requests. Records `revision`
    /// atomically so a later intentional hand-back holds only that revision.
    pub async fn reserve_lane(
        &self,
        (issue, revision): (u64, &str),
        (baseline, review_allowance): (u32, u32),
        max_attempts: u32,
        now: i64,
    ) -> StoreResult<Reservation> {
        let revision = revision.to_owned();
        self.store
            .write_tx(move |tx| {
                if has_open(tx, "lane")? {
                    return Ok(Reservation::Busy);
                }
                let scope = issue_scope(issue);
                if used(tx, &scope, "lane")? >= max_attempts {
                    return Ok(Reservation::Exhausted(Cap::LaneAttempts));
                }
                spend(tx, &scope, "lane")?;
                tx.execute(
                    "UPDATE handoffs SET state = 'invalidated', updated_at = ?2
                     WHERE issue = ?1 AND state <> 'invalidated'",
                    (u64_to_sql(issue, "issue")?, now),
                )?;
                drop_stale_ready_alerts(tx)?;
                let job = insert_job(tx, ("lane", issue), (baseline, review_allowance), now)?;
                let work = Work {
                    key: lane_revision_key(job),
                    issue,
                    state: WorkState::Done,
                    payload: revision,
                };
                put_work(tx, &work, now)?;
                Ok(Reservation::Granted(job))
            })
            .await
    }

    pub async fn open_lane(&self) -> StoreResult<Option<LaneJob>> {
        self.store
            .read(|conn| {
                query_opt(
                    conn,
                    "SELECT id, issue, state, baseline_attempt, attempt_id, review_allowance, created_at
                     FROM job_reservations WHERE kind = 'lane' AND state <> 'released'",
                    (),
                    |row| {
                        Ok(LaneJob {
                            id: row.get(0)?,
                            issue: row.get_u64(1, "issue")?,
                            state: parse(&row.get::<_, String>(2)?, "job_reservations.state")?,
                            baseline_attempt: row.get_u32(3, "baseline_attempt")?,
                            attempt_id: row.get(4)?,
                            review_allowance: row.get_u32(5, "review_allowance")?,
                            created_at: row.get(6)?,
                        })
                    },
                )
            })
            .await
    }

    pub async fn lane_started(&self, job: i64, attempt_id: String, now: i64) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| {
                let issue = query_opt(
                    tx,
                    "UPDATE job_reservations
                     SET state = 'running', attempt_id = ?2, updated_at = ?3 WHERE id = ?1
                     RETURNING issue",
                    (job, attempt_id, now),
                    |row| Ok(row.get(0)?),
                )?;
                issue.map_or(Ok(()), |issue| close_hold(tx, issue))
            })
            .await
    }

    /// Whether this daemon started the lane of `attempt_id`.
    pub async fn started_lane(&self, attempt_id: &str) -> StoreResult<bool> {
        let attempt_id = attempt_id.to_owned();
        self.store
            .read(move |conn| Ok(latest_lane_job_id(conn, &attempt_id)?.is_some()))
            .await
    }

    /// Returns the revision recorded for a coordinator-started lane attempt, preferring the
    /// launch-time `lane_revision:<job>` row over the pre-upgrade `hand_back:<attempt>` fallback.
    pub async fn lane_revision(&self, attempt_id: &str) -> StoreResult<Option<String>> {
        let attempt_id = attempt_id.to_owned();
        self.store
            .read(move |conn| {
                let Some(job) = latest_lane_job_id(conn, &attempt_id)? else {
                    return Ok(None);
                };
                if let Some(revision) = work_payload(conn, &lane_revision_key(job))? {
                    return Ok(Some(revision));
                }
                work_payload(conn, &hand_back_key(&attempt_id))
            })
            .await
    }

    /// Enqueues the lost-lane alert, whose hold opens only once because each pass sees the exit, and, for a pre-upgrade attempt without a launch-time
    /// revision row, records its observed hand-back revision if absent.
    pub async fn record_lost_lane(
        &self,
        (issue, attempt_id): (u64, &str),
        hand_back_revision: Option<&str>,
        alert: Alert,
        now: i64,
    ) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        let hand_back_revision = hand_back_revision.map(str::to_owned);
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                if let Some(revision) = &hand_back_revision
                    && let Some(job) = latest_lane_job_id(tx, &attempt_id)?
                    && work_payload(tx, &lane_revision_key(job))?.is_none()
                {
                    tx.execute(
                        "INSERT INTO pending_work (work_key, issue, state, payload_json, updated_at)
                         VALUES (?1, ?2, 'done', ?3, ?4)
                         ON CONFLICT (work_key) DO NOTHING",
                        (
                            hand_back_key(&attempt_id),
                            u64_to_sql(issue, "issue")?,
                            revision,
                            now,
                        ),
                    )?;
                }
                if enqueue(tx, sent.as_ref(), &alert, now)? {
                    open_hold(tx, &alert, now)?;
                }
                Ok(())
            })
            .await
    }

    pub async fn release_job(&self, job: i64, now: i64) -> StoreResult<()> {
        self.store.write_tx(move |tx| release(tx, job, now)).await
    }

    /// Releases a lane job that certainly never started, and gives its attempt back.
    pub async fn refund_lane(&self, job: i64, now: i64) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| {
                let issue = query_opt(
                    tx,
                    "UPDATE job_reservations SET state = 'released', updated_at = ?2
                     WHERE id = ?1 AND kind = 'lane' AND state = 'reserved'
                     RETURNING issue",
                    (job, now),
                    |row| row.get_u64(0, "issue"),
                )?;
                if let Some(issue) = issue {
                    tx.execute(
                        "UPDATE budgets SET used = used - 1
                         WHERE scope = ?1 AND kind = 'lane' AND used > 0",
                        (issue_scope(issue),),
                    )?;
                    tx.execute(
                        "DELETE FROM pending_work WHERE work_key = ?1",
                        (lane_revision_key(job),),
                    )?;
                }
                Ok(())
            })
            .await
    }

    pub async fn handoff(&self, pr: u64, head_sha: &str) -> StoreResult<Option<HandoffState>> {
        let head_sha = head_sha.to_owned();
        let pr = u64_to_sql(pr, "pr")?;
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT state FROM handoffs WHERE pr = ?1 AND head_sha = ?2",
                    (pr, &head_sha),
                    |row| parse(&row.get::<_, String>(0)?, "handoffs.state"),
                )
            })
            .await
    }

    /// Records the state of a head, invalidates the pull request's other heads and queues the alert.
    /// A ready head ends the hold of its issue.
    pub async fn record_handoff(
        &self,
        (pr, issue, head_sha): (u64, u64, &str),
        state: HandoffState,
        alert: Option<Alert>,
        now: i64,
    ) -> StoreResult<()> {
        let head_sha = head_sha.to_owned();
        let (pr, issue) = (u64_to_sql(pr, "pr")?, u64_to_sql(issue, "issue")?);
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE handoffs SET state = 'invalidated', updated_at = ?3
                     WHERE pr = ?1 AND head_sha <> ?2 AND state <> 'invalidated'",
                    params![pr, head_sha, now],
                )?;
                if state == HandoffState::ReadyForFounder {
                    close_hold(tx, issue)?;
                }
                tx.execute(
                    "INSERT INTO handoffs (pr, head_sha, issue, state, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (pr, head_sha) DO UPDATE
                     SET state = excluded.state, updated_at = excluded.updated_at",
                    params![pr, head_sha, issue, <&str>::from(state), now],
                )?;
                drop_stale_ready_alerts(tx)?;
                if let Some(alert) = &alert {
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    /// Invalidates every handoff except those of the `resting` heads, on which nothing works.
    pub async fn retire_handoffs(&self, resting: Vec<(u64, String)>, now: i64) -> StoreResult<()> {
        let resting = serde_json::json!(resting).to_string();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE handoffs SET state = 'invalidated', updated_at = ?2
                     WHERE state <> 'invalidated' AND NOT EXISTS (
                         SELECT 1 FROM json_each(?1) AS head
                         WHERE json_extract(head.value, '$[0]') = handoffs.pr
                           AND json_extract(head.value, '$[1]') = handoffs.head_sha)",
                    (resting, now),
                )?;
                drop_stale_ready_alerts(tx)
            })
            .await
    }

    /// Takes the oldest pending alert with a status that is sent. A `ready_for_founder` alert is taken only while
    /// its head is ready. Until [`Self::finish_delivery`] the alert counts as possibly sent.
    pub async fn begin_delivery(&self, now: i64) -> StoreResult<Option<Alert>> {
        let sent = self.sent.as_ref().as_ref();
        let sent = sent.map(|statuses| serde_json::json!(statuses).to_string());
        self.store
            .write_tx(move |tx| {
                drop_stale_ready_alerts(tx)?;
                query_opt(
                    tx,
                    "UPDATE delivery_ledger SET state = 'sending', updated_at = ?1
                     WHERE rowid = (SELECT rowid FROM delivery_ledger WHERE state = 'pending'
                                      AND (?2 IS NULL OR json_extract(alert_json, '$.status')
                                          IN (SELECT value FROM json_each(?2)))
                                    ORDER BY created_at, rowid LIMIT 1)
                     RETURNING source_id, occurrence, alert_json",
                    (now, sent),
                    |row| {
                        let alert: Alert = row.get_json(2)?;
                        Ok(Alert {
                            source_id: row.get(0)?,
                            occurrence: row.get(1)?,
                            ..alert
                        })
                    },
                )
            })
            .await
    }

    pub async fn finish_delivery(
        &self,
        alert: &Alert,
        outcome: crate::notify::Delivery,
        now: i64,
    ) -> StoreResult<()> {
        use crate::notify::Delivery;
        let state = match outcome {
            Delivery::Delivered => "delivered",
            Delivery::Refused => "pending",
            Delivery::Uncertain => "uncertain",
        };
        let key = (alert.source_id.clone(), alert.occurrence.clone());
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE delivery_ledger SET state = ?3, updated_at = ?4
                     WHERE source_id = ?1 AND occurrence = ?2 AND state = 'sending'",
                    (&key.0, &key.1, state, now),
                )?;
                Ok(())
            })
            .await
    }

    /// An alert that a stopped daemon was sending may have arrived, so it is not sent again.
    pub async fn settle_interrupted_deliveries(&self, now: i64) -> StoreResult<usize> {
        self.store
            .write_tx(move |tx| {
                Ok(tx.execute(
                    "UPDATE delivery_ledger SET state = 'uncertain', updated_at = ?1
                     WHERE state = 'sending'",
                    (now,),
                )?)
            })
            .await
    }

    /// The stored records that explain what the daemon did, all from one moment.
    pub async fn records(&self, issue: Option<u64>, now: i64) -> StoreResult<Records> {
        let issue = opt_u64_to_sql(issue, "issue")?;
        self.store
            .read_tx(move |tx| Records::read(tx, issue, now))
            .await
    }

    pub async fn counters(&self, now: i64) -> StoreResult<Counters> {
        self.store
            .read(move |conn| {
                let count = |sql: &str| {
                    Ok::<_, StoreError>(
                        query_opt(conn, sql, (), |row| row.get_u32(0, "count"))?.unwrap_or(0),
                    )
                };
                Ok(Counters {
                    wakes_today: used(conn, &day_scope(now), "wake")?,
                    open_judges: u32::from(has_open(conn, "judge")?),
                    open_lanes: u32::from(has_open(conn, "lane")?),
                    undelivered_alerts: count(
                        "SELECT COUNT(*) FROM delivery_ledger WHERE state IN ('pending', 'sending')",
                    )?,
                    uncertain_alerts: count(
                        "SELECT COUNT(*) FROM delivery_ledger WHERE state = 'uncertain'",
                    )?,
                    oldest_undelivered_at: query_opt(
                        conn,
                        "SELECT MIN(created_at) FROM delivery_ledger WHERE state IN ('pending', 'sending')",
                        (),
                        |row| Ok(row.get(0)?),
                    )?
                    .flatten(),
                    open_holds: count(
                        "SELECT COUNT(*) FROM (
                             SELECT issue FROM handoffs WHERE state = 'held'
                             UNION
                             SELECT issue FROM pending_work
                             WHERE work_key GLOB 'hold:*' AND state = 'active')",
                    )?,
                })
            })
            .await
    }
}

fn parse<T: std::str::FromStr>(raw: &str, field: &'static str) -> StoreResult<T> {
    raw.parse().map_err(|_| StoreError::InvalidValue {
        field,
        detail: raw.to_owned(),
    })
}
