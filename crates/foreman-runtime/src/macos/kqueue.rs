//! Real kernel `kqueue(2)` process exit supervisor for macOS.
//!
//! Registers `EVFILT_PROC` with `NOTE_EXIT | NOTE_EXITSTATUS` + `EV_ONESHOT` on a
//! dedicated OS thread woken via a self-pipe (`EVFILT_READ`) for clean shutdown,
//! achieving zero polling sleeps and zero zombie accumulation.

use std::collections::{HashMap, hash_map::Entry};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use foreman_protocol::LaneExitOutcome;
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use tokio::sync::oneshot;

use crate::error::RuntimeError;
use crate::lock_unpoisoned;
use crate::process::{
    child_exited_unreaped, decode_wait_status, reap_child, snapshot_pgid_survivors_excluding,
    verify_process_identity,
};
use crate::runtime::ProcessIdentity;
use crate::supervisor::OwnedExitCallback;

const EXTERNAL_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitStatusCapture {
    WithExitStatus,
    ExitOnly,
    /// Fallback for macOS `P_SUGID` setuid-root `sudo` children where `EVFILT_PROC`
    /// returns `EACCES`/`EPERM` even for `NOTE_EXIT`; driven by `EVFILT_SIGNAL(SIGCHLD)`.
    SigchldFallback,
    /// Fallback for reattached `P_SUGID` / cross-UID processes when `EVFILT_PROC` denies `NOTE_EXIT`.
    ExternalPollFallback,
}

enum WatchOwnership {
    Owned {
        identity: ProcessIdentity,
        on_exit: OwnedExitCallback,
    },
    External(ProcessIdentity),
}

impl WatchOwnership {
    const fn is_owned(&self) -> bool {
        matches!(self, Self::Owned { .. })
    }
}

struct WatchEntry {
    ownership: WatchOwnership,
    exit_status_capture: ExitStatusCapture,
    waiters: Vec<oneshot::Sender<LaneExitOutcome>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownMode {
    Running,
    /// Stop immediately (no owned children remain).
    Immediate,
    /// Keep reaping remaining owned children via `waitpid(2)` until none remain, then exit.
    DrainOwnedThenExit,
}

struct SharedState {
    shutdown: ShutdownMode,
    watched: HashMap<u32, WatchEntry>,
}

/// Event-driven macOS `kqueue(2)` process supervisor.
pub struct KqueueSupervisor {
    kq_fd: Arc<OwnedFd>,
    wake_writer: PipeWriter,
    state: Arc<Mutex<SharedState>>,
    thread: Option<JoinHandle<()>>,
}

impl KqueueSupervisor {
    /// Creates the kernel kqueue descriptor, self-pipe, and dedicated event loop thread.
    pub fn new() -> Result<Self, RuntimeError> {
        // SAFETY: `kqueue` takes no arguments and returns a fresh descriptor on success.
        let raw_kq = unsafe { libc::kqueue() };
        if raw_kq < 0 {
            return Err(RuntimeError::Io(io::Error::last_os_error()));
        }
        // SAFETY: `raw_kq` is a freshly allocated valid kernel file descriptor.
        let kq_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw_kq) });
        fcntl(&*kq_fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;

        let (wake_reader, wake_writer) = io::pipe()?;
        fcntl(&wake_reader, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::from)?;
        fcntl(&wake_writer, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::from)?;

        let init_changes = [
            make_kevent(
                wake_reader.as_raw_fd() as libc::uintptr_t,
                libc::EVFILT_READ,
                libc::EV_ADD | libc::EV_CLEAR,
                0,
            ),
            make_kevent(
                libc::SIGCHLD as libc::uintptr_t,
                libc::EVFILT_SIGNAL,
                libc::EV_ADD | libc::EV_CLEAR,
                0,
            ),
        ];
        kevent_ctl(kq_fd.as_raw_fd(), &init_changes).map_err(RuntimeError::Io)?;

        let state = Arc::new(Mutex::new(SharedState {
            shutdown: ShutdownMode::Running,
            watched: HashMap::new(),
        }));

        let thread_kq = Arc::clone(&kq_fd);
        let thread_state = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("foreman-kqueue-supervisor".to_owned())
            .spawn(move || kqueue_loop(thread_kq, wake_reader, thread_state))
            .map_err(RuntimeError::Io)?;

        Ok(Self {
            kq_fd,
            wake_writer,
            state,
            thread: Some(thread),
        })
    }

    /// Registers a direct child process spawned by this runtime so pre-reap PGID survivors
    /// are captured while the zombie holds the PGID and the child is reaped via `waitpid(2)`.
    pub(crate) fn register_owned(
        &self,
        identity: ProcessIdentity,
        on_exit: OwnedExitCallback,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        let pid = identity.pid;
        let (tx, rx) = oneshot::channel();
        let mut guard = lock_unpoisoned(&self.state);
        ensure_running(&guard)?;
        let kq_raw = self.kq_fd.as_raw_fd();
        let (mut waiters, mut stale_waiters) = (vec![tx], Vec::new());
        if let Some(mut entry) = guard.watched.remove(&pid) {
            let cap = entry.exit_status_capture;
            match &entry.ownership {
                WatchOwnership::External(ext) if ext.start_time_ns != identity.start_time_ns => {
                    clear_kevent(kq_raw, pid, cap);
                    stale_waiters = entry.waiters;
                }
                WatchOwnership::External(_) if cap == ExitStatusCapture::ExternalPollFallback => {
                    waiters.extend(entry.waiters);
                }
                _ => {
                    entry.ownership = WatchOwnership::Owned { identity, on_exit };
                    entry.waiters.extend(waiters);
                    guard.watched.insert(pid, entry);
                    return Ok(rx);
                }
            }
        }

        guard.watched.insert(
            pid,
            WatchEntry {
                ownership: WatchOwnership::Owned {
                    identity,
                    on_exit: Arc::clone(&on_exit),
                },
                exit_status_capture: ExitStatusCapture::WithExitStatus,
                waiters,
            },
        );

        let res = match register_proc_event(pid, true, |p, fflags| {
            add_proc_exit_event(kq_raw, p, fflags)
        }) {
            Ok(capture_mode) => {
                if let Some(entry) = guard.watched.get_mut(&pid) {
                    entry.exit_status_capture = capture_mode;
                }
                drop(guard);
                if capture_mode == ExitStatusCapture::SigchldFallback {
                    wake_loop(&self.wake_writer);
                }
                Ok(rx)
            }
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                drop(guard);
                finalize_owned_exit(&self.state, identity, on_exit, true, None);
                Ok(rx)
            }
            Err(err) => {
                guard.watched.remove(&pid);
                drop(guard);
                Err(RuntimeError::Io(err))
            }
        };
        notify_waiters(stale_waiters, LaneExitOutcome::Unknown);
        res
    }

    /// Reattaches exit monitoring to an owned or external process.
    ///
    /// Checks owned registrations by `(pid, start_time_ns)` FIRST so a child transitioning
    /// through zombie reaping attaches cleanly without racing into `ProcessNotFound`.
    /// For external watches, falls back to `NOTE_EXIT` or identity-verified polling on `EACCES`/`EPERM`.
    pub fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        self.watch_existing_with(identity, add_proc_exit_event)
    }

    fn watch_existing_with(
        &self,
        identity: ProcessIdentity,
        add_event: impl FnMut(RawFd, u32, u32) -> io::Result<()>,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        let Some(tx) = ({
            let mut guard = lock_unpoisoned(&self.state);
            attach_watch(&mut guard, identity, tx, false)?
        }) else {
            return Ok(rx);
        };

        verify_process_identity(identity)?;

        let mut guard = lock_unpoisoned(&self.state);
        let Some(tx) = attach_watch(&mut guard, identity, tx, true)? else {
            return Ok(rx);
        };
        let mut stale_waiters = Vec::new();
        if guard.watched.contains_key(&identity.pid) {
            verify_process_identity(identity)?;
            let kq = self.kq_fd.as_raw_fd();
            if let Some(stale) = guard.watched.remove(&identity.pid) {
                clear_kevent(kq, identity.pid, stale.exit_status_capture);
                stale_waiters = stale.waiters;
            }
        }

        let res = self.finish_external_registration(guard, identity, tx, add_event);
        notify_waiters(stale_waiters, LaneExitOutcome::Unknown);
        res.map(|()| rx)
    }

    fn finish_external_registration(
        &self,
        mut guard: std::sync::MutexGuard<'_, SharedState>,
        identity: ProcessIdentity,
        tx: oneshot::Sender<LaneExitOutcome>,
        mut add_event: impl FnMut(RawFd, u32, u32) -> io::Result<()>,
    ) -> Result<(), RuntimeError> {
        let kq_raw = self.kq_fd.as_raw_fd();
        let mode = match register_proc_event(identity.pid, false, |p, f| add_event(kq_raw, p, f)) {
            Ok(mode) => mode,
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                drop(guard);
                let _ = tx.send(LaneExitOutcome::Unknown);
                return Ok(());
            }
            Err(err) => return Err(RuntimeError::Io(err)),
        };
        let is_poll = mode == ExitStatusCapture::ExternalPollFallback;
        let entry = WatchEntry {
            ownership: WatchOwnership::External(identity),
            exit_status_capture: mode,
            waiters: vec![tx],
        };
        match verify_process_identity(identity) {
            Ok(()) => {
                guard.watched.insert(identity.pid, entry);
                drop(guard);
                if is_poll {
                    wake_loop(&self.wake_writer);
                }
                Ok(())
            }
            Err(RuntimeError::ProcessNotFound { .. }) => {
                if is_poll {
                    drop(guard);
                    notify_waiters(entry.waiters, LaneExitOutcome::Unknown);
                } else {
                    guard.watched.insert(identity.pid, entry);
                }
                Ok(())
            }
            Err(err) => {
                clear_kevent(kq_raw, identity.pid, mode);
                Err(err)
            }
        }
    }

    /// Returns the number of PIDs currently registered in the supervisor table.
    pub fn watched_count(&self) -> usize {
        lock_unpoisoned(&self.state).watched.len()
    }
}

impl Drop for KqueueSupervisor {
    fn drop(&mut self) {
        let has_remaining_owned = {
            let mut guard = lock_unpoisoned(&self.state);
            let non_owned_pids: Vec<u32> = guard
                .watched
                .iter()
                .filter_map(|(&pid, entry)| (!entry.ownership.is_owned()).then_some(pid))
                .collect();
            for pid in non_owned_pids {
                if let Some(entry) = guard.watched.remove(&pid) {
                    clear_kevent(self.kq_fd.as_raw_fd(), pid, entry.exit_status_capture);
                }
            }
            if guard.watched.is_empty() {
                guard.shutdown = ShutdownMode::Immediate;
                false
            } else {
                guard.shutdown = ShutdownMode::DrainOwnedThenExit;
                true
            }
        };

        wake_loop(&self.wake_writer);

        // When owned children remain alive, dropping `JoinHandle` detaches the lightweight
        // reaper thread so it reaps every remaining child via `waitpid(2)` and exits
        // automatically once `watched` becomes empty.
        if let Some(handle) = self.thread.take()
            && !has_remaining_owned
        {
            let _ = handle.join();
        }
    }
}

fn clear_kevent(kq_raw: RawFd, pid: u32, capture: ExitStatusCapture) {
    if capture != ExitStatusCapture::ExternalPollFallback {
        let _ = delete_proc_exit_event(kq_raw, pid);
    }
}

fn ensure_running(guard: &SharedState) -> Result<(), RuntimeError> {
    if guard.shutdown != ShutdownMode::Running {
        return Err(RuntimeError::SupervisorUnavailable {
            reason: "kqueue supervisor has shut down".to_owned(),
        });
    }
    Ok(())
}

fn attach_watch(
    guard: &mut SharedState,
    identity: ProcessIdentity,
    tx: oneshot::Sender<LaneExitOutcome>,
    attach_external: bool,
) -> Result<Option<oneshot::Sender<LaneExitOutcome>>, RuntimeError> {
    ensure_running(guard)?;
    if let Some(entry) = guard.watched.get_mut(&identity.pid) {
        match &entry.ownership {
            WatchOwnership::Owned {
                identity: owned_id, ..
            } => {
                if owned_id.start_time_ns != identity.start_time_ns {
                    return Err(RuntimeError::PidReused {
                        pid: identity.pid,
                        expected_start_time_ns: identity.start_time_ns,
                        actual_start_time_ns: owned_id.start_time_ns,
                    });
                }
                entry.waiters.push(tx);
                return Ok(None);
            }
            WatchOwnership::External(ext)
                if attach_external && ext.start_time_ns == identity.start_time_ns =>
            {
                entry.waiters.push(tx);
                return Ok(None);
            }
            WatchOwnership::External(_) => {}
        }
    }
    Ok(Some(tx))
}

fn finalize_owned_exit(
    state: &Mutex<SharedState>,
    identity: ProcessIdentity,
    on_exit: OwnedExitCallback,
    block_reap: bool,
    kqueue_outcome: Option<LaneExitOutcome>,
) {
    let survivors = snapshot_pgid_survivors_excluding(identity);
    let flags = (!block_reap).then_some(WaitPidFlag::WNOHANG);
    let outcome = reap_child(Pid::from_raw(identity.pid as i32), flags)
        .ok()
        .flatten()
        .or(kqueue_outcome)
        .unwrap_or(LaneExitOutcome::Unknown);
    on_exit(identity, outcome, survivors);
    let waiters = lock_unpoisoned(state)
        .watched
        .remove(&identity.pid)
        .map(|e| e.waiters)
        .unwrap_or_default();
    notify_waiters(waiters, outcome);
}

fn register_proc_event(
    pid: u32,
    allow_sigchld_fallback: bool,
    mut add_fn: impl FnMut(u32, u32) -> io::Result<()>,
) -> io::Result<ExitStatusCapture> {
    let is_perm = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM));
    match add_fn(pid, libc::NOTE_EXIT | libc::NOTE_EXITSTATUS) {
        Ok(()) => Ok(ExitStatusCapture::WithExitStatus),
        Err(err) if is_perm(&err) => match add_fn(pid, libc::NOTE_EXIT) {
            Ok(()) => Ok(ExitStatusCapture::ExitOnly),
            Err(err2) if is_perm(&err2) => Ok(if allow_sigchld_fallback {
                ExitStatusCapture::SigchldFallback
            } else {
                ExitStatusCapture::ExternalPollFallback
            }),
            Err(err2) => Err(err2),
        },
        Err(err) => Err(err),
    }
}

fn resolve_external_outcome(
    capture: ExitStatusCapture,
    fflags: u32,
    data: isize,
) -> LaneExitOutcome {
    match capture {
        ExitStatusCapture::WithExitStatus if (fflags & libc::NOTE_EXITSTATUS) != 0 => {
            decode_wait_status(data as i32)
        }
        ExitStatusCapture::WithExitStatus
        | ExitStatusCapture::ExitOnly
        | ExitStatusCapture::SigchldFallback
        | ExitStatusCapture::ExternalPollFallback => LaneExitOutcome::Unknown,
    }
}

fn wake_loop(mut writer: &PipeWriter) {
    let _ = writer.write(&[1]);
}

fn peek_zombie_nonblocking(pid: u32) -> Option<bool> {
    match child_exited_unreaped(Pid::from_raw(pid as i32)) {
        Ok(exited) => Some(exited),
        Err(Errno::ECHILD) => Some(true),
        Err(_) => None,
    }
}

fn reap_all_sigchld_fallback_pids(state: &Mutex<SharedState>) {
    let fallback_entries: Vec<(ProcessIdentity, OwnedExitCallback)> = lock_unpoisoned(state)
        .watched
        .values()
        .filter_map(
            |entry| match (&entry.ownership, entry.exit_status_capture) {
                (
                    WatchOwnership::Owned { identity, on_exit },
                    ExitStatusCapture::SigchldFallback,
                ) => Some((*identity, Arc::clone(on_exit))),
                _ => None,
            },
        )
        .collect();
    for (identity, on_exit) in fallback_entries {
        if peek_zombie_nonblocking(identity.pid) == Some(true) {
            finalize_owned_exit(state, identity, on_exit, false, None);
        }
    }
}

fn poll_all_external_fallback_pids(
    state: &Mutex<SharedState>,
    mut probe: impl FnMut(ProcessIdentity) -> Result<(), RuntimeError>,
) {
    let mut active = Vec::new();
    lock_unpoisoned(state).watched.retain(|_, e| {
        if let (WatchOwnership::External(identity), ExitStatusCapture::ExternalPollFallback) =
            (&e.ownership, e.exit_status_capture)
        {
            e.waiters.retain(|tx| !tx.is_closed());
            if e.waiters.is_empty() {
                return false;
            }
            active.push(*identity);
        }
        true
    });
    for id in active {
        if matches!(
            probe(id),
            Err(RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. })
        ) {
            let mut g = lock_unpoisoned(state);
            if let Entry::Occupied(occ) = g.watched.entry(id.pid)
                && occ.get().exit_status_capture == ExitStatusCapture::ExternalPollFallback
                && matches!(occ.get().ownership, WatchOwnership::External(c) if c.start_time_ns == id.start_time_ns)
            {
                let e = occ.remove();
                drop(g);
                notify_waiters(e.waiters, LaneExitOutcome::Unknown);
            }
        }
    }
}

fn handle_proc_event(state: &Mutex<SharedState>, ev: &libc::kevent) {
    let pid = ev.ident as u32;
    let (identity, on_exit) = {
        let mut guard = lock_unpoisoned(state);
        let Entry::Occupied(entry) = guard.watched.entry(pid) else {
            return;
        };
        match &entry.get().ownership {
            WatchOwnership::Owned { identity, on_exit } => (*identity, Arc::clone(on_exit)),
            WatchOwnership::External(_) => {
                let entry = entry.remove();
                drop(guard);
                let outcome =
                    resolve_external_outcome(entry.exit_status_capture, ev.fflags, ev.data);
                notify_waiters(entry.waiters, outcome);
                return;
            }
        }
    };
    let kqueue_outcome =
        ((ev.fflags & libc::NOTE_EXITSTATUS) != 0).then(|| decode_wait_status(ev.data as i32));
    finalize_owned_exit(state, identity, on_exit, true, kqueue_outcome);
}

fn dispatch_kevents(
    events: &[libc::kevent],
    mut wake_reader: &PipeReader,
    state: &Mutex<SharedState>,
) -> bool {
    let wake_ident = wake_reader.as_raw_fd() as libc::uintptr_t;
    let mut force_poll = false;
    for ev in events {
        if ev.filter == libc::EVFILT_READ && ev.ident == wake_ident {
            let mut buf = [0u8; 64];
            while matches!(wake_reader.read(&mut buf), Ok(1..)) {}
            reap_all_sigchld_fallback_pids(state);
            force_poll = true;
        } else if ev.filter == libc::EVFILT_SIGNAL && ev.ident == libc::SIGCHLD as libc::uintptr_t {
            reap_all_sigchld_fallback_pids(state);
        } else if ev.filter == libc::EVFILT_PROC {
            handle_proc_event(state, ev);
        }
    }
    force_poll
}

fn kqueue_loop(kq_fd: Arc<OwnedFd>, wake_reader: PipeReader, state: Arc<Mutex<SharedState>>) {
    let mut events = [make_kevent(0, 0, 0, 0); 64];
    let poll_timeout = libc::timespec {
        tv_sec: EXTERNAL_POLL_INTERVAL.as_secs() as libc::time_t,
        tv_nsec: EXTERNAL_POLL_INTERVAL.subsec_nanos() as libc::c_long,
    };
    let mut last_external_poll = Instant::now();

    loop {
        let has_poll = {
            let g = lock_unpoisoned(&state);
            if should_exit_loop(&g) {
                break;
            }
            g.watched
                .values()
                .any(|e| e.exit_status_capture == ExitStatusCapture::ExternalPollFallback)
        };
        let timeout_ptr = if has_poll {
            &poll_timeout as *const _
        } else {
            std::ptr::null()
        };

        // SAFETY: kq_fd is open, events has 64 writable entries, and timeout_ptr is null
        // or borrows poll_timeout for the duration of the call. There are no input changes.
        let n = unsafe {
            libc::kevent(
                kq_fd.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                timeout_ptr,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            tracing::warn!(%err, "kqueue supervisor wait loop exited on error");
            break;
        }

        let force_poll = dispatch_kevents(&events[..n as usize], &wake_reader, &state);
        let poll_due = n == 0 || last_external_poll.elapsed() >= EXTERNAL_POLL_INTERVAL;
        if force_poll || (has_poll && poll_due) {
            poll_all_external_fallback_pids(&state, verify_process_identity);
            last_external_poll = Instant::now();
        }

        if should_exit_loop(&lock_unpoisoned(&state)) {
            break;
        }
    }
}

fn should_exit_loop(state: &SharedState) -> bool {
    match state.shutdown {
        ShutdownMode::Running => false,
        ShutdownMode::Immediate => true,
        ShutdownMode::DrainOwnedThenExit => state.watched.is_empty(),
    }
}

const fn make_kevent(ident: libc::uintptr_t, filter: i16, flags: u16, fflags: u32) -> libc::kevent {
    libc::kevent {
        ident,
        filter,
        flags,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

fn kevent_ctl(kq_fd: RawFd, changes: &[libc::kevent]) -> io::Result<()> {
    let count = libc::c_int::try_from(changes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: changes points to count initialized entries. No output buffer or timeout is supplied.
    let rc = unsafe {
        libc::kevent(
            kq_fd,
            changes.as_ptr(),
            count,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn add_proc_exit_event(kq_fd: RawFd, pid: u32, fflags: u32) -> io::Result<()> {
    kevent_ctl(
        kq_fd,
        &[make_kevent(
            pid as libc::uintptr_t,
            libc::EVFILT_PROC,
            libc::EV_ADD | libc::EV_ONESHOT,
            fflags,
        )],
    )
}

fn delete_proc_exit_event(kq_fd: RawFd, pid: u32) -> io::Result<()> {
    kevent_ctl(
        kq_fd,
        &[make_kevent(
            pid as libc::uintptr_t,
            libc::EVFILT_PROC,
            libc::EV_DELETE,
            0,
        )],
    )
}

fn notify_waiters(waiters: Vec<oneshot::Sender<LaneExitOutcome>>, outcome: LaneExitOutcome) {
    for tx in waiters {
        let _ = tx.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_watch_falls_back_from_exitstatus_to_exit_only_to_sigchld_on_eacces_eperm() {
        for errno in [libc::EACCES, libc::EPERM] {
            let mut seen = Vec::new();
            let mode = register_proc_event(4242, true, |_pid, fflags| {
                seen.push(fflags);
                if (fflags & libc::NOTE_EXITSTATUS) != 0 {
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(())
                }
            })
            .unwrap();
            assert_eq!(mode, ExitStatusCapture::ExitOnly);
            assert_eq!(
                seen,
                vec![libc::NOTE_EXIT | libc::NOTE_EXITSTATUS, libc::NOTE_EXIT]
            );

            let mut seen_both = Vec::new();
            let fallback = register_proc_event(4242, true, |_pid, fflags| {
                seen_both.push(fflags);
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap();
            assert_eq!(fallback, ExitStatusCapture::SigchldFallback);
            assert_eq!(
                seen_both,
                vec![libc::NOTE_EXIT | libc::NOTE_EXITSTATUS, libc::NOTE_EXIT]
            );
        }

        let err = register_proc_event(4242, true, |_pid, _fflags| {
            Err(io::Error::from_raw_os_error(libc::ESRCH))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    #[tokio::test]
    #[allow(clippy::zombie_processes)] // Reaped directly via `KqueueSupervisor` `waitpid(2)` fallback.
    async fn sigchld_fallback_reaps_owned_child_via_kqueue_evfilt_signal() {
        let supervisor = KqueueSupervisor::new().unwrap();
        let (reader, writer) = std::io::pipe().unwrap();
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _; exit 7"])
            .stdin(std::process::Stdio::from(reader))
            .spawn()
            .unwrap();
        let pid = child.id();
        let identity = ProcessIdentity {
            pid,
            pgid: pid,
            start_time_ns: crate::process::process_start_time_ns(pid).unwrap(),
        };
        let (tx, rx) = oneshot::channel();
        lock_unpoisoned(&supervisor.state).watched.insert(
            pid,
            WatchEntry {
                ownership: WatchOwnership::Owned {
                    identity,
                    on_exit: Arc::new(|_, _, _| {}),
                },
                exit_status_capture: ExitStatusCapture::SigchldFallback,
                waiters: vec![tx],
            },
        );
        wake_loop(&supervisor.wake_writer);
        drop(writer);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
            .await
            .expect("SIGCHLD fallback must deliver exit promptly without polling")
            .unwrap();
        assert_eq!(outcome, LaneExitOutcome::Exited { code: 7 });
        assert_eq!(supervisor.watched_count(), 0);
    }

    #[test]
    fn external_watch_retries_without_exitstatus_on_eacces_and_eperm() {
        for errno in [libc::EACCES, libc::EPERM] {
            let mut seen_fflags = Vec::new();
            let capture = register_proc_event(4242, false, |_pid, fflags| {
                seen_fflags.push(fflags);
                if (fflags & libc::NOTE_EXITSTATUS) != 0 {
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(())
                }
            })
            .unwrap();

            assert_eq!(capture, ExitStatusCapture::ExitOnly);
            assert_eq!(
                seen_fflags,
                vec![libc::NOTE_EXIT | libc::NOTE_EXITSTATUS, libc::NOTE_EXIT]
            );
            assert_eq!(
                resolve_external_outcome(capture, libc::NOTE_EXIT | libc::NOTE_EXITSTATUS, 42 << 8),
                LaneExitOutcome::Unknown
            );
            assert_eq!(
                register_proc_event(4242, false, |_, _| Err(io::Error::from_raw_os_error(errno)))
                    .unwrap(),
                ExitStatusCapture::ExternalPollFallback
            );
        }

        let mut attempts = 0usize;
        let err = register_proc_event(4242, false, |_pid, _fflags| {
            attempts += 1;
            Err(io::Error::from_raw_os_error(libc::ESRCH))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    #[tokio::test]
    #[allow(clippy::zombie_processes)] // Owned children are reaped directly via `KqueueSupervisor`.
    async fn external_poll_fallback_verifies_start_time_and_evicts_stale_entries() {
        use LaneExitOutcome::{Exited, Unknown};
        use std::process::{Command, Stdio};

        let e = io::Error::from_raw_os_error;
        let recv = |rx| tokio::time::timeout(Duration::from_secs(3), rx);
        let spawn = |code: i32| {
            let (pr, pw) = std::io::pipe().unwrap();
            let c = Command::new("/bin/sh")
                .args(["-c", &format!("read _; exit {code}")])
                .stdin(Stdio::from(pr))
                .spawn()
                .unwrap();
            let pid = c.id();
            let id = ProcessIdentity {
                pid,
                pgid: pid,
                start_time_ns: crate::process::process_start_time_ns(pid).unwrap(),
            };
            (c, pw, id)
        };
        let put = |st: &Mutex<SharedState>, identity: ProcessIdentity| {
            let (tx, rx) = oneshot::channel();
            let entry = WatchEntry {
                ownership: WatchOwnership::External(identity),
                exit_status_capture: ExitStatusCapture::ExternalPollFallback,
                waiters: vec![tx],
            };
            lock_unpoisoned(st).watched.insert(identity.pid, entry);
            rx
        };

        let sup = KqueueSupervisor::new().unwrap();
        let (mut c1, pw1, id1) = spawn(0);
        let mut stale = id1;
        stale.start_time_ns -= 1;
        let stale_rx = put(&sup.state, stale);
        let eperm = |_: RawFd, _: u32, _: u32| Err(e(libc::EPERM));
        let rx1 = sup.watch_existing_with(id1, eperm).unwrap();
        let rx1b = sup.watch_existing_with(id1, |_, _, _| panic!()).unwrap();
        let bad = sup.watch_existing(stale);
        assert!(matches!(bad, Err(RuntimeError::PidReused { .. })));
        drop(pw1);
        let _ = c1.wait();
        for rx in [stale_rx, rx1, rx1b] {
            assert_eq!(recv(rx).await.unwrap().unwrap(), Unknown);
        }
        assert_eq!(sup.watched_count(), 0);

        for (same, code, old_want) in [(false, 11, Unknown), (true, 12, Exited { code: 12 })] {
            let (_c, pw, id) = spawn(code);
            let mut old = id;
            old.start_time_ns -= u64::from(!same);
            let old_rx = put(&sup.state, old);
            let rx = sup.register_owned(id, Arc::new(|_, _, _| {})).unwrap();
            let cap = lock_unpoisoned(&sup.state).watched[&id.pid].exit_status_capture;
            assert_ne!(cap, ExitStatusCapture::ExternalPollFallback);
            drop(pw);
            assert_eq!(recv(rx).await.unwrap().unwrap(), Exited { code });
            assert_eq!(recv(old_rx).await.unwrap().unwrap(), old_want);
        }

        let st = Mutex::new(SharedState {
            shutdown: ShutdownMode::Running,
            watched: HashMap::new(),
        });
        let mut id = id1;
        let mut rx_l = put(&st, id);
        id.pid += 1;
        drop(put(&st, id));
        poll_all_external_fallback_pids(&st, |_| Err(RuntimeError::Io(e(libc::ENOMEM))));
        assert_eq!(lock_unpoisoned(&st).watched.len(), 1);
        poll_all_external_fallback_pids(&st, |i| {
            Err(RuntimeError::PidReused {
                pid: i.pid,
                expected_start_time_ns: i.start_time_ns,
                actual_start_time_ns: i.start_time_ns + 1,
            })
        });
        assert!(lock_unpoisoned(&st).watched.is_empty() && rx_l.try_recv().unwrap() == Unknown);
    }

    #[tokio::test]
    async fn watch_existing_attaches_to_owned_entry_without_needing_live_sysctl() {
        let supervisor = KqueueSupervisor::new().unwrap();
        let fake_identity = ProcessIdentity {
            pid: 999_991,
            pgid: 999_991,
            start_time_ns: 42_000,
        };
        let (tx_existing, _rx_existing) = oneshot::channel();
        lock_unpoisoned(&supervisor.state).watched.insert(
            fake_identity.pid,
            WatchEntry {
                ownership: WatchOwnership::Owned {
                    identity: fake_identity,
                    on_exit: Arc::new(|_, _, _| {}),
                },
                exit_status_capture: ExitStatusCapture::WithExitStatus,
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

        let entry = lock_unpoisoned(&supervisor.state)
            .watched
            .remove(&fake_identity.pid)
            .unwrap();
        notify_waiters(entry.waiters, LaneExitOutcome::Exited { code: 3 });
        assert_eq!(
            attached_rx.await.unwrap(),
            LaneExitOutcome::Exited { code: 3 }
        );
    }
}
