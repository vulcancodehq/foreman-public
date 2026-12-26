//! Child processes that are read line by line and end with their reader.

use std::io::{self, PipeReader, PipeWriter, Read, Write as _, pipe};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use foreman_protocol::redact::MAX_ENCODED_RECORD_BYTES;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

const READ_BYTES: usize = 16 * 1024;
const MAX_STDERR_BYTES: usize = 4096;
const EXIT_GRACE: Duration = Duration::from_secs(2);
const EXIT_POLL: Duration = Duration::from_millis(10);
/// How often a silent program is checked for its exit.
const EXIT_LOOK: Duration = Duration::from_secs(1);

/// A program with its arguments and the text of its stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

/// How a program ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub code: Option<i32>,
    /// The first part of stderr.
    pub stderr: String,
}

impl Ended {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Text(Vec<u8>),
    /// A line above the record limit, which is not kept.
    Oversized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    End,
    Cancelled,
    TimedOut,
}

struct Running {
    child: Child,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    errors: Vec<u8>,
    has_exited: bool,
}

impl Running {
    fn spawn(invocation: &Invocation) -> io::Result<Self> {
        let mut child = Command::new(&invocation.program)
            .args(&invocation.args)
            .stdin(match invocation.stdin {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        if let (Some(text), Some(mut stdin)) = (&invocation.stdin, child.stdin.take()) {
            // A program that ends without reading its input reports the reason on stderr.
            let _ = stdin.write_all(text.as_bytes());
        }
        Ok(Self {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            errors: Vec::new(),
            has_exited: false,
        })
    }

    /// Passes stdout to `sink` until the program ends, `cancel` is readable or `deadline` passes.
    ///
    /// The end of the pipes is not enough: macOS cannot open a pipe that is closed on exec in one
    /// step, so a program that another thread starts can hold the pipes of this one open.
    fn pump(
        &mut self,
        cancel: Option<BorrowedFd<'_>>,
        deadline: Option<Instant>,
        mut sink: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Stop {
        while self.stdout.is_some() || self.stderr.is_some() {
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            if left == Some(Duration::ZERO) {
                return Stop::TimedOut;
            }
            let wait = if self.has_exited {
                Duration::ZERO
            } else {
                left.map_or(EXIT_LOOK, |left| left.min(EXIT_LOOK))
            };
            let timeout = PollTimeout::try_from(wait).unwrap_or(PollTimeout::ZERO);
            let Ok([out, err, stop]) = self.ready(cancel, timeout) else {
                return Stop::Cancelled;
            };
            if !(out || err || stop) {
                if self.has_exited {
                    return Stop::End;
                }
                self.has_exited = matches!(self.child.try_wait(), Ok(Some(_)));
            }
            if stop {
                return Stop::Cancelled;
            }
            if out && sink(&read_once(&mut self.stdout)).is_err() {
                return Stop::Cancelled;
            }
            if err {
                let bytes = read_once(&mut self.stderr);
                let room = MAX_STDERR_BYTES - self.errors.len();
                self.errors.extend(bytes.iter().take(room));
            }
        }
        Stop::End
    }

    fn ready(
        &self,
        cancel: Option<BorrowedFd<'_>>,
        timeout: PollTimeout,
    ) -> Result<[bool; 3], Errno> {
        let sources = [
            self.stdout.as_ref().map(|pipe| pipe.as_fd()),
            self.stderr.as_ref().map(|pipe| pipe.as_fd()),
            cancel,
        ];
        let mut fds: Vec<_> = sources
            .iter()
            .flatten()
            .map(|fd| PollFd::new(*fd, PollFlags::POLLIN))
            .collect();
        match poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => return Ok([false; 3]),
            Err(error) => return Err(error),
        }
        let mut fired = fds
            .iter()
            .map(|fd| fd.revents().is_none_or(|events| !events.is_empty()));
        Ok(sources.map(|source| source.is_some() && fired.next().unwrap_or(false)))
    }

    /// Waits for the program after its pipes ended, and stops it otherwise.
    fn finish(mut self, stop: Stop) -> io::Result<Ended> {
        self.stdout = None;
        self.stderr = None;
        let mut status = None;
        if stop == Stop::End || self.has_exited {
            status = self.wait_for(EXIT_GRACE)?;
        }
        if status.is_none() {
            self.signal(Signal::SIGTERM);
            status = self.wait_for(EXIT_GRACE)?;
        }
        let status = match status {
            Some(status) => status,
            None => {
                self.signal(Signal::SIGKILL);
                self.child.wait()?
            }
        };
        Ok(Ended {
            code: status.code(),
            stderr: String::from_utf8_lossy(&self.errors).into_owned(),
        })
    }

    fn wait_for(&mut self, grace: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + grace;
        loop {
            let status = self.child.try_wait()?;
            if status.is_some() || Instant::now() >= deadline {
                return Ok(status);
            }
            thread::sleep(EXIT_POLL);
        }
    }

    /// Signals the group while its leader is unreaped, so that no other group has its number.
    fn signal(&self, signal: Signal) {
        if let Ok(group) = i32::try_from(self.child.id()) {
            let _ = killpg(Pid::from_raw(group), signal);
        }
    }
}

fn read_once(pipe: &mut Option<impl Read>) -> Vec<u8> {
    let mut buffer = vec![0; READ_BYTES];
    let read = pipe.as_mut().map_or(Ok(0), |pipe| pipe.read(&mut buffer));
    let count = match read {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => return Vec::new(),
        read => read.unwrap_or(0),
    };
    if count == 0 {
        *pipe = None;
    }
    buffer.truncate(count);
    buffer
}

/// Runs a program to its end and returns at most `max_bytes` of its stdout. More is an error.
pub fn collect(
    invocation: &Invocation,
    timeout: Duration,
    max_bytes: usize,
) -> io::Result<(Ended, Vec<u8>)> {
    let mut running = Running::spawn(invocation)?;
    let mut output = Vec::new();
    let stop = running.pump(None, Some(Instant::now() + timeout), |bytes| {
        output.extend_from_slice(bytes);
        if output.len() > max_bytes {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(())
    });
    let ended = running.finish(stop)?;
    match stop {
        Stop::End => Ok((ended, output)),
        Stop::TimedOut => Err(io::ErrorKind::TimedOut.into()),
        Stop::Cancelled => Err(io::ErrorKind::FileTooLarge.into()),
    }
}

/// Splits bytes into lines of at most [`MAX_ENCODED_RECORD_BYTES`].
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
    skipping: bool,
}

impl Lines {
    fn push(
        &mut self,
        bytes: &[u8],
        sink: &mut impl FnMut(Line) -> io::Result<()>,
    ) -> io::Result<()> {
        for piece in bytes.split_inclusive(|&byte| byte == b'\n') {
            let (text, whole) = match piece.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (piece, false),
            };
            if self.partial.len() + text.len() >= MAX_ENCODED_RECORD_BYTES {
                self.skipping = true;
                self.partial.clear();
            }
            if !self.skipping {
                self.partial.extend_from_slice(text);
            }
            if whole {
                let line = std::mem::take(&mut self.partial);
                sink(match std::mem::take(&mut self.skipping) {
                    true => Line::Oversized,
                    false => Line::Text(line),
                })?;
            }
        }
        Ok(())
    }
}

/// A running program. Dropping it stops the program without waiting for its end.
#[derive(Debug)]
pub struct Stream {
    cancel: Option<PipeWriter>,
    thread: thread::JoinHandle<()>,
}

impl Stream {
    /// Writes instead of only hanging up, because another program may hold the pipe open.
    pub fn cancel(&mut self) {
        if let Some(mut cancel) = self.cancel.take() {
            let _ = cancel.write_all(b"!");
        }
    }

    pub fn is_over(&self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Polls until `is_over` or for at most `limit`.
pub fn wait_until(limit: Duration, mut is_over: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !is_over() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(EXIT_POLL);
    }
    true
}

/// Starts a program and passes its lines to `on_line`, then its end to `on_end`, on a new thread.
/// An error of `on_line` stops the program.
pub fn stream(
    invocation: &Invocation,
    mut on_line: impl FnMut(Line) -> io::Result<()> + Send + 'static,
    on_end: impl FnOnce(Ended) + Send + 'static,
) -> io::Result<Stream> {
    let (cancelled, cancel): (PipeReader, PipeWriter) = pipe()?;
    let mut running = Running::spawn(invocation)?;
    let thread = thread::Builder::new()
        .name("stream".to_owned())
        .spawn(move || {
            let mut lines = Lines::default();
            let stop = running.pump(Some(cancelled.as_fd()), None, |bytes| {
                lines.push(bytes, &mut on_line)
            });
            let ended = running.finish(stop).unwrap_or_else(|error| Ended {
                code: None,
                stderr: error.to_string(),
            });
            on_end(ended);
        })?;
    Ok(Stream {
        cancel: Some(cancel),
        thread,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use nix::sys::signal::kill;

    use super::*;

    fn sh(script: &str, stdin: Option<&str>) -> Invocation {
        Invocation {
            program: "/bin/sh".into(),
            args: vec!["-c".to_owned(), script.to_owned()],
            stdin: stdin.map(str::to_owned),
        }
    }

    #[test]
    fn lines_split_at_any_byte_and_drop_only_the_oversized_one() {
        let long = vec![b'x'; MAX_ENCODED_RECORD_BYTES];
        let most = vec![b'y'; MAX_ENCODED_RECORD_BYTES - 1];
        let input = [b"a\n".as_slice(), &long, b"\n", &most, b"\nb\ncut"].concat();
        for size in [1, 7, 4096, input.len()] {
            let (mut lines, mut seen) = (Lines::default(), Vec::new());
            for bytes in input.chunks(size) {
                let mut sink = |line| {
                    seen.push(line);
                    Ok(())
                };
                lines.push(bytes, &mut sink).unwrap();
            }
            let text = |bytes: &[u8]| Line::Text(bytes.to_vec());
            assert_eq!(seen, [text(b"a"), Line::Oversized, text(&most), text(b"b")]);
        }
    }

    #[test]
    fn collect_passes_stdin_and_reports_the_end() {
        let timeout = Duration::from_secs(60);
        let script = "read -r line; echo \"got $line\"; echo why >&2; exit 2";
        let (ended, output) = collect(&sh(script, Some("{}\n")), timeout, 100).unwrap();
        assert_eq!(output, b"got {}\n");
        assert_eq!((ended.code, ended.stderr.as_str()), (Some(2), "why\n"));

        let error = collect(&sh("echo too long", None), timeout, 3).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        let error = collect(&sh("cat", None), Duration::ZERO, 3).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_program_ends_even_if_another_one_holds_its_pipes() {
        let script = "tail -f /dev/null & echo $!";
        let end = |pid: &[u8]| {
            let pid = str::from_utf8(pid).unwrap().trim().parse().unwrap();
            kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
        };
        let (ended, output) = collect(&sh(script, None), Duration::from_secs(30), 100).unwrap();
        end(&output);
        assert!(ended.success());

        let (sender, receiver) = mpsc::channel();
        let (lines, ends) = (sender.clone(), sender);
        let on_line = move |line| {
            let _ = lines.send(Ok(line));
            Ok(())
        };
        let on_end = move |ended| drop(ends.send(Err(ended)));
        let stream = stream(&sh(script, None), on_line, on_end).unwrap();
        let Ok(Line::Text(pid)) = receiver.recv().unwrap() else {
            panic!("the program prints a process number");
        };
        let ended = receiver.recv_timeout(Duration::from_secs(30));
        end(&pid);
        assert!(ended.unwrap().unwrap_err().success());
        drop(stream);
    }

    #[test]
    fn dropping_a_stream_stops_a_silent_program() {
        let (sender, receiver) = mpsc::channel();
        let (lines, ends) = (sender.clone(), sender);
        let script = "echo ready; exec tail -f /dev/null";
        let stream = stream(
            &sh(script, None),
            move |line| {
                lines
                    .send(Ok(line))
                    .map_err(|_| io::ErrorKind::BrokenPipe.into())
            },
            move |ended| drop(ends.send(Err(ended))),
        )
        .unwrap();
        assert_eq!(receiver.recv().unwrap(), Ok(Line::Text(b"ready".to_vec())));
        drop(stream);
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, None);
    }
}
