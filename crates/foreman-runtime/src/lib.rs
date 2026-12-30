//! Cross-platform Foreman lane runtime, kernel process supervision, streaming pipe
//! capture, privilege dropping, isolated subprocess helpers, dynamic non-overlapping
//! ephemeral port allocation, host pressure probing, and macOS Seatbelt write-fencing.

use std::sync::{Mutex, MutexGuard};

pub mod error;
#[cfg(feature = "async-runtime")]
pub mod linux;
pub mod macos;
pub mod ports;
#[cfg(feature = "async-runtime")]
pub mod posix;
pub mod pressure;
#[cfg(feature = "async-runtime")]
pub mod process;
#[cfg(feature = "async-runtime")]
pub mod runtime;
pub mod seatbelt;
pub mod session;
#[cfg(feature = "async-runtime")]
pub mod streams;
#[cfg(feature = "async-runtime")]
pub mod subprocess;
#[cfg(feature = "async-runtime")]
pub mod supervisor;
pub mod username;
#[cfg(feature = "async-runtime")]
mod weak_lock;

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

pub use error::{RuntimeError, RuntimeResult};
pub use foreman_protocol;
pub use ports::{
    DEFAULT_PORT_POOL_BASE, DEFAULT_PORT_POOL_MAX_SLOTS, DEFAULT_PORT_POOL_STRIDE,
    EPHEMERAL_PORT_MIN, EPHEMERAL_PORT_UPPER_EXCLUSIVE, FOREMAN_PORT_BASE_ENV,
    FOREMAN_PORT_COUNT_ENV, PortAllocator, PortLease, PortPoolConfig,
};
#[cfg(feature = "async-runtime")]
pub use posix::LocalPosixRuntime;
pub use pressure::{
    FsCowInfo, HostPressureProbe, HostPressureSnapshot, NativePressureProbe, StaticPressureProbe,
    canonical_raw_level, classify_pressure_ratio, free_ratio, parse_linux_proc_meminfo,
    probe_fs_cow,
};
#[cfg(feature = "async-runtime")]
pub use process::{
    LinuxProcStat, SUDO_BIN_PATH, SignalTarget, build_clean_env, build_group_list,
    build_sudo_once_argv, build_sudo_signal_argv, decode_wait_status, is_exited_group_denial,
    list_live_pgid_members, parse_linux_proc_stat, parse_linux_proc_stat_starttime_ticks,
    process_live_start_time_ns, process_start_time_ns, signal_name, signal_process_group,
    verify_process_identity, verify_process_in_pgid,
};
#[cfg(feature = "async-runtime")]
pub use runtime::{
    BoxFuture, DEFAULT_KILL_BIN_PATH, LaneRuntime, PrivilegeStrategy, ProcessIdentity,
    SignalAuthority, SpawnSpec, SpawnedLane, StopAction, SudoSignalAuthority,
};
#[cfg(target_os = "macos")]
pub use seatbelt::check_seatbelt;
pub use seatbelt::{SANDBOX_EXEC_BIN_PATH, SandboxPolicy, render_seatbelt_profile};
pub use session::*;
#[cfg(feature = "async-runtime")]
pub use streams::{
    DEFAULT_MAX_CHUNK_BYTES, DEFAULT_OUTPUT_CHANNEL_CAPACITY, DEFAULT_TAIL_MAX_BYTES, OutputChunk,
    OutputLimits, OutputStats, OutputStream, OutputTailBuffer,
};
#[cfg(feature = "async-runtime")]
pub use supervisor::ProcessSupervisor;
pub use username::{MAX_POSIX_USERNAME_LEN, validate_posix_username};
#[cfg(feature = "async-runtime")]
pub use weak_lock::WeakLockMap;
