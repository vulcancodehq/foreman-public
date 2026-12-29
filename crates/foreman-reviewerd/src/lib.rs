//! Foreman reviewer daemon (`foreman-reviewerd`) library interface.

pub mod backend;
pub mod broker;
pub mod comparison;
pub mod config;
pub mod context;
pub mod decision;
pub mod history;
mod model;
pub mod panel_authority;
pub mod peer;
mod performance;
mod prompt;
pub mod rpc;
pub mod service;
pub mod split;
pub mod store;
pub mod triage;
pub mod workspace;

pub use backend::{
    OsReviewBackend, Question, ReviewBackend, ReviewBackendOutput, ReviewBackendRequest,
    ReviewerAnswer, build_agy_readonly_settings, build_backend_argv, build_backend_stdin,
    build_scrubbed_backend_env, build_scrubbed_backend_env_for, is_allowed_credential_env_key,
    is_forbidden_backend_env_key, parse_backend_output_for, review_output_json_schema,
    validate_session_id,
};
pub use broker::{
    BrokerClientError, BrokerPingStatus, BrokerReviewerCredentials, BrokerReviewerToken,
    ReviewerBrokerClient, UnixReviewerBrokerClient,
};
pub use comparison::{
    ComparisonOutcome, JobComparisonAnchor, PERFORMANCE_CHECK_NAME, PERFORMANCE_DECISION_MARKER,
    PerformanceBlockReason, PerformanceCheckRun, PerformanceDecisionIssue,
    PerformanceDecisionPayload, PerformanceDecisionSource, PerformanceGateInput,
    PerformanceGateOutcome, PerformanceIssueDeclaration, PerformanceObligationVerdict,
    PrComparisonSnapshot, StaleReason, combined_issues_block_digest, confirm_comparison,
    evaluate_performance_gate, parse_performance_decision, unchanged_pr,
};
pub use config::{
    PairConfigLayer, ReviewMode, ReviewerConfig, ReviewerConfigError, ReviewerEffort,
    ReviewerProfile, UserPairConfigLayer,
};
pub use decision::{LoopDecision, LoopStopCause, NextStep, RepeatedDispute};
pub use panel_authority::{
    AggregateDecision, AggregatePanelState, PanelHeadAnchor, PanelModePolicy, PanelPolicySnapshot,
    RequiredTrackSpec, TrackHeadStatus, evaluate_panel,
};
pub use peer::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, SystemClock, UidRoleMap,
    is_peer_role_allowed,
};
pub use rpc::{JobHeader, JobResultResponse, JobStatusResponse, MergePlanResponse, ReviewerOp};
pub use service::{ReviewerDependencies, ReviewerServer, ReviewerServerLimits, ReviewerService};
pub use store::{
    AdmitOutcome, AdmittedDiscussJob, AdmittedReviewJob, DiscussionActor, DiscussionTurnRecord,
    FindingCategory, FindingDisposition, FindingResolution, FindingSeverity, JobKind, JobOrigin,
    JobPayload, JobState, LoopHistory, LoopRound, PanelHeadRecord, PendingReply,
    PerformanceObligationRecord, PerformanceRecord, PerformanceVerdict,
    REVIEWERD_MIGRATION_VERSION, ReviewFinding, ReviewJobRecord, ReviewLoopRecord,
    ReviewRoundRecord, ReviewScope, ReviewVerdict, ReviewerStore, SettledFinding, SpentReviews,
    StoredPerformanceDecision,
};
pub use workspace::{ChangedPaths, DiffSummary, ProvisionedJobWorkspace, ReviewerWorkspaceManager};
