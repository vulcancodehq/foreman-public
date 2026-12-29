//! Bare git mirrors, immutable read-only base trees, copy-on-write workspace
//! provisioning, O(1) rename-and-reap workspace GC, parallel `git merge-tree`
//! conflict oracle, and fast dependency manifest hashing for Foreman v2.

pub mod base_tree;
pub mod cow;
pub mod error;
pub mod manifest;
pub mod mirror;
pub mod oracle;
pub mod path_guard;
pub mod reap;
pub mod slug;

pub use foreman_protocol;

pub use base_tree::{
    BaseTree, BaseTreeManager, BaseTreePin, DEFAULT_RETAINED_BASE_TREES, GitSnapshot,
    clone_git_snapshot, ensure_git_snapshot, git_snapshot_digest, git_snapshot_path,
    refresh_git_snapshot,
};
pub use cow::{
    CloneFallbackReason, CloneStrategy, CopyFallbackReason, FallbackCloneMethod, ProvisionOptions,
    ProvisionResult, provision_workspace,
};
pub use error::{GitError, GitResult, ReaperConfigError, RefValidationError, SlugValidationError};
pub use manifest::{
    DEFAULT_MAX_MANIFEST_FILE_BYTES, LockfileKind, ManifestEnvSalt, ManifestHash,
    compute_dependency_manifest_hash, compute_dependency_manifest_hash_with_limit,
};
pub use mirror::{DiffTreeOptions, GitHttpAuth, MirrorManager};
pub use oracle::{ConflictCandidate, ConflictCheck, ConflictOracle};
pub use reap::{
    DEFAULT_REAPER_QUEUE_CAPACITY, ReclaimedWorkspace, WorkspaceReaper, WorkspaceReaperConfig,
    provision_workspace_cancel_safe, provision_workspace_cancel_safe_with,
};
pub use slug::{
    RepoSlug, redact_url_credentials, validate_commit_sha, validate_git_ref, validate_remote_url,
    validate_repo_path,
};
