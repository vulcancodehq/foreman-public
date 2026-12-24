use std::collections::HashMap;

use foreman_ipc::transcript::{TranscriptIndex, TranscriptUse};
use foreman_protocol::observability::{
    CaptureStatus, CorrelationSource, DispositionCounts, ReviewJobSummary, ReviewPhase,
    SeverityCounts, VerifierCounts,
};
use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt, query_vec};
use foreman_store::{StoreError, StoreResult, u64_to_sql};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    CandidateDecision, FindingDisposition, FindingSeverity, JobKind, JobPayload, JobState,
    ReviewerStore,
};
use crate::split::ReviewStrategy;

const SUMMARY_SELECT: &str = "\
SELECT job_id, loop_id, repo, pr_number, head_sha, reviewer_id, kind, scope, round, state, verdict,
       origin_issue, origin_attempt_id, origin_account, corr_issue, corr_attempt_id, corr_source,
       harness, model, effort, COALESCE(admitted_at_ms, created_at * 1000), admitted_at_ms,
       started_at_ms, completed_at_ms, duration_ms, current_phase, phases_json, payload_json,
       (SELECT COUNT(*) FROM review_discussions d
        WHERE d.loop_id = j.loop_id AND d.round = j.round AND d.actor = 'reviewer'),
       error_code, capture_status, transcript_bytes, bytes_dropped
FROM review_jobs j";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobFilter {
    pub job_id: Option<String>,
    pub repo: Option<String>,
    pub pr: Option<u64>,
    pub issue: Option<u64>,
    pub attempt_id: Option<Uuid>,
    pub round: Option<u32>,
    pub reviewer_id: Option<String>,
    pub kind: Option<JobKind>,
    pub since_ms: Option<i64>,
}

/// Position of a job in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobPosition {
    pub order_ts_ms: i64,
    pub job_id: String,
}

struct AnswerCounts {
    severities: SeverityCounts,
    dispositions: DispositionCounts,
    verifier: Option<VerifierCounts>,
}

/// Counts what a job answered. A job that only recorded how it would review has no answer yet.
fn count_answer(state: JobState, payload: &JobPayload) -> Option<AnswerCounts> {
    if state != JobState::Completed && payload.decision.is_none() {
        return None;
    }
    let mut severities = SeverityCounts::default();
    for finding in &payload.findings {
        *match finding.severity {
            FindingSeverity::Low => &mut severities.low,
            FindingSeverity::Medium => &mut severities.medium,
            FindingSeverity::High => &mut severities.high,
            FindingSeverity::Blocker => &mut severities.blocker,
        } += 1;
    }
    let mut dispositions = DispositionCounts::default();
    for resolution in &payload.resolutions {
        *match resolution.disposition {
            FindingDisposition::Fix => &mut dispositions.fix,
            FindingDisposition::Discuss => &mut dispositions.discuss,
            FindingDisposition::Withdrawn => &mut dispositions.withdrawn,
            FindingDisposition::Maintained => &mut dispositions.maintained,
            FindingDisposition::Resolved => &mut dispositions.resolved,
        } += 1;
    }
    let split = !payload.verification.is_empty()
        || payload
            .review_mode
            .as_ref()
            .is_some_and(|mode| mode.mode == ReviewStrategy::Split);
    let verifier = split.then(|| {
        let mut counts = VerifierCounts::default();
        for candidate in &payload.verification {
            *match candidate.decision {
                CandidateDecision::Kept => &mut counts.kept,
                CandidateDecision::Rejected => &mut counts.rejected,
                CandidateDecision::Duplicate => &mut counts.duplicate,
            } += 1;
        }
        counts
    });
    Some(AnswerCounts {
        severities,
        dispositions,
        verifier,
    })
}

fn summary_from_row(row: &Row<'_>) -> StoreResult<ReviewJobSummary> {
    let job_id: String = row.get(0)?;
    let state: JobState = row.get_enum(9)?;
    let payload =
        row.get::<_, Option<String>>(27)?
            .and_then(|json| match JobPayload::parse(&json) {
                Ok(payload) => Some(payload),
                Err(error) => {
                    tracing::warn!(%job_id, %error, "cannot count the findings of a stored job");
                    None
                }
            });
    let counts = payload.and_then(|payload| count_answer(state, &payload));
    Ok(ReviewJobSummary {
        job_id,
        loop_id: row.get(1)?,
        repo: row.get(2)?,
        pr: row.get_u64(3, "pr_number")?,
        head_sha: row.get(4)?,
        reviewer_id: row.get(5)?,
        kind: row.get(6)?,
        scope: row.get(7)?,
        round: row.get_u32(8, "round")?,
        state: state.as_str().to_owned(),
        verdict: row.get(10)?,
        origin_issue: row.get_opt_u64(11, "origin_issue")?,
        origin_attempt_id: row.get(12)?,
        origin_account: row.get_opt_enum(13)?,
        corr_issue: row.get_opt_u64(14, "corr_issue")?,
        corr_attempt_id: row.get(15)?,
        corr_source: row.get_opt_enum(16)?,
        harness: row.get_opt_enum(17)?,
        model: row.get(18)?,
        effort: row.get(19)?,
        order_ts_ms: row.get(20)?,
        admitted_at_ms: row.get(21)?,
        started_at_ms: row.get(22)?,
        completed_at_ms: row.get(23)?,
        duration_ms: row.get_opt_u64(24, "duration_ms")?,
        current_phase: row.get_opt_enum(25)?,
        phases_ms: row.get_opt_json(26)?,
        findings_by_severity: counts.as_ref().map(|counts| counts.severities),
        resolutions_by_disposition: counts.as_ref().map(|counts| counts.dispositions),
        verifier_decisions: counts.and_then(|counts| counts.verifier),
        discussion_exchanges: row.get_u64(28, "discussion_exchanges")?,
        error_code: row.get(29)?,
        capture_status: row.get_enum(30)?,
        transcript_bytes: row.get_opt_u64(31, "transcript_bytes")?,
        bytes_dropped: row.get_opt_u64(32, "bytes_dropped")?,
    })
}

impl ReviewerStore {
    /// Records what a live job does now. The first phase also starts the job.
    pub async fn enter_phase(
        &self,
        job_id: &str,
        phase: ReviewPhase,
        now_ms: i64,
    ) -> StoreResult<()> {
        let job_id = job_id.to_owned();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_jobs
                     SET current_phase = ?2, started_at_ms = COALESCE(started_at_ms, ?3)
                     WHERE job_id = ?1 AND state IN ('queued', 'running')",
                    (&job_id, phase.as_str(), now_ms),
                )?;
                Ok(())
            })
            .await
    }

    /// Records the final state of a job's transcript once.
    pub async fn finish_capture(
        &self,
        job_id: &str,
        status: CaptureStatus,
        transcript_bytes: Option<u64>,
        bytes_dropped: Option<u64>,
    ) -> StoreResult<()> {
        let job_id = job_id.to_owned();
        let transcript_bytes = opt_u64_to_sql(transcript_bytes, "transcript_bytes")?;
        let bytes_dropped = opt_u64_to_sql(bytes_dropped, "bytes_dropped")?;
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_jobs
                     SET capture_status = ?2, transcript_bytes = ?3, bytes_dropped = ?4
                     WHERE job_id = ?1 AND capture_status = 'active'",
                    (&job_id, status.as_str(), transcript_bytes, bytes_dropped),
                )?;
                Ok(())
            })
            .await
    }

    pub async fn capture_status(&self, job_id: &str) -> StoreResult<Option<CaptureStatus>> {
        let job_id = job_id.to_owned();
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT capture_status FROM review_jobs WHERE job_id = ?1",
                    (&job_id,),
                    |row| row.get_enum(0),
                )
            })
            .await
    }

    /// Lists jobs newest first, up to `cutoff_ms` and strictly after `after`.
    pub async fn list_jobs(
        &self,
        filter: JobFilter,
        cutoff_ms: i64,
        after: Option<JobPosition>,
        limit: usize,
    ) -> StoreResult<Vec<ReviewJobSummary>> {
        let pr = opt_u64_to_sql(filter.pr, "pr_number")?;
        let issue = opt_u64_to_sql(filter.issue, "origin_issue")?;
        let limit = u64_to_sql(limit as u64, "limit")?;
        let after = after.unwrap_or(JobPosition {
            order_ts_ms: i64::MAX,
            job_id: String::new(),
        });
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    &format!(
                        "{SUMMARY_SELECT}
                         WHERE (COALESCE(admitted_at_ms, created_at * 1000), job_id) < (?1, ?2)
                           AND COALESCE(admitted_at_ms, created_at * 1000) <= ?3
                           AND (?4 IS NULL OR COALESCE(admitted_at_ms, created_at * 1000) >= ?4)
                           AND (?5 IS NULL OR job_id = ?5)
                           AND (?6 IS NULL OR repo = ?6)
                           AND (?7 IS NULL OR pr_number = ?7)
                           AND (?8 IS NULL OR origin_issue = ?8 OR corr_issue = ?8)
                           AND (?9 IS NULL OR origin_attempt_id = ?9 OR corr_attempt_id = ?9)
                           AND (?10 IS NULL OR round = ?10)
                           AND (?11 IS NULL OR reviewer_id = ?11)
                           AND (?12 IS NULL OR kind = ?12)
                         ORDER BY COALESCE(admitted_at_ms, created_at * 1000) DESC, job_id DESC
                         LIMIT ?13"
                    ),
                    params![
                        after.order_ts_ms,
                        after.job_id,
                        cutoff_ms,
                        filter.since_ms,
                        filter.job_id,
                        filter.repo,
                        pr,
                        issue,
                        filter.attempt_id.map(|id| id.to_string()),
                        filter.round,
                        filter.reviewer_id,
                        filter.kind.map(JobKind::as_str),
                        limit,
                    ],
                    summary_from_row,
                )
            })
            .await
    }

    /// Forgets the phase times of jobs that completed by `before_ms`. The jobs themselves stay,
    /// because their loops need them.
    pub async fn prune_phases(&self, before_ms: i64) -> StoreResult<usize> {
        self.store
            .write_tx(move |tx| {
                Ok(tx.execute(
                    "UPDATE review_jobs SET phases_json = NULL
                     WHERE phases_json IS NOT NULL AND state NOT IN ('queued', 'running')
                       AND COALESCE(completed_at_ms, completed_at * 1000) <= ?1",
                    (before_ms,),
                )?)
            })
            .await
    }
}

impl TranscriptIndex for ReviewerStore {
    type Error = StoreError;

    async fn transcript_uses(&self, ids: Vec<Uuid>) -> StoreResult<HashMap<Uuid, TranscriptUse>> {
        self.store
            .read(move |conn| {
                let mut uses = HashMap::new();
                for id in ids {
                    let found = query_opt(
                        conn,
                        "SELECT state IN ('queued', 'running') OR capture_status = 'active',
                                capture_status = 'pruned',
                                COALESCE(completed_at_ms, completed_at * 1000, updated_at * 1000)
                         FROM review_jobs WHERE job_id = ?1",
                        (id.to_string(),),
                        |row| {
                            Ok(if row.get_bool(0, "in_use")? {
                                TranscriptUse::InUse
                            } else if row.get_bool(1, "pruned")? {
                                TranscriptUse::Pruned
                            } else {
                                TranscriptUse::Completed { at_ms: row.get(2)? }
                            })
                        },
                    )?;
                    uses.extend(found.map(|found| (id, found)));
                }
                Ok(uses)
            })
            .await
    }

    async fn mark_transcript_pruned(&self, id: Uuid) -> StoreResult<()> {
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_jobs SET capture_status = 'pruned'
                     WHERE job_id = ?1 AND capture_status <> 'active'",
                    (id.to_string(),),
                )?;
                Ok(())
            })
            .await
    }
}

/// The correlation columns of a new job. A verified lane outranks a hint.
pub(super) fn correlation(
    origin: Option<&super::JobOrigin>,
    hint: Option<super::FounderHint>,
) -> StoreResult<(Option<i64>, Option<String>, Option<&'static str>)> {
    let (issue, attempt_id, source) = match (origin, hint) {
        (Some(origin), _) => (
            Some(origin.issue),
            Some(origin.attempt_id),
            CorrelationSource::CapClaims,
        ),
        (None, Some(hint)) => (hint.issue, hint.attempt_id, CorrelationSource::FounderHint),
        (None, None) => return Ok((None, None, None)),
    };
    Ok((
        opt_u64_to_sql(issue, "corr_issue")?,
        attempt_id.map(|id| id.to_string()),
        Some(source.as_str()),
    ))
}
