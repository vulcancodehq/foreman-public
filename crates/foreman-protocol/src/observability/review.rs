//! Founder-only reads of review and discussion jobs.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::transcript::transcript_params;
use super::{CaptureStatus, CorrelationSource};
use crate::capability::LaneAccount;
use crate::models::HarnessKind;
use crate::wire_enum;

wire_enum!(
    /// What a running job does now, or did last.
    "snake_case",
    pub enum ReviewPhase {
        ContextFetch,
        WorkspacePrep,
        Backend,
        SplitVerify,
        Publish,
    }
);

/// Elapsed time of each phase. Reviewers that run in parallel count once. A phase that did not run
/// is `null`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPhases {
    pub context_ms: Option<u64>,
    pub workspace_ms: Option<u64>,
    pub backend_ms: Option<u64>,
    pub verify_ms: Option<u64>,
    pub publish_ms: Option<u64>,
}

/// Parameters of `reviewer.list_jobs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListJobsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Matches the lane that started the job, or that a hint named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_id: Option<String>,
    /// `review` or `discuss`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Earliest `order_ts_ms`.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeverityCounts {
    pub low: u64,
    pub medium: u64,
    pub high: u64,
    pub blocker: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispositionCounts {
    pub fix: u64,
    pub discuss: u64,
    pub withdrawn: u64,
    pub maintained: u64,
    pub resolved: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierCounts {
    pub kept: u64,
    pub rejected: u64,
    pub duplicate: u64,
}

/// One review or discussion job. Unmeasured and unknown values are `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewJobSummary {
    pub job_id: String,
    pub loop_id: String,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub reviewer_id: String,
    pub kind: String,
    pub scope: String,
    pub round: u32,
    pub state: String,
    pub verdict: Option<String>,
    pub origin_issue: Option<u64>,
    pub origin_attempt_id: Option<String>,
    pub origin_account: Option<LaneAccount>,
    pub corr_issue: Option<u64>,
    pub corr_attempt_id: Option<String>,
    pub corr_source: Option<CorrelationSource>,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Admission time that orders the listing. Jobs admitted before `admitted_at_ms` was recorded
    /// have whole seconds.
    pub order_ts_ms: i64,
    pub admitted_at_ms: Option<i64>,
    pub started_at_ms: Option<i64>,
    pub completed_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub current_phase: Option<ReviewPhase>,
    pub phases_ms: Option<ReviewPhases>,
    /// `null` until the job has an answer.
    pub findings_by_severity: Option<SeverityCounts>,
    pub resolutions_by_disposition: Option<DispositionCounts>,
    /// `null` unless the job was a split review.
    pub verifier_decisions: Option<VerifierCounts>,
    /// Reviewer replies in discussions of the job's round.
    pub discussion_exchanges: u64,
    pub error_code: Option<String>,
    pub capture_status: CaptureStatus,
    /// Size of the transcript file when it was closed.
    pub transcript_bytes: Option<u64>,
    /// Raw output bytes known to be missing from the transcript.
    pub bytes_dropped: Option<u64>,
}

/// Newest-first page of `reviewer.list_jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListJobsResult {
    /// Jobs that were admitted later are left out of every page of this listing.
    pub cutoff_ms: i64,
    pub jobs: Vec<ReviewJobSummary>,
    pub next_cursor: Option<String>,
}

transcript_params! {
    /// Parameters of `reviewer.transcript`.
    ReviewTranscriptParams, job_id
}
