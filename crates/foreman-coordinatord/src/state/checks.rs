//! Durable state of the scheduled observation checks. A cancellation is final, and so are the terms
//! of an admitted check.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use foreman_protocol::{CheckAnomaly, CheckVerdict};
use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt, query_vec};
use foreman_store::{StoreError, StoreResult, u64_to_sql};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{
    Cap, CoordinatorState, Reservation, day_scope, enqueue, has_open, insert_job, parse, spend,
    used,
};
use crate::config::ChecksConfig;
use crate::github::bounded;
use crate::health::CheckHealth;
use crate::inspect::{MAX_OPEN, MAX_RECENT};
use crate::notify::Alert;
use crate::scope::SignedSchedule;

const CHECK_WAKE: &str = "check_wake";
const MAX_ERROR_BYTES: usize = 300;
/// Seconds before a comment that was certainly not posted is tried again.
const DELIVERY_RETRY_SECS: i64 = 900;
/// Attempts to file a Bug, or to look for one, before the daemon gives up.
const MAX_FILING_ATTEMPTS: u32 = 3;

/// What a check comment was when it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum Disposition {
    Admitted,
    Cancelled,
    ResultSeen,
    DuplicateIgnored,
    EditIgnored,
    Anomaly,
}

impl Disposition {
    /// Whether the comment had an effect, so that a later edit of it has none.
    pub fn is_final(self) -> bool {
        !matches!(self, Self::DuplicateIgnored | Self::Anomaly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeenComment {
    pub id: u64,
    pub updated_at: DateTime<Utc>,
    pub sha256: String,
    pub disposition: Disposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum DeliveryState {
    Delivered,
    Uncertain,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum FilingState {
    Pending,
    Sending,
    Filed,
    Linked,
    Failed,
    /// A Bug may exist. It is looked for, and never requested again.
    Uncertain,
    /// The Bug was not found, so the founder has to look.
    FilingUncertain,
    Skipped,
}

/// A failed check whose Bug has to be filed, or looked for if the state is `Uncertain`.
pub(crate) struct DueFiling {
    pub check_id: String,
    pub marker: String,
    pub result: Value,
    pub state: FilingState,
    pub is_last_attempt: bool,
}

pub(crate) struct FilingEnd {
    pub state: FilingState,
    pub issue: Option<u64>,
    pub error: Option<String>,
    pub alert: Option<Alert>,
}

/// Why a check stays pending.
pub(crate) struct PendingNote {
    pub reason: String,
    /// Raised if the founder can help.
    pub alert: Option<Alert>,
    /// Whether the last read failed the check, so that the next one has to confirm it.
    pub awaits_reread: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Anchor,
    Target,
}

impl Destination {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Anchor => "anchor",
            Self::Target => "target",
        }
    }
}

pub(crate) struct AnchorCursor {
    pub anchor: Option<u64>,
    pub is_suspended: bool,
    pub watermark: Option<DateTime<Utc>>,
    pub last_full_scan_at: Option<i64>,
}

pub(crate) struct AdmittedCheck {
    pub check_id: String,
    pub comment_id: u64,
    pub marker: String,
    pub is_pending: bool,
}

/// What earlier scans of an anchor stored.
#[derive(Default)]
pub(crate) struct CheckLedger {
    pub cursor: Option<AnchorCursor>,
    pub admitted: Vec<AdmittedCheck>,
    pub seen: BTreeMap<u64, SeenComment>,
}

pub(crate) struct NewCheck {
    pub comment_id: u64,
    pub signed: SignedSchedule,
    pub not_before: i64,
    pub deadline: i64,
}

impl NewCheck {
    fn has_summary(&self) -> bool {
        let schedule = &self.signed.schedule;
        schedule.target_issue.is_some() && schedule.spec["on_pass"] == "comment_issue"
    }
}

/// A result on the anchor that counts.
pub(crate) struct AcceptedResult {
    pub check_id: String,
    pub comment_id: u64,
    pub verdict: CheckVerdict,
    pub result: Value,
}

/// What one scan of the anchor's comments found.
#[derive(Default)]
pub(crate) struct ScanUpdate {
    pub is_full: bool,
    pub watermark: Option<DateTime<Utc>>,
    pub admissions: Vec<NewCheck>,
    /// Cancelled checks with the comment that cancels each.
    pub cancellations: Vec<(String, u64)>,
    pub results: Vec<AcceptedResult>,
    pub seen: Vec<SeenComment>,
    pub anomalies: Vec<CheckAnomaly>,
}

pub(crate) struct Suspension {
    pub anchor: Option<u64>,
    pub detail: String,
    /// Raised only if the checks were not suspended yet.
    pub alert: Alert,
}

pub(crate) struct DueCheck {
    pub check_id: String,
    pub marker: String,
    pub digest: String,
    pub target_issue: Option<u64>,
    pub not_before: i64,
    pub deadline: i64,
    pub spec: Value,
    /// Whether the last read failed the check and this one has to confirm it.
    pub is_reread: bool,
}

pub(crate) struct Settlement {
    pub check_id: String,
    pub verdict: CheckVerdict,
    pub result: Value,
    /// Whether the failure is to be filed as a Bug.
    pub files_issue: bool,
    pub alert: Option<Alert>,
}

pub(crate) struct DueDelivery {
    pub check_id: String,
    pub marker: String,
    pub result: Value,
    pub target_issue: Option<u64>,
    pub anchor_comment_id: Option<u64>,
}

pub(crate) struct Delivered {
    pub state: DeliveryState,
    pub comment_id: Option<u64>,
    pub error: Option<String>,
    pub alert: Option<Alert>,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn read_stamp(raw: &str) -> StoreResult<DateTime<Utc>> {
    parse(raw, "updated_at")
}

fn add_anomaly(conn: &Connection, anomaly: &CheckAnomaly, now: i64) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO check_anomalies (comment_id, check_id, reason, recorded_at)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
        (
            u64_to_sql(anomaly.comment_id, "comment_id")?,
            &anomaly.check_id,
            bounded(&anomaly.reason, MAX_ERROR_BYTES),
            now,
        ),
    )?;
    Ok(())
}

impl ScanUpdate {
    fn apply(&self, conn: &Connection, (repo, anchor): (&str, i64), now: i64) -> StoreResult<()> {
        for check in &self.admissions {
            admit(conn, check, (repo, anchor), now)?;
        }
        for accepted in &self.results {
            accept(conn, accepted, repo, now)?;
        }
        for (check_id, comment_id) in &self.cancellations {
            cancel(conn, (repo, check_id), *comment_id, now)?;
        }
        if self.is_full {
            conn.execute(
                "UPDATE scheduled_checks SET anchor_delivery_state = 'pending', updated_at = ?3
                 WHERE repo = ?1 AND anchor_issue = ?2 AND state = 'completed'
                   AND anchor_delivery_state = 'uncertain'",
                (repo, anchor, now),
            )?;
        }
        for anomaly in &self.anomalies {
            add_anomaly(conn, anomaly, now)?;
        }
        for comment in &self.seen {
            conn.execute(
                "INSERT INTO seen_check_comments
                     (comment_id, updated_at, content_sha256, disposition)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (comment_id) DO UPDATE
                 SET updated_at = excluded.updated_at, content_sha256 = excluded.content_sha256,
                     disposition = excluded.disposition",
                (
                    u64_to_sql(comment.id, "comment_id")?,
                    stamp(comment.updated_at),
                    &comment.sha256,
                    <&str>::from(comment.disposition),
                ),
            )?;
        }
        conn.execute(
            "INSERT INTO check_poll_cursor (repo, anchor_issue, anchor_status,
                 watermark_updated_at, last_poll_at, last_full_scan_at)
             VALUES (?1, ?2, 'active', ?3, ?4, ?5)
             ON CONFLICT (repo) DO UPDATE
             SET anchor_issue = excluded.anchor_issue, anchor_status = 'active',
                 suspended_reason = NULL, suspended_at = NULL,
                 watermark_updated_at = excluded.watermark_updated_at,
                 last_poll_at = excluded.last_poll_at,
                 last_full_scan_at = COALESCE(excluded.last_full_scan_at, last_full_scan_at)",
            params![
                repo,
                anchor,
                self.watermark.map(stamp),
                now,
                self.is_full.then_some(now)
            ],
        )?;
        Ok(())
    }
}

fn admit(
    conn: &Connection,
    check: &NewCheck,
    (repo, anchor): (&str, i64),
    now: i64,
) -> StoreResult<()> {
    let SignedSchedule {
        marker,
        digest,
        schedule,
    } = &check.signed;
    let comment_id = check.comment_id;
    let added = conn.execute(
        "INSERT INTO scheduled_checks (repo, check_id, anchor_issue, schedule_comment_id,
             target_issue, signed_marker, schedule_digest, not_before, deadline, spec_json,
             target_delivery_state, updated_at, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
             CASE WHEN EXISTS (SELECT 1 FROM check_cancellations
                               WHERE repo = ?1 AND check_id = ?2)
                  THEN 'cancelled' ELSE 'pending' END)
         ON CONFLICT DO NOTHING",
        params![
            repo,
            schedule.check_id,
            anchor,
            u64_to_sql(comment_id, "comment_id")?,
            opt_u64_to_sql(schedule.target_issue, "target_issue")?,
            marker,
            digest,
            check.not_before,
            check.deadline,
            schedule.spec.to_string(),
            if check.has_summary() {
                "pending"
            } else {
                "skipped"
            },
            now,
        ],
    )?;
    if added == 0 {
        let anomaly = CheckAnomaly {
            comment_id,
            check_id: Some(schedule.check_id.clone()),
            reason: "the check ID belongs to an earlier check".to_owned(),
        };
        add_anomaly(conn, &anomaly, now)?;
    }
    Ok(())
}

/// Completes the check with the result on the anchor. The summary stays due only if this daemon made
/// the result, because another host that made it also posts the summary.
fn accept(conn: &Connection, accepted: &AcceptedResult, repo: &str, now: i64) -> StoreResult<()> {
    let own = query_opt(
        conn,
        "SELECT result_json FROM scheduled_checks WHERE repo = ?1 AND check_id = ?2",
        (repo, &accepted.check_id),
        |row| row.get_opt_json::<Value>(0),
    )?;
    let is_own = own.flatten().as_ref() == Some(&accepted.result);
    conn.execute(
        "UPDATE scheduled_checks
         SET state = 'completed', verdict = ?3, result_json = ?4,
             anchor_delivery_state = 'delivered', anchor_comment_id = ?5,
             target_delivery_state = CASE WHEN ?6 THEN target_delivery_state ELSE 'skipped' END,
             last_error = NULL, updated_at = ?7
         WHERE repo = ?1 AND check_id = ?2 AND state <> 'cancelled'
           AND anchor_delivery_state <> 'delivered'",
        params![
            repo,
            accepted.check_id,
            accepted.verdict.to_string(),
            accepted.result.to_string(),
            u64_to_sql(accepted.comment_id, "comment_id")?,
            is_own,
            now
        ],
    )?;
    Ok(())
}

fn cancel(
    conn: &Connection,
    (repo, check_id): (&str, &str),
    comment_id: u64,
    now: i64,
) -> StoreResult<()> {
    let comment_id = u64_to_sql(comment_id, "comment_id")?;
    let has_result = query_opt(
        conn,
        "SELECT 1 FROM scheduled_checks
         WHERE repo = ?1 AND check_id = ?2 AND anchor_delivery_state = 'delivered'
           AND anchor_comment_id < ?3",
        (repo, check_id, comment_id),
        |_| Ok(()),
    )?;
    if has_result.is_some() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO check_cancellations (repo, check_id, comment_id, recorded_at)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
        (repo, check_id, comment_id, now),
    )?;
    conn.execute(
        "UPDATE scheduled_checks SET state = 'cancelled', updated_at = ?3
         WHERE repo = ?1 AND check_id = ?2 AND state <> 'cancelled'",
        (repo, check_id, now),
    )?;
    Ok(())
}

fn is_suspended(conn: &Connection, repo: &str) -> StoreResult<bool> {
    let status = query_opt(
        conn,
        "SELECT 1 FROM check_poll_cursor WHERE repo = ?1 AND anchor_status = 'suspended'",
        (repo,),
        |_| Ok(()),
    )?;
    Ok(status.is_some())
}

impl CoordinatorState {
    pub(crate) async fn check_ledger(&self, repo: &str, anchor: u64) -> StoreResult<CheckLedger> {
        let (repo, anchor) = (repo.to_owned(), u64_to_sql(anchor, "anchor")?);
        self.store
            .read_tx(move |tx| {
                let cursor = query_opt(
                    tx,
                    "SELECT anchor_issue, anchor_status = 'suspended', watermark_updated_at,
                         last_full_scan_at
                     FROM check_poll_cursor WHERE repo = ?1",
                    (&repo,),
                    |row| {
                        let watermark: Option<String> = row.get(2)?;
                        Ok(AnchorCursor {
                            anchor: row.get_opt_u64(0, "anchor_issue")?,
                            is_suspended: row.get(1)?,
                            watermark: watermark.as_deref().map(read_stamp).transpose()?,
                            last_full_scan_at: row.get(3)?,
                        })
                    },
                )?;
                let admitted = query_vec(
                    tx,
                    "SELECT check_id, schedule_comment_id, signed_marker, state = 'pending'
                     FROM scheduled_checks WHERE repo = ?1 AND anchor_issue = ?2",
                    (&repo, anchor),
                    |row| {
                        Ok(AdmittedCheck {
                            check_id: row.get(0)?,
                            comment_id: row.get_u64(1, "schedule_comment_id")?,
                            marker: row.get(2)?,
                            is_pending: row.get(3)?,
                        })
                    },
                )?;
                let seen = query_vec(
                    tx,
                    "SELECT comment_id, updated_at, content_sha256, disposition
                     FROM seen_check_comments",
                    (),
                    |row| {
                        let id = row.get_u64(0, "comment_id")?;
                        let comment = SeenComment {
                            id,
                            updated_at: read_stamp(&row.get::<_, String>(1)?)?,
                            sha256: row.get(2)?,
                            disposition: parse(&row.get::<_, String>(3)?, "disposition")?,
                        };
                        Ok((id, comment))
                    },
                )?;
                Ok(CheckLedger {
                    cursor,
                    admitted,
                    seen: seen.into_iter().collect(),
                })
            })
            .await
    }

    pub(crate) async fn record_idle_poll(&self, repo: &str, now: i64) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE check_poll_cursor SET last_poll_at = ?2 WHERE repo = ?1",
                    (repo, now),
                )?;
                Ok(())
            })
            .await
    }

    /// Stores a scan of the anchor and ends a suspension.
    pub(crate) async fn apply_check_scan(
        &self,
        repo: &str,
        anchor: u64,
        update: ScanUpdate,
        now: i64,
    ) -> StoreResult<()> {
        let (repo, anchor) = (repo.to_owned(), u64_to_sql(anchor, "anchor")?);
        self.store
            .write_tx(move |tx| update.apply(tx, (&repo, anchor), now))
            .await
    }

    pub(crate) async fn suspend_checks(
        &self,
        repo: &str,
        suspension: Suspension,
        now: i64,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                let anchor = opt_u64_to_sql(suspension.anchor, "anchor")?;
                if !is_suspended(tx, &repo)? {
                    enqueue(tx, sent.as_ref(), &suspension.alert, now)?;
                }
                let detail = bounded(&suspension.detail, MAX_ERROR_BYTES);
                tx.execute(
                    "INSERT INTO check_poll_cursor (repo, anchor_issue, anchor_status,
                         suspended_reason, suspended_at, last_error_at, last_poll_at)
                     VALUES (?1, ?2, 'suspended', ?3, ?4, ?4, ?4)
                     ON CONFLICT (repo) DO UPDATE
                     SET anchor_issue = excluded.anchor_issue, anchor_status = 'suspended',
                         suspended_reason = excluded.suspended_reason,
                         suspended_at = COALESCE(suspended_at, excluded.suspended_at),
                         last_error_at = excluded.last_error_at,
                         last_poll_at = excluded.last_poll_at",
                    (repo, anchor, detail, now),
                )?;
                Ok(())
            })
            .await
    }

    /// The pending checks whose window opened, the longest waiting first.
    pub(crate) async fn due_checks(
        &self,
        repo: &str,
        anchor: u64,
        now: i64,
        limit: u32,
    ) -> StoreResult<Vec<DueCheck>> {
        let (repo, anchor) = (repo.to_owned(), u64_to_sql(anchor, "anchor")?);
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    "SELECT check_id, schedule_digest, target_issue, not_before, deadline, spec_json,
                         signed_marker, confirm_pending_since IS NOT NULL
                     FROM scheduled_checks
                     WHERE repo = ?1 AND anchor_issue = ?2 AND state = 'pending' AND not_before <= ?3
                     ORDER BY evaluated_at NULLS FIRST, not_before, check_id LIMIT ?4",
                    (&repo, anchor, now, limit),
                    |row| {
                        Ok(DueCheck {
                            check_id: row.get(0)?,
                            digest: row.get(1)?,
                            target_issue: row.get_opt_u64(2, "target_issue")?,
                            not_before: row.get(3)?,
                            deadline: row.get(4)?,
                            spec: row.get_json(5)?,
                            marker: row.get(6)?,
                            is_reread: row.get(7)?,
                        })
                    },
                )
            })
            .await
    }

    /// Keeps a check pending and records why.
    pub(crate) async fn keep_check_pending(
        &self,
        (repo, check_id): (&str, &str),
        note: PendingNote,
        now: i64,
    ) -> StoreResult<()> {
        let key = (repo.to_owned(), check_id.to_owned());
        let reason = bounded(&note.reason, MAX_ERROR_BYTES);
        let confirm_since = note.awaits_reread.then_some(now);
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE scheduled_checks
                     SET last_error = ?3, evaluated_at = ?4, confirm_pending_since = ?5
                     WHERE repo = ?1 AND check_id = ?2 AND state = 'pending'",
                    (&key.0, &key.1, reason, now, confirm_since),
                )?;
                if let Some(alert) = &note.alert {
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    /// Records the verdict of a check that is still pending, with its alert.
    pub(crate) async fn settle_check(
        &self,
        repo: &str,
        settlement: Settlement,
        now: i64,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                let settled = tx.execute(
                    "UPDATE scheduled_checks
                     SET state = 'completed', verdict = ?3, result_json = ?4, last_error = NULL,
                         target_delivery_state = CASE WHEN ?5 THEN target_delivery_state
                                                 ELSE 'skipped' END,
                         evaluated_at = ?6, updated_at = ?6, confirm_pending_since = NULL
                     WHERE repo = ?1 AND check_id = ?2 AND state = 'pending'",
                    (
                        &repo,
                        &settlement.check_id,
                        settlement.verdict.to_string(),
                        settlement.result.to_string(),
                        settlement.verdict == CheckVerdict::Passed,
                        now,
                    ),
                )?;
                if settlement.files_issue && settled == 1 {
                    tx.execute(
                        "INSERT INTO check_filing_intents (repo, check_id, updated_at)
                         VALUES (?1, ?2, ?3)",
                        (&repo, &settlement.check_id, now),
                    )?;
                }
                if let Some(alert) = settlement.alert.as_ref().filter(|_| settled == 1) {
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    /// Spends one wake of the checks' and of the daemon's daily cap, but none of an issue, and opens
    /// the only judge job.
    pub(crate) async fn reserve_check_judge(
        &self,
        issue: u64,
        (daily_checks, daily): (u32, u32),
        now: i64,
    ) -> StoreResult<Reservation> {
        self.store
            .write_tx(move |tx| {
                if has_open(tx, "judge")? {
                    return Ok(Reservation::Busy);
                }
                let day = day_scope(now);
                if used(tx, &day, CHECK_WAKE)? >= daily_checks || used(tx, &day, "wake")? >= daily {
                    return Ok(Reservation::Exhausted(Cap::DailyWakes));
                }
                spend(tx, &day, CHECK_WAKE)?;
                spend(tx, &day, "wake")?;
                insert_job(tx, ("judge", issue), (0, 0), now).map(Reservation::Granted)
            })
            .await
    }

    /// The completed checks whose comment on `destination` is due. A summary waits for the result,
    /// and the result waits until it is known which issue it names.
    pub(crate) async fn due_deliveries(
        &self,
        repo: &str,
        anchor: u64,
        destination: Destination,
        now: i64,
    ) -> StoreResult<Vec<DueDelivery>> {
        let (repo, anchor) = (repo.to_owned(), u64_to_sql(anchor, "anchor")?);
        let prefix = destination.prefix();
        let sql = format!(
            "SELECT check_id, signed_marker, result_json, target_issue, anchor_comment_id
             FROM scheduled_checks
             WHERE repo = ?1 AND anchor_issue = ?2 AND state = 'completed'
               AND ('{prefix}' = 'anchor' OR anchor_delivery_state = 'delivered')
               AND NOT EXISTS (SELECT 1 FROM check_filing_intents i
                               WHERE i.repo = scheduled_checks.repo
                                 AND i.check_id = scheduled_checks.check_id
                                 AND (i.state IN ('pending', 'sending', 'uncertain')
                                      OR (i.state = 'failed' AND i.attempts < ?5)))
               AND ({prefix}_delivery_state = 'pending'
                    OR ({prefix}_delivery_state = 'failed' AND delivery_attempted_at <= ?3))
             ORDER BY updated_at, check_id LIMIT ?4"
        );
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    &sql,
                    (
                        &repo,
                        anchor,
                        now - DELIVERY_RETRY_SECS,
                        MAX_RECENT,
                        MAX_FILING_ATTEMPTS,
                    ),
                    |row| {
                        Ok(DueDelivery {
                            check_id: row.get(0)?,
                            marker: row.get(1)?,
                            result: row.get_json(2)?,
                            target_issue: row.get_opt_u64(3, "target_issue")?,
                            anchor_comment_id: row.get_opt_u64(4, "anchor_comment_id")?,
                        })
                    },
                )
            })
            .await
    }

    /// The failures to file, and those whose Bug may exist. Nothing is filed for a check that was
    /// cancelled or that another host completed.
    pub(crate) async fn due_filings(
        &self,
        repo: &str,
        anchor: u64,
        now: i64,
    ) -> StoreResult<Vec<DueFiling>> {
        let (repo, anchor) = (repo.to_owned(), u64_to_sql(anchor, "anchor")?);
        let retry = now - DELIVERY_RETRY_SECS;
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    "SELECT c.check_id, c.signed_marker, c.result_json, i.state, i.attempts
                     FROM check_filing_intents i JOIN scheduled_checks c USING (repo, check_id)
                     WHERE c.repo = ?1 AND c.anchor_issue = ?2 AND i.attempts < ?3
                       AND (i.attempts = 0 OR i.attempted_at <= ?4)
                       AND (i.state = 'uncertain'
                            OR (i.state IN ('pending', 'failed') AND c.state = 'completed'
                                AND c.anchor_delivery_state <> 'delivered'))
                     ORDER BY i.updated_at, c.check_id LIMIT ?5",
                    (&repo, anchor, MAX_FILING_ATTEMPTS, retry, MAX_RECENT),
                    |row| {
                        Ok(DueFiling {
                            check_id: row.get(0)?,
                            marker: row.get(1)?,
                            result: row.get_json(2)?,
                            state: parse(&row.get::<_, String>(3)?, "filing state")?,
                            is_last_attempt: row.get_u32(4, "attempts")? + 1 >= MAX_FILING_ATTEMPTS,
                        })
                    },
                )
            })
            .await
    }

    /// Claims the filing of one Bug. Returns whether the Bug may be requested.
    pub(crate) async fn begin_check_filing(
        &self,
        (repo, check_id): (&str, &str),
        now: i64,
    ) -> StoreResult<bool> {
        let key = (repo.to_owned(), check_id.to_owned());
        self.store
            .write_tx(move |tx| {
                let claimed = tx.execute(
                    "UPDATE check_filing_intents
                     SET state = 'sending', attempted_at = ?3, updated_at = ?3
                     WHERE repo = ?1 AND check_id = ?2 AND state IN ('pending', 'failed')
                       AND EXISTS (SELECT 1 FROM scheduled_checks
                                   WHERE repo = ?1 AND check_id = ?2 AND state = 'completed'
                                     AND anchor_delivery_state <> 'delivered')",
                    (&key.0, &key.1, now),
                )?;
                Ok(claimed == 1)
            })
            .await
    }

    /// Moves a filing on from the state `from`, and names its issue in the result that is due.
    pub(crate) async fn finish_check_filing(
        &self,
        (repo, check_id): (&str, &str),
        from: FilingState,
        end: FilingEnd,
        now: i64,
    ) -> StoreResult<()> {
        let key = (repo.to_owned(), check_id.to_owned());
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                let issue = opt_u64_to_sql(end.issue, "issue")?;
                let error = end.error.as_deref();
                let is_new_search = end.state == FilingState::Uncertain && from != end.state;
                let moved = tx.execute(
                    "UPDATE check_filing_intents
                     SET state = ?4, issue = ?5, last_error = ?6, attempted_at = ?7,
                         updated_at = ?7, attempts = CASE WHEN ?8 THEN 0 ELSE attempts + 1 END
                     WHERE repo = ?1 AND check_id = ?2 AND state = ?3",
                    params![
                        key.0,
                        key.1,
                        <&str>::from(from),
                        <&str>::from(end.state),
                        issue,
                        error.map(|error| bounded(error, MAX_ERROR_BYTES)),
                        now,
                        is_new_search,
                    ],
                )?;
                if moved == 0 {
                    return Ok(());
                }
                if let Some(issue) = issue {
                    let field = match end.state {
                        FilingState::Linked => "$.linked_issue",
                        _ => "$.filed_issue",
                    };
                    tx.execute(
                        "UPDATE scheduled_checks
                         SET result_json = json_set(result_json, ?3, ?4), updated_at = ?5
                         WHERE repo = ?1 AND check_id = ?2 AND anchor_delivery_state = 'pending'",
                        (&key.0, &key.1, field, issue, now),
                    )?;
                }
                if let Some(alert) = &end.alert {
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    /// Marks a comment as possibly posted. Returns whether it may be requested.
    pub(crate) async fn begin_check_delivery(
        &self,
        (repo, check_id): (&str, &str),
        destination: Destination,
        now: i64,
    ) -> StoreResult<bool> {
        let key = (repo.to_owned(), check_id.to_owned());
        let prefix = destination.prefix();
        let sql = format!(
            "UPDATE scheduled_checks
             SET {prefix}_delivery_state = 'sending', delivery_attempted_at = ?3, updated_at = ?3
             WHERE repo = ?1 AND check_id = ?2 AND state = 'completed'
               AND {prefix}_delivery_state IN ('pending', 'failed')"
        );
        self.store
            .write_tx(move |tx| Ok(tx.execute(&sql, (&key.0, &key.1, now))? == 1))
            .await
    }

    pub(crate) async fn finish_check_delivery(
        &self,
        (repo, check_id): (&str, &str),
        destination: Destination,
        delivered: Delivered,
        now: i64,
    ) -> StoreResult<()> {
        let key = (repo.to_owned(), check_id.to_owned());
        let prefix = destination.prefix();
        let sql = format!(
            "UPDATE scheduled_checks
             SET {prefix}_delivery_state = ?3, {prefix}_comment_id = ?4, last_error = ?5,
                 updated_at = ?6
             WHERE repo = ?1 AND check_id = ?2 AND {prefix}_delivery_state = 'sending'"
        );
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                let error = delivered.error.as_deref();
                tx.execute(
                    &sql,
                    (
                        &key.0,
                        &key.1,
                        <&str>::from(delivered.state),
                        opt_u64_to_sql(delivered.comment_id, "comment_id")?,
                        error.map(|error| bounded(error, MAX_ERROR_BYTES)),
                        now,
                    ),
                )?;
                if let Some(alert) = &delivered.alert {
                    enqueue(tx, sent.as_ref(), alert, now)?;
                }
                Ok(())
            })
            .await
    }

    /// A comment that a stopped daemon was posting may exist. A scan finds a result on the anchor, but
    /// the founder has to look for a summary. A Bug is looked for before the result is posted.
    pub(crate) async fn settle_interrupted_checks(&self, now: i64) -> StoreResult<()> {
        let sent = Arc::clone(&self.sent);
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE scheduled_checks SET anchor_delivery_state = 'uncertain', updated_at = ?1
                     WHERE anchor_delivery_state = 'sending'",
                    (now,),
                )?;
                tx.execute(
                    "UPDATE check_filing_intents SET state = 'uncertain', attempts = 0, updated_at = ?1
                     WHERE state = 'sending'",
                    (now,),
                )?;
                let summaries = query_vec(
                    tx,
                    "UPDATE scheduled_checks SET target_delivery_state = 'uncertain', updated_at = ?1
                     WHERE target_delivery_state = 'sending'
                     RETURNING check_id, target_issue",
                    (now,),
                    |row| {
                        let check_id: String = row.get(0)?;
                        Ok((check_id, row.get_opt_u64(1, "target_issue")?))
                    },
                )?;
                for (check_id, issue) in summaries {
                    let mut alert = Alert::uncertain_summary(&check_id);
                    alert.issue = issue;
                    enqueue(tx, sent.as_ref(), &alert, now)?;
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn check_health(&self, now: i64) -> StoreResult<CheckHealth> {
        self.store
            .read_tx(move |tx| {
                let cursor = query_opt(
                    tx,
                    "SELECT anchor_status = 'suspended', last_poll_at, last_full_scan_at
                     FROM check_poll_cursor",
                    (),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                let (anchor_suspended, last_poll_at, last_full_scan_at) =
                    cursor.unwrap_or_default();
                let count = |filter: &str| {
                    let sql = format!(
                        "SELECT COUNT(*) FROM scheduled_checks c
                         LEFT JOIN check_filing_intents i USING (repo, check_id) WHERE {filter}"
                    );
                    let count = query_opt(tx, &sql, (), |row| row.get_u32(0, "count"))?;
                    Ok::<_, StoreError>(count.unwrap_or(0))
                };
                Ok(CheckHealth {
                    enabled: true,
                    anchor_suspended,
                    pending: count("c.state = 'pending'")?,
                    completed: count("c.state = 'completed'")?,
                    cancelled: count("c.state = 'cancelled'")?,
                    last_poll_at,
                    last_full_scan_at,
                    check_wakes_today: used(tx, &day_scope(now), CHECK_WAKE)?,
                    uncertain_deliveries: count(
                        "'uncertain' IN (anchor_delivery_state, target_delivery_state)
                         OR i.state IN ('uncertain', 'filing_uncertain')",
                    )?,
                    filing_uncertain: count("i.state = 'filing_uncertain'")?,
                })
            })
            .await
    }
}

/// The stored part of the `checks` section of an inspection.
#[derive(Debug)]
pub(crate) struct CheckRecords {
    wakes_today: u32,
    anchor: Option<Value>,
    scheduled: Vec<Value>,
    anomalies: Vec<Value>,
}

impl CheckRecords {
    pub fn read(conn: &Connection, issue: Option<i64>, now: i64) -> StoreResult<Self> {
        Ok(Self {
            wakes_today: used(conn, &day_scope(now), CHECK_WAKE)?,
            anchor: query_opt(
                conn,
                "SELECT json_object('issue', anchor_issue, 'status', anchor_status,
                     'suspended_reason', suspended_reason, 'suspended_at', suspended_at,
                     'last_error_at', last_error_at, 'watermark_updated_at', watermark_updated_at,
                     'last_poll_at', last_poll_at, 'last_full_scan_at', last_full_scan_at)
                 FROM check_poll_cursor",
                (),
                |row| row.get_json(0),
            )?,
            scheduled: query_vec(
                conn,
                "SELECT json_object('check_id', check_id, 'intake_source', intake_source,
                     'anchor_issue', anchor_issue, 'target_issue', target_issue,
                     'schedule_digest', schedule_digest, 'not_before', not_before,
                     'deadline', deadline, 'state', c.state, 'verdict', verdict,
                     'filing', i.state, 'filing_error', i.last_error,
                     'filed_issue', json_extract(result_json, '$.filed_issue'),
                     'linked_issue', json_extract(result_json, '$.linked_issue'),
                     'observed', json_extract(result_json, '$.observed'),
                     'sample', json_extract(result_json, '$.sample'),
                     'anchor_delivery_state', anchor_delivery_state,
                     'anchor_comment_id', anchor_comment_id,
                     'target_delivery_state', target_delivery_state,
                     'target_comment_id', target_comment_id, 'last_error', c.last_error,
                     'evaluated_at', evaluated_at, 'updated_at', c.updated_at)
                 FROM scheduled_checks c LEFT JOIN check_filing_intents i USING (repo, check_id)
                 WHERE ?1 IS NULL OR ?1 IN (anchor_issue, target_issue,
                     json_extract(result_json, '$.filed_issue'),
                     json_extract(result_json, '$.linked_issue'))
                 ORDER BY c.state = 'pending' DESC, c.updated_at DESC, check_id LIMIT ?2",
                (issue, MAX_OPEN),
                |row| row.get_json(0),
            )?,
            anomalies: query_vec(
                conn,
                "SELECT json_object('comment_id', comment_id, 'check_id', check_id,
                     'reason', reason, 'recorded_at', recorded_at)
                 FROM check_anomalies ORDER BY recorded_at DESC, comment_id DESC LIMIT ?1",
                (MAX_RECENT,),
                |row| row.get_json(0),
            )?,
        })
    }

    pub fn report(&self, config: Option<&ChecksConfig>) -> Value {
        json!({
            "enabled": config.is_some(),
            "anchor": self.anchor,
            "daily_check_wakes": {
                "used": self.wakes_today,
                "limit": config.map(|checks| checks.max_daily_check_wakes),
            },
            "scheduled": self.scheduled,
            "anomalies": self.anomalies,
        })
    }
}
