//! Founder-only GitHub tracker mutation RPC contracts (`tracker.*`) shared by
//! `foreman-cli` and `foremand`.

use serde::{Deserialize, Serialize};

use crate::admin::{AuthorityAction, AuthorityCheckResult};
use crate::observability::{ClosureGapKind, LeakedStage};
use crate::types::LaneState;
use crate::wire_enum;

/// Local or cross-repository issue blocker target (`<n>` or `<owner/repo>#<n>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockerRef {
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

wire_enum!(
    /// Authority owner of a `### Decision needed` question.
    "kebab-case",
    pub enum QuestionOwner {
        Founder,
        Coordinator,
        Investigation,
    }
);

wire_enum!(
    /// Author recorded on a `### Decision` entry.
    "kebab-case",
    pub enum DecisionAuthor {
        Founder,
        Coordinator,
    }
);

wire_enum!(
    /// Required filing rationale for `issue-write --create`.
    "kebab-case",
    pub enum FilingBasis {
        Blocking,
        FounderRequest,
    }
);

/// Whether a target tracker is configured with `.github/foreman.yml`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrackerKind {
    #[default]
    Managed,
    Unmanaged,
}

impl TrackerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Unmanaged => "unmanaged",
        }
    }
}

impl std::fmt::Display for TrackerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TrackerKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::from_value(serde_json::Value::String(s.to_owned()))
            .map_err(|_| format!("invalid TrackerKind: {s:?}"))
    }
}

wire_enum!(
    /// Canonical issue open/closed state reported in tracker responses.
    "lowercase",
    pub enum TrackerIssueState {
        Open,
        Closed,
    }
);

/// Optional create-time linkage: none, existing blocker, or prerequisite holding a target issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum IssueLinkage {
    #[default]
    None,
    BlockedBy {
        blocker: BlockerRef,
    },
    PrerequisiteOf {
        issue: u64,
        reason: String,
    },
}

/// Discriminated owner + required founder authority basis for `AppendQuestion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "owner", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AppendQuestionTarget {
    Founder { basis: AuthorityBasis },
    Coordinator,
    Investigation,
}

impl AppendQuestionTarget {
    pub const fn owner(self) -> QuestionOwner {
        match self {
            Self::Founder { .. } => QuestionOwner::Founder,
            Self::Coordinator => QuestionOwner::Coordinator,
            Self::Investigation => QuestionOwner::Investigation,
        }
    }
}

/// Authority basis supplied by a caller: direct founder session or delegated action class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AuthorityBasis {
    Founder,
    Action { action: AuthorityAction },
}

/// Authority evaluation outcome included in tracker mutation responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum TrackerAuthorityView {
    FounderInSession,
    Delegated { check: AuthorityCheckResult },
}

/// Founder notice suggested by a tracker mutation (scope amendment or product choice).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackerFounderNotice {
    pub key: String,
    pub message: String,
}

/// Closure mode for `tracker.issue_write` (`--close`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum IssueCloseMode {
    MergedPr {
        merged_pr: u64,
    },
    CompletedEpic,
    NotPlanned {
        decision: String,
        basis: AuthorityBasis,
    },
    Duplicate {
        duplicate_of: u64,
        decision: String,
        basis: AuthorityBasis,
    },
}

/// Discriminated operation performed by `tracker.issue_write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum IssueWriteOp {
    Create {
        basis: FilingBasis,
        title: String,
        issue_type: String,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        milestone: Option<String>,
        #[serde(default)]
        linkage: IssueLinkage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remediation_for: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gap_kind: Option<ClosureGapKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leaked_stage: Option<LeakedStage>,
        body: String,
    },
    CreateEpic {
        basis: FilingBasis,
        title: String,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        milestone: Option<String>,
        body: String,
    },
    CreateUnmanaged {
        basis: FilingBasis,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue_type: Option<String>,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        milestone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_by: Option<BlockerRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<u64>,
        body: String,
    },
    Edit {
        issue: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_revision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_label: Option<String>,
        #[serde(default)]
        set_labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        milestone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_blocked_by: Option<BlockerRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_blocked_by: Option<BlockerRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_sub_issue: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gap_kind: Option<ClosureGapKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leaked_stage: Option<LeakedStage>,
    },
    AppendDecision {
        issue: u64,
        by: DecisionAuthor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_revision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_label: Option<String>,
    },
    AppendQuestion {
        issue: u64,
        target: AppendQuestionTarget,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_revision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_label: Option<String>,
    },
    MigrateQuestion {
        issue: u64,
        heading: String,
        question: String,
        owner: QuestionOwner,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_revision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_label: Option<String>,
    },
    Close {
        issue: u64,
        close_mode: IssueCloseMode,
    },
    ReclassifyAgent {
        issue: u64,
        decision: String,
        basis: AuthorityBasis,
    },
}

/// Request parameters for `tracker.issue_write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueWriteParams {
    pub repo: String,
    #[serde(default)]
    pub dry_run: bool,
    pub op: IssueWriteOp,
}

wire_enum!(
    /// Terminal outcome of `tracker.issue_write`.
    "kebab-case",
    pub enum IssueWriteAction {
        Appended,
        AlreadyRecorded,
        Edited,
        Created,
        AlreadyClosed,
        Reclassified,
        AlreadyAgent,
        Closed,
        Refused,
        Uncertain,
        Failed,
    }
);

wire_enum!(
    "kebab-case",
    pub enum BodyWriteStep {
        Written,
        Present,
        Failed,
    }
);

pub use BodyWriteStep as DecideBodyStep;
pub use BodyWriteStep as HoldBodyStep;
pub use BodyWriteStep as IssueWriteBodyStep;

wire_enum!(
    /// Gate-label step state for `tracker.issue_write`.
    "kebab-case",
    pub enum IssueWriteGateStep {
        Added,
        Removed,
        Absent,
        Kept,
        Failed,
    }
);

/// Step breakdown for guarded body + gate mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueWriteSteps {
    pub body: IssueWriteBodyStep,
    pub gate: IssueWriteGateStep,
}

/// Structured response for `tracker.issue_write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueWriteResult {
    pub dry_run: bool,
    pub repo: String,
    pub action: IssueWriteAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracker: Option<TrackerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<TrackerAuthorityView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_after: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<IssueWriteSteps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub founder_notices: Vec<TrackerFounderNotice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_ops: Vec<String>,
}

/// Request parameters for `tracker.decide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideParams {
    pub repo: String,
    pub issue: u64,
    pub question: String,
    pub summary: String,
    pub body: String,
    pub basis: AuthorityBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal status of `tracker.decide`.
    "kebab-case",
    pub enum DecideStatus {
        Answered,
        AlreadyAnswered,
        AnsweredGateKept,
        Refused,
        Partial,
        Failed,
    }
);

wire_enum!(
    /// Decision-gate label step state for `tracker.decide`.
    "kebab-case",
    pub enum DecideGateStep {
        Removed,
        Absent,
        Kept,
        Failed,
    }
);

/// Step breakdown for `tracker.decide`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideSteps {
    pub body: DecideBodyStep,
    pub gate: DecideGateStep,
}

/// Structured response for `tracker.decide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideResult {
    pub dry_run: bool,
    pub repo: String,
    pub issue: u64,
    pub status: DecideStatus,
    pub steps: DecideSteps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_after: Option<String>,
    #[serde(default)]
    pub remaining: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<TrackerAuthorityView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub founder_notice: Option<TrackerFounderNotice>,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// Request parameters for `tracker.hold`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldParams {
    pub repo: String,
    pub issue: u64,
    pub until: u64,
    pub reason: String,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal status of `tracker.hold`.
    "kebab-case",
    pub enum HoldStatus {
        Held,
        AlreadyHeld,
        Refused,
        Partial,
        Failed,
    }
);

wire_enum!(
    /// Blocked-by link step state for `tracker.hold`.
    "kebab-case",
    pub enum HoldLinkStep {
        Present,
        Added,
        Failed,
    }
);

/// Step breakdown for `tracker.hold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldSteps {
    pub link: HoldLinkStep,
    pub body: HoldBodyStep,
}

/// Compact hold summary attached to prerequisite `issue-write --create` responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldSummary {
    pub status: HoldStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    pub steps: HoldSteps,
}

/// Structured response for `tracker.hold`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldResult {
    pub dry_run: bool,
    pub repo: String,
    pub status: HoldStatus,
    pub issue: u64,
    pub until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    pub steps: HoldSteps,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// Request parameters for `tracker.pr_close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrCloseParams {
    pub repo: String,
    pub pr: u64,
    pub basis: AuthorityBasis,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal outcome of `tracker.pr_close`.
    "kebab-case",
    pub enum PrCloseAction {
        Closed,
        Refused,
        Failed,
    }
);

/// Structured response for `tracker.pr_close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrCloseResult {
    pub dry_run: bool,
    pub repo: String,
    pub pr: u64,
    pub action: PrCloseAction,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<TrackerAuthorityView>,
    #[serde(default)]
    pub disarmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_heading: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_ops: Vec<String>,
}

/// Request parameters for `tracker.pr_ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrReadyParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal outcome of `tracker.pr_ready`.
    "kebab-case",
    pub enum PrReadyAction {
        Ready,
        Skipped,
        Refused,
        Failed,
    }
);

/// Structured response for `tracker.pr_ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrReadyResult {
    pub dry_run: bool,
    pub repo: String,
    pub pr: u64,
    pub action: PrReadyAction,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_ops: Vec<String>,
}

/// Whether `tracker.rearm` requires positive local lane ownership or explicitly confirms an
/// unlinked pull request (wire representation: JSON boolean `confirm_unlinked`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum ConfirmUnlinked {
    #[default]
    RequireLinked,
    Confirmed,
}

impl From<bool> for ConfirmUnlinked {
    fn from(confirmed: bool) -> Self {
        if confirmed {
            Self::Confirmed
        } else {
            Self::RequireLinked
        }
    }
}

impl From<ConfirmUnlinked> for bool {
    fn from(mode: ConfirmUnlinked) -> Self {
        matches!(mode, ConfirmUnlinked::Confirmed)
    }
}

impl ConfirmUnlinked {
    pub const fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }
}

/// Request parameters for `tracker.rearm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RearmParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default)]
    pub environment_resolved: bool,
    #[serde(default)]
    pub performance_measured: bool,
    #[serde(default)]
    pub confirm_unlinked: ConfirmUnlinked,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Per-PR outcome of `tracker.rearm`.
    "kebab-case",
    pub enum RearmAction {
        Armed,
        Skipped,
        Refused,
    }
);

/// Per-PR evaluation record for `tracker.rearm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RearmEntry {
    pub dry_run: bool,
    pub pr: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub action: RearmAction,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_op: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrBatchResult<T> {
    pub repo: String,
    pub results: Vec<T>,
    pub exit_code: i32,
}

pub type RearmResult = PrBatchResult<RearmEntry>;
pub type DisarmResult = PrBatchResult<DisarmEntry>;

/// Request parameters for `tracker.disarm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisarmParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_conflict: Option<u64>,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Per-PR outcome of `tracker.disarm`.
    "kebab-case",
    pub enum DisarmAction {
        Disarmed,
        Skipped,
        Refused,
    }
);

/// Per-PR evaluation record for `tracker.disarm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisarmEntry {
    pub dry_run: bool,
    pub pr: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<u64>,
    pub action: DisarmAction,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_op: Option<String>,
}

/// Request parameters for `tracker.retire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireParams {
    pub repo: String,
    pub issue: u64,
    pub basis: AuthorityBasis,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal outcome of `tracker.retire`.
    "kebab-case",
    pub enum RetireAction {
        Retired,
        Refused,
    }
);

/// Structured response for `tracker.retire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireResult {
    pub repo: String,
    pub issue: u64,
    pub action: RetireAction,
    pub dry_run: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<TrackerAuthorityView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_state: Option<LaneState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    #[serde(default)]
    pub stopped_active_lane: bool,
}

/// Discriminated mode for `tracker.design`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum DesignMode {
    Report,
    File {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basis: Option<AuthorityBasis>,
    },
    Adopt {
        adopt_issue: u64,
        basis: AuthorityBasis,
    },
}

/// Request parameters for `tracker.design`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignParams {
    pub repo: String,
    pub product: u64,
    pub mode: DesignMode,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal outcome of `tracker.design`.
    "kebab-case",
    pub enum DesignAction {
        Reported,
        Created,
        Adopted,
        RelationAdded,
        AlreadyFiled,
        Refused,
        Uncertain,
        Failed,
    }
);

/// Existing design issue summary reported by `tracker.design`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignIssueView {
    pub number: u64,
    pub state: TrackerIssueState,
    pub blocks_product: bool,
    pub trusted: bool,
}

/// Planned `## Foreman` lane spec for a new or adopted design issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignLaneView {
    pub base: String,
    pub touches: Vec<String>,
    pub reads: Vec<String>,
    pub resources: Vec<String>,
    pub run_surface: String,
    pub refreshed_at: String,
}

/// Preview metadata for a newly created design issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignWouldCreate {
    pub title: String,
    pub issue_type: String,
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    pub lane: DesignLaneView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum DesignEligibility {
    Eligible,
    Ineligible,
}

impl From<bool> for DesignEligibility {
    fn from(eligible: bool) -> Self {
        if eligible {
            Self::Eligible
        } else {
            Self::Ineligible
        }
    }
}

impl From<DesignEligibility> for bool {
    fn from(eligibility: DesignEligibility) -> Self {
        eligibility == DesignEligibility::Eligible
    }
}

/// Structured response for `tracker.design`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignResult {
    pub version: u8,
    pub repo: String,
    pub product: u64,
    pub action: DesignAction,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_issue: Option<u64>,
    #[serde(default)]
    pub in_flight: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<TrackerAuthorityView>,
    pub configured: bool,
    #[serde(rename = "eligible")]
    pub eligibility: DesignEligibility,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub design_issues: Vec<DesignIssueView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_directory: Option<String>,
    #[serde(default)]
    pub scenarios: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_create: Option<DesignWouldCreate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_ops: Vec<String>,
}

/// Discriminated destination target for `tracker.issue_intake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum IssueIntakeTarget {
    Create {
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue_type: Option<String>,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        milestone: Option<String>,
        #[serde(default)]
        tracker: TrackerKind,
    },
    Existing {
        existing: u64,
    },
}

/// Request parameters for `tracker.issue_intake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueIntakeParams {
    pub repo: String,
    pub subject: u64,
    pub destination: String,
    pub key: String,
    pub action: AuthorityAction,
    pub target: IssueIntakeTarget,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Terminal outcome of `tracker.issue_intake`.
    "kebab-case",
    pub enum IssueIntakeAction {
        Completed,
        AlreadyLinked,
        Refused,
        Partial,
        Uncertain,
        Failed,
    }
);

wire_enum!(
    /// Creation phase outcome for `tracker.issue_intake`.
    "kebab-case",
    pub enum IssueIntakeCreation {
        Planned,
        Created,
        Reused,
        Uncertain,
    }
);

/// Candidate matching issue returned when an intake marker is ambiguous or closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueIntakeCandidate {
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub state: TrackerIssueState,
}

/// Structured response for `tracker.issue_intake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueIntakeResult {
    pub dry_run: bool,
    pub source_repo: String,
    pub source_issue: u64,
    pub destination: String,
    pub action: IssueIntakeAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<AuthorityCheckResult>,
    pub link_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation: Option<IssueIntakeCreation>,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<IssueIntakeCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_ops: Vec<String>,
    pub exit_code: i32,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn design_result_preserves_boolean_json_fields() {
        for (eligible, eligibility) in [
            (true, DesignEligibility::Eligible),
            (false, DesignEligibility::Ineligible),
        ] {
            let wire = json!({
                "version": 1,
                "repo": "acme/app",
                "product": 7,
                "action": "reported",
                "dry_run": !eligible,
                "in_flight": eligible,
                "configured": true,
                "eligible": eligible,
                "reasons": [],
                "design_issues": [],
                "scenarios": []
            });
            let decoded: DesignResult = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(decoded.eligibility, eligibility);
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn tracker_protocol_roundtrips_and_rejects_unknown_fields() {
        let req = IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: true,
            op: IssueWriteOp::AppendDecision {
                issue: 7,
                by: DecisionAuthor::Founder,
                summary: Some("Use option A".into()),
                body: "Chosen for simplicity.".into(),
                expect_revision: None,
                add_label: None,
                remove_label: Some("needs: decision".into()),
            },
        };
        let encoded = serde_json::to_value(&req).unwrap();
        let decoded: IssueWriteParams = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, req);

        let valid_close = json!({
            "repo": "acme/app",
            "op": {
                "mode": "close",
                "issue": 1,
                "close_mode": { "kind": "completed-epic" }
            }
        });
        assert!(serde_json::from_value::<IssueWriteParams>(valid_close).is_ok());

        let unknown_op_field = json!({
            "repo": "acme/app",
            "op": {
                "mode": "close",
                "issue": 1,
                "close_mode": { "kind": "completed-epic" },
                "extra_unknown": true
            }
        });
        assert!(serde_json::from_value::<IssueWriteParams>(unknown_op_field).is_err());

        let create = |basis: &str| {
            json!({
                "repo": "acme/app",
                "op": {
                    "mode": "create", "basis": basis, "title": "t", "issue_type": "Bug", "body": "b"
                }
            })
        };
        assert!(serde_json::from_value::<IssueWriteParams>(create("blocking")).is_ok());
        assert!(serde_json::from_value::<IssueWriteParams>(create("incident")).is_err());
        let mut bound = create("blocking");
        bound["op"]["incident"] = json!({ "fingerprint": "f", "key": "k" });
        assert!(serde_json::from_value::<IssueWriteParams>(bound).is_err());

        assert!(
            serde_json::from_value::<DecideParams>(json!({
                "repo": "acme/app",
                "issue": 1,
                "question": "Q1",
                "summary": "ok",
                "body": "ok",
                "basis": { "kind": "founder" },
                "reland": 123
            }))
            .is_err()
        );
    }
}
