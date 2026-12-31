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

/// A requested or stored workflow path that got no grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRefusal {
    pub path: String,
    pub reason: WorkflowRefusalReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRefusalReason {
    /// Not one exact workflow file: a glob, a `path#symbol` or a nested path, for example.
    InvalidPath,
    TooManyPaths,
    PathDenied,
    PathNotAllowed,
    Tier2RequiresPrOnly,
    /// The host now allows only a higher tier than the lane was granted.
    TierRaised,
    RelayPolicyUnavailable,
    /// The relay's policy does not list the repository.
    PublicationDisabled,
    /// The broker's `workflow_app` does not cover the repository.
    WorkflowAppMissing,
    BrokerNotReady,
    RelayNotReady,
    ReviewerNotReady,
    QaNotReady,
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

/// How closely blocking findings of consecutive heads match, from the closest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurrenceGranularity {
    /// The reviewer linked a finding to the one that it raises again.
    Lineage,
    /// Nearby lines of one file.
    Hotspot,
    /// Anywhere in one file.
    File,
}

/// Blocking findings that keep coming back on new heads, so the fixes may be oscillating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OscillationWarning {
    /// Consecutive whole-PR reviews of different heads, this one included. At least 2.
    pub consecutive_heads: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granularity: Option<RecurrenceGranularity>,
    /// The recurring findings of this review.
    pub finding_ids: Vec<String>,
    pub paths: Vec<String>,
    pub reason: String,
}

/// How the PR's changed lines grew since the first completed whole-PR review after the last
/// approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffGrowth {
    pub initial_lines: u64,
    pub current_lines: u64,
    pub delta_lines: i64,
    pub growth_pct: i64,
}

impl DiffGrowth {
    /// `None` without a positive `initial_lines` to compare with.
    pub fn between(initial_lines: u64, current_lines: u64) -> Option<Self> {
        let saturated = |value: i128| {
            i64::try_from(value).unwrap_or(if value < 0 { i64::MIN } else { i64::MAX })
        };
        let delta = i128::from(current_lines) - i128::from(initial_lines);
        Some(Self {
            initial_lines,
            current_lines,
            delta_lines: saturated(delta),
            growth_pct: saturated((delta * 100).checked_div(i128::from(initial_lines))?),
        })
    }
}

const LOOP_METADATA_PREFIX: &str = "<!-- pair-review-loop:v1 ";
const LOOP_METADATA_SUFFIX: &str = " -->";
const MAX_LOOP_METADATA_BYTES: usize = 4 * 1024;

/// What a Pair review tells the coordinator about its loop, on the last line of the review body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLoopMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_growth: Option<DiffGrowth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oscillation_warning: Option<OscillationWarning>,
}

impl ReviewLoopMetadata {
    /// Leaves out the finding IDs and paths when they do not fit. `None` when there is nothing to
    /// tell.
    pub fn marker(mut self) -> Option<String> {
        if self == Self::default() {
            return None;
        }
        let render = |metadata: &Self| {
            let json = serde_json::to_string(metadata).ok()?;
            let json = json.replace('<', "\\u003c").replace('>', "\\u003e");
            let marker = format!("{LOOP_METADATA_PREFIX}{json}{LOOP_METADATA_SUFFIX}");
            (marker.len() <= MAX_LOOP_METADATA_BYTES).then_some(marker)
        };
        render(&self).or_else(|| {
            let warning = self.oscillation_warning.as_mut()?;
            warning.finding_ids.clear();
            warning.paths.clear();
            render(&self)
        })
    }

    /// Reads only the last line, which the daemon writes: the text above it can quote the PR.
    /// The caller must have checked who wrote the review.
    pub fn parse(body: &str) -> Option<Self> {
        let line = body.trim_end().lines().next_back()?;
        if line.len() > MAX_LOOP_METADATA_BYTES {
            return None;
        }
        let json = line
            .strip_prefix(LOOP_METADATA_PREFIX)?
            .strip_suffix(LOOP_METADATA_SUFFIX)?;
        serde_json::from_str(json).ok().filter(Self::is_consistent)
    }

    fn is_consistent(&self) -> bool {
        let growth = self.diff_growth.is_none_or(|growth| {
            DiffGrowth::between(growth.initial_lines, growth.current_lines) == Some(growth)
                && self.changed_lines == Some(growth.current_lines)
        });
        let warning = self.oscillation_warning.as_ref();
        growth && warning.is_none_or(|warning| warning.consecutive_heads >= 2)
    }
}
