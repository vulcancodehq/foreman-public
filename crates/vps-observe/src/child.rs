use std::io::Read;
use std::os::fd::AsFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags};
use nix::sys::signal::{SigSet, Signal, killpg};
use nix::unistd::Pid;

use crate::config::{Limits, RuntimeConfig};
use crate::error::ObserveError;
use crate::host_config::TargetConfig;
use crate::io::{fired, wait};

const READ_BYTES: usize = 16 * 1024;
const EXIT_POLL: Duration = Duration::from_millis(10);

/// Prepares a program with a clean environment, no stdin, no blocked signals and its own process
/// group. On Linux it also ends if this process is killed.
fn command(program: &Path, args: &[String]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/")
        .stdin(Stdio::null())
        .process_group(0);
    // SAFETY: pthread_sigmask(3) and prctl(2) are async-signal-safe, and the closure neither
    // allocates nor locks.
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            nix::sys::prctl::set_pdeathsig(Signal::SIGTERM)?;
            Ok(SigSet::empty().thread_set_mask()?)
        })
    };
    command
}

fn group(child: &Child) -> Option<Pid> {
    i32::try_from(child.id()).ok().map(Pid::from_raw)
}

fn exited_by(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(EXIT_POLL),
            Ok(None) | Err(_) => return None,
        }
    }
}

/// A transient unit in the guest, which outlives the local client that started it.
pub(crate) struct GuestUnit {
    pub(crate) name: String,
    guest: String,
    systemctl: std::path::PathBuf,
}

impl GuestUnit {
    pub(crate) fn new(config: &RuntimeConfig, target: &TargetConfig) -> Self {
        Self {
            name: format!("vps-obs-{}", uuid::Uuid::new_v4().simple()),
            guest: target.guest.clone(),
            systemctl: config.tools.systemctl.clone(),
        }
    }

    fn stop(&self, deadline: Duration) -> bool {
        let args = ["-M", &self.guest, "stop", &self.name].map(str::to_owned);
        let spawned = command(&self.systemctl, &args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            return false;
        };
        let stopped = exited_by(&mut child, Instant::now() + deadline);
        if stopped.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        stopped.is_some_and(|status| status.success())
    }
}

/// Which pipe of the source produced bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pipe {
    Stdout,
    Stderr,
}

/// A running source. Dropping it ends its process group and its guest unit.
pub(crate) struct Source {
    child: Child,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    guest: Option<GuestUnit>,
    reaped: bool,
    limits: Limits,
}

impl Source {
    pub(crate) fn spawn(
        config: &RuntimeConfig,
        program: &Path,
        args: &[String],
        guest: Option<GuestUnit>,
    ) -> Result<Self, ObserveError> {
        let mut child = command(program, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| ObserveError::SourceFailed)?;
        Ok(Self {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            guest,
            reaped: false,
            limits: config.limits.clone(),
        })
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    pub(crate) fn poll_fds(&self) -> impl Iterator<Item = (Pipe, PollFd<'_>)> {
        let stdout = self
            .stdout
            .as_ref()
            .map(|pipe| (Pipe::Stdout, pipe.as_fd()));
        let stderr = self
            .stderr
            .as_ref()
            .map(|pipe| (Pipe::Stderr, pipe.as_fd()));
        [stdout, stderr]
            .into_iter()
            .flatten()
            .map(|(pipe, fd)| (pipe, PollFd::new(fd, PollFlags::POLLIN)))
    }

    /// Reads once from a pipe that has an event. Closes the pipe at its end.
    pub(crate) fn read(&mut self, pipe: Pipe) -> Vec<u8> {
        match pipe {
            Pipe::Stdout => read_once(&mut self.stdout),
            Pipe::Stderr => read_once(&mut self.stderr),
        }
    }

    /// Waits for the success of a source that closed its pipes.
    pub(crate) fn finish(self, deadline: Option<Instant>) -> Result<(), ObserveError> {
        match self.exit(deadline)? {
            Some(0) => Ok(()),
            _ => Err(ObserveError::SourceFailed),
        }
    }

    /// Waits for the exit of a source that closed its pipes. A signal gives no code.
    pub(crate) fn exit(mut self, deadline: Option<Instant>) -> Result<Option<i32>, ObserveError> {
        let deadline = deadline.unwrap_or_else(|| Instant::now() + self.limits.stop_deadline);
        let status = exited_by(&mut self.child, deadline);
        self.reaped = status.is_some();
        status
            .map(|status| status.code())
            .ok_or(ObserveError::SourceTimeout)
    }

    /// Ends the group while its leader is unreaped, so that no other group can have its number.
    fn end_group(&mut self) {
        let signal = |child: &Child, signal| group(child).map(|group| killpg(group, signal));
        signal(&self.child, Signal::SIGTERM);
        self.drain_until(Instant::now() + self.limits.kill_grace);
        signal(&self.child, Signal::SIGKILL);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn drain_until(&mut self, deadline: Instant) {
        while !self.is_drained() && Instant::now() < deadline {
            let (pipes, mut fds): (Vec<_>, Vec<_>) = self.poll_fds().unzip();
            if wait(&mut fds, Some(deadline)).is_err() {
                return;
            }
            let ready: Vec<_> = pipes
                .into_iter()
                .zip(&fds)
                .filter_map(|(pipe, fd)| fired(fd).then_some(pipe))
                .collect();
            for pipe in ready {
                self.read(pipe);
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let interrupted = !self.reaped;
        if interrupted {
            self.end_group();
        }
        if let Some(guest) = &self.guest {
            let stopped = guest.stop(self.limits.stop_deadline);
            // The guest's manager can still be creating a unit that the ended client asked for.
            if interrupted && !stopped {
                thread::sleep(self.limits.kill_grace);
                guest.stop(self.limits.stop_deadline);
            }
        }
    }
}

fn read_once(pipe: &mut Option<impl Read>) -> Vec<u8> {
    let mut buffer = vec![0; READ_BYTES];
    let count = pipe
        .as_mut()
        .map_or(Ok(0), |pipe| pipe.read(&mut buffer))
        .unwrap_or(0);
    if count == 0 {
        *pipe = None;
    }
    buffer.truncate(count);
    buffer
}
