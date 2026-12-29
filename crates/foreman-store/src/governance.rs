//! Persistence for notices, rate limits, route exhaustion, authority, approvals, alerts, and findings.

use std::collections::BTreeSet;

use foreman_protocol::{HealthFailureKind, NoticeKind, ParseEnumError};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, bool_to_sql, u64_to_sql};
use crate::events::{EventPruneStats, NewEvent};
use crate::sidecar::{OwedFollowUp, settle_lanes_on};
use crate::sql::{RowExt as _, opt_u64_to_sql, query_opt, query_vec};
use crate::store::Store;

const NOTICE_SELECT: &str = "\
SELECT notice_id, repo, kind, message, issue, pr, acknowledged, created_at, updated_at
FROM notices";

const RATE_LIMIT_SELECT: &str = "\
SELECT bucket, remaining, limit_total, reset_at, secondary_retry_at, updated_at
FROM rate_limits";

const ROUTE_EXHAUSTION_SELECT: &str = "\
SELECT role, harness, route, reason, reset_at, marked_at
FROM route_exhaustion";

const AUTHORITY_GRANT_SELECT: &str = "\
SELECT grant_id, repo, scope, granted_by, expires_at, revoked_at, created_at
FROM authority_grants";

const APPROVAL_SELECT: &str = "\
SELECT approval_id, repo, issue, pr, kind, decision, decided_by, commit_sha, created_at
FROM approvals";

const ALERT_SELECT: &str = "\
SELECT fingerprint, repo, lifecycle, kind, commit_sha, checks_json,
       truncated, resolved_at, created_at, updated_at
FROM alerts";

fn alert_prefix_query(bounded: bool) -> String {
    let upper_bound = if bounded { "AND fingerprint < ?4" } else { "" };
    format!(
        "{ALERT_SELECT} \
         WHERE fingerprint >= ?2 {upper_bound} \
           AND (?1 IS NULL OR repo = ?1) \
           AND (?3 = 1 OR resolved_at IS NULL) \
         ORDER BY created_at ASC, fingerprint ASC"
    )
}

fn prefix_upper_bound(prefix: &str) -> Option<String> {
    prefix.char_indices().rev().find_map(|(index, ch)| {
        let next = match ch {
            '\u{d7ff}' => '\u{e000}',
            ch => char::from_u32(u32::from(ch) + 1)?,
        };
        let mut upper = prefix[..index].to_owned();
        upper.push(next);
        Some(upper)
    })
}

const AUTHORITY_ROLE_SELECT: &str = "\
SELECT repo, role, actor, expires_at, retry_cap, updated_at
FROM authority_roles";

const FINDING_SELECT: &str = "\
SELECT id, repo, issue, category, message, created_at
FROM findings";

/// Persisted operator/coordinator notice (`notices` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeRecord {
    pub notice_id: String,
    pub repo: String,
    pub kind: NoticeKind,
    pub message: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub acknowledged: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl NoticeRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            notice_id: row.get(0)?,
            repo: row.get(1)?,
            kind: row.get_enum(2)?,
            message: row.get(3)?,
            issue: row.get_opt_u64(4, "notices.issue")?,
            pr: row.get_opt_u64(5, "notices.pr")?,
            acknowledged: row.get_bool(6, "notices.acknowledged")?,
            created_at: row.get(7)?,
            updated_at: row.get(8)?,
        })
    }
}

/// Persisted GitHub API rate-limit bucket snapshot (`rate_limits` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitRecord {
    pub bucket: String,
    pub remaining: i64,
    pub limit_total: i64,
    pub reset_at: i64,
    pub secondary_retry_at: Option<i64>,
    pub updated_at: i64,
}

impl RateLimitRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            bucket: row.get(0)?,
            remaining: row.get(1)?,
            limit_total: row.get(2)?,
            reset_at: row.get(3)?,
            secondary_retry_at: row.get(4)?,
            updated_at: row.get(5)?,
        })
    }
}

/// Persisted model/harness route exhaustion marker (`route_exhaustion` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteExhaustionRecord {
    pub role: String,
    pub harness: String,
    pub route: String,
    pub reason: String,
    pub reset_at: Option<i64>,
    pub marked_at: i64,
}

impl RouteExhaustionRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            role: row.get(0)?,
            harness: row.get(1)?,
            route: row.get(2)?,
            reason: row.get(3)?,
            reset_at: row.get(4)?,
            marked_at: row.get(5)?,
        })
    }
}

/// Persisted founder authority grant (`authority_grants` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityGrantRecord {
    pub grant_id: String,
    pub repo: String,
    pub scope: String,
    pub granted_by: String,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub created_at: i64,
}

impl AuthorityGrantRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            grant_id: row.get(0)?,
            repo: row.get(1)?,
            scope: row.get(2)?,
            granted_by: row.get(3)?,
            expires_at: row.get(4)?,
            revoked_at: row.get(5)?,
            created_at: row.get(6)?,
        })
    }
}

pub struct AuthorityGrantUpdateRequest<'a> {
    pub grant_id: &'a str,
    pub repo: &'a str,
    pub expect_revision: i64,
    pub updated_at: String,
    pub dry_run: bool,
}

pub struct AuthorityGrantRevokeRequest<'a> {
    pub grant_id: &'a str,
    pub repo: &'a str,
    pub expect_revision: Option<i64>,
    pub revoked_at: i64,
    pub updated_at: String,
}

/// Persisted governance approval decision (`approvals` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub repo: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub kind: String,
    pub decision: String,
    pub decided_by: String,
    pub commit_sha: Option<String>,
    pub created_at: i64,
}

impl ApprovalRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            approval_id: row.get(0)?,
            repo: row.get(1)?,
            issue: row.get_opt_u64(2, "approvals.issue")?,
            pr: row.get_opt_u64(3, "approvals.pr")?,
            kind: row.get(4)?,
            decision: row.get(5)?,
            decided_by: row.get(6)?,
            commit_sha: row.get(7)?,
            created_at: row.get(8)?,
        })
    }
}

/// Alert lifecycle category constrained by `alerts.lifecycle CHECK (lifecycle IN ('health', 'release'))`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::IntoStaticStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum AlertLifecycle {
    Health,
    Release,
}

impl AlertLifecycle {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Persisted health or release failure alert (`alerts` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRecord {
    pub fingerprint: String,
    pub repo: String,
    pub lifecycle: AlertLifecycle,
    pub kind: HealthFailureKind,
    pub commit_sha: String,
    pub checks_json: String,
    pub truncated: bool,
    pub resolved_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl AlertRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            fingerprint: row.get(0)?,
            repo: row.get(1)?,
            lifecycle: row.get_enum(2)?,
            kind: row.get_enum(3)?,
            commit_sha: row.get(4)?,
            checks_json: row.get(5)?,
            truncated: row.get_bool(6, "alerts.truncated")?,
            resolved_at: row.get(7)?,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        })
    }
}

/// Persisted repository or organization authority role binding (`authority_roles` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityRoleRecord {
    pub repo: String,
    pub role: String,
    pub actor: String,
    pub expires_at: Option<i64>,
    pub retry_cap: Option<u32>,
    pub updated_at: String,
}

impl AuthorityRoleRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            role: row.get(1)?,
            actor: row.get(2)?,
            expires_at: row.get(3)?,
            retry_cap: row.get_opt_u32(4, "authority_roles.retry_cap")?,
            updated_at: row.get(5)?,
        })
    }
}

/// Persisted non-blocking coordinator finding (`findings` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRecord {
    pub id: i64,
    pub repo: String,
    pub issue: Option<u64>,
    pub category: String,
    pub message: String,
    pub created_at: String,
}

impl FindingRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            id: row.get(0)?,
            repo: row.get(1)?,
            issue: row.get_opt_u64(2, "findings.issue")?,
            category: row.get(3)?,
            message: row.get(4)?,
            created_at: row.get(5)?,
        })
    }
}

/// Input payload for inserting a new row in `findings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFinding {
    pub repo: String,
    pub issue: Option<u64>,
    pub category: String,
    pub message: String,
    pub created_at: String,
}

/// Atomic optimistic-concurrency outcome for authority store mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityMutationOutcome<T> {
    Applied { revision: i64, record: T },
    NoChange { revision: i64, record: Option<T> },
    RevisionConflict { expected: i64, current: i64 },
    NotFound,
    AlreadyExists,
    Revoked,
}

/// Atomic outcome for recording a deduplicated admin outage alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminAlertWriteOutcome {
    Recorded(AlertRecord),
    Duplicate(AlertRecord),
    DryRun,
}

/// Minimal tracked PR state/head snapshot read inside an approval mutation transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullHeadSnapshot {
    pub state: String,
    pub head_sha: String,
}

/// Updated fields persisted by [`Store::mutate_approval_record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalUpdate {
    pub decision: String,
    pub decided_by: String,
    pub commit_sha: Option<String>,
}

fn read_authority_revision_tx(conn: &rusqlite::Connection) -> StoreResult<i64> {
    let rev = query_opt(
        conn,
        "SELECT revision FROM authority_state WHERE singleton = 1",
        [],
        |row| Ok(row.get::<_, i64>(0)?),
    )?;
    Ok(rev.unwrap_or(1))
}

fn write_authority_revision_tx(
    conn: &rusqlite::Connection,
    revision: i64,
    updated_at: &str,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO authority_state (singleton, revision, updated_at)
         VALUES (1, ?1, ?2)
         ON CONFLICT(singleton) DO UPDATE SET
             revision = excluded.revision,
             updated_at = excluded.updated_at",
        params![revision, updated_at],
    )?;
    Ok(())
}

impl Store {
    /// Inserts or updates a notice row.
    pub async fn upsert_notice(&self, notice: NoticeRecord) -> StoreResult<()> {
        self.write_tx(move |tx| Self::upsert_notice_in_tx(tx, notice))
            .await
    }

    pub async fn upsert_notice_with_event(
        &self,
        notice: NoticeRecord,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<((), i64, EventPruneStats)> {
        self.write_tx_with_event(event, now, move |tx| Self::upsert_notice_in_tx(tx, notice))
            .await
    }

    /// Inserts a notice and its event atomically only when `notice.notice_id` is not already
    /// present, so concurrent reconciliation cannot overwrite richer notes or emit a duplicate.
    pub async fn insert_notice_if_absent_with_event(
        &self,
        notice: NoticeRecord,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<Option<(i64, EventPruneStats)>> {
        let ((), events, stats) = self
            .write_tx_with_events(now, move |tx| {
                if Self::notice_exists_on(tx, &notice.notice_id)? {
                    return Ok(((), Vec::new()));
                }
                Self::upsert_notice_in_tx(tx, notice)?;
                Ok(((), vec![(event, ())]))
            })
            .await?;
        Ok(events.first().map(|&(seq, ())| (seq, stats)))
    }

    /// Commits a parked lane's resume notice and event together with the lanes that `settled`
    /// lists, verifying `predicate` against the current pull and lane rows in the same write
    /// transaction before persisting anything.
    pub async fn upsert_notice_settling_lanes_if<P>(
        &self,
        notice: NoticeRecord,
        settled: OwedFollowUp,
        event: NewEvent,
        (attempt_id, now, predicate): (String, i64, P),
    ) -> StoreResult<Option<(i64, EventPruneStats)>>
    where
        P: FnOnce(&crate::PullRecord, &crate::LaneRecord) -> bool + Send + 'static,
    {
        let ((), events, stats) = self
            .write_tx_with_events(now, move |tx| {
                let Some(lane) = crate::lanes::select_lane_tx(tx, &attempt_id)? else {
                    return Ok(((), Vec::new()));
                };
                let Some(pull) = Self::get_pull_on(tx, &notice.repo, settled.pr)? else {
                    return Ok(((), Vec::new()));
                };
                if !predicate(&pull, &lane) {
                    return Ok(((), Vec::new()));
                }
                settle_lanes_on(tx, &notice.repo, settled, now)?;
                Self::upsert_notice_in_tx(tx, notice)?;
                Ok(((), vec![(event, ())]))
            })
            .await?;
        Ok(events.first().map(|&(seq, ())| (seq, stats)))
    }

    pub(crate) fn notice_exists_on(tx: &Transaction<'_>, notice_id: &str) -> StoreResult<bool> {
        let exists: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM notices WHERE notice_id = ?1)",
            params![notice_id],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    pub(crate) fn upsert_notice_in_tx(
        tx: &Transaction<'_>,
        notice: NoticeRecord,
    ) -> StoreResult<()> {
        let issue = opt_u64_to_sql(notice.issue, "notices.issue")?;
        let pr = opt_u64_to_sql(notice.pr, "notices.pr")?;
        tx.execute(
            "INSERT INTO notices (
                 notice_id, repo, kind, message, issue, pr,
                 acknowledged, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(notice_id) DO UPDATE SET
                 repo = excluded.repo,
                 kind = excluded.kind,
                 message = excluded.message,
                 issue = excluded.issue,
                 pr = excluded.pr,
                 acknowledged = excluded.acknowledged,
                 updated_at = excluded.updated_at",
            params![
                notice.notice_id,
                notice.repo,
                notice.kind.as_str(),
                notice.message,
                issue,
                pr,
                bool_to_sql(notice.acknowledged),
                notice.created_at,
                notice.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Fetches a notice by `notice_id`.
    pub async fn get_notice(&self, notice_id: &str) -> StoreResult<Option<NoticeRecord>> {
        let notice_id = notice_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{NOTICE_SELECT} WHERE notice_id = ?1"),
                params![notice_id],
                NoticeRecord::from_row,
            )
        })
        .await
    }

    /// Commits the failed launch's lane state, notice and replay event together.
    pub async fn transition_failed_launch_with_notice(
        &self,
        attempt_id: &str,
        transition: crate::LaneTransition,
        notice: NoticeRecord,
        mut event: NewEvent,
    ) -> StoreResult<((), i64, EventPruneStats)> {
        let apply = Self::apply_transition(attempt_id.to_owned(), transition, None);
        event.issue = notice.issue;
        self.write_tx_with_event(event, notice.created_at, move |tx| {
            apply(tx)?;
            Self::upsert_notice_in_tx(tx, notice)
        })
        .await
    }

    /// Lists notices, optionally filtered by `repo` and acknowledgement status,
    /// ordered by `created_at ASC, notice_id ASC`.
    pub async fn list_notices(
        &self,
        repo: Option<&str>,
        include_acknowledged: bool,
    ) -> StoreResult<Vec<NoticeRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        self.read(move |conn| Self::list_notices_on(conn, repo.as_deref(), include_acknowledged))
            .await
    }

    pub(crate) fn list_notices_on(
        conn: &Connection,
        repo: Option<&str>,
        include_acknowledged: bool,
    ) -> StoreResult<Vec<NoticeRecord>> {
        let order = "ORDER BY created_at ASC, notice_id ASC";
        match (repo, include_acknowledged) {
            (Some(repo_filter), true) => query_vec(
                conn,
                &format!("{NOTICE_SELECT} WHERE repo = ?1 {order}"),
                params![repo_filter],
                NoticeRecord::from_row,
            ),
            (Some(repo_filter), false) => query_vec(
                conn,
                &format!("{NOTICE_SELECT} WHERE repo = ?1 AND acknowledged = 0 {order}"),
                params![repo_filter],
                NoticeRecord::from_row,
            ),
            (None, true) => query_vec(
                conn,
                &format!("{NOTICE_SELECT} {order}"),
                [],
                NoticeRecord::from_row,
            ),
            (None, false) => query_vec(
                conn,
                &format!("{NOTICE_SELECT} WHERE acknowledged = 0 {order}"),
                [],
                NoticeRecord::from_row,
            ),
        }
    }

    /// Marks an unacknowledged notice as acknowledged. Returns `true` if updated.
    pub async fn acknowledge_notice(&self, notice_id: &str, updated_at: i64) -> StoreResult<bool> {
        let notice_id = notice_id.to_owned();
        self.write_tx(move |tx| Self::acknowledge_notice_on(tx, &notice_id, updated_at))
            .await
    }

    pub(crate) fn acknowledge_notice_on(
        tx: &Transaction<'_>,
        notice_id: &str,
        updated_at: i64,
    ) -> StoreResult<bool> {
        let changed = tx.execute(
            "UPDATE notices SET acknowledged = 1, updated_at = ?2
             WHERE notice_id = ?1 AND acknowledged = 0",
            params![notice_id, updated_at],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn acknowledge_notices_for_issue_on(
        tx: &Transaction<'_>,
        repo: &str,
        issue: u64,
        updated_at: i64,
    ) -> StoreResult<usize> {
        Self::acknowledge_issue_notices_on(tx, repo, issue, updated_at, true)
    }

    pub(crate) fn acknowledge_non_founder_notices_for_issue_on(
        tx: &Transaction<'_>,
        repo: &str,
        issue: u64,
        updated_at: i64,
    ) -> StoreResult<usize> {
        Self::acknowledge_issue_notices_on(tx, repo, issue, updated_at, false)
    }

    pub(crate) fn acknowledge_notices_for_pull_on(
        conn: &Connection,
        repo: &str,
        pr_number: i64,
        ack_at: i64,
    ) -> StoreResult<usize> {
        Ok(conn.execute(
            "UPDATE notices SET acknowledged = 1, updated_at = MAX(updated_at, ?3)
             WHERE repo = ?1 AND pr = ?2 AND acknowledged = 0",
            params![repo, pr_number, ack_at],
        )?)
    }

    pub(crate) fn acknowledge_issue_notices_on(
        tx: &Transaction<'_>,
        repo: &str,
        issue: u64,
        updated_at: i64,
        include_founder: bool,
    ) -> StoreResult<usize> {
        let issue = u64_to_sql(issue, "notices.issue")?;
        Ok(tx.execute(
            "UPDATE notices SET acknowledged = 1, updated_at = MAX(updated_at, ?3)
             WHERE repo = ?1 AND issue = ?2 AND acknowledged = 0
               AND (?4 OR notice_id NOT GLOB 'founder-notice:*')",
            params![repo, issue, updated_at, include_founder],
        )?)
    }

    /// Lists all tracked rate-limit buckets ordered by `bucket ASC`.
    pub async fn list_rate_limits(&self) -> StoreResult<Vec<RateLimitRecord>> {
        self.read(Self::list_rate_limits_on).await
    }

    pub(crate) fn list_rate_limits_on(conn: &Connection) -> StoreResult<Vec<RateLimitRecord>> {
        query_vec(
            conn,
            &format!("{RATE_LIMIT_SELECT} ORDER BY bucket ASC"),
            [],
            RateLimitRecord::from_row,
        )
    }

    /// Inserts or updates a route exhaustion row keyed by `(role, harness, route)`.
    pub async fn upsert_route_exhaustion(&self, record: RouteExhaustionRecord) -> StoreResult<()> {
        self.write_tx(move |tx| Self::upsert_route_exhaustion_on(tx, &record))
            .await
    }

    pub(crate) fn upsert_route_exhaustion_on(
        tx: &Transaction<'_>,
        record: &RouteExhaustionRecord,
    ) -> StoreResult<()> {
        tx.execute(
            "INSERT INTO route_exhaustion (
                 role, harness, route, reason, reset_at, marked_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(role, harness, route) DO UPDATE SET
                 reason = excluded.reason,
                 reset_at = excluded.reset_at,
                 marked_at = excluded.marked_at",
            params![
                record.role,
                record.harness,
                record.route,
                record.reason,
                record.reset_at,
                record.marked_at,
            ],
        )?;
        Ok(())
    }

    /// Whether the stored mark with the key of `record` ends later than `record` would.
    pub(crate) fn route_exhaustion_outlasts_on(
        tx: &Transaction<'_>,
        record: &RouteExhaustionRecord,
    ) -> StoreResult<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM route_exhaustion
                 WHERE role = ?1 AND harness = ?2 AND route = ?3
                   AND (reset_at IS NULL OR reset_at > ?4)
             )",
            params![record.role, record.harness, record.route, record.reset_at],
            |row| row.get(0),
        )?)
    }

    /// Lists route exhaustion records still active at `now_unix` (`reset_at IS NULL OR reset_at > now_unix`).
    pub async fn list_active_route_exhaustions(
        &self,
        now_unix: i64,
    ) -> StoreResult<Vec<RouteExhaustionRecord>> {
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{ROUTE_EXHAUSTION_SELECT} WHERE reset_at IS NULL OR reset_at > ?1 \
                     ORDER BY role ASC, harness ASC, route ASC"
                ),
                params![now_unix],
                RouteExhaustionRecord::from_row,
            )
        })
        .await
    }

    /// Prunes expired route exhaustion records (`reset_at <= now_unix`).
    pub async fn prune_expired_route_exhaustions(&self, now_unix: i64) -> StoreResult<u64> {
        self.write_tx(move |tx| {
            let deleted = tx.execute(
                "DELETE FROM route_exhaustion WHERE reset_at IS NOT NULL AND reset_at <= ?1",
                params![now_unix],
            )?;
            Ok(deleted as u64)
        })
        .await
    }

    /// Inserts an approval record.
    pub async fn insert_approval(&self, approval: ApprovalRecord) -> StoreResult<()> {
        self.write_tx(move |tx| {
            let issue = opt_u64_to_sql(approval.issue, "approvals.issue")?;
            let pr = opt_u64_to_sql(approval.pr, "approvals.pr")?;
            tx.execute(
                "INSERT INTO approvals (
                     approval_id, repo, issue, pr, kind, decision, decided_by, commit_sha, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    approval.approval_id,
                    approval.repo,
                    issue,
                    pr,
                    approval.kind,
                    approval.decision,
                    approval.decided_by,
                    approval.commit_sha,
                    approval.created_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists approvals for `repo`, optionally filtered by `issue` and/or `pr`,
    /// ordered by `created_at ASC, approval_id ASC`.
    pub async fn list_approvals(
        &self,
        repo: &str,
        issue: Option<u64>,
        pr: Option<u64>,
    ) -> StoreResult<Vec<ApprovalRecord>> {
        let repo = repo.to_owned();
        let issue_sql = opt_u64_to_sql(issue, "approvals.issue")?;
        let pr_sql = opt_u64_to_sql(pr, "approvals.pr")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{APPROVAL_SELECT} \
                     WHERE repo = ?1 AND (?2 IS NULL OR issue = ?2) AND (?3 IS NULL OR pr = ?3) \
                     ORDER BY created_at ASC, approval_id ASC"
                ),
                params![repo, issue_sql, pr_sql],
                ApprovalRecord::from_row,
            )
        })
        .await
    }

    /// Fetches an alert by `fingerprint`.
    pub async fn get_alert(&self, fingerprint: &str) -> StoreResult<Option<AlertRecord>> {
        let fingerprint = fingerprint.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{ALERT_SELECT} WHERE fingerprint = ?1"),
                params![fingerprint],
                AlertRecord::from_row,
            )
        })
        .await
    }

    /// Lists alerts whose `fingerprint` starts with `prefix`, optionally filtered by `repo` and resolution status.
    pub async fn list_alerts_by_prefix(
        &self,
        repo: Option<&str>,
        prefix: &str,
        include_resolved: bool,
    ) -> StoreResult<Vec<AlertRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let prefix = prefix.to_owned();
        let upper = prefix_upper_bound(&prefix);
        let include_resolved = bool_to_sql(include_resolved);
        self.read(move |conn| match upper {
            Some(upper) => query_vec(
                conn,
                &alert_prefix_query(true),
                params![repo, prefix, include_resolved, upper],
                AlertRecord::from_row,
            ),
            None => query_vec(
                conn,
                &alert_prefix_query(false),
                params![repo, prefix, include_resolved],
                AlertRecord::from_row,
            ),
        })
        .await
    }

    /// Atomically checks active deduplication (within `retention_secs` and unresolved) and
    /// records/re-opens an admin alert inside one `BEGIN IMMEDIATE` transaction, explicitly
    /// resetting `created_at` and clearing `resolved_at` when an expired or resolved key re-fires.
    pub async fn record_admin_alert_atomic(
        &self,
        alert: AlertRecord,
        now_unix: i64,
        retention_secs: i64,
        dry_run: bool,
    ) -> StoreResult<AdminAlertWriteOutcome> {
        self.write_tx(move |tx| {
            if let Some(existing) = query_opt(
                tx,
                &format!("{ALERT_SELECT} WHERE fingerprint = ?1"),
                params![alert.fingerprint],
                AlertRecord::from_row,
            )? && existing.resolved_at.is_none()
                && now_unix.saturating_sub(existing.created_at) < retention_secs
            {
                return Ok(AdminAlertWriteOutcome::Duplicate(existing));
            }
            if dry_run {
                return Ok(AdminAlertWriteOutcome::DryRun);
            }
            tx.execute(
                "INSERT INTO alerts (
                     fingerprint, repo, lifecycle, kind, commit_sha, checks_json,
                     truncated, resolved_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9)
                 ON CONFLICT(fingerprint) DO UPDATE SET
                     repo = excluded.repo,
                     lifecycle = excluded.lifecycle,
                     kind = excluded.kind,
                     commit_sha = excluded.commit_sha,
                     checks_json = excluded.checks_json,
                     truncated = excluded.truncated,
                     resolved_at = NULL,
                     created_at = excluded.created_at,
                     updated_at = excluded.updated_at",
                params![
                    alert.fingerprint,
                    alert.repo,
                    alert.lifecycle.as_str(),
                    alert.kind.as_str(),
                    alert.commit_sha,
                    alert.checks_json,
                    bool_to_sql(alert.truncated),
                    alert.created_at,
                    alert.updated_at,
                ],
            )?;
            Ok(AdminAlertWriteOutcome::Recorded(alert))
        })
        .await
    }

    /// Reads the current monotonic authority policy revision (defaults to `1` before the first write).
    pub async fn authority_revision(&self) -> StoreResult<i64> {
        self.read(read_authority_revision_tx).await
    }

    /// Fetches a single authority grant by `grant_id`.
    pub async fn get_authority_grant(
        &self,
        grant_id: &str,
    ) -> StoreResult<Option<AuthorityGrantRecord>> {
        let grant_id = grant_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{AUTHORITY_GRANT_SELECT} WHERE grant_id = ?1"),
                params![grant_id],
                AuthorityGrantRecord::from_row,
            )
        })
        .await
    }

    /// Lists authority grants optionally filtered by `repo` and activity at `now_unix`.
    pub async fn list_authority_grants(
        &self,
        repo: Option<&str>,
        include_inactive: bool,
        now_unix: i64,
    ) -> StoreResult<Vec<AuthorityGrantRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        self.read(move |conn| {
            let sql = if include_inactive {
                format!(
                    "{AUTHORITY_GRANT_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) \
                     ORDER BY repo ASC, grant_id ASC"
                )
            } else {
                format!(
                    "{AUTHORITY_GRANT_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) \
                       AND revoked_at IS NULL \
                       AND expires_at IS NOT NULL \
                       AND expires_at > ?2 \
                     ORDER BY repo ASC, grant_id ASC"
                )
            };
            if include_inactive {
                query_vec(conn, &sql, params![repo], AuthorityGrantRecord::from_row)
            } else {
                query_vec(
                    conn,
                    &sql,
                    params![repo, now_unix],
                    AuthorityGrantRecord::from_row,
                )
            }
        })
        .await
    }

    /// Atomically creates a new authority grant with optimistic `expect_revision` checking.
    pub async fn create_authority_grant_checked(
        &self,
        grant: AuthorityGrantRecord,
        expect_revision: Option<i64>,
        updated_at: String,
    ) -> StoreResult<AuthorityMutationOutcome<AuthorityGrantRecord>> {
        self.write_tx(move |tx| {
            let current = read_authority_revision_tx(tx)?;
            if let Some(expected) = expect_revision
                && expected != current
            {
                return Ok(AuthorityMutationOutcome::RevisionConflict { expected, current });
            }
            if query_opt(
                tx,
                &format!("{AUTHORITY_GRANT_SELECT} WHERE grant_id = ?1"),
                params![grant.grant_id],
                AuthorityGrantRecord::from_row,
            )?
            .is_some()
            {
                return Ok(AuthorityMutationOutcome::AlreadyExists);
            }
            tx.execute(
                "INSERT INTO authority_grants (
                     grant_id, repo, scope, granted_by, expires_at, revoked_at, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    grant.grant_id,
                    grant.repo,
                    grant.scope,
                    grant.granted_by,
                    grant.expires_at,
                    grant.revoked_at,
                    grant.created_at,
                ],
            )?;
            let next_rev = current.saturating_add(1);
            write_authority_revision_tx(tx, next_rev, &updated_at)?;
            Ok(AuthorityMutationOutcome::Applied {
                revision: next_rev,
                record: grant,
            })
        })
        .await
    }

    /// Atomically updates an active (non-revoked) authority grant inside one `BEGIN IMMEDIATE`
    /// transaction after verifying `expect_revision == current` and `revoked_at IS NULL`.
    /// Never overwrites `revoked_at`, `created_at`, or `granted_by`.
    pub async fn update_authority_grant_checked<F, E>(
        &self,
        request: AuthorityGrantUpdateRequest<'_>,
        mutate: F,
    ) -> StoreResult<Result<AuthorityMutationOutcome<AuthorityGrantRecord>, E>>
    where
        F: FnOnce(&AuthorityGrantRecord) -> Result<(String, Option<i64>), E> + Send + 'static,
        E: Send + 'static,
    {
        let AuthorityGrantUpdateRequest {
            grant_id,
            repo,
            expect_revision,
            updated_at,
            dry_run,
        } = request;
        let grant_id = grant_id.to_owned();
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let current = read_authority_revision_tx(tx)?;
            if expect_revision != current {
                return Ok(Ok(AuthorityMutationOutcome::RevisionConflict {
                    expected: expect_revision,
                    current,
                }));
            }
            let Some(mut prev) = query_opt(
                tx,
                &format!("{AUTHORITY_GRANT_SELECT} WHERE grant_id = ?1 AND repo = ?2"),
                params![grant_id, repo],
                AuthorityGrantRecord::from_row,
            )?
            else {
                return Ok(Ok(AuthorityMutationOutcome::NotFound));
            };
            if prev.revoked_at.is_some() {
                return Ok(Ok(AuthorityMutationOutcome::Revoked));
            }
            let (next_scope, next_expires) = match mutate(&prev) {
                Ok(pair) => pair,
                Err(err) => return Ok(Err(err)),
            };
            prev.scope = next_scope;
            prev.expires_at = next_expires;
            if dry_run {
                return Ok(Ok(AuthorityMutationOutcome::Applied {
                    revision: current,
                    record: prev,
                }));
            }
            let changed = tx.execute(
                "UPDATE authority_grants
                 SET scope = ?2, expires_at = ?3
                 WHERE grant_id = ?1 AND repo = ?4 AND revoked_at IS NULL",
                params![prev.grant_id, prev.scope, prev.expires_at, prev.repo],
            )?;
            if changed == 0 {
                return Ok(Ok(AuthorityMutationOutcome::Revoked));
            }
            let next_rev = current.saturating_add(1);
            write_authority_revision_tx(tx, next_rev, &updated_at)?;
            Ok(Ok(AuthorityMutationOutcome::Applied {
                revision: next_rev,
                record: prev,
            }))
        })
        .await
    }

    /// Atomically revokes an authority grant for `repo` with optimistic `expect_revision` checking.
    pub async fn revoke_authority_grant_checked(
        &self,
        request: AuthorityGrantRevokeRequest<'_>,
    ) -> StoreResult<AuthorityMutationOutcome<AuthorityGrantRecord>> {
        let AuthorityGrantRevokeRequest {
            grant_id,
            repo,
            expect_revision,
            revoked_at,
            updated_at,
        } = request;
        let grant_id = grant_id.to_owned();
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let current = read_authority_revision_tx(tx)?;
            if let Some(expected) = expect_revision
                && expected != current
            {
                return Ok(AuthorityMutationOutcome::RevisionConflict { expected, current });
            }
            let Some(mut existing) = query_opt(
                tx,
                &format!("{AUTHORITY_GRANT_SELECT} WHERE grant_id = ?1 AND repo = ?2"),
                params![grant_id, repo],
                AuthorityGrantRecord::from_row,
            )?
            else {
                return Ok(AuthorityMutationOutcome::NotFound);
            };
            if existing.revoked_at.is_some() {
                return Ok(AuthorityMutationOutcome::NoChange {
                    revision: current,
                    record: Some(existing),
                });
            }
            tx.execute(
                "UPDATE authority_grants SET revoked_at = ?2 WHERE grant_id = ?1 AND revoked_at IS NULL",
                params![existing.grant_id, revoked_at],
            )?;
            existing.revoked_at = Some(revoked_at);
            let next_rev = current.saturating_add(1);
            write_authority_revision_tx(tx, next_rev, &updated_at)?;
            Ok(AuthorityMutationOutcome::Applied {
                revision: next_rev,
                record: existing,
            })
        })
        .await
    }

    /// Atomically sets the authority role for `record.repo` (replacing any prior role for that scope)
    /// with optimistic `expect_revision` checking.
    pub async fn set_authority_role_checked(
        &self,
        record: AuthorityRoleRecord,
        expect_revision: Option<i64>,
    ) -> StoreResult<AuthorityMutationOutcome<AuthorityRoleRecord>> {
        self.write_tx(move |tx| {
            let current = read_authority_revision_tx(tx)?;
            if let Some(expected) = expect_revision
                && expected != current
            {
                return Ok(AuthorityMutationOutcome::RevisionConflict { expected, current });
            }
            tx.execute(
                "INSERT INTO authority_roles (repo, role, actor, expires_at, retry_cap, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(repo) DO UPDATE SET
                     role = excluded.role,
                     actor = excluded.actor,
                     expires_at = excluded.expires_at,
                     retry_cap = excluded.retry_cap,
                     updated_at = excluded.updated_at",
                params![
                    record.repo,
                    record.role,
                    record.actor,
                    record.expires_at,
                    record.retry_cap.map(i64::from),
                    record.updated_at,
                ],
            )?;
            let next_rev = current.saturating_add(1);
            write_authority_revision_tx(tx, next_rev, &record.updated_at)?;
            Ok(AuthorityMutationOutcome::Applied {
                revision: next_rev,
                record,
            })
        })
        .await
    }

    /// Atomically clears any authority role for `repo` with optimistic `expect_revision` checking.
    pub async fn clear_authority_role_checked(
        &self,
        repo: &str,
        expect_revision: Option<i64>,
        updated_at: String,
    ) -> StoreResult<AuthorityMutationOutcome<AuthorityRoleRecord>> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let current = read_authority_revision_tx(tx)?;
            if let Some(expected) = expect_revision
                && expected != current
            {
                return Ok(AuthorityMutationOutcome::RevisionConflict { expected, current });
            }
            let Some(existing) = query_opt(
                tx,
                &format!("{AUTHORITY_ROLE_SELECT} WHERE repo = ?1"),
                params![repo],
                AuthorityRoleRecord::from_row,
            )?
            else {
                return Ok(AuthorityMutationOutcome::NoChange {
                    revision: current,
                    record: None,
                });
            };
            tx.execute("DELETE FROM authority_roles WHERE repo = ?1", params![repo])?;
            let next_rev = current.saturating_add(1);
            write_authority_revision_tx(tx, next_rev, &updated_at)?;
            Ok(AuthorityMutationOutcome::Applied {
                revision: next_rev,
                record: existing,
            })
        })
        .await
    }

    /// Lists authority roles, optionally filtered by `repo`.
    pub async fn list_authority_roles(
        &self,
        repo: Option<&str>,
    ) -> StoreResult<Vec<AuthorityRoleRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{AUTHORITY_ROLE_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) \
                     ORDER BY repo ASC, role ASC"
                ),
                params![repo],
                AuthorityRoleRecord::from_row,
            )
        })
        .await
    }

    /// Atomically reads an approval row (and its tracked PR state/head if `pr` is set),
    /// runs `mutate` inside `BEGIN IMMEDIATE`, and applies any returned [`ApprovalUpdate`]
    /// unless `dry_run` is true.
    pub async fn mutate_approval_record<F, R, E>(
        &self,
        approval_id: &str,
        repo: &str,
        dry_run: bool,
        mutate: F,
    ) -> StoreResult<Result<R, E>>
    where
        F: FnOnce(
                Option<ApprovalRecord>,
                Option<PullHeadSnapshot>,
            ) -> Result<(R, Option<ApprovalUpdate>), E>
            + Send
            + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        let approval_id = approval_id.to_owned();
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let rec = query_opt(
                tx,
                &format!("{APPROVAL_SELECT} WHERE approval_id = ?1 AND repo = ?2"),
                params![approval_id, repo],
                ApprovalRecord::from_row,
            )?;
            let pull_snap = match rec.as_ref().and_then(|r| r.pr) {
                Some(pr_num) => {
                    let pr_sql = opt_u64_to_sql(Some(pr_num), "pulls.number")?;
                    query_opt(
                        tx,
                        "SELECT state, head_sha FROM pulls WHERE repo = ?1 AND number = ?2",
                        params![repo, pr_sql],
                        |row| {
                            Ok(PullHeadSnapshot {
                                state: row.get(0)?,
                                head_sha: row.get(1)?,
                            })
                        },
                    )?
                }
                None => None,
            };
            let (out, update) = match mutate(rec, pull_snap) {
                Ok(pair) => pair,
                Err(err) => return Ok(Err(err)),
            };
            if !dry_run && let Some(upd) = update {
                tx.execute(
                    "UPDATE approvals
                     SET decision = ?2, decided_by = ?3, commit_sha = ?4
                     WHERE approval_id = ?1 AND repo = ?5",
                    params![
                        approval_id,
                        upd.decision,
                        upd.decided_by,
                        upd.commit_sha,
                        repo
                    ],
                )?;
            }
            Ok(Ok(out))
        })
        .await
    }

    /// Lists approvals optionally filtered by `repo`, `issue`, and `pr`.
    pub async fn list_approvals_filtered(
        &self,
        repo: Option<&str>,
        issue: Option<u64>,
        pr: Option<u64>,
    ) -> StoreResult<Vec<ApprovalRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let issue_sql = opt_u64_to_sql(issue, "approvals.issue")?;
        let pr_sql = opt_u64_to_sql(pr, "approvals.pr")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{APPROVAL_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) \
                       AND (?2 IS NULL OR issue = ?2) \
                       AND (?3 IS NULL OR pr = ?3) \
                     ORDER BY created_at ASC, approval_id ASC"
                ),
                params![repo, issue_sql, pr_sql],
                ApprovalRecord::from_row,
            )
        })
        .await
    }

    /// Clears (or counts when `dry_run` is true) active unexpired route exhaustion marks
    /// (`reset_at IS NULL OR reset_at > now_unix`) for `route`, optionally scoped to `role`
    /// (`None` clears every role; `Some(r)` clears `r` and cross-role `'all'` rows).
    pub async fn clear_route_exhaustions_matching(
        &self,
        route: &str,
        role: Option<&str>,
        now_unix: i64,
        dry_run: bool,
    ) -> StoreResult<u64> {
        let route = route.to_owned();
        let role = role.map(ToOwned::to_owned);
        if dry_run {
            return self
                .read(move |conn| {
                    let count: i64 = match role {
                        Some(r) => conn.query_row(
                            "SELECT COUNT(*) FROM route_exhaustion \
                             WHERE route = ?1 AND (role = ?2 OR role = 'all') \
                               AND (reset_at IS NULL OR reset_at > ?3)",
                            params![route, r, now_unix],
                            |row| row.get(0),
                        )?,
                        None => conn.query_row(
                            "SELECT COUNT(*) FROM route_exhaustion \
                             WHERE route = ?1 AND (reset_at IS NULL OR reset_at > ?2)",
                            params![route, now_unix],
                            |row| row.get(0),
                        )?,
                    };
                    Ok(count.max(0) as u64)
                })
                .await;
        }
        self.write_tx(move |tx| {
            let deleted = match role {
                Some(r) => tx.execute(
                    "DELETE FROM route_exhaustion \
                     WHERE route = ?1 AND (role = ?2 OR role = 'all') \
                       AND (reset_at IS NULL OR reset_at > ?3)",
                    params![route, r, now_unix],
                )?,
                None => tx.execute(
                    "DELETE FROM route_exhaustion \
                     WHERE route = ?1 AND (reset_at IS NULL OR reset_at > ?2)",
                    params![route, now_unix],
                )?,
            };
            Ok(deleted as u64)
        })
        .await
    }

    /// Atomically inserts a coordinator finding if no identical `(repo, issue, message)`
    /// already exists inside one `BEGIN IMMEDIATE` transaction. Returns `Ok(None)` on duplicate.
    pub async fn insert_finding_if_unique(
        &self,
        finding: NewFinding,
    ) -> StoreResult<Option<FindingRecord>> {
        self.write_tx(move |tx| {
            let issue_sql = opt_u64_to_sql(finding.issue, "findings.issue")?;
            let inserted = tx.execute(
                "INSERT INTO findings (repo, issue, category, message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(repo, COALESCE(issue, 0), message) DO NOTHING",
                params![
                    finding.repo,
                    issue_sql,
                    finding.category,
                    finding.message,
                    finding.created_at,
                ],
            )?;
            if inserted == 0 {
                return Ok(None);
            }
            let id = tx.last_insert_rowid();
            Ok(Some(FindingRecord {
                id,
                repo: finding.repo,
                issue: finding.issue,
                category: finding.category,
                message: finding.message,
                created_at: finding.created_at,
            }))
        })
        .await
    }

    /// Lists findings optionally filtered by `repo`, `issue`, and `limit` ordered by `id ASC`.
    pub async fn list_findings(
        &self,
        repo: Option<&str>,
        issue: Option<u64>,
        limit: Option<usize>,
    ) -> StoreResult<Vec<FindingRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let issue_sql = opt_u64_to_sql(issue, "findings.issue")?;
        let limit_sql = limit.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        self.read(move |conn| match limit_sql {
            Some(lim) => query_vec(
                conn,
                &format!(
                    "{FINDING_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR issue = ?2) \
                     ORDER BY id ASC LIMIT ?3"
                ),
                params![repo, issue_sql, lim],
                FindingRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{FINDING_SELECT} \
                     WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR issue = ?2) \
                     ORDER BY id ASC"
                ),
                params![repo, issue_sql],
                FindingRecord::from_row,
            ),
        })
        .await
    }

    /// Returns the newest `limit` findings for `repo`, newest first, and whether more matched.
    ///
    /// A non-empty `scope_issues` also matches findings without an issue. An empty scope matches
    /// nothing.
    pub async fn list_scoped_findings(
        &self,
        repo: &str,
        scope_issues: Option<&BTreeSet<u64>>,
        limit: usize,
    ) -> StoreResult<(Vec<FindingRecord>, bool)> {
        let scope_json = match scope_issues {
            None => None,
            Some(issues) => {
                let ids: Vec<i64> = issues
                    .iter()
                    .filter_map(|&issue| i64::try_from(issue).ok())
                    .collect();
                if ids.is_empty() {
                    return Ok((Vec::new(), false));
                }
                Some(serde_json::to_string(&ids)?)
            }
        };
        let repo = repo.to_owned();
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut rows = self
            .read(move |conn| {
                query_vec(
                    conn,
                    &format!(
                        "{FINDING_SELECT} \
                         WHERE repo = ?1 AND (?2 IS NULL OR issue IS NULL \
                                              OR issue IN (SELECT value FROM json_each(?2))) \
                         ORDER BY id DESC LIMIT ?3"
                    ),
                    params![repo, scope_json, fetch],
                    FindingRecord::from_row,
                )
            })
            .await?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, truncated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BUILTIN_MIGRATIONS, run_migrations};

    #[test]
    fn alert_prefix_query_uses_the_primary_key_range() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        run_migrations(&mut conn, BUILTIN_MIGRATIONS, 0).unwrap();
        let plan = query_vec(
            &conn,
            &format!("EXPLAIN QUERY PLAN {}", alert_prefix_query(true)),
            params![None::<&str>, "admin:", 0, "admin;"],
            |row| Ok(row.get::<_, String>(3)?),
        )
        .unwrap();
        assert!(
            plan.iter().any(|step| {
                step.contains("SEARCH alerts USING INDEX sqlite_autoindex_alerts_1")
                    && step.contains("fingerprint>? AND fingerprint<?")
            }),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.contains("SCAN alerts")));
    }
}
