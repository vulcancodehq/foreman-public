//! Typed error definitions for the Foreman lane runtime crate.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Convenience result alias for [`RuntimeError`].
pub type RuntimeResult<T> = Result<T, RuntimeError>;

/// Structured errors produced by [`crate::LaneRuntime`] implementations, port allocation,
/// privilege configuration, and kernel process supervision.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("failed to spawn lane process {program}: {source}")]
    SpawnFailed {
        program: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("ephemeral port pool exhausted (max_slots={max_slots})")]
    PortsExhausted { max_slots: u16 },

    #[error("port slot {slot} is out of bounds (max_slots={max_slots})")]
    PortSlotOutOfBounds { slot: u16, max_slots: u16 },

    #[error("port slot {slot} is already allocated")]
    PortSlotInUse { slot: u16 },

    #[error("invalid runtime configuration: {reason}")]
    InvalidConfig { reason: String },

    #[error("process {pid} not found")]
    ProcessNotFound { pid: u32 },

    #[error(
        "pid {pid} was reused (expected start_time_ns={expected_start_time_ns}, actual={actual_start_time_ns})"
    )]
    PidReused {
        pid: u32,
        expected_start_time_ns: u64,
        actual_start_time_ns: u64,
    },

    #[error("failed to send signal {signal} to pid {pid} (pgid {pgid}): {source}")]
    SignalFailed {
        pid: u32,
        pgid: u32,
        signal: i32,
        #[source]
        source: io::Error,
    },

    #[error("privilege drop configuration or execution failed: {reason}")]
    PrivilegeDropFailed { reason: String },

    #[error("process supervisor unavailable: {reason}")]
    SupervisorUnavailable { reason: String },

    #[error("runtime I/O error: {0}")]
    Io(#[from] io::Error),

    /// The lane process was created, then setting it up failed and the runtime killed it.
    #[error("lane process {pid} was created, then killed: {source}")]
    AfterSpawn {
        pid: u32,
        #[source]
        source: Box<RuntimeError>,
    },
}

impl RuntimeError {
    /// Marks a failure raised after the lane process `pid` was created.
    pub fn after_spawn(pid: u32, source: Self) -> Self {
        Self::AfterSpawn {
            pid,
            source: Box::new(source),
        }
    }
}
