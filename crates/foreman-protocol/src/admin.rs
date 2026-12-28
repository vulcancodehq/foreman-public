//! Founder-only administrative, governance, authority, alert, notice, approval,
//! capacity, finding, and online lint JSON-RPC contracts shared by `foreman-cli` and `foremand`.

use serde::{Deserialize, Serialize};

pub use crate::control::StatusParams as CapacityStatusParams;
use crate::scheduler::{GovernorStatusView, RepoQuotaView};
use crate::wire_enum;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_yaml: Option<String>,
}

wire_enum!(
    "lowercase",
    pub enum LintSeverity {
        Error,
        Warning,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintFindingView {
    pub rule: String,
    pub severity: LintSeverity,
    pub subject: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintResult {
    pub repo: String,
    pub config_source: String,
    pub has_errors: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub findings: Vec<LintFindingView>,
    pub rendered: String,
}

wire_enum!(
    /// Action class evaluated by delegated authority checks and grants.
    "kebab-case",
    pub enum AuthorityAction {
        AcceptanceChange,
        DesignApproval,
        DesignAdoption,
        VisualQaOverride,
        PrClosure,
        ImplementationChoice,
        ProductChoice,
        IssueIntake,
        OrganizationIssueIntake,
        IssueClosure,
        IssueClosureNotPlanned,
        IssueReclassification,
        RecoveryFollowup,
        ScopeAmendment,
        RetryExtension,
        ProductionMeasurement,
        StagedVerification,
        Product,
        External,
        Spend,
        Credential,
    }
);

impl AuthorityAction {
    pub const ROUTINE_ACTIONS: &'static [Self] = &[
        Self::ImplementationChoice,
        Self::ScopeAmendment,
        Self::RecoveryFollowup,
    ];

    pub const AUTONOMOUS_ACTIONS: &'static [Self] = &[
        Self::AcceptanceChange,
        Self::DesignApproval,
        Self::DesignAdoption,
        Self::VisualQaOverride,
        Self::PrClosure,
        Self::ImplementationChoice,
        Self::ProductChoice,
        Self::IssueIntake,
        Self::OrganizationIssueIntake,
        Self::IssueClosure,
        Self::IssueClosureNotPlanned,
        Self::IssueReclassification,
        Self::RecoveryFollowup,
        Self::ScopeAmendment,
        Self::RetryExtension,
    ];

    pub const fn is_reserved(self) -> bool {
        matches!(
            self,
            Self::Product | Self::External | Self::Spend | Self::Credential
        )
    }
}

/// Value read back from storage: still active, or retired and refused as new input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Recorded<A, R> {
    Active(A),
    Retired(R),
}

impl<A, R> Recorded<A, R> {
    pub fn active(self) -> Option<A> {
        match self {
            Self::Active(value) => Some(value),
            Self::Retired(_) => None,
        }
    }

    pub fn as_str(self) -> &'static str
    where
        A: Into<&'static str>,
        R: Into<&'static str>,
    {
        match self {
            Self::Active(value) => value.into(),
            Self::Retired(value) => value.into(),
        }
    }
}

wire_enum!(
    /// Action class that stored grants may name but that authorizes nothing.
    "kebab-case",
    pub enum RetiredAuthorityAction {
        MainRevert,
    }
);

pub type RecordedAuthorityAction = Recorded<AuthorityAction, RetiredAuthorityAction>;

wire_enum!(
    /// Delegated authority role assigned to a repository or organization scope.
    "kebab-case",
    pub enum AuthorityRole {
        Routine,
        Autonomous,
    }
);

impl AuthorityRole {
    pub const fn actions(self) -> &'static [AuthorityAction] {
        match self {
            Self::Routine => AuthorityAction::ROUTINE_ACTIONS,
            Self::Autonomous => AuthorityAction::AUTONOMOUS_ACTIONS,
        }
    }
}

wire_enum!(
    /// Allowed justification reasons for `staged-verification` grants and checks.
    "kebab-case",
    pub enum StagingReason {
        AbsentOnTarget,
        ProductionOnlyBoundary,
    }
);

wire_enum!(
    "kebab-case",
    pub enum AuthorityDecisionKind {
        Allow,
        Refuse,
    }
);

wire_enum!(
    "kebab-case",
    pub enum AuthorityRefusalReason {
        ReservedAction,
        NoGrant,
        WrongRepo,
        ActionNotGranted,
        Expired,
        Revoked,
        RoleExpired,
        RoleNotGranted,
        SubjectRequired,
        OutsideSubject,
        DestinationRequired,
        OutsideIntakeOrg,
        EnvironmentRequired,
        WorkloadRequired,
        StagingReasonRequired,
        OutsideEnvironment,
        OutsideWorkload,
        OutsideStagingReason,
    }
);

wire_enum!(
    "snake_case",
    pub enum AuthorityMutationStatus {
        Granted,
        Updated,
        Revoked,
        RoleSet,
        RoleCleared,
        NoChange,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRefusalEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    pub reason: AuthorityRefusalReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityGrantView {
    pub grant_id: String,
    pub repo: String,
    pub actions: Vec<RecordedAuthorityAction>,
    pub granted_by: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_allowance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake_org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staging_reasons: Vec<StagingReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRoleView {
    pub scope: String,
    pub role: AuthorityRole,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_cap: Option<u32>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityShowParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub include_inactive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityShowResult {
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub roles: Vec<AuthorityRoleView>,
    pub grants: Vec<AuthorityGrantView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRoleSetParams {
    pub scope: String,
    pub role: AuthorityRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_cap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<i64>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRoleClearParams {
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<i64>,
    #[serde(default)]
    pub dry_run: bool,
}

wire_enum!(
    /// Delegation profile supported by `authority.readiness`.
    "kebab-case",
    pub enum AuthorityReadinessProfile {
        Routine,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReadinessParams {
    pub repo: String,
    pub profile: AuthorityReadinessProfile,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityCheckParams {
    pub repo: String,
    pub action: AuthorityAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_reason: Option<StagingReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityGrantParams {
    pub repo: String,
    pub id: String,
    pub allow: Vec<AuthorityAction>,
    pub expires: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_allowance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake_org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staging_reasons: Vec<StagingReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<i64>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityUpdateParams {
    pub repo: String,
    pub id: String,
    pub expect_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<AuthorityAction>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_allow: Vec<AuthorityAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjects: Option<Vec<u64>>,
    #[serde(default)]
    pub no_goal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_allowance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake_org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_reasons: Option<Vec<StagingReason>>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRevokeParams {
    pub repo: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<i64>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityMutationResult {
    pub status: AuthorityMutationStatus,
    pub dry_run: bool,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AuthorityGrantView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AuthorityRoleView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityCheckResult {
    pub repo: String,
    pub action: AuthorityAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub decision: AuthorityDecisionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AuthorityRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    pub reasons: Vec<AuthorityRefusalEntry>,
    pub policy_revision: i64,
    pub decision_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReadinessCoverage {
    pub action: AuthorityAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<u64>,
    pub decision: AuthorityDecisionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AuthorityRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub reasons: Vec<AuthorityRefusalEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReadinessResult {
    pub repo: String,
    pub profile: AuthorityReadinessProfile,
    pub actions: Vec<AuthorityAction>,
    pub checked_at: String,
    pub policy_revision: i64,
    pub ready: bool,
    pub coverage: Vec<AuthorityReadinessCoverage>,
}

wire_enum!(
    "snake_case",
    pub enum AlertChannel {
        Push,
        Telegram,
        Local,
    }
);
wire_enum!(
    "snake_case",
    pub enum AlertAction {
        Recorded,
        Delivered,
        Duplicate,
        New,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertRecordParams {
    pub repo: String,
    pub key: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<AlertChannel>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertCheckParams {
    pub repo: String,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertDeliveredParams {
    pub repo: String,
    pub key: String,
    pub channel: AlertChannel,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub include_resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertView {
    pub repo: String,
    pub key: String,
    pub channel: AlertChannel,
    pub message: String,
    pub sent_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertResult {
    pub repo: String,
    pub key: String,
    pub action: AlertAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<AlertChannel>,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertListResult {
    pub alerts: Vec<AlertView>,
}

wire_enum!(
    "kebab-case",
    pub enum FounderNoticeCause {
        PrCleanDisarmed,
        MainCiAdvisory,
        BlockedStep,
    }
);

wire_enum!(
    /// Cause that stored founder notices may name but that no new notice accepts.
    "kebab-case",
    pub enum RetiredFounderNoticeCause {
        MainIncidentStep,
    }
);

pub type RecordedFounderNoticeCause = Recorded<FounderNoticeCause, RetiredFounderNoticeCause>;

wire_enum!(
    "snake_case",
    pub enum FounderNoticeAction {
        Recorded,
        Duplicate,
        Refused,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeRecordParams {
    pub repo: String,
    pub cause: FounderNoticeCause,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<AuthorityAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeAckParams {
    pub notice_id: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeAckResult {
    pub notice_id: String,
    /// Whether this call changed the notice or would change it in a dry run.
    pub acknowledged: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub include_acknowledged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeView {
    pub notice_id: String,
    pub repo: String,
    pub cause: RecordedFounderNoticeCause,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub acknowledged: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeRecordResult {
    pub repo: String,
    pub dry_run: bool,
    pub action: FounderNoticeAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<FounderNoticeView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<AuthorityCheckResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderNoticeListResult {
    pub notices: Vec<FounderNoticeView>,
}

wire_enum!(
    "kebab-case",
    pub enum ApprovalKind {
        PublishRequiredStatus,
        DecidedStep,
    }
);
wire_enum!(
    "snake_case",
    pub enum ApprovalState {
        Pending,
        Authorized,
        Executed,
        Expired,
    }
);
wire_enum!(
    "snake_case",
    pub enum ApprovalAction {
        Requested,
        Existing,
        Checked,
        Attempted,
        Delivered,
        Authorized,
        Executed,
        Refused,
    }
);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPushState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<String>,
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequestView {
    pub id: String,
    pub repo: String,
    pub kind: ApprovalKind,
    pub action: RecordedAuthorityAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub command: Vec<String>,
    pub state: ApprovalState,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    pub push: ApprovalPushState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderApprovalRequestParams {
    pub repo: String,
    pub action: AuthorityAction,
    pub kind: ApprovalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderApprovalIdParams {
    pub repo: String,
    pub id: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderApprovalListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderApprovalResult {
    pub repo: String,
    pub dry_run: bool,
    pub action: ApprovalAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<AuthorityCheckResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<ApprovalRequestView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    pub retry_due: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FounderApprovalListResult {
    pub approvals: Vec<ApprovalRequestView>,
}

wire_enum!(
    /// Role filter accepted by `capacity.clear`.
    "snake_case",
    pub enum CapacityClearRole {
        Implementer,
        Designer,
        All,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityClearParams {
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<CapacityClearRole>,
    #[serde(default)]
    pub founder: bool,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteExhaustionDetailView {
    pub role: String,
    pub harness: String,
    pub route: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    pub marked_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityStatusResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub governor: GovernorStatusView,
    pub quotas: Vec<RepoQuotaView>,
    pub route_exhaustions: Vec<RouteExhaustionDetailView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityClearResult {
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<CapacityClearRole>,
    pub dry_run: bool,
    pub cleared: bool,
    pub cleared_count: u64,
}

wire_enum!(
    "snake_case",
    pub enum FindingAction {
        Recorded,
        Refused,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingAddParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingView {
    pub id: i64,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub category: String,
    pub message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingAddResult {
    pub repo: String,
    pub action: FindingAction,
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<FindingView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingListResult {
    pub findings: Vec<FindingView>,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;

    use super::*;

    #[test]
    fn admin_enums_and_strict_params_roundtrip() {
        assert_eq!(
            AuthorityAction::from_str("implementation-choice"),
            Ok(AuthorityAction::ImplementationChoice)
        );
        assert!(AuthorityAction::Spend.is_reserved());
        assert!(!AuthorityAction::ScopeAmendment.is_reserved());
        assert_eq!(AuthorityRole::Routine.actions().len(), 3);
        assert_eq!(
            StagingReason::from_str("absent-on-target"),
            Ok(StagingReason::AbsentOnTarget)
        );
        assert_eq!(
            FounderNoticeCause::from_str("blocked-step"),
            Ok(FounderNoticeCause::BlockedStep)
        );
        assert_eq!(
            ApprovalKind::from_str("publish-required-status"),
            Ok(ApprovalKind::PublishRequiredStatus)
        );
        assert!(AuthorityAction::from_str("main-revert").is_err());
        assert!(FounderNoticeCause::from_str("main-incident-step").is_err());
        assert!(
            serde_json::from_value::<AuthorityCheckParams>(
                json!({ "repo": "acme/app", "action": "main-revert" })
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<FounderNoticeRecordParams>(json!({
                "repo": "acme/app", "cause": "main-incident-step", "message": "m"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<LintParams>(json!({ "repo": "acme/app", "extra": 1 }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<AuthorityCheckParams>(json!({
                "repo": "acme/app",
                "action": "implementation-choice",
                "bogus": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<FindingAddParams>(json!({
                "repo": "acme/app",
                "message": "note",
                "extra": 1
            }))
            .is_err()
        );
    }
}
