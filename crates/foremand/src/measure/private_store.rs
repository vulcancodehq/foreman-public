use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use foreman_ipc::config::replace_regular_file_at;
use foreman_ipc::{
    IpcError, current_euid, ensure_private_dir, open_dir_nofollow, read_dir_names_at,
};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fchmod, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

pub(super) const MAX_PARAMETER_BYTES: usize = 1_048_576;

const EVIDENCE_RETENTION_SECS: i64 = 7 * 86_400;
const PRIVATE_SUBDIRS: [&str; 2] = ["parameters", "observations"];
const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
const FILE_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NONBLOCK);

fn control_dir(core: &DaemonCore) -> PathBuf {
    let dir = core
        .config
        .db_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn private_root(core: &DaemonCore) -> PathBuf {
    control_dir(core).join("measure").join("private")
}

pub(super) fn evidence_path(core: &DaemonCore, kind: &str, ticket_id: &str) -> PathBuf {
    private_root(core)
        .join(kind)
        .join(format!("{ticket_id}.json"))
}

fn ticket_leaf(ticket_id: &str) -> Option<String> {
    let valid = !ticket_id.is_empty()
        && !matches!(ticket_id, "." | "..")
        && !ticket_id.contains('/')
        && !ticket_id.contains('\0');
    valid.then(|| format!("{ticket_id}.json"))
}

fn ipc_dir_error(err: IpcError) -> ForemandError {
    match err {
        IpcError::IoPath { path, source } => ForemandError::IoPath { path, source },
        other => ForemandError::Io(io::Error::other(other)),
    }
}

fn ensure_private_level(path: &Path) -> ForemandResult<OwnedFd> {
    let fd = ensure_private_dir(path).map_err(ipc_dir_error)?;
    fchmod(&fd, Mode::from_bits_truncate(0o700)).map_err(|err| ForemandError::Io(err.into()))?;
    Ok(fd)
}

pub(super) fn ensure_private_subdir(core: &DaemonCore, kind: &str) -> ForemandResult<OwnedFd> {
    let control = control_dir(core);
    let measure = control.join("measure");
    ensure_private_level(&measure)?;
    let private = measure.join("private");
    ensure_private_level(&private)?;
    ensure_private_level(&private.join(kind))
}

fn validate_private_dir(fd: &OwnedFd) -> Option<()> {
    let stat = fstat(fd).ok()?;
    ((stat.st_mode & 0o7777) == 0o700 && stat.st_uid == current_euid()).then_some(())
}

fn open_private_subdir(core: &DaemonCore, kind: &str) -> Option<OwnedFd> {
    let control = open_dir_nofollow(&control_dir(core)).ok()?;
    let measure = openat(&control, "measure", DIR_FLAGS, Mode::empty()).ok()?;
    validate_private_dir(&measure)?;
    let private = openat(&measure, "private", DIR_FLAGS, Mode::empty()).ok()?;
    validate_private_dir(&private)?;
    let leaf = openat(&private, kind, DIR_FLAGS, Mode::empty()).ok()?;
    validate_private_dir(&leaf)?;
    Some(leaf)
}

pub(super) fn write_parameters(
    core: &DaemonCore,
    ticket_id: &str,
    bytes: &[u8],
) -> ForemandResult<()> {
    let leaf = ticket_leaf(ticket_id)
        .ok_or_else(|| ForemandError::Plan("invalid ticket id for parameter storage".to_owned()))?;
    let dir = ensure_private_subdir(core, "parameters")?;
    replace_regular_file_at(&dir, OsStr::new(&leaf), bytes, 0o600).map_err(ForemandError::Io)?;
    let fd = openat(
        &dir,
        leaf.as_str(),
        FILE_FLAGS | OFlag::O_WRONLY,
        Mode::empty(),
    )
    .map_err(|err| ForemandError::Io(err.into()))?;
    let now = core.clock.now_unix().max(0) as u64;
    File::from(fd)
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(now))
        .map_err(ForemandError::Io)
}

pub(super) fn remove_parameters(core: &DaemonCore, ticket_id: &str) {
    let Some(leaf) = ticket_leaf(ticket_id) else {
        return;
    };
    let Some(dir) = open_private_subdir(core, "parameters") else {
        return;
    };
    let _ = unlinkat(&dir, leaf.as_str(), UnlinkatFlags::NoRemoveDir);
}

pub(super) fn read_parameters(core: &DaemonCore, ticket_id: &str) -> Option<Vec<u8>> {
    let leaf = ticket_leaf(ticket_id)?;
    let dir = open_private_subdir(core, "parameters")?;
    let fd = openat(&dir, leaf.as_str(), FILE_FLAGS, Mode::empty()).ok()?;
    let stat = fstat(&fd).ok()?;
    let valid = stat.st_mode & libc::S_IFMT == libc::S_IFREG
        && stat.st_mode & 0o7777 == 0o600
        && stat.st_nlink == 1
        && stat.st_uid == current_euid()
        && (0..=MAX_PARAMETER_BYTES as i64).contains(&stat.st_size);
    if !valid {
        return None;
    }
    let mut bytes = Vec::with_capacity(stat.st_size as usize);
    File::from(fd)
        .take(MAX_PARAMETER_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_PARAMETER_BYTES).then_some(bytes)
}

pub(super) fn purge_live(core: &DaemonCore, dry_run: bool) -> ForemandResult<()> {
    if dry_run { Ok(()) } else { purge_expired(core) }
}

pub(super) fn purge_expired(core: &DaemonCore) -> ForemandResult<()> {
    let cutoff = core
        .clock
        .now_unix()
        .saturating_sub(EVIDENCE_RETENTION_SECS);
    for kind in PRIVATE_SUBDIRS {
        let Some(dir) = open_private_subdir(core, kind) else {
            continue;
        };
        let display = private_root(core).join(kind);
        let Ok(names) = read_dir_names_at(&dir, &display) else {
            continue;
        };
        for name in names {
            let stat = match fstatat(&dir, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::ENOENT) => continue,
                Err(err) => return Err(ForemandError::Io(err.into())),
            };
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_mtime >= cutoff {
                continue;
            }
            match unlinkat(&dir, name.as_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(err) => return Err(ForemandError::Io(err.into())),
            }
        }
    }
    Ok(())
}
