use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::thread;
use std::time::Instant;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SigHandler, SigSet, Signal, signal};
use nix::unistd::{read, write};

use crate::config::Limits;
use crate::error::ObserveError;

const MAX_REQUEST_BYTES: usize = 4096;

/// The descriptors of one request.
#[derive(Debug, Clone, Copy)]
pub struct Streams<'a> {
    pub stdin: BorrowedFd<'a>,
    pub stdout: BorrowedFd<'a>,
    /// Becomes readable or hangs up when the request must end.
    pub stop: BorrowedFd<'a>,
}

/// Blocks the termination signals and returns a pipe that hangs up on the first one. Call it
/// before any other thread starts, because each thread inherits the signal mask.
pub fn watch_signals() -> Result<OwnedFd, ObserveError> {
    let terminations = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP];
    let signals: SigSet = terminations.into_iter().collect();
    signals.thread_block().map_err(|_| ObserveError::Io)?;
    for termination in terminations {
        // An ignored signal, as background jobs of a shell inherit it, never wakes sigwait(2).
        // SAFETY: SIG_DFL installs no handler, so no code runs in signal context.
        unsafe { signal(termination, SigHandler::SigDfl) }.map_err(|_| ObserveError::Io)?;
    }
    let (stop, held) = io::pipe().map_err(|_| ObserveError::Io)?;
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            let _ = signals.wait();
            drop(held);
        })
        .map_err(|_| ObserveError::Io)?;
    Ok(stop.into())
}

/// Waits for an event on `fds` until `wake`.
pub(crate) fn wait(fds: &mut [PollFd<'_>], wake: Option<Instant>) -> Result<(), ObserveError> {
    let timeout = wake.map_or(PollTimeout::NONE, |wake| {
        let left = wake.saturating_duration_since(Instant::now());
        let whole = left.as_millis().saturating_add(1);
        PollTimeout::try_from(whole).unwrap_or(PollTimeout::MAX)
    });
    match poll(fds, timeout) {
        Ok(_) | Err(Errno::EINTR) => Ok(()),
        Err(_) => Err(ObserveError::Io),
    }
}

pub(crate) fn fired(fd: &PollFd<'_>) -> bool {
    fd.revents().is_none_or(|events| !events.is_empty())
}

/// Puts a descriptor into non-blocking mode. The mode belongs to the open file that the caller
/// shares, so the earlier flags return on drop.
pub(crate) struct NonBlocking<'a> {
    fd: BorrowedFd<'a>,
    earlier: OFlag,
}

impl<'a> NonBlocking<'a> {
    pub(crate) fn set(fd: BorrowedFd<'a>) -> Result<Self, ObserveError> {
        let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(|_| ObserveError::Io)?;
        let earlier = OFlag::from_bits_retain(flags);
        fcntl(fd, FcntlArg::F_SETFL(earlier | OFlag::O_NONBLOCK)).map_err(|_| ObserveError::Io)?;
        Ok(Self { fd, earlier })
    }
}

impl Drop for NonBlocking<'_> {
    fn drop(&mut self) {
        let _ = fcntl(self.fd, FcntlArg::F_SETFL(self.earlier));
    }
}

/// Reads stdin up to its end, within one deadline for the whole request.
pub(crate) fn read_request(
    limits: &Limits,
    streams: &Streams<'_>,
) -> Result<Vec<u8>, ObserveError> {
    let deadline = Instant::now() + limits.request_deadline;
    let _mode = NonBlocking::set(streams.stdin)?;
    let mut request = Vec::new();
    let mut buffer = [0; MAX_REQUEST_BYTES + 1];
    loop {
        let mut fds = [
            PollFd::new(streams.stop, PollFlags::POLLIN),
            PollFd::new(streams.stdin, PollFlags::POLLIN),
        ];
        wait(&mut fds, Some(deadline))?;
        if fired(&fds[0]) {
            return Err(ObserveError::Terminated);
        }
        if Instant::now() >= deadline {
            return Err(ObserveError::RequestTimeout);
        }
        if !fired(&fds[1]) {
            continue;
        }
        match read(streams.stdin, &mut buffer) {
            Ok(0) => return Ok(request),
            Ok(count) => request.extend_from_slice(&buffer[..count]),
            Err(Errno::EAGAIN | Errno::EINTR) => {}
            Err(_) => return Err(ObserveError::Io),
        }
        if request.len() > MAX_REQUEST_BYTES {
            return Err(ObserveError::RequestTooLarge);
        }
    }
}

/// Output that the reader has not accepted yet.
pub(crate) struct Outbox<'a> {
    fd: BorrowedFd<'a>,
    _mode: NonBlocking<'a>,
    pending: Vec<u8>,
    sent: usize,
    stalls_at: Option<Instant>,
    limits: &'a Limits,
}

impl<'a> Outbox<'a> {
    pub(crate) fn new(fd: BorrowedFd<'a>, limits: &'a Limits) -> Result<Self, ObserveError> {
        Ok(Self {
            fd,
            _mode: NonBlocking::set(fd)?,
            pending: Vec::new(),
            sent: 0,
            stalls_at: None,
            limits,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.sent == self.pending.len()
    }

    /// Appends records through `fill`.
    pub(crate) fn fill<T>(&mut self, fill: impl FnOnce(&mut Vec<u8>) -> T) -> T {
        if self.is_empty() {
            self.pending.clear();
            self.sent = 0;
        }
        let result = fill(&mut self.pending);
        self.stalls_at = (!self.is_empty()).then(|| Instant::now() + self.limits.write_stall);
        result
    }

    pub(crate) fn stalls_at(&self) -> Option<Instant> {
        self.stalls_at
    }

    pub(crate) fn poll_fd(&self) -> PollFd<'a> {
        // macOS reports a closed reader of a pipe only to a poll that asks for an event.
        let mut events = PollFlags::POLLHUP;
        events.set(PollFlags::POLLOUT, !self.is_empty());
        PollFd::new(self.fd, events)
    }

    /// Reacts to the result of polling [`Self::poll_fd`].
    pub(crate) fn react(&mut self, polled: PollFlags) -> Result<(), ObserveError> {
        if polled.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err(ObserveError::Disconnected);
        }
        if polled.contains(PollFlags::POLLOUT) {
            match write(self.fd, &self.pending[self.sent..]) {
                Ok(0) | Err(Errno::EAGAIN | Errno::EINTR) => {}
                Ok(count) => {
                    self.sent += count;
                    self.stalls_at =
                        (!self.is_empty()).then(|| Instant::now() + self.limits.write_stall);
                    return Ok(());
                }
                Err(_) => return Err(ObserveError::Disconnected),
            }
        }
        if self.stalls_at.is_some_and(|at| Instant::now() >= at) {
            return Err(ObserveError::WriteTimeout);
        }
        Ok(())
    }

    /// Completes a record that the reader has in part, and drops the records after it.
    pub(crate) fn finish_record(&mut self) {
        if self.sent == 0 || self.pending[self.sent - 1] == b'\n' {
            return;
        }
        let rest = &self.pending[self.sent..];
        let end = rest.iter().position(|&byte| byte == b'\n');
        self.pending
            .truncate(end.map_or(self.pending.len(), |at| self.sent + at + 1));
        while !self.is_empty() {
            let mut fds = [self.poll_fd()];
            let polled = wait(&mut fds, self.stalls_at)
                .and_then(|()| self.react(fds[0].revents().unwrap_or(PollFlags::POLLERR)));
            if polled.is_err() {
                return;
            }
        }
    }
}
