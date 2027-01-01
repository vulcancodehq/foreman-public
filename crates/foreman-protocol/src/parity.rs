//! Founder-only repository and reporting RPC contracts (`repo.state`, `repo.lanes`, `repo.config`,
//! `activity.report`, `handover.generate`, `recovery_prompt.generate`, `repo.init`,
//! `project.sync`) shared by `foreman-cli` and `foremand`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capability::LaneAccount;
pub use crate::control::RepoScopeParams as HandoverParams;
pub use crate::control::RepoScopeParams as RecoveryPromptParams;
use crate::events::NoticeKind;
use crate::tracker::QuestionOwner;
use crate::types::{LaneState, MergeableLocal};
use crate::wire_enum;

wire_enum!(
    /// Derived workflow state of a tracked open issue.
    "snake_case",
    pub enum IssueDerivedState {
        Invalid,
        Container,
        Human,
        Held,
        Gated,
        Blocked,
        Refinable,
        Ready,
        InProgress,
        InReview,
    }
);

impl strum::VariantArray for IssueDerivedState {
    const VARIANTS: &'static [Self] = &[
        Self::Invalid,
        Self::Container,
        Self::Human,
        Self::Held,
        Self::Gated,
        Self::InReview,
        Self::InProgress,
        Self::Blocked,
        Self::Refinable,
        Self::Ready,
    ];
}

impl IssueDerivedState {
    /// States in planner report order.
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

/// Request parameters for `repo.state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoStateParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_yaml: Option<String>,
}

/// Per-issue derived state entry returned by `repo.state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoStateIssueRow {
    pub number: u64,
    pub title: String,
    pub state: IssueDerivedState,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_product: Option<u64>,
}

/// Structured response for `repo.state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoStateResult {
    pub repo: String,
    pub today: String,
    pub has_invalid: bool,
    pub issues: Vec<RepoStateIssueRow>,
    pub rendered: String,
}

/// Request parameters for `repo.lanes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoLanesParams {
    pub repo: String,
    #[serde(default)]
    pub all: bool,
}

/// Serialized lane row returned by `repo.lanes` and `handover.generate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoLaneRow {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub attempt_num: u32,
    pub state: LaneState,
    pub route: String,
    pub account: LaneAccount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_base: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_cause: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

/// Structured response for `repo.lanes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoLanesResult {
    pub repo: String,
    pub all: bool,
    pub lanes: Vec<RepoLaneRow>,
}

wire_enum!(
    /// Validation status of effective `.github/foreman.yml` configuration.
    "kebab-case",
    pub enum ConfigExplainStatus {
        Ok,
        Invalid,
        Missing,
    }
);

/// Request parameters for `repo.config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfigParams {
    pub repo: String,
    #[serde(default)]
    pub explain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// Single effective setting row emitted when explaining `.github/foreman.yml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigExplainRow {
    pub key: String,
    pub value: Value,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Structured response for `repo.config`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfigResult {
    pub repo: String,
    pub status: ConfigExplainStatus,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<ConfigExplainRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Request parameters for `activity.report`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityReportParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Adds [`ActivityReportResult::slo`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slo: bool,
    /// Absolute path of the `foremand` log that holds the admission evidence for `slo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_log: Option<PathBuf>,
}

wire_enum!(
    /// Whether the admission evidence behind an SLO could be read.
    "snake_case",
    pub enum AdmissionLogStatus {
        Read,
        NotGiven,
        Unreadable,
    }
);

/// Nearest-rank latencies of the refinement attempts that reached a stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityLatency {
    pub median_ms: u64,
    pub p95_ms: u64,
}

/// Refinement attempts that started in the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityRefinements {
    pub attempts: u64,
    pub dry_runs: u64,
    pub outcomes: BTreeMap<String, u64>,
    pub failure_codes: BTreeMap<String, u64>,
    pub preview: Option<ActivityLatency>,
    pub apply: Option<ActivityLatency>,
    pub total: Option<ActivityLatency>,
}

/// Closure reviews with, or without, an RFC cited by the reviewed work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityClosureSplit {
    pub reviews: u64,
    pub reviewed_leaves: u64,
    pub product_gaps: u64,
}

/// Closure reviews and follow-ups that were recorded in the window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityClosureSummary {
    pub reviews: u64,
    /// Reviews without a `product:` item.
    pub zero_gap_reviews: u64,
    /// `None` if there is no review.
    pub zero_gap_ratio: Option<f64>,
    pub reviewed_leaves: u64,
    pub followups: u64,
    pub followups_by_gap_kind: BTreeMap<String, u64>,
    pub followups_by_leaked_stage: BTreeMap<String, u64>,
    pub with_rfc: ActivityClosureSplit,
    pub without_rfc: ActivityClosureSplit,
}

/// How long eligible work had no running lane. Minutes add up over repositories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivitySloSummary {
    pub admission_log: AdmissionLogStatus,
    pub admission_records: u64,
    pub malformed_records: u64,
    pub zero_active_eligible_minutes: f64,
    /// Part of the zero-active time in which an admitted issue had no lane yet. `None` if no
    /// admission log was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_unlaunched_minutes: Option<f64>,
    /// The rest of the zero-active time. `None` if no admission log was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_refinement_minutes: Option<f64>,
    pub all_in_session_eligible_minutes: f64,
    /// `None` if no eligible minute is known.
    pub zero_active_eligible_ratio: Option<f64>,
    /// Minutes of the window without valid evidence. Part of no other value.
    pub unknown_minutes: f64,
    /// Minutes in which an admitted launch waited while another issue was being refined.
    pub barrier_delay_minutes: f64,
    pub barrier_delay_events: u64,
    pub refinements: ActivityRefinements,
    /// `None` from a `foremand` that records no closure reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closure: Option<ActivityClosureSummary>,
}

/// Aggregate lane counts over an activity window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityLaneCounts {
    pub total: usize,
    pub starting: usize,
    pub running: usize,
    pub parked_armed: usize,
    pub resuming: usize,
    pub exited: usize,
    pub merged: usize,
    pub retired: usize,
}

/// Summary row for one persisted event in an activity report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityEventSummary {
    pub seq: i64,
    pub repo: String,
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    pub created_at: String,
}

/// Per-repository activity summary over lanes and events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityRepoSummary {
    pub repo: String,
    pub lanes: ActivityLaneCounts,
    pub event_count: usize,
    pub event_types: BTreeMap<String, usize>,
}

/// Structured response for `activity.report`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityReportResult {
    pub since: String,
    pub until: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub limit: usize,
    pub truncated: bool,
    pub total_lanes: ActivityLaneCounts,
    pub total_events: usize,
    pub repos: Vec<ActivityRepoSummary>,
    pub events: Vec<ActivityEventSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slo: Option<ActivitySloSummary>,
}

/// Open pull request summary in a handover report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverPrSummary {
    pub number: u64,
    pub branch: String,
    pub state: String,
    pub draft: bool,
    pub auto_merge: bool,
    pub closing_issues: Vec<u64>,
    pub mergeable_local: MergeableLocal,
}

/// Open decision question extracted from a tracked issue body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverQuestionSummary {
    pub issue: u64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub owner: QuestionOwner,
    pub heading: String,
}

/// Open operator/coordinator notice summary in a handover report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverNoticeSummary {
    pub notice_id: String,
    pub kind: NoticeKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    pub created_at: String,
}

/// Recorded finding summary in a handover report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverFindingSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub category: String,
    pub message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverIssueSummary {
    pub number: u64,
    pub title: String,
}

pub use HandoverIssueSummary as HandoverGoalPause;
pub use HandoverIssueSummary as HandoverRefinableItem;

/// Ready work item summary in a handover report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverReadyItem {
    pub number: u64,
    pub title: String,
    pub admitted: bool,
    pub reasons: Vec<String>,
}

/// Structured response for `handover.generate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverResult {
    pub repo: String,
    pub generated_at: String,
    pub default_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_sha: Option<String>,
    pub paused: bool,
    pub goal_pauses: Vec<HandoverGoalPause>,
    pub ready: Vec<HandoverReadyItem>,
    pub refinable: Vec<HandoverRefinableItem>,
    pub pull_requests: Vec<HandoverPrSummary>,
    pub active_lanes: Vec<RepoLaneRow>,
    pub open_notices: Vec<HandoverNoticeSummary>,
    pub open_questions: Vec<HandoverQuestionSummary>,
    pub findings: Vec<HandoverFindingSummary>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub findings_truncated: bool,
    pub markdown: String,
}

/// Structured response for `recovery_prompt.generate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryPromptResult {
    pub repo: String,
    pub generated_at: String,
    pub prompt: String,
    pub handover: HandoverResult,
}

wire_enum!(
    /// Per-label outcome of `repo.init`.
    "kebab-case",
    pub enum RepoInitLabelStatus {
        Present,
        WouldCreate,
        Created,
        Failed,
    }
);

wire_enum!(
    /// Terminal outcome of `repo.init`.
    "kebab-case",
    pub enum RepoInitAction {
        Previewed,
        Initialized,
        AlreadyInitialized,
        Failed,
    }
);

/// Request parameters for `repo.init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoInitParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Per-label status row returned by `repo.init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoInitLabelEntry {
    pub name: String,
    pub color: String,
    pub description: String,
    pub status: RepoInitLabelStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Structured response for `repo.init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoInitResult {
    pub repo: String,
    pub dry_run: bool,
    pub action: RepoInitAction,
    pub registered: bool,
    pub labels: Vec<RepoInitLabelEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

wire_enum!(
    /// GitHub ProjectV2 `Status` single-select option mapped from derived issue state.
    "kebab-case",
    pub enum ProjectBoardStatus {
        Backlog,
        Ready,
        InProgress,
        InReview,
        Done,
    }
);

impl ProjectBoardStatus {
    /// Returns the exact GitHub ProjectV2 `Status` option label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::Ready => "Ready",
            Self::InProgress => "In progress",
            Self::InReview => "In review",
            Self::Done => "Done",
        }
    }
}

wire_enum!(
    /// Per-issue operation performed or planned by `project.sync`.
    "kebab-case",
    pub enum ProjectSyncOpKind {
        AddAndSet,
        Set,
        Skipped,
        Failed,
    }
);

/// Request parameters for `project.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSyncParams {
    pub repo: String,
    pub project: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
}

/// Per-issue outcome row returned by `project.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSyncEntry {
    pub issue: u64,
    pub dry_run: bool,
    pub kind: ProjectSyncOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ProjectBoardStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Structured response for `project.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSyncResult {
    pub repo: String,
    pub project: u64,
    pub project_id: String,
    pub dry_run: bool,
    pub entries: Vec<ProjectSyncEntry>,
    pub failed_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parity_params_reject_unknown_fields() {
        let cases = [
            serde_json::from_value::<RepoStateParams>(json!({ "repo": "a/b", "extra": 1 }))
                .is_err(),
            serde_json::from_value::<RepoLanesParams>(json!({ "repo": "a/b", "extra": true }))
                .is_err(),
            serde_json::from_value::<RepoConfigParams>(json!({ "repo": "a/b", "extra": 1 }))
                .is_err(),
            serde_json::from_value::<ActivityReportParams>(json!({ "extra": 1 })).is_err(),
            serde_json::from_value::<HandoverParams>(json!({ "repo": "a/b", "extra": 1 })).is_err(),
            serde_json::from_value::<RecoveryPromptParams>(json!({ "repo": "a/b", "extra": 1 }))
                .is_err(),
            serde_json::from_value::<RepoInitParams>(json!({ "repo": "a/b", "extra": 1 })).is_err(),
            serde_json::from_value::<ProjectSyncParams>(
                json!({ "repo": "a/b", "project": 1, "extra": 1 }),
            )
            .is_err(),
        ];
        assert!(cases.into_iter().all(|rejected| rejected));
    }
}
