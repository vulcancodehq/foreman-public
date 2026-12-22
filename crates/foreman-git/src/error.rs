//! Structured error types for `foreman-git`.

use std::path::PathBuf;

pub use foreman_protocol::{RefValidationError, RepoSlugError, SlugValidationError};
use thiserror::Error;

use crate::slug::RepoSlug;

/// Result alias for `foreman-git` operations.
pub type GitResult<T> = Result<T, GitError>;

/// Typed errors returned by bare mirror, base tree, CoW workspace, reaper,
/// conflict oracle, and manifest hashing operations.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("invalid repository slug {input:?}: {reason}")]
    InvalidRepoSlug {
        input: String,
        reason: SlugValidationError,
    },

    #[error("invalid 40-hex commit SHA {input:?}")]
    InvalidSha { input: String },

    #[error("invalid git ref {input:?}: {reason}")]
    InvalidRef {
        input: String,
        reason: RefValidationError,
    },

    #[error("invalid remote URL {input:?}: {reason}")]
    InvalidRemoteUrl {
        input: String,
        reason: RefValidationError,
    },

    #[error("invalid repository path {input:?}: {reason}")]
    InvalidRepoPath {
        input: String,
        reason: RefValidationError,
    },

    #[error("bare mirror not found for {slug} at {path}")]
    MirrorNotFound { slug: RepoSlug, path: PathBuf },

    #[error("git object not found: {object}")]
    ObjectNotFound { object: String },

    #[error(
        "git blob {object} exceeds maximum size {max_bytes} bytes (actual {actual_bytes} bytes)"
    )]
    BlobTooLarge {
        object: String,
        max_bytes: u64,
        actual_bytes: u64,
    },

    #[error("git command `{program}` failed (exit {exit_code:?}): {stderr}")]
    GitCommand {
        program: String,
        args: Vec<String>,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("unexpected output from git `{command}`: {detail}")]
    UnexpectedGitOutput {
        command: &'static str,
        detail: String,
    },

    #[error("path {path} escapes root {root}")]
    PathEscape { root: PathBuf, path: PathBuf },

    #[error("symlink is not permitted at {path}")]
    SymlinkNotAllowed { path: PathBuf },

    #[error("destination already exists: {path}")]
    DestinationExists { path: PathBuf },

    #[error("base tree is missing or not a directory: {path}")]
    InvalidBaseTree { path: PathBuf },

    #[error("invalid reaper configuration: {reason}")]
    InvalidReaperConfig { reason: ReaperConfigError },

    #[error("workspace clone failed from {src} to {dst}: {source}")]
    CloneFailed {
        src: PathBuf,
        dst: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "manifest file {path} exceeds maximum size {max_bytes} bytes (actual {actual_bytes} bytes)"
    )]
    ManifestFileTooLarge {
        path: PathBuf,
        max_bytes: u64,
        actual_bytes: u64,
    },

    #[error("no supported lockfile found in workspace {workspace_root}")]
    LockfileNotFound { workspace_root: PathBuf },

    #[error("invalid JSON in manifest file {path}: {source}")]
    InvalidManifestJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("reaper background worker is closed")]
    ReaperClosed,

    #[error("reaper background queue is full (capacity {capacity})")]
    ReaperQueueFull { capacity: usize },

    #[error("background task failed: {0}")]
    TaskJoin(String),

    #[error("i/o error at {path}: {source}")]
    IoPath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

impl GitError {
    /// Constructs a [`GitError::IoPath`] attached to `path`.
    pub fn io_path(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::IoPath {
            path: path.into(),
            source,
        }
    }
}

impl From<RepoSlugError> for GitError {
    fn from(err: RepoSlugError) -> Self {
        Self::InvalidRepoSlug {
            input: err.input,
            reason: err.reason,
        }
    }
}

/// Structured reasons `WorkspaceReaperConfig` validation can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReaperConfigError {
    #[error("queue capacity must be at least 1")]
    ZeroQueueCapacity,
    #[error("workspaces_root and trash_root must be distinct directories")]
    SameWorkspacesAndTrashRoot,
    #[error("workspaces_root and trash_root must not overlap or contain each other")]
    OverlappingWorkspacesAndTrashRoot,
    #[error("workspaces_root and trash_root must reside on the same filesystem")]
    CrossDeviceTrashRoot,
}
