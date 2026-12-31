//! Durable outcomes of closure reviews and the follow-up issues that they led to.

use foreman_protocol::observability::{
    ClosureFollowupResolution, ClosureFollowupSummary, ClosureGapKind, ClosureReviewSummary,
    ClosureSourceKind, LeakedStage,
};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, u64_to_sql};
use crate::sql::{RowExt as _, query_vec};
use crate::store::Store;

const CLOSURE_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// Position of a closure review in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureReviewPosition {
    pub created_at_ms: i64,
    pub review_id: String,
}

/// Position of a closure follow-up in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureFollowupPosition {
    pub created_at_ms: i64,
    pub repo: String,
    pub source_issue: u64,
    pub followup_issue: u64,
}

fn review_from_row(row: &Row<'_>) -> StoreResult<ClosureReviewSummary> {
    Ok(ClosureReviewSummary {
        review_id: row.get(0)?,
        repo: row.get(1)?,
        source_issue: row.get_u64(2, "closure_reviews.source_issue")?,
        source_kind: row.get_enum::<ClosureSourceKind>(3)?,
        reviewed_leaves: row.get_u64(4, "closure_reviews.reviewed_leaves")?,
        has_rfc: row.get_bool(5, "closure_reviews.has_rfc")?,
        product_gaps: row.get_u64(6, "closure_reviews.product_gaps")?,
        production_items: row.get_u64(7, "closure_reviews.production_items")?,
        created_at_ms: row.get(8)?,
    })
}

fn followup_from_row(row: &Row<'_>) -> StoreResult<ClosureFollowupSummary> {
    Ok(ClosureFollowupSummary {
        repo: row.get(0)?,
        source_issue: row.get_u64(1, "closure_followups.source_issue")?,
        followup_issue: row.get_u64(2, "closure_followups.followup_issue")?,
        wave: row.get_u64(3, "closure_followups.wave")?,
        resolution: row.get_enum::<ClosureFollowupResolution>(4)?,
        gap_kind: row.get_enum::<ClosureGapKind>(5)?,
        leaked_stage: row.get_enum::<LeakedStage>(6)?,
        created_at_ms: row.get(7)?,
    })
}

impl Store {
    /// Records a completed review, and deletes those recorded more than 90 days before it.
    pub async fn record_closure_review(&self, review: ClosureReviewSummary) -> StoreResult<()> {
        self.write_tx(move |tx| {
            tx.execute(
                "DELETE FROM closure_reviews WHERE created_at_ms < ?1",
                [review.created_at_ms.saturating_sub(CLOSURE_TTL_MS)],
            )?;
            tx.execute(
                "INSERT INTO closure_reviews (
                     review_id, repo, source_issue, source_kind, reviewed_leaves, has_rfc,
                     product_gaps, production_items, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    review.review_id,
                    review.repo,
                    u64_to_sql(review.source_issue, "closure_reviews.source_issue")?,
                    review.source_kind.as_str(),
                    u64_to_sql(review.reviewed_leaves, "closure_reviews.reviewed_leaves")?,
                    review.has_rfc,
                    u64_to_sql(review.product_gaps, "closure_reviews.product_gaps")?,
                    u64_to_sql(review.production_items, "closure_reviews.production_items")?,
                    review.created_at_ms,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists up to `limit` reviews newest first, from those recorded at or before `cutoff_ms`.
    pub async fn list_closure_reviews(
        &self,
        (repo, since_ms): (Option<String>, Option<i64>),
        cutoff_ms: i64,
        after: Option<ClosureReviewPosition>,
        limit: usize,
    ) -> StoreResult<Vec<ClosureReviewSummary>> {
        let limit = u64_to_sql(limit as u64, "closure_reviews.limit")?;
        let after = after.unwrap_or(ClosureReviewPosition {
            created_at_ms: i64::MAX,
            review_id: String::new(),
        });
        self.read(move |conn| {
            query_vec(
                conn,
                "SELECT review_id, repo, source_issue, source_kind, reviewed_leaves, has_rfc,
                        product_gaps, production_items, created_at_ms
                 FROM closure_reviews
                 WHERE (created_at_ms, review_id) < (?1, ?2)
                   AND created_at_ms <= ?3
                   AND created_at_ms >= COALESCE(?4, created_at_ms)
                   AND repo = COALESCE(?5, repo)
                 ORDER BY created_at_ms DESC, review_id DESC
                 LIMIT ?6",
                params![
                    after.created_at_ms,
                    after.review_id,
                    cutoff_ms,
                    since_ms,
                    repo,
                    limit
                ],
                review_from_row,
            )
        })
        .await
    }

    /// Records a follow-up and deletes those recorded more than 90 days before it. A follow-up
    /// that is already recorded for its source keeps its first record.
    pub async fn record_closure_followup(
        &self,
        followup: ClosureFollowupSummary,
    ) -> StoreResult<()> {
        self.write_tx(move |tx| {
            tx.execute(
                "DELETE FROM closure_followups WHERE created_at_ms < ?1",
                [followup.created_at_ms.saturating_sub(CLOSURE_TTL_MS)],
            )?;
            tx.execute(
                "INSERT INTO closure_followups (
                     repo, source_issue, followup_issue, wave, resolution, gap_kind,
                     leaked_stage, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (repo, source_issue, followup_issue) DO NOTHING",
                params![
                    followup.repo,
                    u64_to_sql(followup.source_issue, "closure_followups.source_issue")?,
                    u64_to_sql(followup.followup_issue, "closure_followups.followup_issue")?,
                    u64_to_sql(followup.wave, "closure_followups.wave")?,
                    followup.resolution.as_str(),
                    followup.gap_kind.as_str(),
                    followup.leaked_stage.as_str(),
                    followup.created_at_ms,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists up to `limit` follow-ups newest first, from those recorded at or before `cutoff_ms`.
    pub async fn list_closure_followups(
        &self,
        (repo, since_ms): (Option<String>, Option<i64>),
        cutoff_ms: i64,
        after: Option<ClosureFollowupPosition>,
        limit: usize,
    ) -> StoreResult<Vec<ClosureFollowupSummary>> {
        let limit = u64_to_sql(limit as u64, "closure_followups.limit")?;
        let after = after.unwrap_or(ClosureFollowupPosition {
            created_at_ms: i64::MAX,
            repo: String::new(),
            source_issue: 0,
            followup_issue: 0,
        });
        let source_issue = u64_to_sql(after.source_issue, "closure_followups.source_issue")?;
        let followup_issue = u64_to_sql(after.followup_issue, "closure_followups.followup_issue")?;
        self.read(move |conn| {
            query_vec(
                conn,
                "SELECT repo, source_issue, followup_issue, wave, resolution, gap_kind,
                        leaked_stage, created_at_ms
                 FROM closure_followups
                 WHERE (created_at_ms, repo, source_issue, followup_issue) < (?1, ?2, ?3, ?4)
                   AND created_at_ms <= ?5
                   AND created_at_ms >= COALESCE(?6, created_at_ms)
                   AND repo = COALESCE(?7, repo)
                 ORDER BY created_at_ms DESC, repo DESC, source_issue DESC, followup_issue DESC
                 LIMIT ?8",
                params![
                    after.created_at_ms,
                    after.repo,
                    source_issue,
                    followup_issue,
                    cutoff_ms,
                    since_ms,
                    repo,
                    limit
                ],
                followup_from_row,
            )
        })
        .await
    }
}
