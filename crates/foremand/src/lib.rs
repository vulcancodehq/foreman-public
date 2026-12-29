//! Multi-project Foreman v2 control plane daemon (`foremand`) — core configuration,
//! founder-only `0600` Unix domain socket RPC server, broker & durable revocation seams,
//! sidecar stores & health probes, and deterministic `Snapshot` / `Plan` evaluation.

pub mod admin;
pub mod broker;
pub mod config;
pub mod core;
pub mod daemon;
pub mod error;
mod github_auth;
pub mod github_gateway;
pub use github_gateway::RepoCatalog;
pub mod harness;
mod ingress;
pub mod launchagent;
pub mod lifecycle;
pub mod measure;
mod ops;
pub mod peer;
pub mod refine;
pub mod rpc;
pub(crate) mod rpc_dispatch;
pub mod scheduler;
pub mod sidecar;
pub mod snapshot_builder;
pub mod sync;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod tracker_body;
pub mod tracker_ops;
pub mod tracker_write;
pub mod webhook;
pub mod workspace;
pub use workspace as workspace_access;

#[cfg(any(test, feature = "test-support"))]
pub use broker::InMemoryBrokerClient;
pub use broker::{
    BrokerClient, BrokerPingResult, DEFAULT_BROKER_MAX_FRAME_BYTES, DEFAULT_LANE_CAP_TTL_SECS,
    MAX_CAPABILITY_TTL_SECS, MintLaneCapRequest, MintedLaneCapability, UnixBrokerClient,
};
pub use config::{
    DEFAULT_BUILD_LEASE_TTL_SECS, DEFAULT_CATCHUP_SILENCE_SECS, DEFAULT_EVENT_BROADCAST_CAPACITY,
    DEFAULT_MAX_ACTIVE_CODING, DEFAULT_MAX_BUILDS, DEFAULT_MAX_BUILDS_PER_LANE, DEFAULT_MAX_LANES,
    DEFAULT_MAX_RPC_CONNECTIONS, DEFAULT_PRESSURE_POLL_INTERVAL_SECS, DEFAULT_PRIMARY_LANE_USER,
    DEFAULT_REVOCATION_RETRY_SECS, DEFAULT_ROUTED_LANE_USER, DEFAULT_RPC_READ_TIMEOUT_SECS,
    DEFAULT_RPC_WRITE_TIMEOUT_SECS, DEFAULT_STOP_GRACE_SECS, DEFAULT_SYNC_TICK_SECS,
    DEFAULT_WEBHOOK_MAX_BODY_BYTES, DEFAULT_WEBHOOK_PATH, DEFAULT_WEBHOOK_PORT, DaemonConfig,
    GovernorConfig, LaneIdentityPolicy, MAX_BUILD_LEASE_TTL_SECS, MIN_BUILD_LEASE_TTL_SECS,
    PrCheckMode, PrOnlyProtectLabels, RouteEntry, UidGidIdentity, VisualQaMode, VisualQaScope,
    WakeHandlingMode, WebhookConfig, WorkspaceProvisioningMode, default_state_dir,
};
pub use core::{
    DaemonCore, NotifyResult, PendingRevocation, PersistedWatchEvent, ReconcileAction,
    ReconcileActionEntry, ReconcileResult, RegisterRepoInput, ReviewerProvenance, WebhookStats,
    WebhookStatsSnapshot,
};
pub use daemon::{CatchupCoordinator, ForemandBuilder, ForemandDaemon};
pub use error::{
    ERR_CONCURRENCY_LIMIT, ERR_CONFLICT, ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_INVALID_STATE, ERR_NOT_FOUND, ERR_NOT_IMPLEMENTED, ERR_UNAVAILABLE, ERR_UNKNOWN_OP,
    ForemandError, ForemandResult,
};
pub use github_auth::ControlPlaneTokenProvider;
pub use harness::{
    AGY_SEATBELT_SETTINGS_JSON, FOREMAN_RESULT_ENV, FOREMAN_RESULT_FILENAME,
    LANE_TCC_PROTECTED_SUBDIRS, LaneInvocationMode, LaneRole, LaneRouteTarget,
    MAX_PAIR_CONFIG_BYTES, NativeHarnessInvocation, NativeInvocationRequest, NativeLaneEnvPaths,
    NativeRouteRequest, PAIR_LAUNCHER_ENV, PAIR_LAUNCHER_FILENAME, PairLauncherFile,
    PairLauncherImplementer, RepoPairSource, ResolvedPairLayers, ResolvedRoleSelection,
    ThreadIdStreamScanner, append_harness_sandbox_write_paths, append_lane_sandbox_read_denials,
    build_launcher_file, build_native_lane_env, build_route_env, compose_lane_prompt,
    encode_agy_stream_json_prompt, harness_state_subpaths, infer_route_harness,
    parse_stream_thread_id_line, resolve_lane_home, resolve_pair_config_layers,
    resolve_pair_config_layers_with_source, resolve_route_target,
};
pub use launchagent::{
    DEFAULT_FOREMAND_BIN, render_launchagent_plist, render_launchagent_plist_with_config,
};
pub use lifecycle::{
    EnvMirrorAuthProvider, LaneLifecycle, LaneSelector, LaunchBatchResult, LaunchEntry,
    LaunchRequest, MirrorAuthProvider, ParkArmedResult, ResumeLaneRequest, ResumeResult,
    RetireLaneOutcome, StopResult, VerifiedLane, VerifyResult,
};
pub use peer::{
    BoundUnixListener, Clock, FounderPeerPolicy, LanePeerPolicy, OsPeerAuthenticator,
    PeerAuthenticator, PeerCredentials, SystemClock, bind_founder_unix_listener,
    bind_lane_unix_listener,
};
pub use rpc::{LaneRpcServer, RpcServer};
pub use scheduler::{
    MAX_SLOT_WAIT_TIMEOUT_MS, ResolvedRoute, ResourceGovernor, SlotAcquireStep, SlotLeaseRequest,
    is_coding_lane_state,
};
pub use sidecar::{
    DEFAULT_SIDECAR_PROBE_TIMEOUT, MAX_CHECKS_PER_COMMIT, MAX_MAIN_HEALTH_COMMITS,
    PrAttentionTimestamp, SidecarEndpoints, SidecarHealthState, SidecarProbe, StoredCommitCheck,
    StoredMainHealthCommit, StoredPrFiles, probe_all_sidecars, probe_sidecar_socket,
};
pub use snapshot_builder::{
    ComputedRepoPlan, PrAttentionRows, RelationCompleteness, RepoPlanInput,
    ReviewDispositionSummary, StoredReview, build_snapshot, compute_pr_attention,
    compute_repo_plan, extract_closing_issues, extract_failed_check_names, normalize_check_state,
    summarize_reviews,
};
pub use sync::{
    CONFLICT_CANCEL_RPC_TIMEOUT, CatchupReason, ConflictCanceller, DEFAULT_SYNC_PAGE_SIZE,
    DEFAULT_WALL_JUMP_THRESHOLD_SECS, DeltaCheckRun, DeltaFetchOutcome, DeltaIssue, DeltaPull,
    DeltaPullMergeState, DeltaReview, DeltaSyncReport, DeltaSyncer, GitHubDeltaClient,
    HydratedRelations, MergePlanDecision, MergePlanEvaluator, MergePlanIssue, MergePlanRequest,
    RepoConfigRead, SleepWakeDetector, SyncContext, SyncRepoFailure, SyncSweepReport,
    SystemTimeSource, TimeSource, TrackerDeltaClient, UnixSidecarConflictCanceller,
    is_required_check, is_zero_sha,
};
pub use tracker_write::{GitHubTrackerWriteClient, TrackerWriteClient, WriteMethod};
pub use webhook::{
    WebhookServer, build_webhook_router, compute_github_signature, verify_github_signature,
};
pub use workspace_access::{
    CommandOutput, CommandRunner, OsCommandRunner, OsRestrictedWorkspaceDeleter,
    OsWorkspaceAccessPreparer, RestrictedGitCheckout, RestrictedWorkspaceDeleter,
    WorkspaceAccessPreparer, WorkspaceReclaimManager, validate_direct_trash_entry,
    validate_restricted_target_user,
};
