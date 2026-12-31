use std::path::PathBuf;
use std::time::Duration;

use nix::time::{ClockId, clock_gettime};

/// Absolute paths of the only host programs that are started.
#[derive(Debug, Clone)]
pub struct Tools {
    pub docker: PathBuf,
    pub systemctl: PathBuf,
    pub systemd_run: PathBuf,
    pub journalctl: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub request_deadline: Duration,
    /// Longest run of a summary's source.
    pub summary_deadline: Duration,
    /// Longest time without progress while the reader does not accept output.
    pub write_stall: Duration,
    pub policy_interval: Duration,
    /// Time between `SIGTERM` and `SIGKILL`.
    pub kill_grace: Duration,
    /// Longest run of `systemctl stop` for a guest unit.
    pub stop_deadline: Duration,
    /// Shortest time between two starts in the same admission slot.
    pub admission_interval: Duration,
    /// Shortest time between two starts in the same stream slot.
    pub stream_interval: Duration,
}

/// Everything the observer takes from its host. The binary always uses [`Self::default`].
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Inventory of the guests, units and containers that a request can name.
    pub host_path: PathBuf,
    pub policy_path: PathBuf,
    /// Owner that the inventory, the policy and their directory must have.
    pub policy_uid: u32,
    pub slot_dir: PathBuf,
    pub tools: Tools,
    pub proc_root: PathBuf,
    pub disk_root: PathBuf,
    pub limits: Limits,
    /// Milliseconds on a clock that restarts only when `slot_dir` is emptied.
    pub now_ms: fn() -> u64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            host_path: "/etc/vps-observe/host.json".into(),
            policy_path: "/etc/vps-observe/policy.json".into(),
            policy_uid: 0,
            slot_dir: "/run/vps-observe/slots".into(),
            tools: Tools {
                docker: "/usr/bin/docker".into(),
                systemctl: "/usr/bin/systemctl".into(),
                systemd_run: "/usr/bin/systemd-run".into(),
                journalctl: "/usr/bin/journalctl".into(),
            },
            proc_root: "/proc".into(),
            disk_root: "/".into(),
            limits: Limits {
                request_deadline: Duration::from_secs(2),
                summary_deadline: Duration::from_secs(15),
                write_stall: Duration::from_secs(5),
                policy_interval: Duration::from_secs(1),
                kill_grace: Duration::from_millis(500),
                stop_deadline: Duration::from_secs(5),
                admission_interval: Duration::from_millis(250),
                stream_interval: Duration::from_secs(1),
            },
            now_ms: monotonic_ms,
        }
    }
}

fn monotonic_ms() -> u64 {
    clock_gettime(ClockId::CLOCK_MONOTONIC)
        .ok()
        .and_then(|now| u64::try_from(Duration::from(now).as_millis()).ok())
        .unwrap_or(0)
}
