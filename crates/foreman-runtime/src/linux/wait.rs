//! Native Linux/POSIX process supervision with pre-reap PGID survivor snapshots
//! (`waitid(P_PID, ..., WEXITED | WNOWAIT | WNOHANG)`) and `pidfd_open(2)` + `AsyncFd`.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_protocol::LaneExitOutcome;
use nix::errno::Errno;
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use tokio::signal::unix::{SignalKind, signal as unix_signal};
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;

use crate::error::RuntimeError;
use crate::lock_unpoisoned;
use crate::process::{
    child_exit_unreaped, reap_child, snapshot_pgid_survivors_excluding, verify_process_identity,
};
use crate::runtime::ProcessIdentity;
use crate::supervisor::OwnedExitCallback;

struct OwnedWatchEntry {
    identity: ProcessIdentity,
    waiters: Vec<oneshot::Sender<LaneExitOutcome>>,
}

/// Event-driven Linux process supervisor tracking owned children and external PIDs.
pub struct LinuxWaitSupervisor {
    owned_waiters: Arc<Mutex<HashMap<u32, OwnedWatchEntry>>>,
}

impl LinuxWaitSupervisor {
    /// Creates a new Linux/POSIX supervisor.
    pub fn new() -> Result<Self, RuntimeError> {
        Ok(Self {
            owned_waiters: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) fn register_owned(
        &self,
        identity: ProcessIdentity,
        on_exit: OwnedExitCallback,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        let pid = identity.pid;
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = lock_unpoisoned(&self.owned_waiters);
            let entry = guard.entry(pid).or_insert_with(|| OwnedWatchEntry {
                identity,
                waiters: Vec::new(),
            });
            entry.identity = identity;
            entry.waiters.push(tx);
        }

        let waiters = Arc::clone(&self.owned_waiters);
        tokio::spawn(async move {
            let outcome = wait_snapshot_and_reap_owned(identity, on_exit).await;
            let senders = lock_unpoisoned(&waiters)
                .remove(&pid)
                .map(|e| e.waiters)
                .unwrap_or_default();
            for sender in senders {
                let _ = sender.send(outcome);
            }
        });

        Ok(rx)
    }

    /// Reattaches exit monitoring to an owned or external process.
    ///
    /// Checks owned registrations by `(pid, start_time_ns)` FIRST so a child transitioning
    /// through zombie reaping attaches cleanly without racing into `ProcessNotFound`.
    pub fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        {
            let mut guard = lock_unpoisoned(&self.owned_waiters);
            if let Some(entry) = guard.get_mut(&identity.pid) {
                if entry.identity.start_time_ns == identity.start_time_ns {
                    let (tx, rx) = oneshot::channel();
                    entry.waiters.push(tx);
                    return Ok(rx);
                }
                return Err(RuntimeError::PidReused {
                    pid: identity.pid,
                    expected_start_time_ns: identity.start_time_ns,
                    actual_start_time_ns: entry.identity.start_time_ns,
                });
            }
        }

        verify_process_identity(identity)?;
        watch_external_process(identity)
    }

    /// Returns the number of owned child PIDs currently tracked by this supervisor.
    pub fn watched_count(&self) -> usize {
        lock_unpoisoned(&self.owned_waiters).len()
    }
}

async fn wait_snapshot_and_reap_owned(
    identity: ProcessIdentity,
    on_exit: OwnedExitCallback,
) -> LaneExitOutcome {
    #[cfg(target_os = "linux")]
    if let Ok(async_fd) = open_async_pidfd(identity.pid) {
        let _ = async_fd.readable().await;
    }

    let (outcome, survivors) = match try_snapshot_and_reap_nonblocking_async(identity).await {
        Some(result) => result,
        None => await_nonblocking_waitid_loop(identity).await,
    };

    on_exit(identity, outcome, survivors);
    outcome
}

/// Pure async fallback loop using `SIGCHLD` + a 50ms safety tick and non-blocking
/// `waitid(..., WEXITED | WNOWAIT | WNOHANG)` — never holds a `spawn_blocking` thread,
/// so Tokio runtime shutdown never hangs even if a child stays alive.
async fn await_nonblocking_waitid_loop(
    identity: ProcessIdentity,
) -> (LaneExitOutcome, Vec<ProcessIdentity>) {
    let mut sigchld = unix_signal(SignalKind::child()).ok();
    let mut fallback_tick = tokio::time::interval(Duration::from_millis(50));
    fallback_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    if let Some(result) = try_snapshot_and_reap_nonblocking_async(identity).await {
        return result;
    }
    fallback_tick.tick().await;

    loop {
        if let Some(ref mut chld) = sigchld {
            tokio::select! {
                _ = chld.recv() => {}
                _ = fallback_tick.tick() => {}
            }
        } else {
            fallback_tick.tick().await;
        }
        if let Some(result) = try_snapshot_and_reap_nonblocking_async(identity).await {
            return result;
        }
    }
}

#[cfg(target_os = "linux")]
fn open_async_pidfd(pid: u32) -> io::Result<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>> {
    use std::os::fd::{FromRawFd, OwnedFd};

    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use tokio::io::unix::AsyncFd;

    // SAFETY: pidfd_open takes a PID and flags by value and has no pointer arguments.
    let raw_fd =
        unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pidfd_open` returned a valid new file descriptor owned by this process.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw_fd as libc::c_int) };
    let flags = OFlag::from_bits_retain(fcntl(&pidfd, FcntlArg::F_GETFL)?);
    fcntl(&pidfd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    // SAFETY: `pidfd` remains open and refers to the same file description until `AsyncFd` drops.
    unsafe { AsyncFd::register(pidfd) }.map_err(io::Error::from)
}

#[cfg(target_os = "linux")]
fn resolved_unknown() -> oneshot::Receiver<LaneExitOutcome> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(LaneExitOutcome::Unknown);
    rx
}

async fn try_snapshot_and_reap_nonblocking_async(
    identity: ProcessIdentity,
) -> Option<(LaneExitOutcome, Vec<ProcessIdentity>)> {
    let pid = Pid::from_raw(identity.pid as i32);
    let observed = match child_exit_unreaped(pid) {
        Ok(Some(outcome)) => outcome,
        Err(Errno::ECHILD) => return Some((LaneExitOutcome::Unknown, Vec::new())),
        Ok(None) | Err(_) => return None,
    };

    tokio::task::spawn_blocking(move || {
        // The unreaped child reserves its PID while the process group is inspected.
        let survivors = snapshot_pgid_survivors_excluding(identity);

        let outcome = match reap_child(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(outcome) => outcome?,
            // nix has already reaped the child when decoding a real-time signal returns EINVAL.
            Err(Errno::EINVAL) => observed,
            Err(_) => LaneExitOutcome::Unknown,
        };

        Some((outcome, survivors))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(target_os = "linux")]
fn watch_external_process(
    identity: ProcessIdentity,
) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
    let async_fd = match open_async_pidfd(identity.pid) {
        Ok(fd) => fd,
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => return Ok(resolved_unknown()),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
            return Ok(spawn_proc_fallback_watcher(identity));
        }
        Err(err) => return Err(RuntimeError::Io(err)),
    };
    // Re-verify live identity after `pidfd_open` to defeat TOCTOU PID reuse and zombies.
    match verify_process_identity(identity) {
        Ok(()) => {}
        Err(RuntimeError::ProcessNotFound { .. }) => return Ok(resolved_unknown()),
        Err(err) => return Err(err),
    }
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = tx.closed() => {}
            _ = async_fd.readable() => {
                let _ = tx.send(LaneExitOutcome::Unknown);
            }
        }
    });
    Ok(rx)
}

#[cfg(not(target_os = "linux"))]
fn watch_external_process(
    identity: ProcessIdentity,
) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
    Ok(spawn_proc_fallback_watcher(identity))
}

fn spawn_proc_fallback_watcher(identity: ProcessIdentity) -> oneshot::Receiver<LaneExitOutcome> {
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                biased;
                () = tx.closed() => break,
                _ = interval.tick() => {
                    if verify_process_identity(identity).is_err() {
                        let _ = tx.send(LaneExitOutcome::Unknown);
                        break;
                    }
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn watch_existing_attaches_to_owned_entry_before_proc_lookup() {
        let supervisor = LinuxWaitSupervisor::new().unwrap();
        let fake_identity = ProcessIdentity {
            pid: 999_992,
            pgid: 999_992,
            start_time_ns: 42_000,
        };
        let (tx_existing, _rx_existing) = oneshot::channel();
        lock_unpoisoned(&supervisor.owned_waiters).insert(
            fake_identity.pid,
            OwnedWatchEntry {
                identity: fake_identity,
                waiters: vec![tx_existing],
            },
        );

        let attached_rx = supervisor.watch_existing(fake_identity).unwrap();
        let wrong_start = ProcessIdentity {
            start_time_ns: fake_identity.start_time_ns + 1,
            ..fake_identity
        };
        assert!(matches!(
            supervisor.watch_existing(wrong_start),
            Err(RuntimeError::PidReused { .. })
        ));

        let entry = lock_unpoisoned(&supervisor.owned_waiters)
            .remove(&fake_identity.pid)
            .unwrap();
        for tx in entry.waiters {
            let _ = tx.send(LaneExitOutcome::Exited { code: 4 });
        }
        assert_eq!(
            attached_rx.await.unwrap(),
            LaneExitOutcome::Exited { code: 4 }
        );
    }
}
