mod context;
mod delta;
mod diagnostic;
mod engine;
mod github_delta;
mod merge_plan;
mod pr_check;
mod sync;
mod visual_qa;
mod wake;
mod watch;
pub(super) mod webhook;

pub(crate) use self::diagnostic::{FaultKind, Sidecar, hold_reason};
pub(crate) use self::visual_qa::preview_screens;
pub(crate) use self::wake::RepoActivity;

use foreman_git::{ConflictCandidate, validate_commit_sha, validate_git_ref};

use crate::error::{ForemandError, ForemandResult};

pub use self::context::{
    CONFLICT_CANCEL_RPC_TIMEOUT, ConflictCanceller, SyncContext, UnixSidecarConflictCanceller,
};
pub use self::delta::{
    DeltaCheckRun, DeltaFetchOutcome, DeltaIssue, DeltaPull, DeltaPullMergeState, DeltaReview,
    HydratedRelations, RepoConfigRead, TrackerDeltaClient,
};
pub use self::engine::is_required_check;
pub(crate) use self::engine::{
    decode_required_checks, pull_verification_gates, required_checks, verification_blocks_parking,
    wake_still_applies,
};
pub use self::github_delta::{DEFAULT_SYNC_PAGE_SIZE, GitHubDeltaClient};
pub use self::merge_plan::{
    MergePlanDecision, MergePlanEvaluator, MergePlanIssue, MergePlanRequest,
};
pub use self::sync::{DeltaSyncReport, DeltaSyncer, SyncRepoFailure, SyncSweepReport};
pub use self::wake::{
    CatchupReason, DEFAULT_WALL_JUMP_THRESHOLD_SECS, SleepWakeDetector, SystemTimeSource,
    TimeSource,
};
pub use foreman_protocol::is_zero_sha;

fn sync_sha(value: &str, field: &'static str) -> ForemandResult<String> {
    foreman_protocol::validate_commit_sha(value)
        .ok_or_else(|| ForemandError::InvalidParams(format!("invalid {field} SHA")))
}

fn validate_sync_ref(value: &str) -> ForemandResult<()> {
    validate_git_ref(value)
        .map_err(|_| ForemandError::InvalidParams("invalid default branch ref".into()))
}

fn commit_status_issuer(login: Option<&str>) -> Option<String> {
    let login = login.map(str::trim).filter(|login| !login.is_empty())?;
    Some(format!("status:{login}"))
}

fn valid_candidate(pr_number: u64, head_sha: &str) -> Option<ConflictCandidate> {
    validate_commit_sha(head_sha)
        .ok()
        .filter(|sha| !is_zero_sha(sha))
        .map(|sha| ConflictCandidate::new(pr_number, sha))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_sha_rejects_malformed_values_without_echoing_them() {
        for input in ["sha is broken", "ghp_synthetic_secret_never_log_me"] {
            let error = sync_sha(input, "default branch").unwrap_err();
            assert!(matches!(error, ForemandError::InvalidParams(_)));
            assert!(!error.to_string().contains(input));
        }
    }
}
