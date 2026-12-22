//! Shared local POSIX `LaneRuntime` implementation used on both macOS and Linux.

use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use foreman_protocol::LaneExitOutcome;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use tokio::sync::oneshot;

use crate::error::RuntimeError;
use crate::lock_unpoisoned;
use crate::ports::{PortAllocator, PortLease, PortPoolConfig};
use crate::process::{
    SignalTarget, build_std_command, build_sudo_signal_argv, own_pgid, process_start_time_ns,
};
use crate::runtime::{
    BoxFuture, LaneRuntime, ProcessIdentity, SignalAuthority, SpawnSpec, SpawnedLane, StopAction,
};
use crate::streams::{OutputLimits, spawn_pipe_capture};
use crate::supervisor::ProcessSupervisor;

struct ChildRollbackGuard {
    child: Option<Child>,
    port_lease: Option<PortLease>,
    signal_authority: SignalAuthority,
    reaper: Sender<RollbackReapJob>,
}

impl ChildRollbackGuard {
    fn disarm(mut self) -> Result<PortLease, RuntimeError> {
        let port_lease =
            self.port_lease
                .take()
                .ok_or_else(|| RuntimeError::SupervisorUnavailable {
                    reason: "pending spawn has no port lease".to_owned(),
                })?;
        let _ = self.child.take();
        Ok(port_lease)
    }
}

impl Drop for ChildRollbackGuard {
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let pid = Pid::from_raw(child.id() as i32);
        let group_denied = child.id() > 1
            && child.id() != own_pgid()
            && killpg(pid, Signal::SIGKILL) == Err(Errno::EPERM);
        let child_denied = kill(pid, Signal::SIGKILL) == Err(Errno::EPERM);
        let job = RollbackReapJob {
            child,
            port_lease: self.port_lease.take(),
            sudo_authority: (group_denied || child_denied).then(|| self.signal_authority.clone()),
        };
        if let Err(err) = self.reaper.send(job) {
            tracing::error!(%err, %pid, "rollback reaper unavailable");
        }
    }
}

struct RollbackReapJob {
    child: Child,
    port_lease: Option<PortLease>,
    sudo_authority: Option<SignalAuthority>,
}

const ROLLBACK_SUDO_TIMEOUT: Duration = Duration::from_secs(5);
const ROLLBACK_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn rollback_reaper() -> Result<Sender<RollbackReapJob>, RuntimeError> {
    static WORKER: Mutex<Option<Sender<RollbackReapJob>>> = Mutex::new(None);
    get_or_start_reaper(&WORKER, || {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("foreman-rollback-reaper".to_owned())
            .spawn(move || run_rollback_reaper(rx))?;
        Ok(tx)
    })
}

fn get_or_start_reaper(
    worker: &Mutex<Option<Sender<RollbackReapJob>>>,
    start: impl FnOnce() -> io::Result<Sender<RollbackReapJob>>,
) -> Result<Sender<RollbackReapJob>, RuntimeError> {
    let mut worker = lock_unpoisoned(worker);
    if let Some(tx) = worker.as_ref() {
        return Ok(tx.clone());
    }
    let tx = start().map_err(|err| RuntimeError::SupervisorUnavailable {
        reason: format!("could not start rollback reaper: {err}"),
    })?;
    *worker = Some(tx.clone());
    Ok(tx)
}

fn run_rollback_reaper(rx: mpsc::Receiver<RollbackReapJob>) {
    let mut pending = Vec::new();
    loop {
        let incoming = if pending.is_empty() {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(ROLLBACK_POLL_INTERVAL)
        };
        match incoming {
            Ok(job) => pending.push(PendingRollback::new(job)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        pending.retain_mut(PendingRollback::still_waiting);
    }
}

struct PendingRollback {
    child: Child,
    _port_lease: Option<PortLease>,
    signal_helpers: Vec<Child>,
    helper_deadline: Instant,
}

impl PendingRollback {
    fn new(job: RollbackReapJob) -> Self {
        let pid = job.child.id();
        let signal_helpers = match job.sudo_authority {
            Some(SignalAuthority::Sudo {
                target_user,
                authority,
            }) => [
                (pid > 1 && pid != own_pgid()).then_some(SignalTarget::ProcessGroup(pid)),
                Some(SignalTarget::Process(pid)),
            ]
            .into_iter()
            .flatten()
            .filter_map(|target| {
                let (bin, argv) =
                    build_sudo_signal_argv(&target_user, &authority, libc::SIGKILL, target).ok()?;
                Command::new(bin)
                    .args(argv)
                    .env_clear()
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()
            })
            .collect(),
            _ => Vec::new(),
        };
        Self {
            child: job.child,
            _port_lease: job.port_lease,
            signal_helpers,
            helper_deadline: Instant::now() + ROLLBACK_SUDO_TIMEOUT,
        }
    }

    fn still_waiting(&mut self) -> bool {
        let helper_timed_out = Instant::now() >= self.helper_deadline;
        self.signal_helpers.retain_mut(|helper| {
            if helper_timed_out {
                let _ = helper.kill();
            }
            child_pending(helper)
        });
        !self.signal_helpers.is_empty() || child_pending(&mut self.child)
    }
}

fn child_pending(child: &mut Child) -> bool {
    match child.try_wait() {
        Ok(status) => status.is_none(),
        Err(err) => err.raw_os_error() != Some(libc::ECHILD),
    }
}

struct PendingSpawn {
    rollback: ChildRollbackGuard,
    identity: ProcessIdentity,
    output_limits: OutputLimits,
    stdin_bytes: Option<Vec<u8>>,
}

/// Local POSIX lane runtime backed by [`ProcessSupervisor`] (`kqueue` on macOS,
/// `waitid(WEXITED | WNOWAIT)` + `pidfd_open` on Linux), streaming pipe capture,
/// and [`PortAllocator`].
pub struct LocalPosixRuntime {
    port_allocator: PortAllocator,
    supervisor: Arc<ProcessSupervisor>,
}

impl LocalPosixRuntime {
    /// Creates a new local POSIX runtime with the given ephemeral port pool configuration.
    pub fn new(port_pool: PortPoolConfig) -> Result<Self, RuntimeError> {
        let port_allocator = PortAllocator::new(port_pool)?;
        let supervisor = Arc::new(ProcessSupervisor::new()?);
        Ok(Self {
            port_allocator,
            supervisor,
        })
    }

    /// Creates a new local POSIX runtime using [`PortPoolConfig::default()`].
    pub fn with_defaults() -> Result<Self, RuntimeError> {
        Self::new(PortPoolConfig::default())
    }

    /// Returns a reference to the underlying kernel process supervisor.
    pub fn supervisor(&self) -> &ProcessSupervisor {
        &self.supervisor
    }

    fn finalize_spawn(
        &self,
        pending: PendingSpawn,
        before_supervise: impl FnOnce(ProcessIdentity) -> Result<(), RuntimeError>,
    ) -> Result<SpawnedLane, RuntimeError> {
        let identity = pending.identity;
        before_supervise(identity)
            .and_then(|()| self.supervise_spawned(pending))
            .map_err(|err| RuntimeError::after_spawn(identity.pid, err))
    }

    fn supervise_spawned(&self, pending: PendingSpawn) -> Result<SpawnedLane, RuntimeError> {
        let PendingSpawn {
            mut rollback,
            identity,
            output_limits,
            stdin_bytes,
        } = pending;
        let (stdin, stdout, stderr) = rollback
            .child
            .as_mut()
            .map(|child| (child.stdin.take(), child.stdout.take(), child.stderr.take()))
            .unwrap_or_default();
        let stdin = stdin
            .map(tokio::process::ChildStdin::from_std)
            .transpose()?;
        let stdout = stdout
            .map(tokio::process::ChildStdout::from_std)
            .transpose()?;
        let stderr = stderr
            .map(tokio::process::ChildStderr::from_std)
            .transpose()?;
        self.supervisor
            .register_signal_authority(identity, rollback.signal_authority.clone())?;
        let exit_rx = match self.supervisor.register_owned(identity) {
            Ok(rx) => rx,
            Err(err) => {
                let _ = self
                    .supervisor
                    .register_signal_authority(identity, SignalAuthority::Direct);
                return Err(err);
            }
        };
        let port_lease = rollback.disarm()?;
        let capture = spawn_pipe_capture(stdout, stderr, output_limits);
        if let (Some(mut child_stdin), Some(bytes)) = (stdin, stdin_bytes) {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt as _;
                let _ = child_stdin.write_all(&bytes).await;
                let _ = child_stdin.shutdown().await;
            });
        }
        Ok(SpawnedLane::new(
            identity,
            port_lease,
            exit_rx,
            capture,
            Arc::clone(&self.supervisor),
        ))
    }
}

fn spawn_child_guarded(
    spec: SpawnSpec,
    port_lease: PortLease,
    reaper: Sender<RollbackReapJob>,
) -> Result<PendingSpawn, RuntimeError> {
    let child = build_std_command(&spec, &port_lease)?
        .spawn()
        .map_err(|source| RuntimeError::SpawnFailed {
            program: spec.program,
            source,
        })?;
    let pid = child.id();
    let rollback = ChildRollbackGuard {
        child: Some(child),
        port_lease: Some(port_lease),
        signal_authority: SignalAuthority::from_privilege(&spec.privilege),
        reaper,
    };
    let start_time_ns =
        process_start_time_ns(pid).map_err(|err| RuntimeError::after_spawn(pid, err))?;
    Ok(PendingSpawn {
        rollback,
        identity: ProcessIdentity {
            pid,
            pgid: pid,
            start_time_ns,
        },
        output_limits: spec.output_limits,
        stdin_bytes: spec.stdin_bytes,
    })
}

impl LaneRuntime for LocalPosixRuntime {
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
        Box::pin(async move {
            spec.validate()?;
            let port_lease = self.port_allocator.allocate()?;
            let reaper = rollback_reaper()?;
            let pending =
                tokio::task::spawn_blocking(move || spawn_child_guarded(spec, port_lease, reaper))
                    .await
                    .map_err(|err| RuntimeError::SupervisorUnavailable {
                        reason: format!("spawn blocking task failed: {err}"),
                    })??;
            self.finalize_spawn(pending, |_| Ok(()))
        })
    }

    fn stop(
        &self,
        identity: ProcessIdentity,
        action: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
        Box::pin(async move { self.supervisor.stop_verified(identity, action).await })
    }

    fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>> {
        Box::pin(async move { self.supervisor.watch_existing(identity) })
    }

    fn register_signal_authority(
        &self,
        identity: ProcessIdentity,
        authority: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        self.supervisor
            .register_signal_authority(identity, authority)
    }

    fn port_allocator(&self) -> &PortAllocator {
        &self.port_allocator
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::verify_process_identity;
    use crate::runtime::PrivilegeStrategy;
    use crate::streams::OutputLimits;
    use foreman_protocol::LaneAccount;
    use std::collections::BTreeMap;
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn rollback_reaper_retries_after_a_thread_start_failure() {
        let worker = Mutex::new(None);
        let unavailable = || Err(Errno::EAGAIN.into());
        assert!(matches!(
            get_or_start_reaper(&worker, unavailable),
            Err(RuntimeError::SupervisorUnavailable { .. })
        ));
        let (tx, _rx) = mpsc::channel();
        assert!(get_or_start_reaper(&worker, || Ok(tx)).is_ok());
        assert!(get_or_start_reaper(&worker, unavailable).is_ok());
    }

    #[tokio::test]
    async fn post_spawn_failure_kills_and_reaps_child_and_releases_port() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = LocalPosixRuntime::new(PortPoolConfig {
            base_port: 57_000,
            stride: 10,
            max_slots: 1,
        })
        .unwrap();

        let spec = SpawnSpec {
            attempt_id: Uuid::new_v4(),
            repo: "vulcancodehq/foreman".to_owned(),
            issue: 202,
            account: LaneAccount::Primary,
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "exec sleep 60".to_owned()],
            workspace_path: tmp.path().to_path_buf(),
            capability_token: None,
            env_allowlist: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            privilege: PrivilegeStrategy::CurrentUser,
            output_limits: OutputLimits::default(),
            sandbox: None,
            stdin_bytes: None,
        };

        let missing = SpawnSpec {
            program: tmp.path().join("missing-lane-program"),
            ..spec.clone()
        };
        let before_child = runtime.spawn(missing).await.unwrap_err();
        assert!(matches!(before_child, RuntimeError::SpawnFailed { .. }));
        assert_eq!(runtime.port_allocator().available_count(), 1);

        let (reaper, jobs) = mpsc::channel();
        let port_lease = runtime.port_allocator().allocate().unwrap();
        let pending = spawn_child_guarded(spec, port_lease, reaper).unwrap();
        let launched = pending.identity;
        let err = runtime
            .finalize_spawn(pending, |_| {
                Err(RuntimeError::SupervisorUnavailable {
                    reason: "injected post-spawn setup failure".to_owned(),
                })
            })
            .unwrap_err();

        assert!(matches!(
            &err,
            RuntimeError::AfterSpawn { pid, source }
                if *pid == launched.pid
                    && matches!(**source, RuntimeError::SupervisorUnavailable { .. })
        ));
        let mut job = jobs.try_recv().unwrap();
        assert_eq!(runtime.port_allocator().available_count(), 0);
        assert_eq!(job.child.wait().unwrap().signal(), Some(libc::SIGKILL));
        drop(job);
        assert!(matches!(
            verify_process_identity(launched),
            Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
        ));
        assert_eq!(runtime.port_allocator().allocated_count(), 0);
        assert_eq!(runtime.port_allocator().available_count(), 1);
    }
}
