use std::collections::HashMap;

use foreman_store::StoreResult;
use foreman_store::sql::{RowExt, query_opt, query_vec};
use rusqlite::{Connection, Row};
use serde_json::Value;

use super::admission::{ReviewTrackKey, TrackInDb};
use super::discussions::{TURN_COLUMNS, decode_turn};
use super::{
    JobPayload, JobState, LoopHistory, LoopRound, ReviewRoundRecord, ReviewScope, ReviewVerdict,
    ReviewerStore, SpentReviews,
};

pub(crate) struct ReviewedJob {
    pub(super) loop_id: String,
    pub(super) scope: ReviewScope,
    completed: bool,
    posted: bool,
    changed_lines: Option<u64>,
    pub(super) record: Option<ReviewRoundRecord>,
}

impl ReviewedJob {
    fn counts(&self) -> bool {
        self.published()
            || self
                .record
                .as_ref()
                .is_some_and(ReviewRoundRecord::has_blocking_finding)
    }

    fn published(&self) -> bool {
        self.completed || self.posted
    }

    pub(super) fn approves(&self) -> bool {
        self.completed
            && self
                .record
                .as_ref()
                .is_some_and(ReviewRoundRecord::approves)
    }
}

pub(super) fn spent_reviews(jobs: &[ReviewedJob]) -> SpentReviews {
    jobs.iter().fold(SpentReviews::default(), |spent, job| {
        let next = spent.with(job.scope, job.approves());
        SpentReviews {
            rounds: if job.published() {
                next.rounds
            } else {
                spent.rounds
            },
            ..next
        }
    })
}

fn decode_round(row: &Row<'_>) -> StoreResult<ReviewRoundRecord> {
    Ok(ReviewRoundRecord {
        loop_id: row.get(0)?,
        round: row.get_u32(1, "round")?,
        job_id: row.get(2)?,
        head_sha: row.get(3)?,
        base_sha: row.get(4)?,
        base_ref_name: row.get(5)?,
        merge_base_sha: row.get(6)?,
        verdict: row.get_enum(7)?,
        findings: row.get_json(8)?,
        review_url: row.get(9)?,
        session_id: row.get(10)?,
        created_at: row.get(11)?,
    })
}

pub(super) fn round_record(
    conn: &Connection,
    loop_id: &str,
    round: u32,
) -> StoreResult<Option<ReviewRoundRecord>> {
    query_opt(
        conn,
        "SELECT loop_id, round, job_id, head_sha, base_sha, base_ref_name,
                merge_base_sha, verdict, findings_json, review_url, session_id, created_at
         FROM review_rounds WHERE loop_id = ?1 AND round = ?2",
        (loop_id, i64::from(round)),
        decode_round,
    )
}

const REVIEWED_JOBS: &str =
    "SELECT r.loop_id, r.round, r.job_id, r.head_sha, r.base_sha, r.base_ref_name,
            r.merge_base_sha, r.verdict, r.findings_json, r.review_url, r.session_id, r.created_at,
            j.loop_id, j.head_sha, j.scope, j.state = 'completed',
            j.review_url IS NOT NULL OR r.review_url IS NOT NULL, r.job_id IS NOT NULL,
            j.kind = 'discuss', j.round, j.job_id, j.base_sha, j.base_ref_name,
            j.merge_base_sha, j.review_url, j.updated_at, j.payload_json
     FROM review_jobs j LEFT JOIN review_rounds r ON r.job_id = j.job_id
     WHERE j.repo = ?1 AND j.pr_number = ?2 AND j.reviewer_id = ?3
       AND (j.review_url IS NOT NULL OR r.job_id IS NOT NULL)";

/// Admission shares these rows, so a payload that cannot be read only leaves the size unknown. Only a
/// legacy payload, without the field, takes the size that selected its mode.
fn decode_changed_lines(row: &Row<'_>) -> Option<u64> {
    let payload: Value = serde_json::from_str(&row.get::<_, String>(26).ok()?).ok()?;
    payload
        .get("changed_lines")
        .or_else(|| payload.get("review_mode")?.get("lines"))?
        .as_u64()
}

fn decode_reviewed_job(row: &Row<'_>) -> StoreResult<ReviewedJob> {
    let loop_id: String = row.get(12)?;
    let record = if row.get::<_, bool>(18)? {
        Some(ReviewRoundRecord {
            loop_id: loop_id.clone(),
            round: row.get_u32(19, "round")?,
            job_id: row.get(20)?,
            head_sha: row.get(13)?,
            base_sha: row.get(21)?,
            base_ref_name: row.get(22)?,
            merge_base_sha: row.get(23)?,
            verdict: ReviewVerdict::Approve,
            findings: Vec::new(),
            review_url: row.get(24)?,
            session_id: None,
            created_at: row.get(25)?,
        })
    } else {
        row.get::<_, bool>(17)?
            .then(|| decode_round(row))
            .transpose()?
    };
    Ok(ReviewedJob {
        loop_id,
        scope: row.get_enum(14)?,
        completed: row.get(15)?,
        posted: row.get(16)?,
        changed_lines: decode_changed_lines(row),
        record,
    })
}

pub(super) fn reviewed_loop(
    conn: &Connection,
    track: &TrackInDb,
    loop_id: &str,
) -> StoreResult<Vec<ReviewedJob>> {
    let (repo, pr, reviewer) = track.params();
    let mut jobs = query_vec(
        conn,
        &format!("{REVIEWED_JOBS} AND j.loop_id = ?4 ORDER BY j.rowid"),
        (repo, pr, reviewer, loop_id),
        decode_reviewed_job,
    )?;
    jobs.retain(ReviewedJob::counts);
    Ok(jobs)
}

pub(super) fn latest_reviewed_job(
    conn: &Connection,
    track: &TrackInDb,
    head: Option<&str>,
) -> StoreResult<Option<ReviewedJob>> {
    let select_head = if head.is_some() {
        " AND j.head_sha = ?4"
    } else {
        ""
    };
    let mut stmt = conn.prepare_cached(&format!(
        "{REVIEWED_JOBS}{select_head} ORDER BY j.rowid DESC"
    ))?;
    let (repo, pr, reviewer) = track.params();
    let mut rows = match head {
        Some(head) => stmt.query((repo, pr, reviewer, head))?,
        None => stmt.query((repo, pr, reviewer))?,
    };
    while let Some(row) = rows.next()? {
        let job = decode_reviewed_job(row)?;
        if job.counts() {
            return Ok(Some(job));
        }
    }
    Ok(None)
}

impl ReviewerStore {
    /// Returns counted rounds in admission order, even when the clock moves backwards.
    pub async fn loop_history(
        &self,
        track: ReviewTrackKey<'_>,
        loop_id: &str,
    ) -> StoreResult<LoopHistory> {
        let track = track.db()?;
        let lid = loop_id.to_owned();
        self.store
            .read(move |conn| {
                let jobs = reviewed_loop(conn, &track, &lid)?;
                let spent = spent_reviews(&jobs);
                let latest_is_lost = jobs.last().is_some_and(|job| job.record.is_none());
                let mut rounds: Vec<_> = jobs
                    .into_iter()
                    .filter_map(|job| {
                        Some(LoopRound {
                            record: job.record?,
                            scope: job.scope,
                            completed: job.completed,
                            posted: job.posted,
                            changed_lines: job.changed_lines,
                            turns: Vec::new(),
                        })
                    })
                    .collect();
                let mut indices = HashMap::new();
                for (idx, round) in rounds.iter().enumerate() {
                    indices.entry(round.record.round).or_insert(idx);
                }
                for turn in query_vec(
                    conn,
                    &format!(
                        "SELECT {TURN_COLUMNS} FROM review_discussions WHERE loop_id = ?1
                              ORDER BY round, finding_id, exchange_index"
                    ),
                    (&lid,),
                    decode_turn,
                )? {
                    if let Some(idx) = indices.get(&turn.round) {
                        rounds[*idx].turns.push(turn);
                    }
                }
                let stale_review = last_stale_mode(conn, &track)?;
                Ok(LoopHistory {
                    rounds,
                    latest_is_lost,
                    spent,
                    stale_review,
                })
            })
            .await
    }

    pub async fn latest_round_for_head(
        &self,
        track: ReviewTrackKey<'_>,
        head_sha: &str,
    ) -> StoreResult<Option<ReviewRoundRecord>> {
        let track = track.db()?;
        let head = head_sha.to_ascii_lowercase();
        self.store
            .read(move |conn| {
                Ok(latest_reviewed_job(conn, &track, Some(&head))?
                    .filter(|job| job.completed)
                    .and_then(|job| job.record))
            })
            .await
    }
}

fn last_stale_mode(
    conn: &Connection,
    track: &TrackInDb,
) -> StoreResult<Option<(ReviewScope, crate::split::ModeSelection)>> {
    query_opt(
        conn,
        "SELECT state, scope, payload_json FROM review_jobs
         WHERE repo = ?1 AND pr_number = ?2 AND reviewer_id = ?3 AND kind = 'review'
           AND state NOT IN ('queued', 'running')
         ORDER BY rowid DESC LIMIT 1",
        track.params(),
        |row| {
            if row.get_enum::<JobState>(0)? == JobState::Stale
                && let Ok(payload) = row.get::<_, String>(2)
            {
                let scope = row.get_enum(1)?;
                return Ok(JobPayload::parse(&payload)
                    .ok()
                    .and_then(|payload| payload.review_mode)
                    .map(|mode| (scope, mode)));
            }
            Ok(None)
        },
    )
    .map(Option::flatten)
}
