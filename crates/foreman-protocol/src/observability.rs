//! Execution telemetry, lane log files, sidecar transcripts and the founder-only observability RPCs.

mod budget;
mod qa;
mod review;
mod transcript;

pub use budget::{ListRequest, ResponseBudget, decode_cursor, encode_cursor};
pub use qa::{
    AssessmentDetailParams, AssessmentDetailResult, AssessmentScreen, AssessmentStatus,
    AssessmentSummary, AssessmentTargetKind, ListAssessmentsParams, ListAssessmentsResult, QaPhase,
    QaPhases, QaTranscriptParams, ScreenPhase, ScreenStatus,
};
pub use review::{
    DispositionCounts, ListJobsParams, ListJobsResult, ReviewJobSummary, ReviewPhase, ReviewPhases,
    ReviewTranscriptParams, SeverityCounts, VerifierCounts,
};
pub use transcript::{TranscriptMode, TranscriptPage, TranscriptRange, TranscriptStatus};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capability::LaneAccount;
use crate::models::HarnessKind;
use crate::types::{LaneState, ParseEnumError};

/// Returned when not even one item fits the caller's response budget.
pub const ERR_PAGE_TOO_SMALL: &str = "page_too_small";

/// Smallest accepted `max_response_bytes`. A shortened error response always fits it.
pub const MIN_OBSERVABILITY_RESPONSE_BYTES: usize = 128;

/// Largest `limit` of `observability.list_generations`.
pub const MAX_GENERATIONS_PAGE: u32 = 200;

/// Largest `limit` of `reviewer.list_jobs` and `qa.list_assessments`.
pub const MAX_SIDECAR_PAGE: u32 = 200;

/// `limit` of `reviewer.list_jobs` and `qa.list_assessments` when the caller names none.
pub const DEFAULT_SIDECAR_PAGE: u32 = 50;

/// Lane log directory below the founder's home.
pub const LANE_LOG_DIR: &str = "Library/Logs/foreman/lanes";

/// Hard size limit of one attempt's log file, metadata included.
pub const MAX_LANE_LOG_BYTES: u64 = 32 * 1024 * 1024;

/// File name of an attempt's log inside [`LANE_LOG_DIR`].
pub fn lane_log_file_name(attempt_id: Uuid) -> String {
    format!("{attempt_id}.jsonl")
}

macro_rules! telemetry_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
            strum::Display, strum::IntoStaticStr, strum::EnumString,
        )]
        #[serde(rename_all = "snake_case")]
        #[strum(
            serialize_all = "snake_case",
            parse_err_ty = ParseEnumError,
            parse_err_fn = ParseEnumError::for_type::<Self>
        )]
        pub enum $name { $($(#[$variant_meta])* $variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                self.into()
            }
        }
    };
}

telemetry_enum! {
    /// Role that a lane generation executes.
    GenerationRole { Implementer, Designer }
}

telemetry_enum! {
    /// How the generation's route was chosen.
    GenerationRoute {
        /// The primary account without failover.
        Primary,
        /// The routed account because the caller selected it.
        Routed,
        /// Another route because the selected one was exhausted.
        Fallback,
    }
}

telemetry_enum! {
    /// Resolved result of a generation. Absent when no result was resolved for it.
    GenerationOutcome {
        Completed, ExitedWithPr, HandBack, AskUser, NotActionable, Failed, Killed, Stopped, Signaled,
    }
}

telemetry_enum! {
    /// How a generation's process ended. Present on every settled generation, and only there.
    GenerationExitCode {
        Zero,
        Nonzero,
        Signaled,
        NotLoggedIn,
        /// The process ended while no daemon watched it.
        ExitedDuringRestart,
        Unknown,
    }
}

telemetry_enum! {
    /// State of a generation's persisted output.
    CaptureStatus {
        Active,
        /// All output was persisted, apart from redacted secrets.
        Complete,
        /// The file reached its size limit.
        Truncated,
        /// Some output was lost or withheld, or could still have followed.
        Partial,
        /// The daemon stopped watching the output while the process ran on.
        Interrupted,
        WriteFailed,
        Pruned,
        Unavailable,
    }
}

telemetry_enum! {
    /// Who linked an execution to a lane. A link is a hint and never grants access.
    CorrelationSource {
        /// The verified capability of the lane that started the execution.
        CapClaims,
        /// The founder's caller, which found exactly one lane for the pull request.
        FounderHint,
    }
}

telemetry_enum! {
    /// Where the lane's most recent launch or resume failed.
    StartFailureStage { CapabilityMint, WorkspacePrepare, Spawn, Activation }
}

/// Parameters of `observability.list_generations`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListGenerationsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<GenerationRole>,
    /// Earliest `started_at_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page. Keep the other filters unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Upper bound for the whole serialized response, at least
    /// [`MIN_OBSERVABILITY_RESPONSE_BYTES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

/// Token use and context occupancy that a harness reported for one generation. A value that the
/// harness did not report, or that lost output may have changed, is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamMetrics {
    /// Largest input of a single model call, cached tokens included.
    #[serde(default)]
    pub peak_input_tokens: Option<u64>,
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default)]
    pub compaction_count: Option<u64>,
    /// Input tokens that were neither read from nor, if reported apart, written to the cache.
    #[serde(default)]
    pub uncached_input_tokens: Option<u64>,
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

/// One activated generation of a lane attempt. Unmeasured and unknown values are `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationSummary {
    pub attempt_id: String,
    pub generation: u32,
    pub repo: String,
    pub issue: u64,
    pub pr: Option<u64>,
    pub attempt_num: u32,
    pub skill: Option<String>,
    pub current_lane_state: LaneState,
    pub role: Option<GenerationRole>,
    pub route: GenerationRoute,
    pub account: LaneAccount,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub provision_ms: Option<u64>,
    pub spawn_ms: Option<u64>,
    pub first_observed_pr_ms: Option<u64>,
    pub outcome: Option<GenerationOutcome>,
    pub exit_code: Option<GenerationExitCode>,
    pub exit_cause: Option<String>,
    pub rounds_reported: Option<u64>,
    pub followups_count: Option<u64>,
    /// Configured input size at which the harness compacts its context.
    #[serde(default)]
    pub auto_compact_tokens: Option<u64>,
    #[serde(flatten)]
    pub metrics: StreamMetrics,
    pub capture_status: CaptureStatus,
    /// Raw output bytes that the log represents.
    pub bytes_captured: Option<u64>,
    /// Raw output bytes that the log does not represent.
    pub bytes_dropped: Option<u64>,
    /// File name inside [`LANE_LOG_DIR`], unless the output is unavailable or pruned.
    pub log_file: Option<String>,
}

/// Newest-first page of `observability.list_generations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListGenerationsResult {
    /// Generations that started later are left out of every page of this listing.
    pub cutoff_ms: i64,
    pub generations: Vec<GenerationSummary>,
    pub next_cursor: Option<String>,
}

/// Parameters of `observability.lane_detail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDetailParams {
    pub attempt_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneAttemptSummary {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub pr: Option<u64>,
    pub attempt_num: u32,
    pub state: LaneState,
    pub role: Option<GenerationRole>,
    pub skill: Option<String>,
    pub account: LaneAccount,
    pub exit_cause: Option<String>,
    pub last_start_failure_stage: Option<StartFailureStage>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

/// A finding recorded for the lane's issue. Findings carry no attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneFinding {
    pub id: i64,
    pub category: String,
    pub message: String,
    pub created_at: String,
}

/// A notice recorded for the lane's issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneNotice {
    pub notice_id: String,
    pub kind: String,
    pub message: String,
    pub acknowledged: bool,
    pub created_at: i64,
}

/// One page of `observability.lane_detail`: generations newest first, then the findings and the
/// notices of the lane's issue oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneDetailResult {
    pub lane: LaneAttemptSummary,
    pub generations: Vec<GenerationSummary>,
    pub findings: Vec<LaneFinding>,
    pub notices: Vec<LaneNotice>,
    pub next_cursor: Option<String>,
}
