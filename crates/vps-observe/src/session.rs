use std::time::Instant;

use nix::poll::{PollFd, PollFlags};

use crate::child::{Pipe, Source};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::HostConfig;
use crate::io::{Outbox, Streams, fired, wait};
use crate::policy::{self, Transcript};

/// Largest answer of a summary's source.
const MAX_SUMMARY_BYTES: usize = 4 * 1024 * 1024;

/// Turns the bytes of a source into whole output records.
pub(crate) trait Sink {
    fn accept(&mut self, pipe: Pipe, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), ObserveError>;

    fn finish(&mut self, _out: &mut Vec<u8>) {}
}

/// Keeps the stdout of a summary's source. Its stderr never leaves this process.
struct Collected {
    stdout: Vec<u8>,
    max_bytes: usize,
}

impl Sink for Collected {
    fn accept(&mut self, pipe: Pipe, bytes: &[u8], _: &mut Vec<u8>) -> Result<(), ObserveError> {
        if pipe == Pipe::Stdout {
            self.stdout.extend_from_slice(bytes);
        }
        if self.stdout.len() > self.max_bytes {
            return Err(ObserveError::SourceInvalid);
        }
        Ok(())
    }
}

/// What ends a source or a delivery besides its own end, the reader and a signal.
enum Bound<'a> {
    Deadline(Instant),
    /// The policy must grant the transcript all the time.
    Grant {
        transcript: Transcript<'a>,
        next_check: Instant,
    },
    Unbounded,
}

impl<'a> Bound<'a> {
    /// Checks the grant of a `transcript` at once and then at every policy interval.
    fn granted(transcript: Option<Transcript<'a>>) -> Self {
        transcript.map_or(Self::Unbounded, |transcript| Self::Grant {
            transcript,
            next_check: Instant::now(),
        })
    }

    fn wake(&self) -> Option<Instant> {
        match self {
            Self::Deadline(at) | Self::Grant { next_check: at, .. } => Some(*at),
            Self::Unbounded => None,
        }
    }

    fn check(&mut self, config: &RuntimeConfig, host: &HostConfig) -> Result<(), ObserveError> {
        let now = Instant::now();
        match self {
            Self::Deadline(at) if now >= *at => Err(ObserveError::SourceTimeout),
            Self::Grant {
                transcript,
                next_check,
            } if now >= *next_check => {
                *next_check = now + config.limits.policy_interval;
                if policy::grants(config, host, *transcript) {
                    Ok(())
                } else {
                    Err(ObserveError::PolicyRevoked)
                }
            }
            _ => Ok(()),
        }
    }
}

/// The reader of one request.
pub(crate) struct Session<'a> {
    config: &'a RuntimeConfig,
    host: &'a HostConfig,
    stop: std::os::fd::BorrowedFd<'a>,
    outbox: Outbox<'a>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(
        config: &'a RuntimeConfig,
        host: &'a HostConfig,
        streams: &Streams<'a>,
    ) -> Result<Self, ObserveError> {
        Ok(Self {
            config,
            host,
            stop: streams.stop,
            outbox: Outbox::new(streams.stdout, &config.limits)?,
        })
    }

    pub(crate) fn grants(&self, transcript: Transcript<'_>) -> bool {
        policy::grants(self.config, self.host, transcript)
    }

    /// Returns the whole stdout of a source that succeeds in time.
    pub(crate) fn collect(&mut self, source: Source) -> Result<Vec<u8>, ObserveError> {
        match self.collect_any(source, MAX_SUMMARY_BYTES)? {
            (Some(0), stdout) => Ok(stdout),
            _ => Err(ObserveError::SourceFailed),
        }
    }

    /// Returns the exit code and the whole stdout of a source that ends in time.
    pub(crate) fn collect_any(
        &mut self,
        mut source: Source,
        max_bytes: usize,
    ) -> Result<(Option<i32>, Vec<u8>), ObserveError> {
        let deadline = Instant::now() + self.config.limits.summary_deadline;
        let mut collected = Collected {
            stdout: Vec::new(),
            max_bytes,
        };
        self.pump(&mut source, &mut collected, &mut Bound::Deadline(deadline))?;
        let code = source.exit(Some(deadline))?;
        Ok((code, collected.stdout))
    }

    /// Sends one record. If the grant of a `transcript` is revoked, the unsent rest is dropped,
    /// even in the middle of the record.
    pub(crate) fn send(
        &mut self,
        record: &[u8],
        transcript: Option<Transcript<'_>>,
    ) -> Result<(), ObserveError> {
        let mut bound = Bound::granted(transcript);
        self.outbox.fill(|out| out.extend_from_slice(record));
        while !self.outbox.is_empty() {
            bound.check(self.config, self.host)?;
            self.step(None, bound.wake())?;
        }
        Ok(())
    }

    /// Relays a source until it ends. A `transcript` also ends when its grant is revoked.
    pub(crate) fn relay(
        &mut self,
        mut source: Source,
        sink: &mut dyn Sink,
        transcript: Option<Transcript<'_>>,
    ) -> Result<(), ObserveError> {
        let mut bound = Bound::granted(transcript);
        let relayed = self.pump(&mut source, sink, &mut bound).and_then(|()| {
            self.outbox.fill(|out| sink.finish(out));
            self.pump(&mut source, sink, &mut bound)
        });
        match relayed {
            Ok(()) => source.finish(None),
            Err(error) => {
                drop(source);
                if matches!(
                    error,
                    ObserveError::PolicyRevoked | ObserveError::Terminated
                ) {
                    self.outbox.finish_record();
                }
                Err(error)
            }
        }
    }

    /// Moves output until the source closed its pipes and the reader accepted everything.
    fn pump(
        &mut self,
        source: &mut Source,
        sink: &mut dyn Sink,
        bound: &mut Bound<'_>,
    ) -> Result<(), ObserveError> {
        loop {
            bound.check(self.config, self.host)?;
            if self.outbox.is_empty() && source.is_drained() {
                return Ok(());
            }
            for pipe in self.step(Some(source), bound.wake())? {
                let bytes = source.read(pipe);
                self.outbox.fill(|out| sink.accept(pipe, &bytes, out))?;
            }
        }
    }

    /// Waits once. The source is read only while the reader accepted all earlier output.
    fn step(
        &mut self,
        source: Option<&Source>,
        wake: Option<Instant>,
    ) -> Result<Vec<Pipe>, ObserveError> {
        let source = source.filter(|_| self.outbox.is_empty());
        let mut fds = vec![
            PollFd::new(self.stop, PollFlags::POLLIN),
            self.outbox.poll_fd(),
        ];
        let mut pipes = Vec::new();
        for (pipe, fd) in source.iter().flat_map(|source| source.poll_fds()) {
            pipes.push(pipe);
            fds.push(fd);
        }
        let wake = [wake, self.outbox.stalls_at()].into_iter().flatten().min();
        wait(&mut fds, wake)?;
        if fired(&fds[0]) {
            return Err(ObserveError::Terminated);
        }
        self.outbox
            .react(fds[1].revents().unwrap_or(PollFlags::POLLERR))?;
        Ok(pipes
            .into_iter()
            .zip(&fds[2..])
            .filter_map(|(pipe, fd)| fired(fd).then_some(pipe))
            .collect())
    }
}
