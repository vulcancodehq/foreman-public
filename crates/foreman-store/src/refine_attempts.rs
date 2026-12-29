//! Durable outcomes of refinement attempts (`refine_attempts` table).

use foreman_protocol::observability::{RefineAttemptSummary, RefineFailureCode, RefineOutcome};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, u64_to_sql};
use crate::sql::{RowExt as _, opt_u64_to_sql, query_vec};
use crate::store::Store;

const ATTEMPT_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// Position of an attempt in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefineAttemptPosition {
    pub started_at_ms: i64,
    pub attempt_id: String,
}

fn attempt_from_row(row: &Row<'_>) -> StoreResult<RefineAttemptSummary> {
    Ok(RefineAttemptSummary {
        attempt_id: row.get(0)?,
        repo: row.get(1)?,
        issue: row.get_u64(2, "refine_attempts.issue")?,
        body_revision: row.get(3)?,
        started_at_ms: row.get(4)?,
        finished_at_ms: row.get(5)?,
        outcome: row.get_enum::<RefineOutcome>(6)?,
        failure_code: row.get_opt_enum::<RefineFailureCode>(7)?,
        preview_ms: row.get_u64(8, "refine_attempts.preview_ms")?,
        apply_ms: row.get_opt_u64(9, "refine_attempts.apply_ms")?,
        total_ms: row.get_u64(10, "refine_attempts.total_ms")?,
        dry_run: row.get_bool(11, "refine_attempts.dry_run")?,
        gap_count: row.get_u64(12, "refine_attempts.gap_count")?,
        warning_count: row.get_u64(13, "refine_attempts.warning_count")?,
    })
}

impl Store {
    /// Records a finished attempt, and deletes those that started more than 90 days before it.
    pub async fn record_refine_attempt(&self, attempt: RefineAttemptSummary) -> StoreResult<()> {
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO refine_attempts (
                     attempt_id, repo, issue, body_revision, started_at_ms, finished_at_ms,
                     outcome, failure_code, preview_ms, apply_ms, total_ms, dry_run,
                     gap_count, warning_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    attempt.attempt_id,
                    attempt.repo,
                    u64_to_sql(attempt.issue, "refine_attempts.issue")?,
                    attempt.body_revision,
                    attempt.started_at_ms,
                    attempt.finished_at_ms,
                    attempt.outcome.as_str(),
                    attempt.failure_code.map(RefineFailureCode::as_str),
                    u64_to_sql(attempt.preview_ms, "refine_attempts.preview_ms")?,
                    opt_u64_to_sql(attempt.apply_ms, "refine_attempts.apply_ms")?,
                    u64_to_sql(attempt.total_ms, "refine_attempts.total_ms")?,
                    attempt.dry_run,
                    u64_to_sql(attempt.gap_count, "refine_attempts.gap_count")?,
                    u64_to_sql(attempt.warning_count, "refine_attempts.warning_count")?,
                ],
            )?;
            tx.execute(
                "DELETE FROM refine_attempts WHERE started_at_ms < ?1",
                params![attempt.started_at_ms.saturating_sub(ATTEMPT_TTL_MS)],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists up to `limit` attempts newest first, from those that started at or before
    /// `cutoff_ms`.
    pub async fn list_refine_attempts(
        &self,
        (repo, since_ms): (Option<String>, Option<i64>),
        cutoff_ms: i64,
        after: Option<RefineAttemptPosition>,
        limit: usize,
    ) -> StoreResult<Vec<RefineAttemptSummary>> {
        let limit = u64_to_sql(limit as u64, "refine_attempts.limit")?;
        let after = after.unwrap_or(RefineAttemptPosition {
            started_at_ms: i64::MAX,
            attempt_id: String::new(),
        });
        self.read(move |conn| {
            query_vec(
                conn,
                "SELECT attempt_id, repo, issue, body_revision, started_at_ms, finished_at_ms,
                        outcome, failure_code, preview_ms, apply_ms, total_ms, dry_run,
                        gap_count, warning_count
                 FROM refine_attempts
                 WHERE (started_at_ms, attempt_id) < (?1, ?2)
                   AND started_at_ms <= ?3
                   AND started_at_ms >= COALESCE(?4, started_at_ms)
                   AND repo = COALESCE(?5, repo)
                 ORDER BY started_at_ms DESC, attempt_id DESC
                 LIMIT ?6",
                params![
                    after.started_at_ms,
                    after.attempt_id,
                    cutoff_ms,
                    since_ms,
                    repo,
                    limit
                ],
                attempt_from_row,
            )
        })
        .await
    }
}
