use foreman_protocol::observability::ReviewPhases;
use foreman_protocol::{CapClaims, HarnessKind, LaneAccount, ParseEnumError, wire_enum};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::decision::LoopDecision;
use crate::split::ModeSelection;
use crate::store::PRIMARY_REVIEWER;

pub(crate) fn primary_reviewer_id() -> String {
    PRIMARY_REVIEWER.to_owned()
}

wire_enum!(
    "snake_case",
    pub enum JobKind {
        Review,
        Discuss,
    }
);
wire_enum!(
    "snake_case",
    pub enum ReviewScope {
        Full,
        FollowUp,
        NewLoop,
        Rebase,
        CiFix,
        Discuss,
    }
);
wire_enum!(
    "snake_case",
    pub enum JobState {
        Queued,
        Running,
        Completed,
        Failed,
        Stale,
        Cancelled,
    }
);
wire_enum!(
    "snake_case",
    pub enum ReviewVerdict {
        Approve,
        RequestChanges,
        Comment,
    }
);
wire_enum!(
    "snake_case",
    pub enum FindingDisposition {
        Fix,
        Discuss,
        Withdrawn,
        Maintained,
        Resolved,
    }
);
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    strum::IntoStaticStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>)]
pub enum FindingSeverity {
    #[serde(alias = "advisory", alias = "question")]
    Low,
    Medium,
    #[serde(alias = "blocking")]
    High,
    Blocker,
}

impl FindingSeverity {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

wire_enum!(
    "snake_case",
    pub enum FindingCategory {
        Defect,
        Divergence,
    }
);
wire_enum!(
    "snake_case",
    pub enum DiscussionActor {
        Implementer,
        Reviewer,
    }
);
wire_enum!(
    "snake_case",
    pub enum PerformanceVerdict {
        Passed,
        Staged,
        None,
        Failed,
        Blocked,
        Inconclusive,
    }
);
wire_enum!(
    "snake_case",
    pub enum CandidateDecision {
        Kept,
        Duplicate,
        Rejected,
    }
);

impl JobState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Stale | Self::Cancelled
        )
    }
}

const fn uncategorized() -> FindingCategory {
    FindingCategory::Defect
}

impl FindingSeverity {
    /// Whether the finding must be fixed before the PR is approved.
    pub fn requests_changes(self) -> bool {
        self >= Self::Medium
    }
}

impl FindingDisposition {
    pub const fn closes(self) -> bool {
        matches!(self, Self::Resolved | Self::Withdrawn)
    }
}

impl ReviewScope {
    /// How many reviews a loop allows of a scope that checks only what changed after an approval.
    /// Approving ones do not spend a round, so they need a limit of their own.
    pub const fn after_approval_limit(self) -> Option<u32> {
        match self {
            Self::CiFix => Some(2),
            Self::Rebase => Some(3),
            _ => None,
        }
    }
}

impl ReviewVerdict {
    pub const fn github_review_event(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
            Self::Comment => "COMMENT",
        }
    }

    pub const fn github_check_conclusion(self) -> &'static str {
        match self {
            Self::Approve => "success",
            Self::RequestChanges => "action_required",
            Self::Comment => "neutral",
        }
    }
}

impl PerformanceVerdict {
    pub const fn is_passing(self) -> bool {
        matches!(self, Self::Passed | Self::Staged | Self::None)
    }

    pub const fn is_obligation_passing(self) -> bool {
        matches!(self, Self::Passed | Self::Staged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFinding {
    /// `<round>.<index>`, assigned by the daemon.
    pub id: String,
    pub severity: FindingSeverity,
    /// Absent from rounds stored before findings had a category.
    #[serde(default = "uncategorized")]
    pub category: FindingCategory,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub title: String,
    pub body: String,
    /// The earlier finding that this one raises again.
    #[serde(default)]
    pub previous: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingResolution {
    pub finding: String,
    pub disposition: FindingDisposition,
    pub reply: String,
}

/// A resolution, and where the finding that it names is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledFinding {
    pub round: u32,
    pub finding_id: String,
    pub resolution: FindingResolution,
    /// The ID that the decision is stored under.
    pub turn_id: String,
}

/// The verifier's decision on a candidate finding of a split review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedCandidate {
    /// `<concern>.<n>`: the reviewer of the concern reported it as its `n`th finding.
    pub id: String,
    pub decision: CandidateDecision,
    pub reason: String,
    /// The position in `findings`, from 1, of the finding that a kept or duplicate candidate became.
    pub merged_into: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobPayload {
    pub findings: Vec<ReviewFinding>,
    pub resolutions: Vec<FindingResolution>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub decision: Option<LoopDecision>,
    /// The decisions in `resolutions` that are not on GitHub yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_replies: Vec<PendingReply>,
    /// How a review of the whole PR ran, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<ModeSelection>,
    /// Additions plus deletions of the whole PR at the reviewed head. A retry that keeps an earlier
    /// mode still measures them again, so they can differ from the lines in `review_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<VerifiedCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performance: Option<PerformanceRecord>,
}

impl JobPayload {
    /// Accepts legacy results stored as a bare array of findings.
    pub fn parse(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str::<Vec<ReviewFinding>>(json)
            .map(|findings| Self {
                findings,
                ..Self::default()
            })
            .or_else(|_| serde_json::from_str(json))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReply {
    /// Marks the posted comment. Nobody can know this random ID before the comment exists, so a match
    /// proves that the reply was posted.
    pub turn_id: String,
    pub round: u32,
    pub finding_id: String,
    /// What `resolutions` calls the finding.
    pub finding: String,
    /// When the first attempt began that may have posted the reply.
    #[serde(default)]
    pub sent_at: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ReplyOutcome {
    Posted,
    /// It is certainly not on the PR.
    NotPosted(String),
    /// Nothing more is known about whether it was posted.
    Unclear(String),
}

impl PendingReply {
    pub fn of(settled: &SettledFinding) -> Self {
        Self {
            turn_id: settled.turn_id.clone(),
            round: settled.round,
            finding_id: settled.finding_id.clone(),
            finding: settled.resolution.finding.clone(),
            sent_at: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoopRound {
    pub record: ReviewRoundRecord,
    pub scope: ReviewScope,
    /// False when publishing the review or its check failed or was interrupted. The author may then
    /// have seen its findings, but an approval does not count.
    pub completed: bool,
    pub posted: bool,
    pub changed_lines: Option<u64>,
    pub turns: Vec<DiscussionTurnRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct LoopHistory {
    pub rounds: Vec<LoopRound>,
    /// The latest published review has no stored round to use as history.
    pub latest_is_lost: bool,
    pub spent: SpentReviews,
    /// The scope and mode of the PR's latest review when that review went stale. A retry of that
    /// scope reviews the same round, so it keeps that mode. A stale `new_loop` review leaves its own
    /// loop, so the PR rather than the loop tells.
    pub stale_review: Option<(ReviewScope, ModeSelection)>,
}

impl LoopHistory {
    /// Adds an exchange that is not stored yet.
    pub fn push_exchange(
        &mut self,
        (round, finding_id): (u32, &str),
        message: &str,
        reply: &str,
        disposition: FindingDisposition,
    ) {
        let Some(round) = self.rounds.iter_mut().find(|r| r.record.round == round) else {
            return;
        };
        let mut push = |actor, body: &str, disposition| {
            round.turns.push(DiscussionTurnRecord {
                discussion_id: String::new(),
                loop_id: round.record.loop_id.clone(),
                round: round.record.round,
                finding_id: finding_id.to_owned(),
                exchange_index: u32::MAX,
                actor,
                body: body.to_owned(),
                disposition,
                created_at: 0,
            });
        };
        push(DiscussionActor::Implementer, message, None);
        push(DiscussionActor::Reviewer, reply, Some(disposition));
    }
}

/// How many reviews a loop has used of each limited kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpentReviews {
    pub rounds: u32,
    pub ci_fixes: u32,
    pub rebases: u32,
}

impl SpentReviews {
    pub fn with(self, scope: ReviewScope, approves: bool) -> Self {
        let free =
            scope == ReviewScope::Discuss || (approves && scope.after_approval_limit().is_some());
        Self {
            rounds: self.rounds + u32::from(!free),
            ci_fixes: self.ci_fixes + u32::from(scope == ReviewScope::CiFix),
            rebases: self.rebases + u32::from(scope == ReviewScope::Rebase),
        }
    }

    pub(crate) fn of_scope(self, scope: ReviewScope) -> u32 {
        match scope {
            ReviewScope::CiFix => self.ci_fixes,
            ReviewScope::Rebase => self.rebases,
            _ => self.rounds,
        }
    }
}

impl LoopRound {
    pub fn approves(&self) -> bool {
        self.completed && self.record.approves()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLoopRecord {
    pub loop_id: String,
    pub repo: String,
    pub pr_number: u64,
    pub base_ref_name: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The lane that asked for a job, as its verified capability proved it at admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobOrigin {
    pub issue: u64,
    pub attempt_id: Uuid,
    pub account: LaneAccount,
}

impl From<&CapClaims> for JobOrigin {
    fn from(claims: &CapClaims) -> Self {
        Self {
            issue: claims.issue,
            attempt_id: claims.attempt_id,
            account: claims.account,
        }
    }
}

/// The lane that a founder call says a job is about. It never grants access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FounderHint {
    pub issue: Option<u64>,
    pub attempt_id: Option<Uuid>,
}

/// What admission records about a job for later inspection.
#[derive(Debug, Clone, Default)]
pub struct AdmissionFacts {
    /// Taken from the admission second when unset.
    pub admitted_at_ms: Option<i64>,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub hint: Option<FounderHint>,
}

/// Measured times of a finished job. Unmeasured ones stay `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobTiming {
    pub completed_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub phases: Option<ReviewPhases>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewJobRecord {
    pub job_id: String,
    pub loop_id: String,
    pub repo: String,
    pub pr_number: u64,
    #[serde(default = "primary_reviewer_id")]
    pub reviewer_id: String,
    pub kind: JobKind,
    pub scope: ReviewScope,
    pub round: u32,
    pub state: JobState,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub merge_base_sha: String,
    pub verdict: Option<ReviewVerdict>,
    pub summary: Option<String>,
    pub review_url: Option<String>,
    pub check_run_id: Option<u64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub payload_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    /// `None` for a job that the founder started, or that predates capability checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<JobOrigin>,
}

#[derive(Debug, Clone)]
pub struct JobCompletionUpdate {
    pub job_id: String,
    pub state: JobState,
    pub verdict: Option<ReviewVerdict>,
    pub summary: Option<String>,
    pub review_url: Option<String>,
    pub check_run_id: Option<u64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub payload_json: Option<String>,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub timing: JobTiming,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRoundRecord {
    pub loop_id: String,
    pub round: u32,
    pub job_id: String,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub merge_base_sha: String,
    pub verdict: ReviewVerdict,
    pub findings: Vec<ReviewFinding>,
    pub review_url: Option<String>,
    pub session_id: Option<String>,
    pub created_at: i64,
}

impl ReviewRoundRecord {
    /// Requires an approving verdict and no findings that request changes.
    pub fn approves(&self) -> bool {
        self.verdict == ReviewVerdict::Approve && !self.has_blocking_finding()
    }

    pub(crate) fn has_blocking_finding(&self) -> bool {
        self.findings.iter().any(|f| f.severity.requests_changes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscussionTurnRecord {
    pub discussion_id: String,
    pub loop_id: String,
    pub round: u32,
    pub finding_id: String,
    pub exchange_index: u32,
    pub actor: DiscussionActor,
    pub body: String,
    pub disposition: Option<FindingDisposition>,
    pub created_at: i64,
}

/// Whether the reviewer's last word in these turns ended the finding.
pub fn is_closed_by<'a>(turns: impl IntoIterator<Item = &'a DiscussionTurnRecord>) -> bool {
    turns
        .into_iter()
        .filter(|turn| turn.actor == DiscussionActor::Reviewer)
        .last()
        .and_then(|turn| turn.disposition)
        .is_some_and(FindingDisposition::closes)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPerformanceDecision {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub declaration_identity: String,
    pub block_digest: String,
    pub verdict: PerformanceVerdict,
    pub issues_json: String,
    pub decided_at: i64,
    pub recorded_at: i64,
}

/// Performance obligations and capture digests bound to a reviewed head.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceRecord {
    #[serde(default)]
    pub declaration_identity: Option<String>,
    #[serde(default)]
    pub obligations: Vec<PerformanceObligationRecord>,
}

/// One obligation's capture result for a head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceObligationRecord {
    pub issue: u64,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub workload: Option<String>,
    #[serde(default)]
    pub input_class: Option<String>,
    #[serde(default)]
    pub workload_digest: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}
