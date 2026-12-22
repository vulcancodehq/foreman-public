//! Signal-safe, heartbeat-enforcing, output-capped `foreman exec` implementation.
//!
//! Strictly synchronous and zero-Tokio so `foreman` preserves `<5ms` cold start and `<8 MiB` RSS.

use std::collections::VecDeque;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command as ProcessCommand, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::DateTime;
use foreman_ipc::IpcError;
use foreman_ipc::cli::{CliError, emit_result};
use foreman_protocol::{
    ERR_FORBIDDEN, ERR_NOT_FOUND, EXIT_USAGE_OR_ERROR, SlotAcquireParams, SlotHeartbeatParams,
    SlotKind, SlotLeaseView, SlotReleaseParams,
};
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, killpg, sigaction};
use nix::unistd::{Pid, getpgrp};
use serde::Serialize;
use serde_json::{Value, json};

use crate::rpc_client::{ExecAuthContext, RpcClient, RpcClientError, resolve_exec_auth};
use crate::{ExecArgs, RpcOptions};

const MAX_SLOT_WAIT_TIMEOUT_MS: u64 = 600_000;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
const PGID_POLL_SLICE: Duration = Duration::from_millis(25);
const HEARTBEAT_JOIN_GRACE: Duration = Duration::from_millis(200);
const HANDLED_SIGNALS: [Signal; 3] = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGCHLD];

static SIGNAL_GUARD_LOCK: Mutex<()> = Mutex::new(());
static WAKE_PIPE: OnceLock<(PipeReader, PipeWriter)> = OnceLock::new();
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static RECEIVED_SIGNAL: AtomicI32 = AtomicI32::new(0);

type CaptureHandle = JoinHandle<io::Result<CapturedStream>>;
type CapturePair = (CaptureHandle, CaptureHandle);

struct ChildSpec<'a> {
    program: &'a str,
    args: &'a [String],
    lease: &'a SlotLeaseView,
    json_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedStream {
    text: String,
    truncated: bool,
}

enum ChildWaitResult {
    Exited(ExitStatus),
    Signaled(i32),
    Revoked(String),
}

pub(crate) fn run_exec(rpc: RpcOptions<'_>, args: ExecArgs) -> Result<i32, CliError> {
    let (kind, program, cmd_args) = validate_exec_args(&args)?;
    let (auth, lease, timeout) = acquire_slot_lease(rpc, kind, &args)?;
    let sig_guard = ExecSignalGuard::install().map_err(|err| {
        release_slot_rpc(&auth, &lease.lease_id, timeout);
        CliError::runtime(format!("failed to install exec signal handlers: {err}"))
    })?;
    let mut lease_guard = SlotLeaseGuard::start(auth, &lease, args.lease_ttl_secs, timeout);
    if let Some(sig) = sig_guard.received_signal() {
        lease_guard.release_now();
        drop(sig_guard);
        return Ok(128 + sig);
    }

    let spec = ChildSpec {
        program,
        args: cmd_args,
        lease: &lease,
        json_mode: rpc.json,
    };
    let (wait_result, captures) = run_exec_child(&spec, &sig_guard, &lease_guard)?;
    // Release lease and restore default signal dispositions BEFORE joining capture threads so
    // an inherited-pipe descendant cannot hold the slot lease or block SIGTERM/SIGINT.
    lease_guard.release_now();
    let late_signal = sig_guard.restore_and_take_signal();
    if let Some(sig) = late_signal
        && matches!(wait_result, ChildWaitResult::Exited(_))
    {
        return Ok(128 + sig);
    }
    emit_exec_outcome(rpc.json, &lease, wait_result, captures)
}

fn validate_exec_args(args: &ExecArgs) -> Result<(SlotKind, &str, &[String]), CliError> {
    let kind = SlotKind::from_str(&args.slot).map_err(|_| {
        CliError::usage(format!("invalid --slot {:?}; expected `build`", args.slot))
    })?;
    if args.lease_ttl_secs == Some(0) {
        return Err(CliError::usage(
            "--lease-ttl-secs must be a positive integer",
        ));
    }
    if let Some(ms) = args.wait_timeout_ms
        && ms > MAX_SLOT_WAIT_TIMEOUT_MS
    {
        return Err(CliError::usage(format!(
            "--wait-timeout-ms must be <= {MAX_SLOT_WAIT_TIMEOUT_MS}, got {ms}"
        )));
    }
    let Some((program, cmd_args)) = args.command.split_first() else {
        return Err(CliError::usage("exec requires a command after `--`"));
    };
    Ok((kind, program, cmd_args))
}

fn acquire_slot_lease(
    rpc: RpcOptions<'_>,
    kind: SlotKind,
    args: &ExecArgs,
) -> Result<(ExecAuthContext, SlotLeaseView, Duration), CliError> {
    let auth = resolve_exec_auth(rpc.socket).map_err(|e| CliError::runtime(e.to_string()))?;
    let timeout = rpc.default_timeout();
    let read_timeout = args.wait_timeout_ms.map_or(timeout, |ms| {
        timeout.max(Duration::from_millis(ms).saturating_add(Duration::from_secs(5)))
    });
    let params = SlotAcquireParams {
        kind,
        holder_id: None,
        repo: None,
        lease_ttl_secs: args.lease_ttl_secs,
        wait_timeout_ms: args.wait_timeout_ms,
        capability: auth.capability.clone(),
    };
    let raw =
        slot_rpc_call(&auth, "slot.acquire", &params, read_timeout, timeout).map_err(|e| {
            CliError::runtime(scrub_capability(auth.capability.as_deref(), e.to_string()))
        })?;
    let lease: SlotLeaseView = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid slot.acquire response: {e}")))?;
    Ok((auth, lease, timeout))
}

fn run_exec_child(
    spec: &ChildSpec<'_>,
    sig_guard: &ExecSignalGuard,
    lease_guard: &SlotLeaseGuard,
) -> Result<(ChildWaitResult, Option<CapturePair>), CliError> {
    let mut cmd = ProcessCommand::new(spec.program);
    cmd.args(spec.args)
        .env("FOREMAN_SLOT_LEASE_ID", &spec.lease.lease_id)
        .env("FOREMAN_SLOT_INDEX", spec.lease.slot_index.to_string())
        .process_group(0);
    if spec.json_mode {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    } else {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| CliError::runtime(format!("failed to spawn {:?}: {e}", spec.program)))?;
    let captures = if spec.json_mode {
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = terminate_child_group(&mut child, sig_guard, Signal::SIGKILL, Duration::ZERO);
            return Err(CliError::runtime("child stdio pipes unavailable"));
        };
        Some((
            thread::spawn(move || capture_bounded_stream(out, MAX_CAPTURE_BYTES)),
            thread::spawn(move || capture_bounded_stream(err, MAX_CAPTURE_BYTES)),
        ))
    } else {
        None
    };
    let wait_result = wait_exec_child(&mut child, sig_guard, lease_guard)?;
    Ok((wait_result, captures))
}

fn wait_exec_child(
    child: &mut Child,
    sig_guard: &ExecSignalGuard,
    lease_guard: &SlotLeaseGuard,
) -> Result<ChildWaitResult, CliError> {
    loop {
        if let Some(sig) = sig_guard.received_signal() {
            let sig_kind = Signal::try_from(sig).unwrap_or(Signal::SIGTERM);
            let _ = terminate_child_group(child, sig_guard, sig_kind, TERMINATE_GRACE);
            return Ok(ChildWaitResult::Signaled(sig));
        }
        if lease_guard.is_revoked() {
            let _ = terminate_child_group(child, sig_guard, Signal::SIGTERM, TERMINATE_GRACE);
            let reason = lease_guard
                .revocation_reason()
                .unwrap_or_else(|| "slot lease heartbeat rejected by daemon".to_owned());
            return Ok(ChildWaitResult::Revoked(reason));
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|e| CliError::runtime(format!("failed to wait for child: {e}")))?
        {
            return Ok(ChildWaitResult::Exited(status));
        }
        sig_guard.poll_wake(None);
    }
}

fn emit_exec_outcome(
    json_mode: bool,
    lease: &SlotLeaseView,
    wait_result: ChildWaitResult,
    captures: Option<CapturePair>,
) -> Result<i32, CliError> {
    let join = |label: &str, h: CaptureHandle| -> Result<CapturedStream, CliError> {
        h.join()
            .map_err(|_| CliError::runtime(format!("{label} capture thread panicked")))?
            .map_err(|e| CliError::runtime(format!("failed to read child {label}: {e}")))
    };
    match wait_result {
        ChildWaitResult::Signaled(sig) => Ok(128 + sig),
        ChildWaitResult::Revoked(reason) => {
            Err(CliError::runtime(format!("slot lease revoked: {reason}")))
        }
        ChildWaitResult::Exited(status) => {
            let exit_code = status
                .code()
                .or_else(|| status.signal().map(|sig| 128 + sig))
                .unwrap_or(EXIT_USAGE_OR_ERROR);
            if let Some((out_h, err_h)) = captures {
                let (stdout, stderr) = (join("stdout", out_h)?, join("stderr", err_h)?);
                let payload = json!({
                    "lease": lease, "exit_code": exit_code,
                    "stdout": stdout.text, "stderr": stderr.text,
                    "stdout_truncated": stdout.truncated, "stderr_truncated": stderr.truncated,
                });
                emit_result(json_mode, &payload, || Ok(()))?;
            }
            Ok(exit_code)
        }
    }
}

struct ExecSignalGuard {
    _lock: MutexGuard<'static, ()>,
    wake_reader: &'static PipeReader,
    prev: Vec<(Signal, SigAction)>,
}

impl ExecSignalGuard {
    fn install() -> io::Result<Self> {
        let lock = SIGNAL_GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (reader, _) = ensure_wake_pipe()?;
        drain_wake_pipe(reader);
        RECEIVED_SIGNAL.store(0, Ordering::SeqCst);

        let action = SigAction::new(
            SigHandler::Handler(exec_signal_handler),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        let mut guard = Self {
            _lock: lock,
            wake_reader: reader,
            prev: Vec::with_capacity(HANDLED_SIGNALS.len()),
        };
        for sig in HANDLED_SIGNALS {
            // SAFETY: `exec_signal_handler` uses only async-signal-safe atomics, `errno`
            // save/restore, and `libc::write` on the permanent non-blocking pipe in `WAKE_PIPE`.
            let old = unsafe { sigaction(sig, &action) }
                .map_err(|e| io::Error::from_raw_os_error(e as i32))?;
            guard.prev.push((sig, old));
        }
        Ok(guard)
    }

    fn received_signal(&self) -> Option<i32> {
        let sig = RECEIVED_SIGNAL.load(Ordering::Acquire);
        (sig != 0).then_some(sig)
    }

    fn restore_handlers(&mut self) {
        for (sig, prev) in self.prev.drain(..).rev() {
            // SAFETY: Restores the disposition captured at `install()` while holding `_lock`.
            let _ = unsafe { sigaction(sig, &prev) };
        }
    }

    fn restore_and_take_signal(mut self) -> Option<i32> {
        self.restore_handlers();
        self.received_signal()
    }

    fn poll_wake(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|d| Instant::now() + d);
        let fd = self.wake_reader.as_raw_fd();
        while let Some(ms) = poll_timeout_ms(deadline) {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` targets the permanent wake pipe FD kept alive in `WAKE_PIPE`.
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc > 0 {
                drain_wake_pipe(self.wake_reader);
                return true;
            }
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
        false
    }
}

impl Drop for ExecSignalGuard {
    fn drop(&mut self) {
        self.restore_handlers();
    }
}

extern "C" fn exec_signal_handler(sig: libc::c_int) {
    let saved_errno = Errno::last_raw();
    if sig == libc::SIGTERM || sig == libc::SIGINT {
        let _ = RECEIVED_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    }
    let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `libc::write` is async-signal-safe; `fd` is the permanent non-blocking pipe
        // write end held in `WAKE_PIPE` for process lifetime.
        let _ = unsafe { libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1) };
    }
    Errno::set_raw(saved_errno);
}

fn ensure_wake_pipe() -> io::Result<&'static (PipeReader, PipeWriter)> {
    if let Some(pipe) = WAKE_PIPE.get() {
        return Ok(pipe);
    }
    let (reader, writer) = io::pipe()?;
    let set_nb = |fd: std::os::fd::BorrowedFd<'_>| -> io::Result<()> {
        let fl =
            fcntl(fd, FcntlArg::F_GETFL).map_err(|e| io::Error::from_raw_os_error(e as i32))?;
        fcntl(
            fd,
            FcntlArg::F_SETFL(OFlag::from_bits_retain(fl) | OFlag::O_NONBLOCK),
        )
        .map_err(|e| io::Error::from_raw_os_error(e as i32))?;
        Ok(())
    };
    set_nb(reader.as_fd())?;
    set_nb(writer.as_fd())?;
    let _ = WAKE_PIPE.set((reader, writer));
    let pipe = WAKE_PIPE
        .get()
        .ok_or_else(|| io::Error::other("wake pipe failed to initialize"))?;
    WAKE_WRITE_FD.store(pipe.1.as_raw_fd(), Ordering::Release);
    Ok(pipe)
}

fn drain_wake_pipe(mut reader: &PipeReader) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf) {
            Ok(n) if n > 0 => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
}

fn notify_wake_pipe() {
    if let Some((_, writer)) = WAKE_PIPE.get() {
        let _ = (&*writer).write(&[1]);
    }
}

fn poll_timeout_ms(deadline: Option<Instant>) -> Option<libc::c_int> {
    let Some(dl) = deadline else {
        return Some(-1);
    };
    let rem = dl.saturating_duration_since(Instant::now());
    (!rem.is_zero()).then(|| rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int)
}

fn terminate_child_group(
    child: &mut Child,
    sig_guard: &ExecSignalGuard,
    initial_sig: Signal,
    grace: Duration,
) -> io::Result<ExitStatus> {
    let raw_pid = i32::try_from(child.id()).unwrap_or(0);
    let pid = Pid::from_raw(raw_pid);
    send_group_signal(pid, initial_sig);

    let deadline = Instant::now() + grace;
    loop {
        let leader_done = child_exited_nowait(pid);
        if leader_done && !pgid_has_other_members(raw_pid, raw_pid) {
            return child.wait();
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        sig_guard.poll_wake(Some(if leader_done {
            rem.min(PGID_POLL_SLICE)
        } else {
            rem
        }));
    }

    // Leader stays unreaped until after SIGKILL so the kernel cannot recycle `raw_pid` as a PGID.
    send_group_signal(pid, Signal::SIGKILL);
    child.wait()
}

fn send_group_signal(pgid: Pid, sig: Signal) {
    if pgid.as_raw() > 1 && pgid != getpgrp() && matches!(killpg(pgid, sig), Err(Errno::ESRCH)) {
        let _ = kill(pgid, sig);
    }
}

#[cfg(target_os = "macos")]
fn child_exited_nowait(pid: Pid) -> bool {
    if pid.as_raw() <= 1 {
        return true;
    }
    loop {
        // SAFETY: `siginfo` is zeroed POD; `waitid` writes `si_pid` on exit without reaping.
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid.as_raw() as libc::id_t,
                &mut siginfo,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if rc == 0 {
            return siginfo.si_pid != 0;
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return true,
            _ => return false,
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn child_exited_nowait(pid: Pid) -> bool {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    if pid.as_raw() <= 1 {
        return true;
    }
    loop {
        match waitid(
            Id::Pid(pid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
        ) {
            Ok(WaitStatus::StillAlive) => return false,
            Ok(_) | Err(Errno::ECHILD) => return true,
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
}

#[cfg(target_os = "macos")]
fn pgid_has_other_members(pgid: libc::pid_t, leader_pid: libc::pid_t) -> bool {
    if pgid <= 1 {
        return false;
    }
    let mut pids = [0 as libc::pid_t; 64];
    let buf_bytes = std::mem::size_of_val(&pids) as libc::c_int;
    // SAFETY: `pids` is a valid writable buffer; macOS `proc_listpgrppids` returns entry count or -1.
    let count_raw = unsafe { libc::proc_listpgrppids(pgid, pids.as_mut_ptr().cast(), buf_bytes) };
    if count_raw < 0 {
        return io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    pids[..(count_raw as usize).min(pids.len())]
        .iter()
        .any(|&p| p > 1 && p != leader_pid)
}

#[cfg(not(target_os = "macos"))]
fn pgid_has_other_members(pgid: libc::pid_t, leader_pid: libc::pid_t) -> bool {
    let Ok(entries) = (pgid > 1).then(|| std::fs::read_dir("/proc")).transpose() else {
        return true;
    };
    let expected = pgid.to_string();
    entries.into_iter().flatten().flatten().any(|entry| {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else {
            return false;
        };
        pid > 1 && pid != leader_pid && linux_proc_live_in_pgid(pid, expected.as_str())
    })
}

#[cfg(not(target_os = "macos"))]
fn linux_proc_live_in_pgid(pid: libc::pid_t, expected_pgid: &str) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(tail) = bytes
        .iter()
        .rposition(|&b| b == b')')
        .and_then(|i| bytes.get(i + 1..))
        .and_then(|raw| std::str::from_utf8(raw).ok())
    else {
        return false;
    };
    let mut f = tail.split_whitespace();
    let (state, _, pgrp) = (f.next(), f.next(), f.next());
    pgrp == Some(expected_pgid) && !matches!(state, Some("Z" | "X" | "x"))
}

struct HeartbeatShared {
    stop: (Mutex<bool>, Condvar),
    revoked: AtomicBool,
    revoked_reason: Mutex<Option<String>>,
}

struct LeaseOps {
    capability: Option<String>,
    heartbeat: Box<dyn FnMut() -> Result<(), RpcClientError> + Send>,
    release: Box<dyn FnOnce() + Send>,
    wake: Box<dyn Fn() + Send>,
}

struct SlotLeaseGuard {
    shared: Arc<HeartbeatShared>,
    release_fn: Option<Box<dyn FnOnce() + Send>>,
    heartbeat_done: Option<mpsc::Receiver<()>>,
    heartbeat_thread: Option<JoinHandle<()>>,
    join_grace: Duration,
    released: bool,
}

impl SlotLeaseGuard {
    fn start(
        auth: ExecAuthContext,
        lease: &SlotLeaseView,
        ttl: Option<u64>,
        timeout: Duration,
    ) -> Self {
        let interval = heartbeat_interval_for_lease(lease, ttl);
        let (hb_auth, hb_id, rel_id) =
            (auth.clone(), lease.lease_id.clone(), lease.lease_id.clone());
        let cap = auth.capability.clone();
        Self::start_with_ops(
            interval,
            HEARTBEAT_JOIN_GRACE,
            LeaseOps {
                capability: cap,
                heartbeat: Box::new(move || {
                    let p = SlotHeartbeatParams {
                        lease_id: hb_id.clone(),
                        lease_ttl_secs: ttl,
                        capability: hb_auth.capability.clone(),
                    };
                    slot_rpc_call(&hb_auth, "slot.heartbeat", &p, timeout, timeout).map(|_| ())
                }),
                release: Box::new(move || release_slot_rpc(&auth, &rel_id, timeout)),
                wake: Box::new(notify_wake_pipe),
            },
        )
    }

    fn start_with_ops(interval: Duration, join_grace: Duration, mut ops: LeaseOps) -> Self {
        let shared = Arc::new(HeartbeatShared {
            stop: (Mutex::new(false), Condvar::new()),
            revoked: AtomicBool::new(false),
            revoked_reason: Mutex::new(None),
        });
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let hb = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            while !wait_until_deadline(&hb.stop, interval) {
                if let Err(err) = (ops.heartbeat)()
                    && is_terminal_heartbeat_error(&err)
                {
                    let scrubbed = scrub_capability(ops.capability.as_deref(), err.to_string());
                    hb.revoked_reason
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert(scrubbed);
                    hb.revoked.store(true, Ordering::Release);
                    (ops.wake)();
                    break;
                }
            }
            let _ = done_tx.try_send(());
        });
        Self {
            shared,
            release_fn: Some(ops.release),
            heartbeat_done: Some(done_rx),
            heartbeat_thread: Some(handle),
            join_grace,
            released: false,
        }
    }

    fn is_revoked(&self) -> bool {
        self.shared.revoked.load(Ordering::Acquire)
    }

    fn revocation_reason(&self) -> Option<String> {
        self.shared
            .revoked_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn release_now(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let (lock, cvar) = &self.shared.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
        // Release slot BEFORE joining heartbeat thread so a hung heartbeat cannot block release.
        if let Some(release) = self.release_fn.take() {
            release();
        }
        let finished = self.heartbeat_done.take().is_none_or(|rx| {
            matches!(
                rx.recv_timeout(self.join_grace),
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
            )
        });
        if finished && let Some(handle) = self.heartbeat_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SlotLeaseGuard {
    fn drop(&mut self) {
        self.release_now();
    }
}

fn wait_until_deadline(stop: &(Mutex<bool>, Condvar), interval: Duration) -> bool {
    let (lock, cvar) = stop;
    let deadline = Instant::now() + interval;
    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if *stopped {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        stopped = cvar
            .wait_timeout(stopped, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

fn slot_rpc_call<T: Serialize>(
    auth: &ExecAuthContext,
    op: &str,
    params: &T,
    read_timeout: Duration,
    write_timeout: Duration,
) -> Result<Value, RpcClientError> {
    let encoded = serde_json::to_value(params)
        .map_err(|e| RpcClientError::Ipc(IpcError::MalformedResponse(e.to_string())))?;
    let mut client = RpcClient::connect_with_uid(
        &auth.socket_path,
        auth.expected_peer_uid,
        Some(read_timeout),
        Some(write_timeout),
    )?;
    client.call(op, encoded)
}

fn release_slot_rpc(auth: &ExecAuthContext, lease_id: &str, timeout: Duration) {
    let params = SlotReleaseParams {
        lease_id: lease_id.to_owned(),
        capability: auth.capability.clone(),
    };
    let _ = slot_rpc_call(auth, "slot.release", &params, timeout, timeout);
}

fn is_terminal_heartbeat_error(err: &RpcClientError) -> bool {
    matches!(err, RpcClientError::Ipc(IpcError::Remote { code, .. }) if code == ERR_FORBIDDEN || code == ERR_NOT_FOUND)
}

fn capture_bounded_stream<R: Read>(mut reader: R, max_bytes: usize) -> io::Result<CapturedStream> {
    let mut ring = VecDeque::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if push_ring_bytes(&mut ring, &chunk[..n], max_bytes) {
            truncated = true;
        }
    }
    Ok(decode_captured_tail(ring.make_contiguous(), truncated))
}

fn push_ring_bytes(ring: &mut VecDeque<u8>, slice: &[u8], max_bytes: usize) -> bool {
    if max_bytes == 0 {
        return !slice.is_empty();
    }
    if slice.len() >= max_bytes {
        let truncated = slice.len() > max_bytes || !ring.is_empty();
        ring.clear();
        ring.extend(&slice[slice.len() - max_bytes..]);
        return truncated;
    }
    let overflow = (ring.len() + slice.len()).saturating_sub(max_bytes);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(slice);
    overflow > 0
}

fn decode_captured_tail(bytes: &[u8], truncated: bool) -> CapturedStream {
    let mut skip = 0usize;
    if truncated {
        while skip < 3 && skip < bytes.len() && (bytes[skip] & 0b1100_0000) == 0b1000_0000 {
            skip += 1;
        }
    }
    CapturedStream {
        text: String::from_utf8_lossy(&bytes[skip..]).into_owned(),
        truncated,
    }
}

fn scrub_capability(cap: Option<&str>, text: String) -> String {
    match cap {
        Some(secret) if !secret.is_empty() => text.replace(secret, "[REDACTED]"),
        _ => text,
    }
}

fn heartbeat_interval_for_lease(lease: &SlotLeaseView, fallback_ttl: Option<u64>) -> Duration {
    let ts = |raw: &str| {
        DateTime::parse_from_rfc3339(raw.trim())
            .ok()
            .map(|dt| dt.timestamp())
    };
    let daemon_ttl = ts(&lease.acquired_at)
        .zip(ts(&lease.expires_at))
        .and_then(|(acq, exp)| exp.checked_sub(acq))
        .and_then(|diff| (diff > 0).then_some(diff as u64));
    let effective_ttl = daemon_ttl
        .unwrap_or_else(|| fallback_ttl.unwrap_or(120))
        .min(600);
    Duration::from_secs((effective_ttl / 3).max(1))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use foreman_protocol::{ERR_INTERNAL, ERR_SHUTTING_DOWN, RpcError};

    use super::*;

    #[test]
    fn heartbeat_interval_derives_from_daemon_lease_window() {
        let lease = |acq: &str, exp: &str| SlotLeaseView {
            lease_id: "l-1".into(),
            kind: SlotKind::Build,
            slot_index: 0,
            holder_id: "h".into(),
            repo: None,
            acquired_at: acq.into(),
            heartbeat_at: acq.into(),
            expires_at: exp.into(),
        };
        assert_eq!(
            heartbeat_interval_for_lease(
                &lease("2026-12-12T00:00:00Z", "2026-12-12T00:00:15Z"),
                None
            ),
            Duration::from_secs(5)
        );
        assert_eq!(
            heartbeat_interval_for_lease(
                &lease("2026-12-12T00:00:00Z", "2026-12-12T00:00:02Z"),
                Some(120)
            ),
            Duration::from_secs(1)
        );
        assert_eq!(
            heartbeat_interval_for_lease(&lease("bad", "bad"), Some(30)),
            Duration::from_secs(10)
        );
        assert_eq!(
            heartbeat_interval_for_lease(&lease("bad", "bad"), Some(u64::MAX)),
            Duration::from_secs(200)
        );
    }

    #[test]
    fn bounded_stream_capture_enforces_cap_and_trims_utf8_boundaries() {
        let cases: &[(&str, &[u8], usize, &str, bool)] = &[
            ("empty", b"", 8, "", false),
            ("exact cap", b"abcdef", 6, "abcdef", false),
            ("over cap keeps tail", b"abcdefghij", 4, "ghij", true),
            ("zero cap truncates", b"abc", 0, "", true),
            ("2-byte utf8 split", "aéZ".as_bytes(), 2, "Z", true),
            ("3-byte utf8 split", "a€Z".as_bytes(), 3, "Z", true),
            ("4-byte utf8 split", "a🦀Z".as_bytes(), 4, "Z", true),
            (
                "trim capped at 3",
                &[b'x', 0x80, 0x80, 0x80, 0x80, b'Y'],
                5,
                "\u{FFFD}Y",
                true,
            ),
            ("untruncated invalid", &[0x80, b'Z'], 4, "\u{FFFD}Z", false),
        ];
        for &(name, input, cap, text, trunc) in cases {
            let got = capture_bounded_stream(Cursor::new(input), cap).unwrap();
            assert_eq!(
                (got.text.as_str(), got.truncated),
                (text, trunc),
                "case={name}"
            );
        }
    }

    #[test]
    fn terminal_heartbeat_error_classification_and_capability_scrubbing() {
        let remote =
            |code: &str| RpcClientError::Ipc(IpcError::from_rpc_error(RpcError::new(code, "m")));
        for (name, err, expected) in [
            ("forbidden", remote(ERR_FORBIDDEN), true),
            ("not_found", remote(ERR_NOT_FOUND), true),
            ("internal", remote(ERR_INTERNAL), false),
            ("shutting_down", remote(ERR_SHUTTING_DOWN), false),
            (
                "timeout",
                RpcClientError::Ipc(IpcError::Timeout(Duration::from_secs(1))),
                false,
            ),
            ("eof", RpcClientError::Ipc(IpcError::UnexpectedEof), false),
        ] {
            assert_eq!(is_terminal_heartbeat_error(&err), expected, "case={name}");
        }
        assert_eq!(
            scrub_capability(Some("v1.secret.sig"), "err v1.secret.sig".into()),
            "err [REDACTED]"
        );
        assert_eq!(scrub_capability(None, "plain".into()), "plain");
    }

    #[test]
    fn slot_lease_guard_releases_before_hung_heartbeat_and_signals_revocation() {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (unblock_tx, unblock_rx) = mpsc::sync_channel(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel(1);
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (rel_events, hb_events) = (Arc::clone(&events), Arc::clone(&events));

        let mut guard = SlotLeaseGuard::start_with_ops(
            Duration::ZERO,
            Duration::ZERO,
            LeaseOps {
                capability: None,
                heartbeat: Box::new(move || {
                    let _ = entered_tx.send(());
                    let _ = unblock_rx.recv();
                    hb_events.lock().unwrap().push("heartbeat_exit");
                    let _ = exited_tx.send(());
                    Ok(())
                }),
                release: Box::new(move || rel_events.lock().unwrap().push("release")),
                wake: Box::new(|| {}),
            },
        );

        entered_rx.recv().unwrap();
        guard.release_now();
        guard.release_now();
        assert_eq!(*events.lock().unwrap(), vec!["release"]);
        unblock_tx.send(()).unwrap();
        exited_rx.recv().unwrap();
        assert_eq!(*events.lock().unwrap(), vec!["release", "heartbeat_exit"]);

        let (wake_tx, wake_rx) = mpsc::sync_channel(1);
        let mut revoked_guard = SlotLeaseGuard::start_with_ops(
            Duration::ZERO,
            Duration::from_secs(1),
            LeaseOps {
                capability: Some("v1.topsecret.hmac".into()),
                heartbeat: Box::new(|| {
                    Err(RpcClientError::Ipc(IpcError::from_rpc_error(
                        RpcError::new(ERR_FORBIDDEN, "revoked v1.topsecret.hmac"),
                    )))
                }),
                release: Box::new(|| {}),
                wake: Box::new(move || {
                    let _ = wake_tx.try_send(());
                }),
            },
        );
        wake_rx.recv().unwrap();
        assert!(revoked_guard.is_revoked());
        let reason = revoked_guard.revocation_reason().unwrap();
        assert!(!reason.contains("v1.topsecret.hmac") && reason.contains("[REDACTED]"));
        revoked_guard.release_now();
    }
}
