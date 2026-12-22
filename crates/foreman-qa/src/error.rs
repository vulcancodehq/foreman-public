use thiserror::Error;

pub type QaResult<T> = Result<T, QaError>;

#[derive(Debug, Error)]
pub enum QaError {
    #[error("invalid input for {field}: {detail}")]
    InvalidInput { field: &'static str, detail: String },

    #[error("failed to decode PNG image: {0}")]
    ImageDecode(String),

    #[error("failed to encode PNG image: {0}")]
    ImageEncode(String),

    #[error("PNG image exceeds safety limit: {0}")]
    ImageBomb(String),

    #[error(
        "image dimensions mismatch: expected {expected_width}x{expected_height}, got {actual_width}x{actual_height}"
    )]
    ImageDimensionMismatch {
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },

    #[error("vision payload cap exceeded: {0}")]
    PayloadCapExceeded(String),

    #[error("QA gate requires 3 distinct non-zero App IDs: {0}")]
    AppIdentityCollision(String),

    #[error("invalid evidence repository: {0}")]
    InvalidEvidenceRepo(String),

    #[error("evidence verification failed: {0}")]
    EvidenceVerification(String),

    #[error("GitHub ref update conflict after retries: {0}")]
    RefConflict(String),

    #[error("PR head moved: expected {expected}, observed {observed}")]
    StaleHead { expected: String, observed: String },

    #[error("capture execution failed: {0}")]
    Capture(String),

    #[error("vision assessment failed: {0}")]
    Vision(String),

    #[error("GitHub API error: {0}")]
    GitHub(#[from] foreman_github::GitHubError),

    #[error("store error: {0}")]
    Store(#[from] foreman_store::StoreError),

    #[error("git error: {0}")]
    Git(#[from] foreman_git::GitError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}
