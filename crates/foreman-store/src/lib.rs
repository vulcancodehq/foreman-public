//! Foreman v2 local SQLite WAL state store.
//!
//! Each store runs writes on a dedicated thread and reads through a read-only pool.
//! Schema migrations are append-only and checked against the applied SHA-256 digests.

pub mod closure_observability;
pub mod error;
pub mod events;
pub mod governance;
pub mod lane_generations;
pub mod lanes;
pub mod migrations;
pub mod qa;
pub mod qa_assessments;
pub mod refine_attempts;
pub mod repos;
pub mod scheduler;
pub mod sidecar;
pub mod snapshots;
pub mod sql;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tracker;

pub use foreman_protocol;
pub use foreman_protocol::sha256_hex;

pub use closure_observability::{ClosureFollowupPosition, ClosureReviewPosition};
pub use error::{StoreError, StoreResult, sql_to_u32, sql_to_u64, u64_to_sql};
pub use events::{EventPruneStats, EventRecord, GLOBAL_EVENT_REPO, NewEvent, WatchCommit};
pub use governance::{
    AdminAlertWriteOutcome, AlertLifecycle, AlertRecord, ApprovalRecord, ApprovalUpdate,
    AuthorityGrantRecord, AuthorityGrantRevokeRequest, AuthorityGrantUpdateRequest,
    AuthorityMutationOutcome, AuthorityRoleRecord, FindingRecord, NewFinding, NoticeRecord,
    PullHeadSnapshot, RateLimitRecord, RouteExhaustionRecord,
};
pub use lane_generations::{
    CaptureResult, GenerationExit, GenerationFilter, GenerationPosition, LaneDetailItem,
    LaneDetailPosition, LaneLogUse, LaneTelemetry, NewLaneGeneration,
};
pub use lanes::{
    ActivatedLane, DepartingProcess, ExitCommit, ExitNotice, FieldUpdate, LaneBindingUpdate,
    LaneRecord, LaneRetirement, LaneRoleSelection, LaneThreadIdUpdate, LaneTransition,
    can_transition_lane_state, is_active_lane_state,
};
pub use migrations::{
    AppliedMigration, BUILTIN_MIGRATIONS, Migration, SchemaProfile, list_applied_migrations,
    run_migrations,
};
pub use qa::{
    MeasureConclusion, MeasureDecisionRecord, MeasureTicketClaimOutcome, MeasureTicketClaimPayload,
    MeasureTicketClaimRequest, MeasureTicketRecord, MeasureTicketStatus,
    MeasureTicketUpdateOutcome, MeasureTicketUpdateRequest, MeasureVerdict, PassReuseQuery,
    QaBaselineLimits, QaBaselineQuery, QaBaselineRecord, QaClassification, QaDefaultRunRecord,
    QaObligationRecord, QaObligationStatus, QaRunRecord, QaRunStage, QaRunVerdict,
};
pub use qa_assessments::{
    AssessmentOutcome, NewQaAssessment, NewQaAssessmentScreen, QaAssessmentEnd, QaAssessmentFilter,
    QaAssessmentPosition, QaTranscriptUse, ScreenResult, UnfinishedScreen,
    interrupt_qa_assessments_on,
};
pub use refine_attempts::RefineAttemptPosition;
pub use repos::{RepoRecord, RepoRegistration};
#[cfg(any(test, feature = "test-support"))]
pub use scheduler::HostPressureSampleRecord;
pub use scheduler::{
    BuildSlotAcquireRequest, BuildSlotRecord, DEFAULT_MAX_PRESSURE_SAMPLES, NewHostPressureSample,
    PortLeaseRecord, RepoQuotaRecord, SlotAcquireOutcome, SlotHeartbeatOutcome, SlotReleaseOutcome,
    format_rfc3339_utc, parse_rfc3339_to_unix,
};
pub use sidecar::{
    LateConflictDisarmPhase, LateConflictDisarmRecord, MAX_CHECKS_PER_COMMIT,
    MAX_MAIN_HEALTH_COMMITS, MainHealthMerge, PendingRevocationRecord, PrAttentionTimestamp,
    PrFilesUpdate, StoredCommitCheck, StoredMainHealthCommit, StoredPrFiles, normalize_check_state,
};
pub use store::{
    BUSY_TIMEOUT_MS, DEFAULT_EVENT_MAX_ROWS, DEFAULT_EVENT_RETENTION_SECS,
    DEFAULT_READER_POOL_SIZE, DEFAULT_WRITER_QUEUE_CAPACITY, Store, StoreConfig,
    configure_reader_connection, configure_writer_connection,
};
pub use tracker::{
    AppliedRelationRead, IssueRecord, IssueRelation, PullMergeStatusUpdate, PullRecord,
    RelationRead,
};
