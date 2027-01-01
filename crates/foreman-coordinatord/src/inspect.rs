//! Why work ended or waits, as it is stored and as `coordinator.inspect` reports it.

use foreman_store::StoreResult;
use foreman_store::sql::{RowExt, query_opt, query_vec};
use rusqlite::Connection;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::CycleRecord;
use crate::github::bounded;
use crate::notify::{AlertReason, AlertStatus};
use crate::state::{CheckRecords, WorkState, day_scope, used};

const VERSION: u32 = 1;
const MAX_DETAILS: usize = 5;
const MAX_DETAIL_BYTES: usize = 300;

/// Most rows of each list that holds history, newest first.
pub(crate) const MAX_RECENT: u32 = 20;
/// Most rows of each list that holds open work or issues.
pub(crate) const MAX_OPEN: u32 = 100;

/// Where a refinement stood when it ended. A default value means that it is not known, for example
/// after a restart between the verification and the apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub draft_round: u32,
    pub lint_repairs_used: u32,
    pub base_sha: Option<String>,
}

/// Payload of a failed `refine:` row. Rows of earlier releases have an empty one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedRefine {
    v: u32,
    pub hold_reason: AlertReason,
    #[serde(flatten)]
    pub progress: Progress,
    pub updated_at: i64,
    pub founder_questions: Vec<String>,
    pub refusal_reasons: Vec<String>,
    /// Whether a list or one of its texts was cut.
    pub truncated: bool,
}

impl FailedRefine {
    pub fn new(
        hold_reason: AlertReason,
        (founder_questions, refusal_reasons): (&[String], &[String]),
        progress: Progress,
        updated_at: i64,
    ) -> Self {
        let cut = |texts: &[String]| {
            texts.len() > MAX_DETAILS || texts.iter().any(|text| text.len() > MAX_DETAIL_BYTES)
        };
        let keep = |texts: &[String]| {
            let texts = texts.iter().take(MAX_DETAILS);
            texts.map(|text| bounded(text, MAX_DETAIL_BYTES)).collect()
        };
        Self {
            v: VERSION,
            hold_reason,
            progress,
            updated_at,
            truncated: cut(founder_questions) || cut(refusal_reasons),
            founder_questions: keep(founder_questions),
            refusal_reasons: keep(refusal_reasons),
        }
    }
}

/// How the wake of a stopped lane ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeOutcome {
    Resumed,
    Wait,
    Escalated,
    ExtraRequiredCheckFailed,
    JudgeFault,
    ReviewRoundsExhausted,
    LaneExhausted,
    ResumeRefused,
}

impl WakeOutcome {
    pub(crate) const fn state(self) -> WorkState {
        match self {
            Self::Resumed
            | Self::Wait
            | Self::Escalated
            | Self::ExtraRequiredCheckFailed
            | Self::LaneExhausted => WorkState::Done,
            Self::JudgeFault | Self::ReviewRoundsExhausted | Self::ResumeRefused => {
                WorkState::Failed
            }
        }
    }

    /// The alert of the outcome. An exhausted lane budget raises its own, and the handoff reports a
    /// failed extra required check.
    pub(crate) const fn alert(self) -> Option<(AlertStatus, AlertReason)> {
        let reason = match self {
            Self::Resumed | Self::Wait | Self::LaneExhausted | Self::ExtraRequiredCheckFailed => {
                return None;
            }
            Self::ReviewRoundsExhausted => {
                let status = AlertStatus::BudgetExhausted;
                return Some((status, AlertReason::ReviewRoundsExhausted));
            }
            Self::Escalated => AlertReason::JudgeEscalate,
            Self::JudgeFault => AlertReason::JudgeFault,
            Self::ResumeRefused => AlertReason::ResumeRefused,
        };
        Some((AlertStatus::NeedsDecision, reason))
    }
}

/// Payload of a `wake:` row that is done or failed. Earlier releases stored the bare attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalWake {
    v: u32,
    pub decision: WakeOutcome,
    pub attempt_id: String,
    pub updated_at: i64,
}

impl TerminalWake {
    pub fn new(decision: WakeOutcome, attempt_id: &str, updated_at: i64) -> Self {
        Self {
            v: VERSION,
            decision,
            attempt_id: attempt_id.to_owned(),
            updated_at,
        }
    }
}

/// The payload as `T` writes it, or `null` if it has another shape or version.
fn details<T: DeserializeOwned + Serialize>(payload: &str) -> Value {
    let known = serde_json::from_str::<T>(payload).ok();
    let known = known.map(|known| json!(known));
    known.filter(|known| known["v"] == VERSION).into()
}

struct Row {
    key: String,
    issue: u64,
    state: String,
    payload: String,
    updated_at: i64,
}

impl Row {
    fn active_refine(&self) -> Value {
        let payload: Value = serde_json::from_str(&self.payload).unwrap_or_default();
        json!({
            "issue": self.issue,
            "revision": self.key.strip_prefix("refine:").and_then(|key| key.rsplit(':').next()),
            "phase": payload["phase"],
            "retry_count": payload["retry_count"].as_u64().unwrap_or(0),
            "retry_after": payload["retry_after"],
            "last_error_code": payload["last_error_code"],
            "has_pending_draft": payload["pending"].is_object(),
            "updated_at": self.updated_at,
        })
    }

    fn pending_check(&self) -> Value {
        let payload: Value = serde_json::from_str(&self.payload).unwrap_or_default();
        json!({
            "key": self.key,
            "issue": self.issue,
            "first_seen_at": payload["first_seen_at"],
            "updated_at": self.updated_at,
        })
    }

    fn cycle(&self) -> Value {
        self.with_details(&details::<CycleRecord>(&self.payload))
    }

    fn terminal(&self) -> Value {
        let details = if self.key.starts_with("refine") {
            details::<FailedRefine>(&self.payload)
        } else {
            details::<TerminalWake>(&self.payload)
        };
        self.with_details(&details)
    }

    fn with_details(&self, details: &Value) -> Value {
        json!({
            "key": self.key,
            "issue": self.issue,
            "state": self.state,
            "updated_at": self.updated_at,
            "details_available": !details.is_null(),
            "details": details,
        })
    }
}

/// The stored part of the report, for one issue or for all of them.
#[derive(Debug, Serialize)]
pub struct Records {
    #[serde(skip)]
    pub(crate) wakes_today: u32,
    /// The issue of the open judge job.
    #[serde(skip)]
    pub(crate) judged_issue: Option<u64>,
    #[serde(skip)]
    pub(crate) issue_budgets: Vec<Value>,
    active_work: Vec<Value>,
    pending_extra_checks: Vec<Value>,
    extra_check_cycles: Vec<Value>,
    terminal_work: Vec<Value>,
    recent_job_reservations: Vec<Value>,
    pub(crate) recent_handoffs: Vec<Value>,
    recent_alerts: Vec<Value>,
    no_pr_exits: Vec<Value>,
    #[serde(skip)]
    pub(crate) checks: CheckRecords,
}

const ISSUE_BUDGETS: &str = "
    WITH known (issue) AS (
        SELECT ?1
        UNION SELECT CAST(substr(scope, 7) AS INTEGER) FROM budgets WHERE scope GLOB 'issue:*'
        UNION SELECT issue FROM pending_work
        UNION SELECT issue FROM job_reservations
        UNION SELECT issue FROM handoffs
        UNION SELECT json_extract(alert_json, '$.issue') FROM delivery_ledger)
    SELECT json_object(
        'issue', issue,
        'wakes_used', COALESCE((SELECT used FROM budgets
            WHERE scope = 'issue:' || issue AND kind = 'wake'), 0),
        'lane_attempts_used', COALESCE((SELECT used FROM budgets
            WHERE scope = 'issue:' || issue AND kind = 'lane'), 0))
    FROM known WHERE issue IS NOT NULL AND (?1 IS NULL OR issue = ?1)
    ORDER BY issue DESC LIMIT ?2";

const JOBS: &str = "
    SELECT json_object('id', id, 'kind', kind, 'issue', issue, 'state', state,
        'attempt_id', attempt_id, 'baseline_attempt', baseline_attempt,
        'review_allowance', review_allowance, 'created_at', created_at, 'updated_at', updated_at)
    FROM job_reservations WHERE ?1 IS NULL OR issue = ?1
    ORDER BY id DESC LIMIT ?2";

const HANDOFFS: &str = "
    SELECT json_object('pr', pr, 'head_sha', head_sha, 'issue', issue, 'state', state,
        'updated_at', updated_at)
    FROM handoffs WHERE ?1 IS NULL OR issue = ?1
    ORDER BY updated_at DESC, rowid DESC LIMIT ?2";

const ALERTS: &str = "
    SELECT json_object('source_id', source_id, 'occurrence', occurrence, 'state', state,
        'status', json_extract(alert_json, '$.status'),
        'reason', json_extract(alert_json, '$.reason'),
        'issue', json_extract(alert_json, '$.issue'),
        'pr', json_extract(alert_json, '$.pr'),
        'head_sha', json_extract(alert_json, '$.head_sha'),
        'created_at', created_at, 'updated_at', updated_at)
    FROM delivery_ledger WHERE ?1 IS NULL OR json_extract(alert_json, '$.issue') = ?1
    ORDER BY created_at DESC, rowid DESC LIMIT ?2";

const NO_PR_EXITS: &str = "
    SELECT json_object('issue', job.issue, 'attempt_id', job.attempt_id, 'job_id', job.id,
        'launched_at', job.created_at, 'reported_at', alert.created_at,
        'alert_state', alert.state)
    FROM delivery_ledger AS alert
    JOIN job_reservations AS job ON job.id = (
        SELECT MAX(id) FROM job_reservations
        WHERE kind = 'lane' AND 'lane:' || attempt_id = alert.source_id)
    WHERE alert.occurrence = 'no-pull-request' AND (?1 IS NULL OR job.issue = ?1)
    ORDER BY alert.created_at DESC, alert.rowid DESC LIMIT ?2";

impl Records {
    pub(crate) fn read(conn: &Connection, issue: Option<i64>, now: i64) -> StoreResult<Self> {
        let list = |sql: &str, limit: u32| {
            query_vec(conn, sql, (issue, limit), |row| row.get_json::<Value>(0))
        };
        let work = |filter: &str, limit: u32, show: fn(&Row) -> Value| {
            let sql = format!(
                "SELECT work_key, issue, state, payload_json, updated_at FROM pending_work
                 WHERE ({filter}) AND (?1 IS NULL OR issue = ?1)
                 ORDER BY updated_at DESC, rowid DESC LIMIT ?2"
            );
            query_vec(conn, &sql, (issue, limit), |row| {
                Ok(show(&Row {
                    key: row.get(0)?,
                    issue: row.get_u64(1, "issue")?,
                    state: row.get(2)?,
                    payload: row.get(3)?,
                    updated_at: row.get(4)?,
                }))
            })
        };
        Ok(Self {
            wakes_today: used(conn, &day_scope(now), "wake")?,
            judged_issue: query_opt(
                conn,
                "SELECT issue FROM job_reservations WHERE kind = 'judge' AND state <> 'released'",
                (),
                |row| row.get_u64(0, "issue"),
            )?,
            issue_budgets: list(ISSUE_BUDGETS, MAX_OPEN)?,
            active_work: work(
                "(work_key GLOB 'refine:*' OR work_key GLOB 'refine_cycle:*') AND state = 'active'",
                MAX_OPEN,
                Row::active_refine,
            )?,
            pending_extra_checks: work(
                "work_key GLOB 'extra_check_pending:*' AND state = 'active'",
                MAX_OPEN,
                Row::pending_check,
            )?,
            extra_check_cycles: work(
                "work_key GLOB 'extra_check_cycle:*'",
                MAX_RECENT,
                Row::cycle,
            )?,
            terminal_work: work(
                "((work_key GLOB 'refine:*' OR work_key GLOB 'refine_cycle:*') AND state = 'failed')
                 OR (work_key GLOB 'wake:*' AND state IN ('done', 'failed'))",
                MAX_RECENT,
                Row::terminal,
            )?,
            recent_job_reservations: list(JOBS, MAX_RECENT)?,
            recent_handoffs: list(HANDOFFS, MAX_RECENT)?,
            recent_alerts: list(ALERTS, MAX_RECENT)?,
            no_pr_exits: list(NO_PR_EXITS, MAX_RECENT)?,
            checks: CheckRecords::read(conn, issue, now)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_are_cut_at_character_boundaries_and_say_so() {
        let at_limit = "é".repeat(150);
        for (texts, kept, truncated) in [
            (vec![at_limit.clone()], vec![at_limit.clone()], false),
            (
                vec![format!("x{at_limit}")],
                vec![format!("x{}", "é".repeat(149))],
                true,
            ),
            (vec!["🦀".repeat(76)], vec!["🦀".repeat(75)], true),
            (vec!["q".to_owned(); 5], vec!["q".to_owned(); 5], false),
            (vec!["q".to_owned(); 6], vec!["q".to_owned(); 5], true),
        ] {
            for (questions, reasons) in [(&texts[..], &[][..]), (&[][..], &texts[..])] {
                let reason = AlertReason::FounderQuestions;
                let lists = (questions, reasons);
                let failed = FailedRefine::new(reason, lists, Progress::default(), 1);
                assert_eq!(failed.truncated, truncated, "{texts:?}");
                let stored = [failed.founder_questions, failed.refusal_reasons].concat();
                assert_eq!(stored, kept);
            }
        }
    }
}
