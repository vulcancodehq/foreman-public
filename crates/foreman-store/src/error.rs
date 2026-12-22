//! Typed errors and integer/boolean conversion helpers for `foreman-store`.

use foreman_protocol::{LaneState, ParseEnumError};
use thiserror::Error;

/// Result alias for store operations.
pub type StoreResult<T> = Result<T, StoreError>;

/// Errors returned by SQLite store initialization, migrations, and queries.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid canonical enum in store: {0}")]
    InvalidEnum(#[from] ParseEnumError),

    #[error(
        "migration {version} ({name}) checksum mismatch: expected {expected}, recorded {actual}"
    )]
    MigrationChecksumMismatch {
        version: i64,
        name: String,
        expected: String,
        actual: String,
    },

    #[error("migration {version} ({name}) name mismatch: expected {expected}, recorded {actual}")]
    MigrationNameMismatch {
        version: i64,
        name: String,
        expected: String,
        actual: String,
    },

    #[error("invalid migration set at version {version}: {detail}")]
    MigrationOrderInvalid { version: i64, detail: String },

    #[error("migration {version} ({name}) failed: {source}")]
    MigrationFailed {
        version: i64,
        name: String,
        #[source]
        source: rusqlite::Error,
    },

    #[error("invalid lane transition for {attempt_id}: {from} -> {to}")]
    InvalidLaneTransition {
        attempt_id: String,
        from: LaneState,
        to: LaneState,
    },

    #[error("lane {attempt_id} still records process {pid}")]
    LaneProcessRecorded { attempt_id: String, pid: u32 },

    #[error("{entity} not found: {key}")]
    NotFound { entity: &'static str, key: String },

    #[error("invalid value for {field}: {detail}")]
    InvalidValue { field: &'static str, detail: String },

    #[error("sqlite pragma {pragma} verification failed: expected {expected}, got {actual}")]
    PragmaVerificationFailed {
        pragma: &'static str,
        expected: String,
        actual: String,
    },

    #[error("store writer actor is closed")]
    WriterClosed,

    #[error("store reader pool is closed")]
    ReaderPoolClosed,

    #[error("background store task failed: {0}")]
    TaskJoin(String),
}

pub fn u64_to_sql(value: u64, field: &'static str) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| StoreError::InvalidValue {
        field,
        detail: format!("{value} exceeds SQLite signed 64-bit integer range"),
    })
}

pub fn sql_to_u64(value: i64, field: &'static str) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| StoreError::InvalidValue {
        field,
        detail: format!("negative SQLite integer {value} cannot convert to u64"),
    })
}

pub fn sql_to_u32(value: i64, field: &'static str) -> StoreResult<u32> {
    u32::try_from(value).map_err(|_| StoreError::InvalidValue {
        field,
        detail: format!("SQLite integer {value} out of u32 range"),
    })
}

pub(crate) fn sql_to_u16(value: i64, field: &'static str) -> StoreResult<u16> {
    u16::try_from(value).map_err(|_| StoreError::InvalidValue {
        field,
        detail: format!("SQLite integer {value} out of u16 range"),
    })
}

pub(crate) const fn bool_to_sql(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

pub(crate) fn sql_to_bool(value: i64, field: &'static str) -> StoreResult<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(StoreError::InvalidValue {
            field,
            detail: format!("expected boolean integer 0 or 1, got {other}"),
        }),
    }
}
