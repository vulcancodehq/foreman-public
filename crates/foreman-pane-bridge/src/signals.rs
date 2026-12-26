use std::io::{self, PipeReader, PipeWriter, pipe};
use std::sync::OnceLock;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::unistd::write;

static WAKE: OnceLock<PipeWriter> = OnceLock::new();

extern "C" fn wake(_: i32) {
    let errno = Errno::last_raw();
    if let Some(pipe) = WAKE.get() {
        let _ = write(pipe, b"!");
    }
    Errno::set_raw(errno);
}

/// Returns a pipe that becomes readable on `SIGTERM`, `SIGINT` or `SIGHUP`. A handler, unlike a
/// blocked signal, is not inherited by the programs that this process starts.
pub fn watch() -> io::Result<PipeReader> {
    let (reader, writer) = pipe()?;
    fcntl(&writer, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    WAKE.set(writer)
        .map_err(|_| io::Error::other("signals are already watched"))?;
    let action = SigAction::new(
        SigHandler::Handler(wake),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        // SAFETY: the handler only loads an initialized static, calls write(2), which is
        // async-signal-safe, and restores errno.
        unsafe { sigaction(signal, &action) }?;
    }
    Ok(reader)
}
