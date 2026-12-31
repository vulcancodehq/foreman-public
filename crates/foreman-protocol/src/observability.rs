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
use crate::wire_enum;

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
    /// How the daemon parked a generation. Absent unless that park was committed, whatever the
    /// process exit or the lane's own result says.
    ParkDisposition {
        /// Parked once the daemon had armed its pull request.
        AutoParked,
        /// Parked on request, by the founder or by the lane.
        ManualParked,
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

telemetry_enum! {
    /// What a generation's harness output says about its token use.
    UsageReporting {
        /// Token use was reported and no output was lost.
        Reported,
        /// Every usage report so far counts zero tokens.
        ZeroFromProvider,
        /// No usage report has been seen yet.
        Absent,
        /// Lost or unreadable output may hide token use.
        Lost,
    }
}

telemetry_enum! {
    /// How a refinement attempt ended.
    RefineOutcome {
        Applied,
        /// A dry run that found nothing to fix.
        DryRunOk,
        /// The body was written, but not all labels.
        Partial,
        /// The draft has gaps or findings.
        RefusedGaps,
        /// The issue body changed, or the caller named no revision to compare it with.
        RefusedConflict,
        /// The issue cannot be refined now, whatever the draft says.
        RefusedIneligible,
        /// The draft is not the one that the verifier passed.
        VerifierRejected,
        Error,
    }
}

telemetry_enum! {
    /// Why a refinement attempt did not end as `applied` or `dry_run_ok`.
    RefineFailureCode {
        DraftMalformed,
        DraftGaps,
        DraftFindings,
        DraftStale,
        DraftUnverified,
        RevisionUnverified,
        RevisionStale,
        BaseUnavailable,
        IssueIneligible,
        LabelWriteFailed,
        BodyWriteUnconfirmed,
        InvalidParams,
        InvalidConfig,
        NotFound,
        Conflict,
        GithubError,
        GitError,
        StoreError,
        InternalError,
    }
}

/// One finished `refine.apply` call. Holds no text of the issue or the draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefineAttemptSummary {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    /// SHA-256 of the issue body that the draft was judged against.
    pub body_revision: Option<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub outcome: RefineOutcome,
    pub failure_code: Option<RefineFailureCode>,
    /// Time until the first write to GitHub, or the whole attempt if it wrote nothing.
    pub preview_ms: u64,
    pub apply_ms: Option<u64>,
    pub total_ms: u64,
    pub dry_run: bool,
    pub gap_count: u64,
    pub warning_count: u64,
}

/// Parameters of the listings of refinement attempts, closure reviews and closure follow-ups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListRefineAttemptsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Earliest `started_at_ms` or `created_at_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

/// Newest-first page of `observability.list_refine_attempts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRefineAttemptsResult {
    pub cutoff_ms: i64,
    pub attempts: Vec<RefineAttemptSummary>,
    pub next_cursor: Option<String>,
}

wire_enum!(
    /// What a closure review covered.
    "snake_case",
    pub enum ClosureSourceKind {
        Epic,
        Goal,
    }
);

wire_enum!(
    /// Whether a closure follow-up was filed for the gap or existed before.
    "snake_case",
    pub enum ClosureFollowupResolution {
        Created,
        Reused,
    }
);

wire_enum!(
    /// Why a closure review found a gap.
    "snake_case",
    pub enum ClosureGapKind {
        IntentGap,
        SiblingParity,
        DeferredScope,
        ImplEscape,
        PolicyGate,
        ProdVerify,
        Hygiene,
    }
);

wire_enum!(
    /// The stage that should have caught a gap before the closure review.
    "snake_case",
    pub enum LeakedStage {
        Investigation,
        Refiner,
        Verifier,
        Implementer,
        PairReviewer,
        Tooling,
        PostDeploy,
    }
);

/// One completed closure review. Exported as telemetry, so it must never hold free text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureReviewSummary {
    pub review_id: String,
    pub repo: String,
    pub source_issue: u64,
    pub source_kind: ClosureSourceKind,
    pub reviewed_leaves: u64,
    pub has_rfc: bool,
    pub product_gaps: u64,
    pub production_items: u64,
    pub created_at_ms: i64,
}

/// One issue that follows up a closure review. Exported as telemetry, so it must never hold free
/// text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureFollowupSummary {
    pub repo: String,
    pub source_issue: u64,
    pub followup_issue: u64,
    pub wave: u64,
    pub resolution: ClosureFollowupResolution,
    pub gap_kind: ClosureGapKind,
    pub leaked_stage: LeakedStage,
    pub created_at_ms: i64,
}

/// Parameters of `observability.list_closure_reviews`.
pub type ListClosureReviewsParams = ListRefineAttemptsParams;

/// Parameters of `observability.list_closure_followups`.
pub type ListClosureFollowupsParams = ListRefineAttemptsParams;

/// Newest-first page of `observability.list_closure_reviews`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListClosureReviewsResult {
    pub cutoff_ms: i64,
    pub reviews: Vec<ClosureReviewSummary>,
    pub next_cursor: Option<String>,
}

/// Newest-first page of `observability.list_closure_followups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListClosureFollowupsResult {
    pub cutoff_ms: i64,
    pub followups: Vec<ClosureFollowupSummary>,
    pub next_cursor: Option<String>,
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

impl StreamMetrics {
    /// Occupancy so far. A configured window replaces the reported one, and zero is no window.
    pub fn live_occupancy(self, configured_window: Option<u64>) -> LiveOccupancy {
        let known = |window: Option<u64>| window.filter(|&tokens| tokens > 0);
        let context_window = known(configured_window).or(known(self.context_window_tokens));
        LiveOccupancy {
            peak_input_tokens: self.peak_input_tokens,
            context_window,
            compaction_count: self.compaction_count,
            peak_utilization_pct: self
                .peak_input_tokens
                .zip(context_window)
                .map(|(peak, window)| utilization_pct(peak, window)),
            ..LiveOccupancy::default()
        }
    }
}

fn utilization_pct(peak: u64, window: u64) -> u8 {
    let pct = u128::from(peak) * 100 / u128::from(window);
    u8::try_from(pct).map_or(100, |pct| pct.min(100))
}

/// What a harness process has done so far, apart from the tokens it billed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamActivity {
    /// `None` until a harness event or a loss is seen, like the two counts.
    pub usage_reporting: Option<UsageReporting>,
    pub assistant_turns: Option<u64>,
    pub tool_calls: Option<u64>,
    /// Whether the harness reported the result of its latest turn.
    pub result_observed: bool,
    /// Turns whose result was reported before any output was lost.
    pub clean_turns: u64,
    /// Whether output was dropped, unreadable or too long to scan.
    pub scanner_lost: bool,
}

/// Peak context occupancy and observed compactions of a running generation. The peak never drops
/// after a compaction, so it is not the current occupancy. Unknown values are absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveOccupancy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_count: Option<u64>,
    /// Whole percent of the window, rounded down and at most 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_utilization_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_reporting: Option<UsageReporting>,
    /// Main-thread assistant messages and tool calls observed. Lost output can hide more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
    /// Whole seconds from the start of the generation to this reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
}

impl LiveOccupancy {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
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
    /// Provider slug of a routed native launch, or `None` on a primary account and in rows
    /// recorded before providers were stored.
    #[serde(default)]
    pub provider: Option<String>,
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
    /// Set from the commit of the park, so also while the process is still exiting.
    #[serde(default)]
    pub park_disposition: Option<ParkDisposition>,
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn live_occupancy_prefers_the_configured_window_and_omits_unknown_values() {
        for (peak, reported, compactions, configured, expected) in [
            (None, None, None, None, json!({})),
            (None, None, None, Some(200), json!({"context_window": 200})),
            (None, None, Some(2), None, json!({"compaction_count": 2})),
            (
                None,
                Some(200),
                Some(0),
                None,
                json!({"context_window": 200, "compaction_count": 0}),
            ),
            (Some(50), None, None, None, json!({"peak_input_tokens": 50})),
            (
                Some(50),
                Some(0),
                None,
                Some(0),
                json!({"peak_input_tokens": 50}),
            ),
            (
                Some(50),
                Some(200),
                None,
                Some(0),
                json!({"peak_input_tokens": 50, "context_window": 200, "peak_utilization_pct": 25}),
            ),
            (
                Some(199),
                Some(1_000),
                None,
                Some(200),
                json!({"peak_input_tokens": 199, "context_window": 200, "peak_utilization_pct": 99}),
            ),
            (
                Some(u64::MAX),
                None,
                None,
                Some(1),
                json!({"peak_input_tokens": u64::MAX, "context_window": 1, "peak_utilization_pct": 100}),
            ),
            (
                Some(u64::MAX),
                None,
                None,
                Some(u64::MAX),
                json!({"peak_input_tokens": u64::MAX, "context_window": u64::MAX, "peak_utilization_pct": 100}),
            ),
        ] {
            let metrics = StreamMetrics {
                peak_input_tokens: peak,
                context_window_tokens: reported,
                compaction_count: compactions,
                ..StreamMetrics::default()
            };
            let live = metrics.live_occupancy(configured);
            assert_eq!(live.is_empty(), expected == json!({}));
            assert_eq!(serde_json::to_value(live).unwrap(), expected);
        }
    }
}
