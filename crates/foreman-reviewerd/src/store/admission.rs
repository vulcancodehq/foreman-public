use foreman_protocol::observability::CaptureStatus;
use foreman_protocol::{ERR_INVALID_PARAMS, HarnessKind};
use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt};
use foreman_store::{StoreError, StoreResult, u64_to_sql};
use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use super::history::{latest_reviewed_job, reviewed_loop, round_record, spent_reviews};
use super::{
    AdmissionFacts, DiscussionActor, DiscussionTurnRecord, JobKind, JobOrigin, ReviewFinding,
    ReviewRoundRecord, ReviewScope, ReviewerStore, is_closed_by,
};

pub const PRIMARY_REVIEWER: &str = "primary";

#[derive(Clone, Copy)]
pub struct ReviewTrackKey<'a> {
    pub repo: &'a str,
    pub pr_number: u64,
    pub reviewer_id: &'a str,
}

impl<'a> ReviewTrackKey<'a> {
    pub const fn primary(repo: &'a str, pr_number: u64) -> Self {
        Self {
            repo,
            pr_number,
            reviewer_id: PRIMARY_REVIEWER,
        }
    }

    pub(super) fn db(self) -> StoreResult<TrackInDb> {
        Ok(TrackInDb {
            repo: self.repo.to_ascii_lowercase(),
            pr_number: u64_to_sql(self.pr_number, "pr_number")?,
            reviewer_id: self.reviewer_id.to_owned(),
        })
    }
}

pub(super) struct TrackInDb {
    repo: String,
    pr_number: i64,
    reviewer_id: String,
}

impl TrackInDb {
    pub(super) fn params(&self) -> (&str, i64, &str) {
        (&self.repo, self.pr_number, &self.reviewer_id)
    }

    pub(super) fn active_job(&self, conn: &Connection) -> StoreResult<Option<String>> {
        query_opt(
            conn,
            "SELECT job_id FROM review_jobs
             WHERE repo = ?1 AND pr_number = ?2 AND reviewer_id = ?3
               AND state IN ('queued', 'running')",
            self.params(),
            |row| Ok(row.get(0)?),
        )
    }

    /// Refuses another job once the jobs of every loop spent what the pull request may start, or what
    /// this reviewer may start on it. A job refused because its comparison does not require the reviewer
    /// spends nothing.
    fn allowance_refusal<T>(
        &self,
        conn: &Connection,
        (per_pr, per_track): (Option<u32>, Option<u32>),
    ) -> StoreResult<Option<AdmitOutcome<T>>> {
        if per_pr.is_none() && per_track.is_none() {
            return Ok(None);
        }
        let (all, own) = query_opt(
            conn,
            "SELECT COUNT(*), COALESCE(SUM(reviewer_id = ?3), 0) FROM review_jobs
             WHERE repo = ?1 AND pr_number = ?2 AND error_code IS NOT ?4",
            (
                &self.repo,
                self.pr_number,
                &self.reviewer_id,
                ERR_INVALID_PARAMS,
            ),
            |row| Ok((row.get_u32(0, "spent")?, row.get_u32(1, "spent")?)),
        )?
        .unwrap_or_default();
        let spent = |spent, allowance: &u32| spent >= *allowance;
        Ok(per_pr
            .filter(|allowance| spent(all, allowance))
            .map(|allowance| AdmitOutcome::PrAllowanceSpent { allowance })
            .or(per_track
                .filter(|allowance| spent(own, allowance))
                .map(|allowance| AdmitOutcome::TrackAllowanceSpent { allowance })))
    }

    pub(super) fn loop_refusal<T>(
        &self,
        conn: &Connection,
        loop_id: &str,
    ) -> StoreResult<Option<AdmitOutcome<T>>> {
        let owner = query_opt(
            conn,
            "SELECT repo, pr_number, reviewer_id FROM review_loops WHERE loop_id = ?1",
            (loop_id,),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        Ok(match owner {
            None => Some(AdmitOutcome::LoopNotFound),
            Some((repo, pr, reviewer))
                if !repo.eq_ignore_ascii_case(&self.repo)
                    || pr != self.pr_number
                    || reviewer != self.reviewer_id =>
            {
                Some(AdmitOutcome::LoopWrongPr)
            }
            Some(_) => None,
        })
    }

    fn next_loop(
        &self,
        conn: &Connection,
        scope: ReviewScope,
        latest: Option<String>,
        (base_ref, now): (&str, i64),
    ) -> StoreResult<String> {
        if scope != ReviewScope::NewLoop {
            if let Some(loop_id) = latest {
                return Ok(loop_id);
            }
            if let Some(loop_id) = query_opt(
                conn,
                "SELECT loop_id FROM review_jobs
                 WHERE repo = ?1 AND pr_number = ?2 AND reviewer_id = ?3 AND kind = 'review'
                 ORDER BY rowid DESC LIMIT 1",
                self.params(),
                |row| Ok(row.get(0)?),
            )? {
                return Ok(loop_id);
            }
        }
        let loop_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO review_loops (loop_id, repo, pr_number, reviewer_id, base_ref_name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            (&loop_id, &self.repo, self.pr_number, &self.reviewer_id, base_ref, now),
        )?;
        Ok(loop_id)
    }

    fn insert_job(&self, conn: &Connection, job: QueuedJob<'_>) -> StoreResult<String> {
        let job_id = Uuid::new_v4().to_string();
        let origin = job.origin;
        let origin_issue = opt_u64_to_sql(origin.map(|origin| origin.issue), "origin_issue")?;
        let facts = job.facts;
        let (corr_issue, corr_attempt_id, corr_source) =
            super::telemetry::correlation(origin, facts.hint)?;
        conn.execute(
            "INSERT INTO review_jobs (
                 job_id, loop_id, repo, pr_number, reviewer_id, kind, scope, round, state,
                 head_sha, base_sha, base_ref_name, merge_base_sha, created_at, updated_at,
                 origin_issue, origin_attempt_id, origin_account,
                 corr_issue, corr_attempt_id, corr_source, harness, model, effort,
                 admitted_at_ms, capture_status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', ?9, ?10, ?11, ?12, ?13, ?13,
                 ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
            params![
                &job_id,
                job.loop_id,
                &self.repo,
                self.pr_number,
                &self.reviewer_id,
                job.kind.as_str(),
                job.scope.as_str(),
                i64::from(job.round),
                job.head,
                job.base,
                job.base_ref,
                job.merge_base,
                job.now,
                origin_issue,
                origin.map(|origin| origin.attempt_id.to_string()),
                origin.map(|origin| origin.account.as_str()),
                corr_issue,
                corr_attempt_id,
                corr_source,
                facts.harness.map(HarnessKind::as_str),
                facts.model,
                facts.effort,
                facts
                    .admitted_at_ms
                    .unwrap_or_else(|| job.now.saturating_mul(1000)),
                CaptureStatus::Active.as_str(),
            ],
        )?;
        conn.execute(
            "UPDATE review_loops SET updated_at = ?1 WHERE loop_id = ?2",
            (job.now, job.loop_id),
        )?;
        Ok(job_id)
    }
}

struct QueuedJob<'a> {
    loop_id: &'a str,
    kind: JobKind,
    scope: ReviewScope,
    round: u32,
    head: &'a str,
    base: &'a str,
    base_ref: &'a str,
    merge_base: &'a str,
    now: i64,
    origin: Option<&'a JobOrigin>,
    facts: &'a AdmissionFacts,
}

pub(super) fn origin_from_row(row: &Row<'_>, first: usize) -> StoreResult<Option<JobOrigin>> {
    let Some(issue) = row.get_opt_u64(first, "origin_issue")? else {
        return Ok(None);
    };
    let attempt_id: String = row.get(first + 1)?;
    Ok(Some(JobOrigin {
        issue,
        attempt_id: Uuid::parse_str(&attempt_id).map_err(|error| StoreError::InvalidValue {
            field: "origin_attempt_id",
            detail: error.to_string(),
        })?,
        account: row.get_enum(first + 2)?,
    }))
}

pub struct ReviewAdmission<'a> {
    pub track: ReviewTrackKey<'a>,
    pub scope: ReviewScope,
    pub loop_id: Option<&'a str>,
    pub head_sha: &'a str,
    pub base_sha: &'a str,
    pub base_ref_name: &'a str,
    pub max_rounds: u32,
    pub now: i64,
    pub origin: Option<&'a JobOrigin>,
    pub facts: AdmissionFacts,
}

#[derive(Clone, Copy)]
pub struct FindingTarget<'a> {
    pub track: ReviewTrackKey<'a>,
    pub loop_id: &'a str,
    pub round: u32,
    pub finding_id: &'a str,
}

impl<'a> FindingTarget<'a> {
    pub const fn primary(
        repo: &'a str,
        pr: u64,
        loop_id: &'a str,
        round: u32,
        finding_id: &'a str,
    ) -> Self {
        Self {
            track: ReviewTrackKey::primary(repo, pr),
            loop_id,
            round,
            finding_id,
        }
    }
}

impl ReviewerStore {
    pub async fn admit_review_job(
        &self,
        input: ReviewAdmission<'_>,
    ) -> StoreResult<AdmitOutcome<AdmittedReviewJob>> {
        let track = input.track.db()?;
        let head = input.head_sha.to_ascii_lowercase();
        let base = input.base_sha.to_ascii_lowercase();
        let base_ref = input.base_ref_name.to_owned();
        let explicit = input.loop_id.map(ToOwned::to_owned);
        let origin = input.origin.cloned();
        let ReviewAdmission {
            scope,
            max_rounds,
            now,
            facts,
            ..
        } = input;
        let allowances = (self.pr_job_allowance, self.pr_track_job_allowance);
        self.store
            .write_tx(move |tx| {
                if let Some(existing_job_id) = track.active_job(tx)? {
                    return Ok(AdmitOutcome::ActiveJobExists { existing_job_id });
                }
                if let Some(refusal) = track.allowance_refusal(tx, allowances)? {
                    return Ok(refusal);
                }
                let latest = latest_reviewed_job(tx, &track, None)?;
                let loop_id = if let Some(lid) = explicit {
                    if let Some(refusal) = track.loop_refusal(tx, &lid)? {
                        return Ok(refusal);
                    }
                    if latest.is_some_and(|job| job.loop_id != lid) {
                        return Ok(AdmitOutcome::LoopSuperseded);
                    }
                    lid
                } else {
                    track.next_loop(tx, scope, latest.map(|job| job.loop_id), (&base_ref, now))?
                };

                let reviewed = reviewed_loop(tx, &track, &loop_id)?;
                if let Some(refusal) = round_limit(&reviewed, scope, max_rounds) {
                    return Ok(refusal);
                }
                let prior = query_opt(
                    tx,
                    "SELECT COALESCE(MAX(round), 0) FROM review_jobs
                     WHERE loop_id = ?1 AND kind = 'review'",
                    (&loop_id,),
                    |row| row.get_u32(0, "round"),
                )?
                .unwrap_or(0);
                let round = prior.saturating_add(1);

                let job_id = track.insert_job(
                    tx,
                    QueuedJob {
                        loop_id: &loop_id,
                        kind: JobKind::Review,
                        scope,
                        round,
                        head: &head,
                        base: &base,
                        base_ref: &base_ref,
                        merge_base: "",
                        now,
                        origin: origin.as_ref(),
                        facts: &facts,
                    },
                )?;
                Ok(AdmitOutcome::Admitted(AdmittedReviewJob {
                    job_id,
                    loop_id,
                    round,
                    origin,
                }))
            })
            .await
    }

    pub async fn admit_discuss_job(
        &self,
        target: FindingTarget<'_>,
        origin: Option<&JobOrigin>,
        max_exchanges: u32,
        (now, facts): (i64, AdmissionFacts),
    ) -> StoreResult<AdmitOutcome<AdmittedDiscussJob>> {
        let track = target.track.db()?;
        let origin = origin.cloned();
        let lid = target.loop_id.to_owned();
        let fid = target.finding_id.to_owned();
        let round = target.round;
        let allowances = (self.pr_job_allowance, self.pr_track_job_allowance);
        self.store
            .write_tx(move |tx| {
                if let Some(refusal) = track.loop_refusal(tx, &lid)? {
                    return Ok(refusal);
                }
                if let Some(existing_job_id) = track.active_job(tx)? {
                    return Ok(AdmitOutcome::ActiveJobExists { existing_job_id });
                }
                if let Some(refusal) = track.allowance_refusal(tx, allowances)? {
                    return Ok(refusal);
                }
                let Some(round_record) = round_record(tx, &lid, round)? else {
                    return Ok(AdmitOutcome::RoundNotFound);
                };
                let Some(finding) = round_record.findings.iter().find(|f| f.id == fid).cloned()
                else {
                    return Ok(AdmitOutcome::FindingNotFound);
                };

                let latest = latest_reviewed_job(tx, &track, None)?;
                if latest.as_ref().is_some_and(|job| job.loop_id != lid) {
                    return Ok(AdmitOutcome::LoopSuperseded);
                }
                let in_latest = latest.is_some_and(|job| {
                    !job.approves() && job.record.is_some_and(|r| r.round == round)
                });
                let existing_turns = super::discussions::finding_turns(tx, &lid, round, &fid)?;
                if !in_latest
                    || !finding.severity.requests_changes()
                    || is_closed_by(&existing_turns)
                {
                    return Ok(AdmitOutcome::FindingNotOpen);
                }
                let reviewer_turns = existing_turns
                    .iter()
                    .filter(|t| t.actor == DiscussionActor::Reviewer)
                    .count();
                if reviewer_turns >= max_exchanges as usize {
                    return Ok(AdmitOutcome::MaxExchangesReached { max_exchanges });
                }

                let job_id = track.insert_job(
                    tx,
                    QueuedJob {
                        loop_id: &lid,
                        kind: JobKind::Discuss,
                        scope: ReviewScope::Discuss,
                        round,
                        head: &round_record.head_sha,
                        base: &round_record.base_sha,
                        base_ref: &round_record.base_ref_name,
                        merge_base: &round_record.merge_base_sha,
                        now,
                        origin: origin.as_ref(),
                        facts: &facts,
                    },
                )?;
                Ok(AdmitOutcome::Admitted(AdmittedDiscussJob {
                    job_id,
                    round_record,
                    finding,
                    existing_turns,
                }))
            })
            .await
    }
}

impl ReviewerStore {
    /// Whether a lane of `issue` was admitted to a job on this pull request, which means that it
    /// proved then that the pull request belongs to its issue.
    pub(crate) async fn has_job_from_issue(
        &self,
        (repo, pr_number): (&str, u64),
        issue: u64,
    ) -> StoreResult<bool> {
        let repo = repo.to_ascii_lowercase();
        let pr_number = u64_to_sql(pr_number, "pr_number")?;
        let issue = u64_to_sql(issue, "origin_issue")?;
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT 1 FROM review_jobs
                     WHERE repo = ?1 AND pr_number = ?2 AND origin_issue = ?3 LIMIT 1",
                    (&repo, pr_number, issue),
                    |_| Ok(()),
                )
                .map(|found| found.is_some())
            })
            .await
    }
}

fn round_limit(
    jobs: &[super::ReviewedJob],
    scope: ReviewScope,
    max_rounds: u32,
) -> Option<AdmitOutcome<AdmittedReviewJob>> {
    let spent = spent_reviews(jobs).of_scope(scope);
    if let Some(limit) = scope.after_approval_limit() {
        if !jobs.last().is_some_and(super::ReviewedJob::approves) {
            return Some(AdmitOutcome::ApprovalRequired);
        }
        return (spent >= limit).then_some(AdmitOutcome::ScopeLimitReached { scope, limit });
    }
    (spent >= max_rounds).then_some(AdmitOutcome::MaxRoundsReached { max_rounds })
}

/// Discriminated result of atomic SQLite job admission (`admit_review_job` / `admit_discuss_job`).
#[derive(Debug, Clone)]
pub enum AdmitOutcome<T> {
    Admitted(T),
    ActiveJobExists { existing_job_id: String },
    LoopNotFound,
    LoopWrongPr,
    LoopSuperseded,
    RoundNotFound,
    FindingNotFound,
    FindingNotOpen,
    MaxRoundsReached { max_rounds: u32 },
    ApprovalRequired,
    ScopeLimitReached { scope: ReviewScope, limit: u32 },
    MaxExchangesReached { max_exchanges: u32 },
    PrAllowanceSpent { allowance: u32 },
    TrackAllowanceSpent { allowance: u32 },
}

#[derive(Debug, Clone)]
pub struct AdmittedReviewJob {
    pub job_id: String,
    pub loop_id: String,
    pub round: u32,
    pub origin: Option<JobOrigin>,
}

#[derive(Debug, Clone)]
pub struct AdmittedDiscussJob {
    pub job_id: String,
    pub round_record: ReviewRoundRecord,
    pub finding: ReviewFinding,
    pub existing_turns: Vec<DiscussionTurnRecord>,
}
