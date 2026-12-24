//! Founder-only reads of Visual QA assessments.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::transcript::transcript_params;
use super::{CaptureStatus, CorrelationSource};
use crate::models::HarnessKind;
use crate::wire_enum;

wire_enum!(
    "snake_case",
    pub enum AssessmentTargetKind {
        PrScreens,
        DefaultBranch,
    }
);

wire_enum!(
    /// `partial` means that some screens have a verdict and others do not.
    "snake_case",
    pub enum AssessmentStatus {
        Running,
        Completed,
        Partial,
        Skipped,
        AlreadyAssessed,
        Failed,
        Cancelled,
        Interrupted,
    }
);

wire_enum!(
    /// `blocked` and `inconclusive` screens were assessed, and carry the same verdict.
    "snake_case",
    pub enum ScreenStatus {
        Pending,
        Running,
        Completed,
        Skipped,
        AlreadyAssessed,
        Failed,
        Cancelled,
        Interrupted,
        Blocked,
        Inconclusive,
    }
);

wire_enum!(
    /// The step of a screen that failed or was cut off.
    "snake_case",
    pub enum ScreenPhase {
        CaptureHead,
        CaptureBase,
        Baseline,
        Vision,
        Publish,
    }
);

wire_enum!(
    "snake_case",
    pub enum QaPhase {
        Capture,
        Baseline,
        Vision,
        Publish,
    }
);

/// Elapsed time of each stage over all screens. Screens that run in parallel count once. A stage that
/// did not run is `null`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaPhases {
    pub capture_ms: Option<u64>,
    pub baseline_ms: Option<u64>,
    pub vision_ms: Option<u64>,
    pub publish_ms: Option<u64>,
}

/// Parameters of `qa.list_assessments`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListAssessmentsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assessment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
    /// Matches assessments with a screen of this scenario, whatever became of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<AssessmentTargetKind>,
    /// Earliest `started_at_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page. Keep the other filters unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

/// One `qa.assess` call. Unmeasured and unknown values are `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentSummary {
    pub assessment_id: String,
    pub request_task_id: Option<String>,
    pub repo: String,
    pub pr: Option<u64>,
    pub head_sha: String,
    pub base_sha: Option<String>,
    pub target_kind: AssessmentTargetKind,
    pub corr_issue: Option<u64>,
    pub corr_attempt_id: Option<String>,
    pub corr_source: Option<CorrelationSource>,
    pub status: AssessmentStatus,
    pub screens_total: u64,
    pub screens_passed: u64,
    /// Screens that failed the assessment, or that could not be assessed because a step failed.
    pub screens_failed: u64,
    /// Screens that were sent to the vision model.
    pub vision_invoked: u64,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub phases_ms: Option<QaPhases>,
    pub capture_status: CaptureStatus,
    /// Size of the transcript file when it was closed.
    pub transcript_bytes: Option<u64>,
    /// Raw output bytes known to be missing from the transcript.
    pub bytes_dropped: Option<u64>,
    pub error_code: Option<String>,
}

/// Newest-first page of `qa.list_assessments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAssessmentsResult {
    /// Assessments that started later are left out of every page of this listing.
    pub cutoff_ms: i64,
    pub assessments: Vec<AssessmentSummary>,
    pub next_cursor: Option<String>,
}

/// Parameters of `qa.assessment_detail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssessmentDetailParams {
    pub assessment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentScreen {
    pub screen_index: u32,
    pub scenario_id: String,
    pub review_id: Option<String>,
    pub run_name: Option<String>,
    pub viewport_key: Option<String>,
    pub status: ScreenStatus,
    pub failing_phase: Option<ScreenPhase>,
    pub verdict: Option<String>,
    pub vision_invoked: bool,
    /// The run that `qa.publish` can use, once it is stored.
    pub linked_run_id: Option<String>,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentDetailResult {
    pub assessment: AssessmentSummary,
    pub screens: Vec<AssessmentScreen>,
}

transcript_params! {
    /// Parameters of `qa.transcript`.
    QaTranscriptParams, assessment_id
}
