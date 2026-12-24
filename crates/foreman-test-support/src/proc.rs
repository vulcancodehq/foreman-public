//! Process, FIFO rendezvous, and bounded wait helpers for integration tests.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Output};
use std::time::{Duration, Instant};

/// RAII guard that kills and reaps a [`std::process::Child`] on drop unless consumed.
#[derive(Debug)]
pub struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }
    pub fn as_mut(&mut self) -> io::Result<&mut Child> {
        self.0.as_mut().ok_or_else(|| ErrorKind::Other.into())
    }
    pub fn wait(mut self) -> io::Result<ExitStatus> {
        self.0.take().ok_or(ErrorKind::Other)?.wait()
    }
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        self.0.take().ok_or(ErrorKind::Other)?.wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Creates a `0600` POSIX named FIFO at `path` without spawning `mkfifo`.
pub fn create_fifo(path: &Path) -> io::Result<()> {
    let raw = path.as_os_str().as_encoded_bytes();
    let c = std::ffi::CString::new(raw).map_err(|_| ErrorKind::InvalidInput)?;
    // SAFETY: `c` is a valid NUL-terminated path buffer.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Opened `O_RDWR | O_NONBLOCK | O_CLOEXEC` named FIFO for unidirectional rendezvous or signaling.
///
/// Use each FIFO in one direction only (reader-only or signaler-only; never mix `signal()` and
/// `read_line*()` on the same FIFO).
#[derive(Debug)]
pub struct FifoRendezvous {
    path: PathBuf,
    rw: File,
}

impl FifoRendezvous {
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        create_fifo(&path)?;
        let flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).custom_flags(flags);
        let rw = opts.open(&path)?;
        Ok(Self { path, rw })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn signal(&mut self) -> io::Result<()> {
        self.rw.write_all(b"\n")
    }
    pub fn read_line(&mut self, timeout: Duration) -> io::Result<String> {
        let mut lines = read_lines_fd(&mut self.rw, 1, timeout)?;
        Ok(lines.pop().ok_or(ErrorKind::UnexpectedEof)?)
    }
    pub async fn read_lines_async(&self, n: usize, timeout: Duration) -> io::Result<Vec<String>> {
        let mut f = self.rw.try_clone()?;
        let task = tokio::task::spawn_blocking(move || read_lines_fd(&mut f, n, timeout));
        task.await.map_err(io::Error::other)?
    }
    pub async fn read_line_async(&self, timeout: Duration) -> io::Result<String> {
        let mut lines = self.read_lines_async(1, timeout).await?;
        Ok(lines.pop().ok_or(ErrorKind::UnexpectedEof)?)
    }
}

fn wait_poll(fd: i32, rem: Duration) -> io::Result<()> {
    if rem.is_zero() {
        return Err(ErrorKind::TimedOut.into());
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(rem.as_millis().max(1)).unwrap_or(i32::MAX);
    // SAFETY: `pfd` points to one valid `libc::pollfd` for the duration of `poll`.
    match unsafe { libc::poll(&mut pfd, 1, ms) } {
        rc if rc > 0 => Ok(()),
        0 => Err(ErrorKind::TimedOut.into()),
        _ => match io::Error::last_os_error() {
            e if e.kind() == ErrorKind::Interrupted => Ok(()),
            e => Err(e),
        },
    }
}

fn read_lines_fd(file: &mut File, n: usize, timeout: Duration) -> io::Result<Vec<String>> {
    let (deadline, fd) = (Instant::now() + timeout, file.as_raw_fd());
    let (mut buf, mut byte, mut newlines) = (Vec::new(), [0u8; 1], 0usize);
    while newlines < n {
        match file.read(&mut byte) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(_) => {
                buf.push(byte[0]);
                newlines += usize::from(byte[0] == b'\n');
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                wait_poll(fd, deadline.saturating_duration_since(Instant::now()))?;
            }
            Err(e) => return Err(e),
        }
    }
    let s = String::from_utf8(buf).map_err(io::Error::other)?;
    Ok(s.lines().take(n).map(str::to_owned).collect())
}

/// Bound for a wait that returns as soon as its condition holds. It only stops a hung test, so it
/// exceeds the slowest run on a loaded host instead of estimating the expected one.
pub const HANG_GUARD: Duration = Duration::from_secs(120);

/// Bounded condition waiter for external OS/process state transitions.
pub fn wait_for_condition<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(val) = f() {
            return Ok(val);
        }
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Bounded async condition waiter replacing raw `yield_now()` busy-spin loops.
pub async fn wait_until_async<T, Fut: std::future::Future<Output = Option<T>>>(
    timeout: Duration,
    mut f: impl FnMut() -> Fut,
) -> io::Result<T> {
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(val) = f().await {
                return val;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .map_err(|_| ErrorKind::TimedOut.into())
}
