//! The program inside a mirrored pane. It shows what the bridge sends and never reads input.

use std::fs;
use std::io::{self, Read as _, Write};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::Path;

use foreman_ipc::{IpcError, current_euid, verify_peer_uid_std};
use foreman_protocol::DisplayKind;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use crate::backend::BackendKind;
use crate::model::{AgentId, LogLine};
use crate::osc;
use crate::text::{MAX_DISPLAY_BYTES, clean};
use crate::wire::{Decoder, Frame, Hello, encode};

#[derive(Debug, thiserror::Error)]
pub enum FollowerError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Ipc(#[from] IpcError),
    #[error("the bridge socket is not a private socket of this user")]
    UnsafeSocket,
}

/// The only writer of the terminal. Each frame is one write, so that sequences never mix.
struct Screen<W> {
    out: W,
    backend: BackendKind,
    is_coordinator: bool,
}

impl<W: Write> Screen<W> {
    fn show(&mut self, frame: &Frame) -> io::Result<()> {
        let bytes = match (frame, self.backend) {
            (Frame::LogLine(line), _) => printed(line),
            (Frame::StateUpdate(update), BackendKind::Hc) => {
                let mut out = if self.is_coordinator {
                    osc::window_title(&update.title)
                } else {
                    String::new()
                };
                out.push_str(&osc::status(update));
                out
            }
            (Frame::Clear | Frame::Shutdown, BackendKind::Hc) => osc::clear(),
            (_, BackendKind::Herdr) => return Ok(()),
        };
        self.out.write_all(bytes.as_bytes())?;
        self.out.flush()
    }
}

/// Adds the only styles of the terminal around text that is already inert.
fn printed(line: &LogLine) -> String {
    let text = clean(&line.text, MAX_DISPLAY_BYTES);
    let prefix = match line.style() {
        DisplayKind::Plain | DisplayKind::Assistant => return format!("{text}\n"),
        DisplayKind::Heading => "\x1b[1;36m",
        DisplayKind::ToolUse => "\x1b[1;36m● \x1b[0m\x1b[1m",
        DisplayKind::ToolResult => "\x1b[2m  ⎿  ",
        DisplayKind::ToolError => "\x1b[31m  ⎿  ",
        DisplayKind::Progress => "\x1b[2m  … ",
        DisplayKind::Success => "\x1b[32m",
        DisplayKind::Warning => "\x1b[33m",
        DisplayKind::Error => "\x1b[1;31m",
        DisplayKind::Meta => "\x1b[2m",
        DisplayKind::Stderr => "\x1b[31m! ",
    };
    format!("{prefix}{text}\x1b[0m\n")
}

fn connect(socket: &Path) -> Result<UnixStream, FollowerError> {
    let private = |path: &Path| -> io::Result<fs::Metadata> {
        let meta = fs::symlink_metadata(path)?;
        let is_ours = meta.uid() == current_euid() && meta.mode() & 0o077 == 0;
        is_ours
            .then_some(meta)
            .ok_or_else(|| io::ErrorKind::PermissionDenied.into())
    };
    let dir = socket.parent().ok_or(FollowerError::UnsafeSocket)?;
    let is_private = private(dir)?.is_dir() && private(socket)?.file_type().is_socket();
    if !socket.is_absolute() || !is_private {
        return Err(FollowerError::UnsafeSocket);
    }
    let stream = UnixStream::connect(socket)?;
    verify_peer_uid_std(&stream, current_euid())?;
    Ok(stream)
}

/// Shows frames until the bridge says so or leaves, `stop` becomes readable or the terminal ends.
pub fn run(
    backend: BackendKind,
    socket: &Path,
    id: AgentId,
    nonce: String,
    stop: impl std::os::fd::AsFd,
) -> Result<(), FollowerError> {
    let is_coordinator = id.is_coordinator();
    let mut stream = connect(socket)?;
    let pid = std::process::id();
    stream.write_all(&encode(&Hello { id, nonce, pid })?)?;
    let mut screen = Screen {
        out: io::stdout().lock(),
        backend,
        is_coordinator,
    };
    match follow(&mut stream, &mut screen, stop) {
        Err(FollowerError::Io(error)) if is_hangup(&error) => Ok(()),
        ended => ended,
    }
}

/// `EIO` is how a write to a terminal without a master side fails.
fn is_hangup(error: &io::Error) -> bool {
    let kinds = [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset];
    kinds.contains(&error.kind()) || error.raw_os_error() == Some(Errno::EIO as i32)
}

fn follow(
    stream: &mut UnixStream,
    screen: &mut Screen<impl Write>,
    stop: impl std::os::fd::AsFd,
) -> Result<(), FollowerError> {
    let mut decoder = Decoder::default();
    let mut buffer = [0; 16 * 1024];
    loop {
        let mut fds = [
            PollFd::new(stop.as_fd(), PollFlags::POLLIN),
            PollFd::new(stream.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let stopped = fds[0].any().unwrap_or(true);
        let count = if stopped {
            0
        } else {
            stream.read(&mut buffer)?
        };
        if count == 0 {
            screen.show(&Frame::Clear)?;
            return Ok(());
        }
        decoder.push(&buffer[..count]);
        while let Some(frame) = decoder.take::<Frame>()? {
            screen.show(&frame)?;
            if frame == Frame::Shutdown {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentState, LogStream, OscApp};
    use crate::wire::StateUpdate;

    fn shown(backend: BackendKind, is_coordinator: bool, frames: &[Frame]) -> String {
        let out = Vec::new();
        let mut screen = Screen {
            out,
            backend,
            is_coordinator,
        };
        for frame in frames {
            screen.show(frame).unwrap();
        }
        String::from_utf8(screen.out).unwrap()
    }

    #[test]
    fn untrusted_lines_cannot_forge_a_sequence() {
        let line = |stream, text| Frame::LogLine(LogLine::plain(stream, text));
        let frames = [
            line(LogStream::Stdout, "a\x1b]7501;state=error\x07\r\nb"),
            Frame::StateUpdate(StateUpdate {
                app: OscApp::Deepseek,
                state: AgentState::Working,
                kind: None,
                title: String::new(),
                message: String::new(),
                progress: None,
            }),
            line(LogStream::Stderr, "\u{9d}52;c;QQ=="),
            Frame::Clear,
        ];
        let lines = [
            "a␛]7501;state=error␇␍␊b\n",
            "\x1b[31m! \u{fffd}52;c;QQ==\x1b[0m\n",
        ];
        assert_eq!(shown(BackendKind::Herdr, false, &frames), lines.concat());
        let status = "\x1b]7501;state=working:app=deepseek\x1b\\";
        let clear = "\x1b]7501;state=clear\x1b\\";
        assert_eq!(
            shown(BackendKind::Hc, false, &frames),
            [lines[0], status, lines[1], clear].concat()
        );

        let titled = [Frame::StateUpdate(StateUpdate {
            app: OscApp::Foreman,
            state: AgentState::Idle,
            kind: None,
            title: "foreman\x1b]52;c;QQ==\x07 (vulcancodehq)".to_owned(),
            message: "watching".to_owned(),
            progress: None,
        })];
        assert_eq!(shown(BackendKind::Herdr, true, &titled), "");
        let non_coordinator = shown(BackendKind::Hc, false, &titled);
        assert!(
            !non_coordinator.contains("\x1b]2;"),
            "non-coordinator panes must not emit OSC 2: {non_coordinator:?}"
        );
        assert!(non_coordinator.starts_with("\x1b]7501;state=idle:app=foreman:"));

        let hc_titled = shown(BackendKind::Hc, true, &titled);
        let (osc2, osc7501) = hc_titled
            .split_once("\x1b]7501;")
            .expect("OSC 2 precedes OSC 7501");
        assert_eq!(osc2, "\x1b]2;foreman␛]52;c;QQ==␇ (vulcancodehq)\x1b\\");
        assert!(osc7501.starts_with("state=idle:app=foreman:"));
    }
    #[test]
    fn every_kind_adds_only_its_own_fixed_style() {
        let hostile =
            "x\x1b[0m\x1b]7501;state=done\x1b\\\x1b]52;c;QQ==\x07\u{9b}2J\u{9d}\u{202e}\n";
        let inert = "x␛[0m␛]7501;state=done␛\\␛]52;c;QQ==␇\u{fffd}2J\u{fffd}\u{fffd}␊";
        for (kind, prefix) in [
            (DisplayKind::Plain, ""),
            (DisplayKind::Assistant, ""),
            (DisplayKind::Meta, "\x1b[2m"),
            (DisplayKind::Stderr, "\x1b[31m! "),
            (DisplayKind::Heading, "\x1b[1;36m"),
            (DisplayKind::ToolUse, "\x1b[1;36m● \x1b[0m\x1b[1m"),
            (DisplayKind::ToolResult, "\x1b[2m  ⎿  "),
            (DisplayKind::ToolError, "\x1b[31m  ⎿  "),
            (DisplayKind::Progress, "\x1b[2m  … "),
            (DisplayKind::Success, "\x1b[32m"),
            (DisplayKind::Warning, "\x1b[33m"),
            (DisplayKind::Error, "\x1b[1;31m"),
        ] {
            let reset = if prefix.is_empty() { "" } else { "\x1b[0m" };
            let frame = Frame::LogLine(LogLine::styled(kind, hostile));
            for backend in [BackendKind::Hc, BackendKind::Herdr] {
                let shown = shown(backend, false, std::slice::from_ref(&frame));
                assert_eq!(shown, format!("{prefix}{inert}{reset}\n"), "{kind:?}");
            }
        }
    }
}
