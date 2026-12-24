//! Trusted opens and bounded reads of append-only log files.

use std::fs::File;
use std::io;
use std::ops::ControlFlow;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use foreman_ipc::cli::CliError;
use foreman_ipc::privilege::has_extended_acl;
use foreman_ipc::{IpcError, open_trusted_dir_chain};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, SFlag, fstat};

const BLOCK_BYTES: usize = 32 * 1024;

/// Longest line that is shown whole. Persisted lane records are at most 64 KiB.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Who may have written a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LogAccess {
    /// Readable and writable by its owner alone.
    Private,
    /// Writable by its owner alone.
    OwnerWritten,
    /// Like [`Self::OwnerWritten`], with an ACL that grants the founder read access.
    FounderReadable,
}

/// A log file in a directory that only `owner` can change.
#[derive(Debug, Clone)]
pub(super) struct LogPath {
    pub(super) dir: PathBuf,
    pub(super) name: String,
    pub(super) owner: u32,
    pub(super) access: LogAccess,
}

/// Identifies the file behind a name.
pub(super) type FileId = (u64, u64);

pub(super) struct OpenLog {
    pub(super) file: File,
    pub(super) id: FileId,
    pub(super) len: u64,
}

impl LogPath {
    pub(super) fn display(&self) -> String {
        self.dir.join(&self.name).display().to_string()
    }

    /// Opens the log without following links. A missing file or directory is `None`.
    pub(super) fn open(&self) -> Result<Option<OpenLog>, CliError> {
        let fail = |reason: String| {
            CliError::runtime(format!("refusing to read {}: {reason}", self.display()))
        };
        let dir = match open_trusted_dir_chain(&self.dir, Some(self.owner)) {
            Ok(dir) => dir,
            Err(IpcError::IoPath { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(fail(error.to_string())),
        };
        self.open_in(&dir).map_err(|error| fail(error.to_string()))
    }

    fn open_in(&self, dir: &OwnedFd) -> io::Result<Option<OpenLog>> {
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let file = match openat(dir, self.name.as_str(), flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (dir_stat, stat) = (fstat(dir)?, fstat(&file)?);
        let refused = |reason: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
            || stat.st_nlink != 1
        {
            return refused("it is not a regular file with a single link");
        }
        if stat.st_uid != self.owner || dir_stat.st_uid != self.owner {
            return refused("it has another owner");
        }
        let others = Mode::S_IRWXG | Mode::S_IRWXO;
        let forbidden = match self.access {
            LogAccess::Private => others,
            LogAccess::OwnerWritten | LogAccess::FounderReadable => Mode::S_IWGRP | Mode::S_IWOTH,
        };
        let shared = |mode| Mode::from_bits_truncate(mode).intersects(forbidden);
        if shared(stat.st_mode) || shared(dir_stat.st_mode) {
            return refused("other accounts have access to it");
        }
        if self.access != LogAccess::FounderReadable && has_extended_acl(&file)? {
            return refused("an ACL grants access to it");
        }
        Ok(Some(OpenLog {
            file,
            id: (u64::try_from(stat.st_dev).unwrap_or(0), stat.st_ino),
            len: u64::try_from(stat.st_size).unwrap_or(0),
        }))
    }
}

pub(super) struct Line<'a> {
    /// Without its newline, and cut at [`MAX_LINE_BYTES`].
    pub(super) bytes: &'a [u8],
    /// Where the line starts in the file.
    pub(super) offset: u64,
}

/// Visits the complete lines in `from..to` and returns the offset behind the last visited one.
pub(super) fn visit_lines<E: From<CliError>>(
    file: &File,
    from: u64,
    to: u64,
    mut visit: impl FnMut(Line<'_>) -> Result<ControlFlow<()>, E>,
) -> Result<u64, E> {
    let mut block = vec![0; BLOCK_BYTES];
    let mut line = Vec::new();
    let (mut line_start, mut at) = (from, from);
    while at < to {
        let want = usize::try_from(to - at)
            .unwrap_or(BLOCK_BYTES)
            .min(BLOCK_BYTES);
        let read = file
            .read_at(&mut block[..want], at)
            .map_err(|error| CliError::runtime(format!("cannot read the log: {error}")))?;
        if read == 0 {
            break;
        }
        for piece in block[..read].split_inclusive(|&b| b == b'\n') {
            at += piece.len() as u64;
            let body = piece.strip_suffix(b"\n");
            let room = MAX_LINE_BYTES - line.len();
            let text = body.unwrap_or(piece);
            line.extend_from_slice(&text[..text.len().min(room)]);
            if body.is_none() {
                continue;
            }
            let visited = Line {
                bytes: &line,
                offset: line_start,
            };
            line_start = at;
            if visit(visited)?.is_break() {
                return Ok(line_start);
            }
            line.clear();
        }
    }
    Ok(line_start)
}

/// Offset at which the last `count` complete lines of the first `len` bytes start.
pub(super) fn tail_offset(file: &File, len: u64, count: usize) -> io::Result<u64> {
    let mut block = vec![0; BLOCK_BYTES];
    let mut newlines = 0;
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(BLOCK_BYTES as u64);
        let block = &mut block[..(end - start) as usize];
        file.read_exact_at(block, start)?;
        for at in (0..block.len()).rev().filter(|&at| block[at] == b'\n') {
            if newlines == count {
                return Ok(start + at as u64 + 1);
            }
            newlines += 1;
        }
        end = start;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use foreman_ipc::current_euid;
    use tempfile::TempDir;

    use super::*;

    fn private_log(tmp: &TempDir, content: &str) -> LogPath {
        let dir = tmp.path().canonicalize().unwrap().join("lanes");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = LogPath {
            dir,
            name: "log".into(),
            owner: current_euid(),
            access: LogAccess::Private,
        };
        fs::write(path.dir.join("log"), content).unwrap();
        fs::set_permissions(path.dir.join("log"), fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[test]
    fn only_private_regular_single_link_files_are_opened() {
        let tmp = TempDir::new().unwrap();
        let path = private_log(&tmp, "x\n");
        assert_eq!(path.open().unwrap().unwrap().len, 2);
        let (file, other) = (path.dir.join("log"), path.dir.join("other"));
        let foreign = LogPath {
            owner: current_euid() + 1,
            ..path.clone()
        };
        assert!(foreign.open().is_err());

        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(path.open().is_err());
        let owner_written = LogPath {
            access: LogAccess::OwnerWritten,
            ..path.clone()
        };
        assert!(owner_written.open().unwrap().is_some());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o622)).unwrap();
        assert!(owner_written.open().is_err());

        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&file, &other).unwrap();
        assert!(path.open().is_err());
        fs::remove_file(&file).unwrap();
        assert!(path.open().unwrap().is_none());
        symlink(&other, &file).unwrap();
        assert!(path.open().is_err());
        let missing = LogPath {
            dir: path.dir.join("gone"),
            ..path
        };
        assert!(missing.open().unwrap().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_acl_is_accepted_only_where_the_founder_reads_through_one() {
        let tmp = TempDir::new().unwrap();
        let path = private_log(&tmp, "x\n");
        let granted = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow write"])
            .arg(path.dir.join(&path.name))
            .status()
            .unwrap();
        assert!(granted.success());
        for (access, accepted) in [
            (LogAccess::Private, false),
            (LogAccess::OwnerWritten, false),
            (LogAccess::FounderReadable, true),
        ] {
            let path = LogPath {
                access,
                ..path.clone()
            };
            assert_eq!(path.open().is_ok(), accepted, "{access:?}");
        }
    }

    #[test]
    fn lines_are_read_whole_across_blocks_and_an_unfinished_one_waits() {
        let tmp = TempDir::new().unwrap();
        let long = "l".repeat(BLOCK_BYTES + 10);
        let huge = "h".repeat(MAX_LINE_BYTES + 10);
        let path = private_log(&tmp, &format!("one\n{long}\n{huge}\n\nlast\npart"));
        let log = path.open().unwrap().unwrap();
        let mut lines = Vec::new();
        let next = visit_lines::<CliError>(&log.file, 0, log.len, |line| {
            lines.push((line.offset, line.bytes.len()));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
        let lengths: Vec<_> = lines.iter().map(|(_, len)| *len).collect();
        assert_eq!(lengths, [3, long.len(), MAX_LINE_BYTES, 0, 4]);
        assert_eq!(next, log.len - 4);
        for (count, line) in [
            (0, None),
            (1, Some(4)),
            (2, Some(3)),
            (3, Some(2)),
            (9, Some(0)),
        ] {
            let expected = line.map_or(next, |index: usize| lines[index].0);
            let offset = tail_offset(&log.file, next, count).unwrap();
            assert_eq!(offset, expected, "{count}");
        }
    }
}
