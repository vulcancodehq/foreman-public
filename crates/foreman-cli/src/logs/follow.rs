//! Waiting for a growing log without an async runtime.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use foreman_ipc::cli::CliError;
use nix::sys::signal::{SigHandler, SigSet, Signal, signal};

use super::files::{FileId, Line, LogPath, OpenLog, visit_lines};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Paces a follow loop.
pub(super) trait Pace {
    /// Waits for the next look at the log, or breaks when the user interrupts.
    fn wait(&mut self) -> ControlFlow<()>;
}

/// Polls until `SIGINT`.
pub(super) struct UntilInterrupted(Arc<AtomicBool>);

impl UntilInterrupted {
    pub(super) fn start() -> Result<Self, CliError> {
        let fail = |error: String| CliError::runtime(format!("cannot wait for SIGINT: {error}"));
        let mut interrupt = SigSet::empty();
        interrupt.add(Signal::SIGINT);
        interrupt.thread_block().map_err(|e| fail(e.to_string()))?;
        // An ignored signal, as background jobs of a shell inherit it, never wakes sigwait(2).
        // SAFETY: SIG_DFL installs no handler, so no code runs in signal context.
        unsafe { signal(Signal::SIGINT, SigHandler::SigDfl) }.map_err(|e| fail(e.to_string()))?;
        let interrupted = Arc::new(AtomicBool::new(false));
        let (flag, reader) = (Arc::clone(&interrupted), thread::current());
        thread::Builder::new()
            .name("sigint".to_owned())
            .spawn(move || {
                if interrupt.wait().is_ok() {
                    flag.store(true, Ordering::Release);
                    reader.unpark();
                }
            })
            .map_err(|e| fail(e.to_string()))?;
        Ok(Self(interrupted))
    }
}

impl Pace for UntilInterrupted {
    fn wait(&mut self) -> ControlFlow<()> {
        if !self.0.load(Ordering::Acquire) {
            thread::park_timeout(POLL_INTERVAL);
        }
        if self.0.load(Ordering::Acquire) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// A read position in a log that can grow, disappear or be replaced under its name.
pub(super) struct Cursor {
    path: LogPath,
    file: Option<FileId>,
    offset: u64,
}

/// What a look at the log found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    Read,
    /// The file is gone, or never existed.
    Missing,
}

impl Cursor {
    pub(super) fn new(path: LogPath) -> Self {
        Self {
            path,
            file: None,
            offset: 0,
        }
    }

    /// Continues at `offset` of the opened file.
    pub(super) fn at(path: LogPath, log: &OpenLog, offset: u64) -> Self {
        Self {
            path,
            file: Some(log.id),
            offset,
        }
    }

    /// Whether this cursor has read from a file.
    pub(super) fn is_open(&self) -> bool {
        self.file.is_some()
    }

    /// Visits the complete lines that were added since the last look. Reopening the name each time
    /// checks its owner and mode again, and restarts at the beginning of a replaced or cut file.
    pub(super) fn read_new(
        &mut self,
        visit: impl FnMut(Line<'_>) -> Result<ControlFlow<()>, CliError>,
    ) -> Result<Look, CliError> {
        let Some(log) = self.path.open()? else {
            return Ok(Look::Missing);
        };
        if self.file != Some(log.id) || log.len < self.offset {
            self.file = Some(log.id);
            self.offset = 0;
        }
        self.offset = visit_lines(&log.file, self.offset, log.len, visit)?;
        Ok(Look::Read)
    }
}
