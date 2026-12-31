//! Push event stream payloads emitted by `foremand` watchers.

use serde::{Deserialize, Serialize};
use strum::IntoStaticStr;
use uuid::Uuid;

use crate::capability::{LaneAccount, WorkflowFileGrant};
use crate::gates::GateStatus;
use crate::scheduler::PressureLevel;
use crate::types::PrAttentionReason;

mod payloads;

pub use self::payloads::*;

/// Discriminated union of watch events streamed to CLI and coordinator subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, IntoStaticStr)]
#[serde(tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum WatchEvent {
    LaneStarted {
        repo: String,
        issue: u64,
        attempt_id: Uuid,
        account: LaneAccount,
        ts_unix: i64,
    },
    LaneExited {
        repo: String,
        issue: u64,
        attempt_id: Uuid,
        exit: LaneExitOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        #[serde(default, flatten)]
        details: Box<LaneExitDetails>,
        ts_unix: i64,
    },
    LaneParkedArmed {
        repo: String,
        issue: u64,
        attempt_id: Uuid,
        pr_number: u64,
        ts_unix: i64,
    },
    LaneResumed {
        repo: String,
        issue: u64,
        attempt_id: Uuid,
        reason: LaneResumeReason,
        ts_unix: i64,
    },
    /// The workflow authority that an issue's `touches` or a resumed lane's stored grants led to.
    WorkflowScopeDecided {
        repo: String,
        issue: u64,
        attempt_id: Uuid,
        granted: Vec<WorkflowFileGrant>,
        refused: Vec<WorkflowRefusal>,
        /// Set when the whole host was refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<WorkflowRefusalReason>,
        ts_unix: i64,
    },
    LaneStalled {
        repo: String,
        issue: u64,
        attempt: u32,
        minutes: u64,
        limit: u64,
        ts_unix: i64,
    },
    LaneOverdue {
        repo: String,
        issue: u64,
        attempt: u32,
        minutes: u64,
        bound_minutes: f64,
        p90_minutes: f64,
        samples: u64,
        multiple: f64,
        pr: Option<u64>,
        command_running: Option<bool>,
        ts_unix: i64,
    },
    QueuedLaunchHeld {
        repo: String,
        issue: u64,
        blocker: u64,
        reason: String,
        ts_unix: i64,
    },
    QueuedLaunchFired {
        repo: String,
        issue: u64,
        blocker: u64,
        pid: Option<u32>,
        status: String,
        ts_unix: i64,
    },
    PrOpened {
        repo: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        pr_number: u64,
        #[serde(default)]
        issues: Vec<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default)]
        armed: bool,
        head_sha: String,
        ts_unix: i64,
    },
    PrLinked {
        repo: String,
        pr_number: u64,
        issues: Vec<u64>,
        head_sha: String,
        ts_unix: i64,
    },
    PrMerged {
        repo: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        pr_number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        merge_sha: Option<String>,
        ts_unix: i64,
    },
    PrConflictDetected {
        repo: String,
        pr_number: u64,
        base_sha: String,
        head_sha: String,
        ts_unix: i64,
    },
    PrAttentionChanged {
        repo: String,
        pr_number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<PrAttentionReason>,
        #[serde(flatten, default)]
        evidence: Box<PrAttentionEvidence>,
        ts_unix: i64,
    },
    ApprovalArmed {
        repo: String,
        pr_number: u64,
        issue: u64,
        ts_unix: i64,
    },
    GateCleared {
        repo: String,
        issue: u64,
        gate: String,
        ts_unix: i64,
    },
    BecameReady {
        repo: String,
        issue: u64,
        ts_unix: i64,
    },
    RefinableChanged {
        repo: String,
        issues: Vec<u64>,
        candidates: Vec<u64>,
        ts_unix: i64,
    },
    Paused {
        repo: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        ts_unix: i64,
    },
    Resumed {
        repo: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        ts_unix: i64,
    },
    CheckFailed {
        repo: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pr_number: Option<u64>,
        check_name: String,
        head_sha: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gates: Vec<GateStatus>,
        ts_unix: i64,
    },
    ChecksPassed {
        repo: String,
        #[serde(alias = "pr")]
        pr_number: u64,
        head_sha: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gates: Vec<GateStatus>,
        ts_unix: i64,
    },
    PrHeadChanged {
        repo: String,
        #[serde(alias = "pr")]
        pr_number: u64,
        previous_head_sha: String,
        head_sha: String,
        ts_unix: i64,
    },
    PrClosed {
        repo: String,
        #[serde(alias = "pr")]
        pr_number: u64,
        head_sha: String,
        ts_unix: i64,
    },
    PrBaseChanged {
        repo: String,
        #[serde(alias = "pr")]
        pr_number: u64,
        base_ref: String,
        ts_unix: i64,
    },
    PrBehind {
        repo: String,
        #[serde(alias = "pr")]
        pr_number: u64,
        head_sha: String,
        base_sha: String,
        ts_unix: i64,
    },
    ReviewChangesRequested {
        repo: String,
        pr_number: u64,
        round: u32,
        /// This and the next two come only from a review that the reviewer App wrote.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed_lines: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_growth: Option<DiffGrowth>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oscillation_warning: Option<OscillationWarning>,
        ts_unix: i64,
    },
    HealthChanged {
        repo: String,
        status: HealthStatus,
        #[serde(default)]
        commit: String,
        #[serde(default)]
        pr: Option<u64>,
        #[serde(default = "source_failure_kind")]
        kind: HealthFailureKind,
        #[serde(default)]
        recovered: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incident: Option<Box<HealthIncidentSummary>>,
        ts_unix: i64,
    },
    ReleaseChanged {
        repo: String,
        #[serde(alias = "state")]
        status: ReleaseLifecycleState,
        #[serde(default)]
        commit: String,
        #[serde(default)]
        pr: Option<u64>,
        #[serde(default = "release_failure_kind")]
        kind: HealthFailureKind,
        #[serde(default)]
        recovered: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incident: Option<Box<HealthIncidentSummary>>,
        ts_unix: i64,
    },
    PrCheckStarted {
        repo: String,
        pr_number: u64,
        head_sha: String,
        pid: u32,
        ts_unix: i64,
    },
    PrCheckHeld {
        repo: String,
        pr_number: u64,
        head_sha: String,
        reason: String,
        ts_unix: i64,
    },
    VisualQaStarted {
        repo: String,
        pr_number: u64,
        head_sha: String,
        pid: u32,
        ts_unix: i64,
    },
    VisualQaResult {
        repo: String,
        pr_number: u64,
        head_sha: String,
        status: String,
        reason: Option<String>,
        ts_unix: i64,
    },
    VisualDefaultResult {
        repo: String,
        commit: String,
        pr: u64,
        status: String,
        scenarios: Vec<VisualDefaultScenario>,
        run_id: String,
        reason: Option<String>,
        ts_unix: i64,
    },
    VisualQaHeld {
        repo: String,
        pr_number: u64,
        head_sha: String,
        reason: String,
        ts_unix: i64,
    },
    AcceptanceGateHeld {
        repo: String,
        pr_number: u64,
        head_sha: String,
        conclusion: String,
        reasons: Vec<String>,
        ts_unix: i64,
    },
    NoticeEmitted {
        repo: String,
        notice_id: String,
        kind: NoticeKind,
        message: String,
        ts_unix: i64,
    },
    RateLimitAlert {
        resource: String,
        remaining: u64,
        reset_unix: i64,
        ts_unix: i64,
    },
    HostPressureChanged {
        level: PressureLevel,
        free_ratio: f64,
        swap_used_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        ts_unix: i64,
    },
}

const fn source_failure_kind() -> HealthFailureKind {
    HealthFailureKind::Source
}

const fn release_failure_kind() -> HealthFailureKind {
    HealthFailureKind::Release
}

impl WatchEvent {
    /// Returns the event timestamp in Unix seconds.
    pub const fn ts_unix(&self) -> i64 {
        match self {
            Self::LaneStarted { ts_unix, .. }
            | Self::LaneExited { ts_unix, .. }
            | Self::LaneParkedArmed { ts_unix, .. }
            | Self::LaneResumed { ts_unix, .. }
            | Self::WorkflowScopeDecided { ts_unix, .. }
            | Self::LaneStalled { ts_unix, .. }
            | Self::LaneOverdue { ts_unix, .. }
            | Self::QueuedLaunchHeld { ts_unix, .. }
            | Self::QueuedLaunchFired { ts_unix, .. }
            | Self::PrOpened { ts_unix, .. }
            | Self::PrLinked { ts_unix, .. }
            | Self::PrMerged { ts_unix, .. }
            | Self::PrConflictDetected { ts_unix, .. }
            | Self::PrAttentionChanged { ts_unix, .. }
            | Self::ApprovalArmed { ts_unix, .. }
            | Self::GateCleared { ts_unix, .. }
            | Self::BecameReady { ts_unix, .. }
            | Self::RefinableChanged { ts_unix, .. }
            | Self::Paused { ts_unix, .. }
            | Self::Resumed { ts_unix, .. }
            | Self::CheckFailed { ts_unix, .. }
            | Self::ChecksPassed { ts_unix, .. }
            | Self::PrHeadChanged { ts_unix, .. }
            | Self::PrClosed { ts_unix, .. }
            | Self::PrBaseChanged { ts_unix, .. }
            | Self::PrBehind { ts_unix, .. }
            | Self::ReviewChangesRequested { ts_unix, .. }
            | Self::HealthChanged { ts_unix, .. }
            | Self::ReleaseChanged { ts_unix, .. }
            | Self::PrCheckStarted { ts_unix, .. }
            | Self::PrCheckHeld { ts_unix, .. }
            | Self::VisualQaStarted { ts_unix, .. }
            | Self::VisualQaResult { ts_unix, .. }
            | Self::VisualDefaultResult { ts_unix, .. }
            | Self::VisualQaHeld { ts_unix, .. }
            | Self::AcceptanceGateHeld { ts_unix, .. }
            | Self::NoticeEmitted { ts_unix, .. }
            | Self::RateLimitAlert { ts_unix, .. }
            | Self::HostPressureChanged { ts_unix, .. } => *ts_unix,
        }
    }

    /// Returns the snake_case event type discriminant matching the JSON `type` tag.
    pub fn kind_str(&self) -> &'static str {
        self.into()
    }
}

#[cfg(test)]
mod tests;
