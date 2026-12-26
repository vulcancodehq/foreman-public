use std::fs::{File, TryLockError};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::OwnedFd;
use std::time::Duration;

use foreman_ipc::ensure_trusted_runtime_dir;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;

use crate::config::RuntimeConfig;
use crate::error::ObserveError;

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
const EVENTS: &[&str] = &["foreman-events"];
const LANE: &[&str] = &["active-lane"];
const TAILS: &[&str] = &["tail-0", "tail-1", "tail-2", "tail-3"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pool {
    Admission,
    Events,
    Lane,
    Tails,
}

impl Pool {
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Admission => ADMISSION,
            Self::Events => EVENTS,
            Self::Lane => LANE,
            Self::Tails => TAILS,
        }
    }

    fn start_interval(self, config: &RuntimeConfig) -> Duration {
        match self {
            Self::Admission => config.limits.admission_interval,
            Self::Events | Self::Lane | Self::Tails => config.limits.stream_interval,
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
pub(crate) fn acquire(config: &RuntimeConfig, pool: Pool) -> Result<Slot, ObserveError> {
    let dir = ensure_trusted_runtime_dir(&config.slot_dir, 0o700, None)
        .map_err(|_| ObserveError::SlotsUnavailable)?;
    let interval = pool.start_interval(config);
    for name in pool.names() {
        let taken = take(&dir, name, (config.now_ms)(), interval)
            .map_err(|_| ObserveError::SlotsUnavailable)?;
        if let Some(slot) = taken {
            return Ok(slot);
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
