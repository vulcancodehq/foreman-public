use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

const STATUS_POLL_MS: u16 = 10;
const PIPE_COLLECT_GRACE: Duration = Duration::from_millis(500);
const TERMINATION_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct BoundedCommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs the command with closed stdin and captures the first `max_output_bytes` of each output
/// stream. Further output is drained, with a short grace after the direct child exits when
/// descendants hold a pipe open. On timeout, the direct child gets a short termination grace
/// before it is killed and reaped.
pub fn run_command_bounded(
    command: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> io::Result<BoundedCommandOutput> {
    let started = Instant::now();
    if timeout.is_zero() {
        return Err(elapsed(timeout));
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = collect(&mut child, started, timeout, max_output_bytes);
    if result.is_err() {
        terminate(&mut child);
    }
    result
}

fn elapsed(timeout: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("command timed out after {timeout:?}"),
    )
}

fn collect(
    child: &mut Child,
    started: Instant,
    timeout: Duration,
    cap: usize,
) -> io::Result<BoundedCommandOutput> {
    let (stdout, stderr) = child
        .stdout
        .take()
        .zip(child.stderr.take())
        .ok_or_else(|| io::Error::other("missing child output pipes"))?;
    let mut pipes = [
        Capture::new(OwnedFd::from(stdout).into())?,
        Capture::new(OwnedFd::from(stderr).into())?,
    ];
    let mut exited = None;
    let status = loop {
        if exited.is_none() {
            exited = child.try_wait()?.map(|status| (status, Instant::now()));
        }
        let remaining = if let Some((status, since)) = exited {
            let remaining = PIPE_COLLECT_GRACE.saturating_sub(since.elapsed());
            if remaining.is_zero() || pipes.iter().all(|capture| capture.pipe.is_none()) {
                break status;
            }
            remaining
        } else {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(elapsed(timeout));
            }
            remaining
        };
        let [out, err] = &mut pipes;
        let stdout_progress = out.read(cap)?;
        let stderr_progress = err.read(cap)?;
        if !stdout_progress && !stderr_progress {
            wait_for_output(out, err, remaining)?;
        }
    };
    let [out, err] = pipes;
    Ok(BoundedCommandOutput {
        status,
        stdout: out.bytes,
        stderr: err.bytes,
    })
}

fn wait_for_output(out: &Capture, err: &Capture, remaining: Duration) -> io::Result<()> {
    let wait = remaining.as_millis().clamp(1, u128::from(STATUS_POLL_MS)) as u16;
    let ready = match (out.poll_fd(), err.poll_fd()) {
        (Some(a), Some(b)) => poll(&mut [a, b], wait),
        (Some(fd), None) | (None, Some(fd)) => poll(&mut [fd], wait),
        (None, None) => poll(&mut [], wait),
    };
    match ready {
        Ok(_) | Err(Errno::EINTR) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

struct Capture {
    pipe: Option<File>,
    bytes: Vec<u8>,
}

impl Capture {
    fn new(pipe: File) -> io::Result<Self> {
        fcntl(&pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        Ok(Self {
            pipe: Some(pipe),
            bytes: Vec::new(),
        })
    }

    fn poll_fd(&self) -> Option<PollFd<'_>> {
        self.pipe
            .as_ref()
            .map(|pipe| PollFd::new(pipe.as_fd(), PollFlags::POLLIN))
    }

    fn read(&mut self, cap: usize) -> io::Result<bool> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(false);
        };
        let mut buf = [0; 8192];
        match pipe.read(&mut buf) {
            Ok(0) => {
                self.pipe = None;
                Ok(true)
            }
            Ok(n) => {
                self.bytes
                    .extend_from_slice(&buf[..n.min(cap - self.bytes.len())]);
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(err) => Err(err),
        }
    }
}

fn terminate(child: &mut Child) {
    if matches!(child.try_wait(), Ok(None)) {
        // sudo relays SIGTERM to the command running under another account.
        let _ = kill(Pid::from_raw(child.id().cast_signed()), Signal::SIGTERM);
        let start = Instant::now();
        while start.elapsed() < TERMINATION_GRACE {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(u64::from(STATUS_POLL_MS))),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
