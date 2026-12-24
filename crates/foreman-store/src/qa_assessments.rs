//! History of Visual QA assessments (`qa_assessments` and `qa_assessment_screens` tables).
//!
//! Every `qa.assess` call has its own rows, so a retry never overwrites how an earlier call failed.

use std::collections::HashMap;

use foreman_protocol::HarnessKind;
use foreman_protocol::observability::{
    AssessmentDetailResult, AssessmentScreen, AssessmentStatus, AssessmentSummary,
    AssessmentTargetKind, CaptureStatus, CorrelationSource, QaPhases, ScreenPhase, ScreenStatus,
};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, u64_to_sql};
use crate::qa::QaRunVerdict;
use crate::sql::{RowExt as _, opt_u64_to_sql, query_opt, query_vec};
use crate::store::Store;

const SUMMARY_SELECT: &str = "\
SELECT assessment_id, request_task_id, repo, pr, head_sha, base_sha, target_kind, corr_issue,
       corr_attempt_id, status, screens_total, screens_passed, screens_failed, vision_invoked,
       harness, model, effort, started_at_ms, ended_at_ms, duration_ms, phases_json,
       capture_status, transcript_bytes, bytes_dropped, error_code
FROM qa_assessments a";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewQaAssessment {
    pub assessment_id: String,
    pub request_task_id: String,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub target_kind: AssessmentTargetKind,
    pub corr_issue: Option<u64>,
    pub corr_attempt_id: Option<String>,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at_ms: i64,
    /// Their positions are their `screen_index`.
    pub screens: Vec<NewQaAssessmentScreen>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewQaAssessmentScreen {
    pub scenario_id: String,
    pub review_id: String,
    pub run_name: String,
    pub viewport_key: String,
}

/// What a worker found out about its screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenResult {
    Assessed(QaRunVerdict),
    Failed {
        phase: Option<ScreenPhase>,
        error_code: &'static str,
    },
}

/// Where the work on a screen stood when it was cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnfinishedScreen {
    pub index: u32,
    pub phase: Option<ScreenPhase>,
    pub vision_invoked: bool,
}

/// How an assessment ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssessmentOutcome {
    /// It ran to its end. The screens decide between `completed`, `partial`, `failed` and `skipped`.
    Finished,
    AlreadyAssessed,
    Failed {
        error_code: String,
        /// The results were assessed but could not be published.
        publishing: bool,
    },
    Cancelled {
        error_code: String,
        publishing: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaAssessmentEnd {
    pub outcome: AssessmentOutcome,
    pub ended_at_ms: i64,
    pub duration_ms: Option<u64>,
    pub phases: QaPhases,
    pub capture_status: CaptureStatus,
    pub transcript_bytes: Option<u64>,
    pub bytes_dropped: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QaAssessmentFilter {
    pub assessment_id: Option<String>,
    pub repo: Option<String>,
    pub pr: Option<u64>,
    pub issue: Option<u64>,
    pub attempt_id: Option<String>,
    pub scenario_id: Option<String>,
    pub target_kind: Option<AssessmentTargetKind>,
    pub since_ms: Option<i64>,
}

/// Position of an assessment in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaAssessmentPosition {
    pub started_at_ms: i64,
    pub assessment_id: String,
}

/// Whether the transcript of an assessment may be removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaTranscriptUse {
    InUse,
    /// An interrupted assessment counts from its start, because nobody saw it end.
    Completed {
        at_ms: i64,
    },
    Pruned,
}

fn summary_from_row(row: &Row<'_>) -> StoreResult<AssessmentSummary> {
    let corr_issue = row.get_opt_u64(7, "qa_assessments.corr_issue")?;
    let corr_attempt_id: Option<String> = row.get(8)?;
    let correlated = corr_issue.is_some() || corr_attempt_id.is_some();
    Ok(AssessmentSummary {
        assessment_id: row.get(0)?,
        request_task_id: row.get(1)?,
        repo: row.get(2)?,
        pr: row.get_opt_u64(3, "qa_assessments.pr")?,
        head_sha: row.get(4)?,
        base_sha: row.get(5)?,
        target_kind: row.get_enum(6)?,
        corr_issue,
        corr_attempt_id,
        corr_source: correlated.then_some(CorrelationSource::FounderHint),
        status: row.get_enum(9)?,
        screens_total: row.get_u64(10, "qa_assessments.screens_total")?,
        screens_passed: row.get_u64(11, "qa_assessments.screens_passed")?,
        screens_failed: row.get_u64(12, "qa_assessments.screens_failed")?,
        vision_invoked: row.get_u64(13, "qa_assessments.vision_invoked")?,
        harness: row.get_opt_enum(14)?,
        model: row.get(15)?,
        effort: row.get(16)?,
        started_at_ms: row.get(17)?,
        ended_at_ms: row.get(18)?,
        duration_ms: row.get_opt_u64(19, "qa_assessments.duration_ms")?,
        phases_ms: row.get_opt_json(20)?,
        capture_status: row.get_enum(21)?,
        transcript_bytes: row.get_opt_u64(22, "qa_assessments.transcript_bytes")?,
        bytes_dropped: row.get_opt_u64(23, "qa_assessments.bytes_dropped")?,
        error_code: row.get(24)?,
    })
}

fn screen_from_row(row: &Row<'_>) -> StoreResult<AssessmentScreen> {
    Ok(AssessmentScreen {
        screen_index: row.get_u32(0, "qa_assessment_screens.screen_index")?,
        scenario_id: row.get(1)?,
        review_id: row.get(2)?,
        run_name: row.get(3)?,
        viewport_key: row.get(4)?,
        status: row.get_enum(5)?,
        failing_phase: row.get_opt_enum(6)?,
        verdict: row.get(7)?,
        vision_invoked: row.get_bool(8, "qa_assessment_screens.vision_invoked")?,
        linked_run_id: row.get(9)?,
        error_code: row.get(10)?,
    })
}

fn insert_on(tx: &Transaction<'_>, new: &NewQaAssessment) -> StoreResult<()> {
    let id = &new.assessment_id;
    tx.execute(
        "INSERT INTO qa_assessments (
             assessment_id, request_task_id, repo, pr, head_sha, base_sha, target_kind, corr_issue,
             corr_attempt_id, status, screens_total, harness, model, effort, started_at_ms,
             capture_status
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            id,
            new.request_task_id,
            new.repo,
            u64_to_sql(new.pr, "qa_assessments.pr")?,
            new.head_sha,
            new.base_sha,
            new.target_kind.as_str(),
            opt_u64_to_sql(new.corr_issue, "qa_assessments.corr_issue")?,
            new.corr_attempt_id,
            AssessmentStatus::Running.as_str(),
            u64_to_sql(new.screens.len() as u64, "qa_assessments.screens_total")?,
            new.harness.map(HarnessKind::as_str),
            new.model,
            new.effort,
            new.started_at_ms,
            CaptureStatus::Active.as_str(),
        ],
    )?;
    for (index, screen) in new.screens.iter().enumerate() {
        tx.execute(
            "INSERT INTO qa_assessment_screens (
                 assessment_id, screen_index, scenario_id, review_id, run_name, viewport_key, status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                u64_to_sql(index as u64, "qa_assessment_screens.screen_index")?,
                screen.scenario_id,
                screen.review_id,
                screen.run_name,
                screen.viewport_key,
                ScreenStatus::Pending.as_str(),
            ],
        )?;
    }
    Ok(())
}

fn refresh_counts_on(tx: &Transaction<'_>, id: &str) -> StoreResult<()> {
    tx.execute(
        "UPDATE qa_assessments
         SET (screens_passed, screens_failed, vision_invoked) = (
             SELECT COALESCE(SUM(verdict = 'passed'), 0),
                    COALESCE(SUM(COALESCE(verdict, status) = 'failed'), 0),
                    COALESCE(SUM(vision_invoked), 0)
             FROM qa_assessment_screens WHERE assessment_id = ?1)
         WHERE assessment_id = ?1",
        [id],
    )?;
    Ok(())
}

const fn assessed_status(verdict: QaRunVerdict) -> ScreenStatus {
    match verdict {
        QaRunVerdict::Blocked => ScreenStatus::Blocked,
        QaRunVerdict::Inconclusive => ScreenStatus::Inconclusive,
        _ => ScreenStatus::Completed,
    }
}

/// Ends the screens that no worker finished. `running` ones get the first status, `pending` ones
/// the second.
fn end_screens_on(
    tx: &Transaction<'_>,
    id: &str,
    (running, pending): (ScreenStatus, ScreenStatus),
) -> StoreResult<()> {
    tx.execute(
        "UPDATE qa_assessment_screens
         SET status = CASE status WHEN 'running' THEN ?2 ELSE ?3 END
         WHERE assessment_id = ?1 AND status IN ('running', 'pending')",
        params![id, running.as_str(), pending.as_str()],
    )?;
    Ok(())
}

fn cut_off_on(tx: &Transaction<'_>, id: &str, screens: &[UnfinishedScreen]) -> StoreResult<()> {
    for screen in screens {
        tx.execute(
            "UPDATE qa_assessment_screens
             SET status = ?3, failing_phase = ?4, vision_invoked = ?5
             WHERE assessment_id = ?1 AND screen_index = ?2 AND status IN ('pending', 'running')",
            params![
                id,
                screen.index,
                ScreenStatus::Cancelled.as_str(),
                screen.phase.map(ScreenPhase::as_str),
                screen.vision_invoked
            ],
        )?;
    }
    refresh_counts_on(tx, id)
}

fn finish_on(tx: &Transaction<'_>, id: &str, end: &QaAssessmentEnd) -> StoreResult<()> {
    let cut_off = (ScreenStatus::Cancelled, ScreenStatus::Skipped);
    let (unfinished, fixed, error_code, publishing) = match &end.outcome {
        AssessmentOutcome::Finished => (cut_off, None, None, false),
        AssessmentOutcome::AlreadyAssessed => {
            let status = ScreenStatus::AlreadyAssessed;
            let fixed = Some(AssessmentStatus::AlreadyAssessed);
            ((status, status), fixed, None, false)
        }
        AssessmentOutcome::Failed {
            error_code,
            publishing,
        } => {
            let fixed = publishing.then_some(AssessmentStatus::Failed);
            (cut_off, fixed, Some(error_code), *publishing)
        }
        AssessmentOutcome::Cancelled {
            error_code,
            publishing,
        } => {
            let fixed = Some(AssessmentStatus::Cancelled);
            (cut_off, fixed, Some(error_code), *publishing)
        }
    };
    end_screens_on(tx, id, unfinished)?;
    if publishing {
        tx.execute(
            "UPDATE qa_assessment_screens SET failing_phase = ?2
             WHERE assessment_id = ?1 AND verdict IS NOT NULL AND failing_phase IS NULL",
            params![id, ScreenPhase::Publish.as_str()],
        )?;
    }
    refresh_counts_on(tx, id)?;
    let (total, assessed): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COUNT(verdict) FROM qa_assessment_screens WHERE assessment_id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let failed = matches!(end.outcome, AssessmentOutcome::Failed { .. });
    let status = fixed.unwrap_or(match (total, assessed) {
        (0, _) if !failed => AssessmentStatus::Skipped,
        (total, assessed) if assessed == total && !failed => AssessmentStatus::Completed,
        (total, assessed) if assessed > 0 && assessed < total => AssessmentStatus::Partial,
        _ => AssessmentStatus::Failed,
    });
    tx.execute(
        "UPDATE qa_assessments
         SET status = ?2, ended_at_ms = ?3, duration_ms = ?4, phases_json = ?5, capture_status = ?6,
             transcript_bytes = ?7, bytes_dropped = ?8,
             error_code = COALESCE(?9, (
                 SELECT error_code FROM qa_assessment_screens
                 WHERE assessment_id = ?1 AND error_code IS NOT NULL
                 ORDER BY screen_index LIMIT 1))
         WHERE assessment_id = ?1 AND status = 'running'",
        params![
            id,
            status.as_str(),
            end.ended_at_ms,
            opt_u64_to_sql(end.duration_ms, "qa_assessments.duration_ms")?,
            serde_json::to_string(&end.phases)?,
            end.capture_status.as_str(),
            opt_u64_to_sql(end.transcript_bytes, "qa_assessments.transcript_bytes")?,
            opt_u64_to_sql(end.bytes_dropped, "qa_assessments.bytes_dropped")?,
            error_code,
        ],
    )?;
    Ok(())
}

/// Ends the assessments that a previous daemon left running, in the caller's recovery
/// transaction. Screens and assessments that already ended keep their results.
pub fn interrupt_qa_assessments_on(tx: &Transaction<'_>) -> StoreResult<usize> {
    tx.execute(
        "UPDATE qa_assessment_screens
         SET status = CASE status WHEN 'running' THEN 'interrupted' ELSE 'cancelled' END
         WHERE status IN ('running', 'pending')
           AND assessment_id IN (SELECT assessment_id FROM qa_assessments WHERE status = 'running')",
        [],
    )?;
    let interrupted = tx.execute(
        "UPDATE qa_assessments
         SET status = 'interrupted', capture_status = 'interrupted', duration_ms = NULL
         WHERE status = 'running'",
        [],
    )?;
    tx.execute(
        "UPDATE qa_assessments SET capture_status = 'interrupted' WHERE capture_status = 'active'",
        [],
    )?;
    Ok(interrupted)
}

fn screens_on(conn: &Connection, id: &str) -> StoreResult<Vec<AssessmentScreen>> {
    query_vec(
        conn,
        "SELECT screen_index, scenario_id, review_id, run_name, viewport_key, status, failing_phase,
                verdict, vision_invoked, linked_run_id, error_code
         FROM qa_assessment_screens WHERE assessment_id = ?1 ORDER BY screen_index",
        [id],
        screen_from_row,
    )
}

impl Store {
    /// Records an assessment and all its screens before any of them is captured.
    pub async fn insert_qa_assessment(&self, new: NewQaAssessment) -> StoreResult<()> {
        self.write_tx(move |tx| insert_on(tx, &new)).await
    }

    pub async fn start_qa_screen(&self, assessment_id: &str, index: u32) -> StoreResult<()> {
        let id = assessment_id.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE qa_assessment_screens SET status = 'running'
                 WHERE assessment_id = ?1 AND screen_index = ?2 AND status = 'pending'",
                params![id, index],
            )?;
            Ok(())
        })
        .await
    }

    /// Records the result of a screen, and returns its row. `None` means that the screen had
    /// already ended, which leaves it as it was.
    pub async fn finish_qa_screen(
        &self,
        assessment_id: &str,
        index: u32,
        result: ScreenResult,
        vision_invoked: bool,
    ) -> StoreResult<Option<AssessmentScreen>> {
        let id = assessment_id.to_owned();
        let (status, phase, verdict, error_code) = match result {
            ScreenResult::Assessed(verdict) => {
                (assessed_status(verdict), None, Some(verdict), None)
            }
            ScreenResult::Failed { phase, error_code } => {
                (ScreenStatus::Failed, phase, None, Some(error_code))
            }
        };
        self.write_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE qa_assessment_screens
                 SET status = ?3, failing_phase = ?4, verdict = ?5, vision_invoked = ?6,
                     error_code = ?7
                 WHERE assessment_id = ?1 AND screen_index = ?2 AND status IN ('pending', 'running')",
                params![
                    id,
                    index,
                    status.as_str(),
                    phase.map(ScreenPhase::as_str),
                    verdict.map(QaRunVerdict::as_str),
                    vision_invoked,
                    error_code,
                ],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            refresh_counts_on(tx, &id)?;
            let mut screens = screens_on(tx, &id)?.into_iter();
            Ok(screens.find(|screen| screen.screen_index == index))
        })
        .await
    }

    /// Ends `screens` as `cancelled`, except those whose result was recorded first. Returns all
    /// screens of the assessment. No later result can change one that has ended.
    pub async fn cut_off_qa_screens(
        &self,
        assessment_id: &str,
        screens: Vec<UnfinishedScreen>,
    ) -> StoreResult<Vec<AssessmentScreen>> {
        let id = assessment_id.to_owned();
        self.write_tx(move |tx| {
            cut_off_on(tx, &id, &screens)?;
            screens_on(tx, &id)
        })
        .await
    }

    /// Links a screen to its stored `qa_runs` row.
    pub async fn link_qa_screen_run(
        &self,
        assessment_id: &str,
        index: u32,
        run_id: &str,
    ) -> StoreResult<()> {
        let (id, run_id) = (assessment_id.to_owned(), run_id.to_owned());
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE qa_assessment_screens SET linked_run_id = ?3
                 WHERE assessment_id = ?1 AND screen_index = ?2",
                params![id, index, run_id],
            )?;
            Ok(())
        })
        .await
    }

    /// Ends a running assessment and its unfinished screens in one step.
    pub async fn finish_qa_assessment(
        &self,
        assessment_id: &str,
        end: QaAssessmentEnd,
    ) -> StoreResult<()> {
        let id = assessment_id.to_owned();
        self.write_tx(move |tx| finish_on(tx, &id, &end)).await
    }

    /// Lists assessments newest first, up to `cutoff_ms` and strictly after `after`.
    pub async fn list_qa_assessments(
        &self,
        filter: QaAssessmentFilter,
        cutoff_ms: i64,
        after: Option<QaAssessmentPosition>,
        limit: usize,
    ) -> StoreResult<Vec<AssessmentSummary>> {
        let pr = opt_u64_to_sql(filter.pr, "qa_assessments.pr")?;
        let issue = opt_u64_to_sql(filter.issue, "qa_assessments.corr_issue")?;
        let limit = u64_to_sql(limit as u64, "qa_assessments.limit")?;
        let after = after.unwrap_or(QaAssessmentPosition {
            started_at_ms: i64::MAX,
            assessment_id: String::new(),
        });
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{SUMMARY_SELECT}
                     WHERE (started_at_ms, assessment_id) < (?1, ?2)
                       AND started_at_ms <= ?3
                       AND started_at_ms >= COALESCE(?4, started_at_ms)
                       AND (?5 IS NULL OR assessment_id = ?5)
                       AND (?6 IS NULL OR repo = ?6)
                       AND (?7 IS NULL OR pr = ?7)
                       AND (?8 IS NULL OR corr_issue = ?8)
                       AND (?9 IS NULL OR corr_attempt_id = ?9)
                       AND (?10 IS NULL OR target_kind = ?10)
                       AND (?11 IS NULL OR EXISTS (
                           SELECT 1 FROM qa_assessment_screens s
                           WHERE s.scenario_id = ?11 AND s.assessment_id = a.assessment_id))
                     ORDER BY started_at_ms DESC, assessment_id DESC LIMIT ?12"
                ),
                params![
                    after.started_at_ms,
                    after.assessment_id,
                    cutoff_ms,
                    filter.since_ms,
                    filter.assessment_id,
                    filter.repo,
                    pr,
                    issue,
                    filter.attempt_id,
                    filter.target_kind.map(AssessmentTargetKind::as_str),
                    filter.scenario_id,
                    limit,
                ],
                summary_from_row,
            )
        })
        .await
    }

    pub async fn qa_assessment_detail(
        &self,
        assessment_id: &str,
    ) -> StoreResult<Option<AssessmentDetailResult>> {
        let id = assessment_id.to_owned();
        self.read_tx(move |tx| {
            let assessment = query_opt(
                tx,
                &format!("{SUMMARY_SELECT} WHERE assessment_id = ?1"),
                [&id],
                summary_from_row,
            )?;
            let Some(assessment) = assessment else {
                return Ok(None);
            };
            let screens = screens_on(tx, &id)?;
            Ok(Some(AssessmentDetailResult {
                assessment,
                screens,
            }))
        })
        .await
    }

    pub async fn qa_capture_status(
        &self,
        assessment_id: &str,
    ) -> StoreResult<Option<CaptureStatus>> {
        let id = assessment_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                "SELECT capture_status FROM qa_assessments WHERE assessment_id = ?1",
                [id],
                |row| row.get_enum(0),
            )
        })
        .await
    }

    /// Says for each known assessment whether its transcript is still needed.
    pub async fn qa_transcript_uses(
        &self,
        ids: Vec<String>,
    ) -> StoreResult<HashMap<String, QaTranscriptUse>> {
        self.read(move |conn| {
            let mut uses = HashMap::new();
            for id in ids {
                let found = query_opt(
                    conn,
                    "SELECT status = 'running' OR capture_status = 'active',
                            capture_status = 'pruned', COALESCE(ended_at_ms, started_at_ms)
                     FROM qa_assessments WHERE assessment_id = ?1",
                    [&id],
                    |row| {
                        Ok(if row.get_bool(0, "in_use")? {
                            QaTranscriptUse::InUse
                        } else if row.get_bool(1, "pruned")? {
                            QaTranscriptUse::Pruned
                        } else {
                            QaTranscriptUse::Completed { at_ms: row.get(2)? }
                        })
                    },
                )?;
                uses.extend(found.map(|found| (id, found)));
            }
            Ok(uses)
        })
        .await
    }

    pub async fn mark_qa_transcript_pruned(&self, assessment_id: &str) -> StoreResult<()> {
        let id = assessment_id.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE qa_assessments SET capture_status = 'pruned'
                 WHERE assessment_id = ?1 AND capture_status <> 'active'",
                [id],
            )?;
            Ok(())
        })
        .await
    }

    /// Deletes assessments that ended by `before_ms`, with their screens.
    pub async fn prune_qa_assessments(&self, before_ms: i64) -> StoreResult<usize> {
        self.write_tx(move |tx| {
            Ok(tx.execute(
                "DELETE FROM qa_assessments
                 WHERE status <> 'running' AND capture_status <> 'active'
                   AND started_at_ms <= ?1 AND COALESCE(ended_at_ms, started_at_ms) <= ?1",
                [before_ms],
            )?)
        })
        .await
    }
}
