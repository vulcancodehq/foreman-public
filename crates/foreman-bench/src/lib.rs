//! Multi-project 30-lane stress and soak benchmark harness for Foreman v2 (`foremand`).
//!
//! Exercises the real in-process `foremand` control plane (SQLite WAL, Unix domain sockets,
//! `LocalPosixRuntime`, ephemeral `PortAllocator`, `ResourceGovernor` build semaphore,
//! loopback HMAC-SHA256 webhook ingress, and local bare Git mirrors with `ConflictOracle`).

pub mod metrics;
#[cfg(feature = "soak")]
pub mod soak;

pub use metrics::{
    BenchReport, GateResult, HostPressureSummary, LatencyStats, MAX_CONFLICT_WAKE_MS,
    MAX_RPC_P99_US, MAX_SCAFFOLDING_RSS_BYTES, RELAXED_SCAFFOLDING_RSS_BYTES,
    current_process_rss_bytes, parse_linux_statm_rss_bytes,
};
#[cfg(feature = "soak")]
pub use soak::{BenchError, SoakConfig, run_soak};
