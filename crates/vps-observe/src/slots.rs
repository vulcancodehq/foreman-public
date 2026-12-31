use std::fs::{File, TryLockError};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::OwnedFd;
use std::time::Duration;

use foreman_ipc::ensure_trusted_runtime_dir;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;

use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::TargetName;

/// Requests that are being read, and summaries.
const ADMISSION: &[&str] = &[
    "admission-0",
    "admission-1",
    "admission-2",
    "admission-3",
    "admission-4",
    "admission-5",
    "admission-6",
    "admission-7",
];
const TAILS: &[&str] = &["tail-0", "tail-1", "tail-2", "tail-3"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pool<'a> {
    Admission,
    Events(&'a TargetName),
    Lane(&'a TargetName),
    Tails,
}

impl Pool<'_> {
    fn start_interval(self, config: &RuntimeConfig) -> Duration {
        match self {
            Self::Admission => config.limits.admission_interval,
            Self::Events(_) | Self::Lane(_) | Self::Tails => config.limits.stream_interval,
        }
    }
}

/// Holds an exclusive `flock(2)`, which the kernel releases when this process ends in any way.
#[derive(Debug)]
pub(crate) struct Slot(File);

impl Drop for Slot {
    fn drop(&mut self) {
        // A child between fork(2) and execve(2) still shares the lock, so closing cannot release it.
        let _ = self.0.unlock();
    }
}

/// Takes a free slot whose last start is long enough ago. Never waits.
pub(crate) fn acquire(config: &RuntimeConfig, pool: Pool<'_>) -> Result<Slot, ObserveError> {
    let dir = ensure_trusted_runtime_dir(&config.slot_dir, 0o700, None)
        .map_err(|_| ObserveError::SlotsUnavailable)?;
    let interval = pool.start_interval(config);
    let now_ms = (config.now_ms)();
    let try_slot =
        |name: &str| take(&dir, name, now_ms, interval).map_err(|_| ObserveError::SlotsUnavailable);
    match pool {
        Pool::Admission => {
            for name in ADMISSION {
                if let Some(slot) = try_slot(name)? {
                    return Ok(slot);
                }
            }
        }
        Pool::Tails => {
            for name in TAILS {
                if let Some(slot) = try_slot(name)? {
                    return Ok(slot);
                }
            }
        }
        Pool::Events(target) => {
            if let Some(slot) = try_slot(&format!("foreman-events-{}", target.as_str()))? {
                return Ok(slot);
            }
        }
        Pool::Lane(target) => {
            if let Some(slot) = try_slot(&format!("active-lane-{}", target.as_str()))? {
                return Ok(slot);
            }
        }
    }
    Err(ObserveError::Busy)
}

fn take(
    dir: &OwnedFd,
    name: &str,
    now_ms: u64,
    interval: Duration,
) -> std::io::Result<Option<Slot>> {
    let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let slot = Slot(File::from(openat(
        dir,
        name,
        flags,
        Mode::from_bits_truncate(0o600),
    )?));
    let mut file = &slot.0;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut last = [0; 8];
    let started = file.read_exact(&mut last).is_ok();
    let since = now_ms.checked_sub(u64::from_le_bytes(last));
    if started && since.is_some_and(|ms| Duration::from_millis(ms) < interval) {
        return Ok(None);
    }
    file.rewind()?;
    file.write_all(&now_ms.to_le_bytes())?;
    Ok(Some(slot))
}
