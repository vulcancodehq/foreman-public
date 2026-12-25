use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr};

use crate::tracker::QuestionOwner;
use crate::types::ParseEnumError;

/// Process termination outcome of an implementer lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LaneExitOutcome {
    Exited { code: i32 },
    Signaled { signal: i32 },
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneExitDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<LaneResultQuestion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disagreements: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneResultQuestion {
    pub owner: QuestionOwner,
    pub question: String,
    pub options: Vec<String>,
    pub recommendation: String,
}

/// Reason a parked or stopped lane was resumed.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum LaneResumeReason {
    Conflict,
    CheckFailed,
    ReviewChangesRequested,
    Stalled,
    Manual,
    Retry,
}

impl LaneResumeReason {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Classification of a repository main-branch health failure.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum HealthFailureKind {
    Source,
    Infrastructure,
    Release,
}

impl HealthFailureKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Discriminated repository health status emitted on health transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HealthStatus {
    Passed,
    Pending,
    Missing,
    None,
    Failed {
        kind: HealthFailureKind,
        detail: String,
    },
}

/// Lifecycle state of a tracked release check or workflow.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum ReleaseLifecycleState {
    None,
    Pending,
    Missing,
    Passed,
    Failed,
}

impl ReleaseLifecycleState {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Category of an operator or coordinator notice.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum NoticeKind {
    Info,
    Warning,
    ActionRequired,
    Stall,
    Health,
    Release,
    RateLimit,
}

impl NoticeKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Evidence attached to an attention reason, with elapsed time measured at emission.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrAttentionEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_issues: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exited_issues: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
}

/// Bounded, sanitized evidence for a failed default-branch check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthIncidentSummary {
    pub fingerprint: String,
    pub repo: String,
    pub commit: String,
    pub kind: HealthFailureKind,
    pub checks: Vec<HealthIncidentCheck>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthIncidentCheck {
    pub name: String,
    pub issuer: String,
    pub state: String,
    pub run: Option<u64>,
    pub job: Option<u64>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualDefaultScenario {
    pub scenario: String,
    pub review_id: String,
    pub run: String,
    pub verdict: VisualScenarioVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<VisualDefaultFinding>,
    /// Findings of this scenario that are left out of `findings`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub findings_omitted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualDefaultFinding {
    pub severity: String,
    pub body: String,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualScenarioVerdict {
    Passed,
    Failed,
    Blocked,
    Inconclusive,
}
