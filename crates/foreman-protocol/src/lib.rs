//! Frozen wire protocol, capability tokens, socket endpoints, and canonical
//! domain types shared across all Foreman v2 crates and daemons.

pub mod admin;
pub mod broker;
pub mod capability;
pub mod check;
pub mod control;
pub mod diag;
pub mod events;
pub mod frame;
pub mod fs;
pub mod gates;
pub mod ids;
pub mod models;
pub mod observability;
pub mod parity;
pub mod redact;
pub mod refine_measure;
pub mod relay;
pub mod rpc;
pub mod rpc_common;
pub mod scheduler;
pub mod sidecar_watch;
pub mod sockets;
pub mod telemetry;
pub mod tracker;
pub mod transcript;
pub mod types;

pub use admin::{
    AlertAction, AlertChannel, AlertCheckParams, AlertDeliveredParams, AlertListParams,
    AlertListResult, AlertRecordParams, AlertResult, AlertView, ApprovalAction, ApprovalKind,
    ApprovalPushState, ApprovalRequestView, ApprovalState, AuthorityAction, AuthorityCheckParams,
    AuthorityCheckResult, AuthorityDecisionKind, AuthorityGrantParams, AuthorityGrantView,
    AuthorityMutationResult, AuthorityMutationStatus, AuthorityReadinessCoverage,
    AuthorityReadinessParams, AuthorityReadinessProfile, AuthorityReadinessResult,
    AuthorityRefusalEntry, AuthorityRefusalReason, AuthorityRevokeParams, AuthorityRole,
    AuthorityRoleClearParams, AuthorityRoleSetParams, AuthorityRoleView, AuthorityShowParams,
    AuthorityShowResult, AuthorityUpdateParams, CapacityClearParams, CapacityClearResult,
    CapacityClearRole, CapacityStatusParams, CapacityStatusResult, FindingAction, FindingAddParams,
    FindingAddResult, FindingListParams, FindingListResult, FindingView, FounderApprovalIdParams,
    FounderApprovalListParams, FounderApprovalListResult, FounderApprovalRequestParams,
    FounderApprovalResult, FounderNoticeAction, FounderNoticeCause, FounderNoticeListParams,
    FounderNoticeListResult, FounderNoticeRecordParams, FounderNoticeRecordResult,
    FounderNoticeView, LintFindingView, LintParams, LintResult, LintSeverity, Recorded,
    RecordedAuthorityAction, RecordedFounderNoticeCause, RetiredAuthorityAction,
    RetiredFounderNoticeCause, RouteExhaustionDetailView, StagingReason,
};
pub use broker::{BrokerPingGeneration, BrokerPingResult, BrokerPingStatus};
pub use capability::{
    CAPABILITY_TOKEN_VERSION, CapClaims, CapabilityAudience, CapabilityError, CapabilitySecret,
    ERR_CAPABILITY_REVOKED, ERR_UNAUTHORIZED_CAPABILITY, ExpectedBinding, FOREMAN_DAEMON_UID_ENV,
    FOREMAN_LANE_CAP_ENV, LaneAccount, MAX_CAPABILITY_TTL_SECS, MAX_WORKFLOW_GRANTS,
    WorkflowFileGrant, WorkflowGrantError, WorkflowTier, canonicalize_workflow_grants,
    is_issue_branch, is_workflow_grant_path, sign_capability, validate_workflow_grants,
    verify_capability,
};
pub use check::{
    CheckAnomaly, CheckDelivery, CheckDeliveryTarget, CheckDetail, CheckFilingOptions,
    CheckIssueDelivery, CheckListParams, CheckListResult, CheckPublishParams, CheckPublishResult,
    CheckRecordOutcomeParams, CheckRecordOutcomeResult, CheckShowParams, CheckShowResult,
    CheckState, CheckSummary, CheckVerdict,
};
pub use control::{
    EventsSubscribeParams, LaneSelector, LaunchBatchResult, LaunchEntry, LaunchParams,
    LaunchQueueCancelParams, LaunchQueueCancelResult, LaunchQueueParams, LaunchQueueResult,
    MAX_STOP_GRACE_MS, NotifyParams, ParkArmedParams, ReconcileAction, ReconcileActionEntry,
    ReconcileParams, ReconcileResult, RegisterRepoParams, RepoScopeParams, ResumeParams,
    SidecarHealthState, SidecarProbe, StatusParams, StopParams, VerifyParams, WireStopAction,
    resolve_lane_selector,
};
pub use events::{
    HealthFailureKind, HealthStatus, LaneExitOutcome, LaneResumeReason, NoticeKind,
    ReleaseLifecycleState, WatchEvent,
};
pub use frame::{
    DEFAULT_BROKER_MAX_FRAME_BYTES, MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES,
    ProtocolError,
};
#[cfg(feature = "async-io")]
pub use frame::{FrameReader, write_frame, write_json_frame};
pub use ids::{
    FailedCheckError, MAX_FAILED_CHECK_BYTES, MAX_ID_BYTES, MAX_SLUG_SEGMENT_LEN,
    RFC3986_UNRESERVED, RefValidationError, RepoSlug, RepoSlugError, SlugValidationError,
    canonical_json_digest, check_cli_token, encode_path_segments, is_clean_relative_path,
    is_git_oid, is_hex_len, is_safe_git_ref, is_sha40, is_sha256_hex, is_zero_sha,
    percent_encode_rfc3986, sha256_hex, validate_commit_sha, validate_failed_check,
    validate_git_ref, validate_id, validate_repo_path,
};
pub use models::{
    ALLOWED_AI_CREDENTIAL_ENV, HarnessKind, MAX_SESSION_ID_BYTES, is_valid_session_id,
};
pub use parity::{
    ActivityClosureSplit, ActivityClosureSummary, ActivityEventSummary, ActivityLaneCounts,
    ActivityLatency, ActivityRefinements, ActivityRepoSummary, ActivityReportParams,
    ActivityReportResult, ActivitySloSummary, AdmissionLogStatus, ConfigExplainRow,
    ConfigExplainStatus, HandoverFindingSummary, HandoverGoalPause, HandoverIssueSummary,
    HandoverNoticeSummary, HandoverParams, HandoverPrSummary, HandoverQuestionSummary,
    HandoverReadyItem, HandoverRefinableItem, HandoverResult, IssueDerivedState,
    ProjectBoardStatus, ProjectSyncEntry, ProjectSyncOpKind, ProjectSyncParams, ProjectSyncResult,
    RecoveryPromptParams, RecoveryPromptResult, RepoConfigParams, RepoConfigResult, RepoInitAction,
    RepoInitLabelEntry, RepoInitLabelStatus, RepoInitParams, RepoInitResult, RepoLaneRow,
    RepoLanesParams, RepoLanesResult, RepoStateIssueRow, RepoStateParams, RepoStateResult,
};
pub use redact::{is_sensitive_key, redact_secrets};
pub use refine_measure::{
    MeasureAction, MeasureClaimParams, MeasureConclusionKind, MeasureConfirmationNext,
    MeasureConfirmationView, MeasureDecisionBudget, MeasureDigestCheck, MeasureGrantRevisionRef,
    MeasureImportParams, MeasureIssueDecision, MeasureObligationDecision, MeasureObservedStats,
    MeasureOpenVerificationAction, MeasureOpenVerificationIssueRow, MeasureOpenVerificationParams,
    MeasureOpenVerificationResult, MeasureParameterSetRef, MeasurePerformanceDecision,
    MeasurePublicationView, MeasureRefreshAction, MeasureRefreshParams, MeasureRefreshResult,
    MeasureStage, MeasureTicketParams, MeasureTicketResult, MeasureVerdictKind, OpenPrRefinement,
    RefineAction, RefineApplyParams, RefineAssignmentTemplates, RefineBlockerSummary,
    RefineBriefAction, RefineBriefContext, RefineBriefIssue, RefineBriefParams, RefineBriefPayload,
    RefineBriefResult, RefineChoiceChanges, RefineDecisionCounts, RefineDisposition,
    RefineDraftGap, RefineDraftValidation, RefineDroppedChoice, RefineGapSection,
    RefineIssueSummary, RefineLabelChanges, RefineNextEntry, RefineNextParams, RefineNextResult,
    RefineRefreshParams, RefineResult, RefineRunningRow, RefineSectionChange, RefineUnlinkedPr,
};
pub use rpc::{
    ERR_INVALID_REQUEST, ERR_UNSUPPORTED_VERSION, PROTOCOL_VERSION, RpcError, RpcPayload,
    RpcRequest, RpcResponse, RpcVersion,
};
pub use rpc_common::{
    CancelParams, ERR_BROKER_ERROR, ERR_CONCURRENCY_LIMIT, ERR_FORBIDDEN, ERR_GITHUB_ERROR,
    ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_JOB_CONFLICT, ERR_NOT_FOUND, ERR_OUTSIDE_GOAL,
    ERR_PR_ONLY, ERR_RATE_LIMITED, ERR_SHUTTING_DOWN, ERR_UNKNOWN_OP, EmptyParams, JobIdParams,
    RestartAck, parse_empty_params, parse_strict_or_empty, parse_strict_params,
};
pub use scheduler::{
    GovernorStatusView, HostPressureView, PressureLevel, RepoQuotaParams, RepoQuotaView,
    RouteExhaustionReportParams, RouteExhaustionView, SlotAcquireParams, SlotHeartbeatParams,
    SlotKind, SlotLeaseView, SlotReleaseParams, SlotStatusParams, SlotStatusView,
};
pub use sockets::{
    BROKER_SOCKET, DIAG_SOCKET, FOREMAND_LANE_SOCKET_PATH, FOREMAND_SOCKET_FILENAME,
    QA_FOUNDER_SOCKET, QA_LANE_SOCKET, RELAY_SOCKET, REVIEWER_SOCKET, RUN_DIR, SIDECAR_DIRS,
    SidecarDirs, SocketEndpoint,
};
pub use tracker::{
    AppendQuestionTarget, AuthorityBasis, BlockerRef, BodyWriteStep, ConfirmUnlinked,
    DecideBodyStep, DecideGateStep, DecideParams, DecideResult, DecideStatus, DecideSteps,
    DecisionAuthor, DesignAction, DesignEligibility, DesignIssueView, DesignLaneView, DesignMode,
    DesignParams, DesignResult, DesignWouldCreate, DisarmAction, DisarmEntry, DisarmParams,
    DisarmResult, FilingBasis, HoldBodyStep, HoldLinkStep, HoldParams, HoldResult, HoldStatus,
    HoldSteps, HoldSummary, IssueCloseMode, IssueIntakeAction, IssueIntakeCandidate,
    IssueIntakeCreation, IssueIntakeParams, IssueIntakeResult, IssueIntakeTarget, IssueLinkage,
    IssueWriteAction, IssueWriteBodyStep, IssueWriteGateStep, IssueWriteOp, IssueWriteParams,
    IssueWriteResult, IssueWriteSteps, PrBatchResult, PrCloseAction, PrCloseParams, PrCloseResult,
    PrReadyAction, PrReadyParams, PrReadyResult, QuestionOwner, RearmAction, RearmEntry,
    RearmParams, RearmResult, RetireAction, RetireParams, RetireResult, TrackerAuthorityView,
    TrackerFounderNotice, TrackerIssueState, TrackerKind,
};
pub use transcript::{DisplayKind, DisplayLine, bound_display_lines, format_agent_record};
pub use types::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, ExitCode, IssueRelationKind, LaneState,
    MergeableLocal, OutputStream, ParseEnumError, PeerRole, PrAttentionReason,
};
