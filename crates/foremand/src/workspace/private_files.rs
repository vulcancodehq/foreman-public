use std::ffi::CString;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use foreman_runtime::PrivilegeStrategy;
use nix::fcntl::{self, OFlag};
use nix::sys::stat::{self, Mode};
use nix::unistd::{self, Gid, Uid, UnlinkatFlags};
use serde::{Deserialize, Serialize};

use crate::error::ForemandResult;

use super::paths::{errno_err, io_path, open_pinned_subpath, resolve_workspace_rel, ws_err};
use super::runner::read_bounded;

const MAX_LANE_RESULT_BYTES: usize = 65_536;

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneResultFile {
    #[default]
    Absent,
    Present(String),
    Invalid(LaneResultFileError),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum LaneResultFileError {
    #[error("lane result exceeds 64 KiB")]
    Oversize,
    #[error("lane result is not a regular file")]
    InvalidKind,
    #[error("lane result is not valid UTF-8")]
    InvalidUtf8,
    #[error("lane result could not be read")]
    Unreadable,
}

pub(super) fn read_lane_result(dir: io::Result<OwnedFd>, filename: &str) -> LaneResultFile {
    use LaneResultFile::{Absent, Invalid, Present};
    use LaneResultFileError::{InvalidKind, InvalidUtf8, Oversize, Unreadable};

    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let fd = dir.and_then(|dir| {
        fcntl::openat(dir, filename, flags, Mode::empty()).map_err(io::Error::from)
    });
    let fd = match fd {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Absent,
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::ELOOP | libc::ENOTDIR | libc::ENXIO)
            ) =>
        {
            return Invalid(InvalidKind);
        }
        Err(_) => return Invalid(Unreadable),
    };
    match stat::fstat(&fd) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG => {}
        Ok(_) => return Invalid(InvalidKind),
        Err(_) => return Invalid(Unreadable),
    }
    match read_bounded(fs::File::from(fd), MAX_LANE_RESULT_BYTES) {
        Ok(bytes) => String::from_utf8(bytes).map_or(Invalid(InvalidUtf8), Present),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Invalid(Oversize),
        Err(_) => Invalid(Unreadable),
    }
}

pub(super) fn lane_private_dir<'a>(
    dir: &'a Path,
    workspaces_root: &Path,
) -> ForemandResult<(PathBuf, &'a Path)> {
    resolve_workspace_rel(dir, workspaces_root).ok_or_else(|| {
        ws_err(format!(
            "lane private file dir {} is outside workspaces_root {}",
            dir.display(),
            workspaces_root.display()
        ))
    })
}

pub(super) fn validate_safe_lane_filename(filename: &str) -> ForemandResult<()> {
    if filename.is_empty()
        || filename.len() > 128
        || filename.starts_with('-')
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\0')
        || filename.contains("..")
        || !filename
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ws_err(format!("unsafe lane private filename {filename:?}")));
    }
    Ok(())
}

pub(super) fn write_local_private_file(
    dir: &Path,
    filename: &str,
    contents: &[u8],
    workspaces_root: &Path,
    privilege: &PrivilegeStrategy,
) -> ForemandResult<PathBuf> {
    validate_safe_lane_filename(filename)?;
    let (canon_root, rel) = lane_private_dir(dir, workspaces_root)?;
    if matches!(privilege, PrivilegeStrategy::SudoOnce { .. }) {
        return Err(ws_err(
            "cannot write private file locally for SudoOnce lane without sudo command runner",
        ));
    }
    let dir_fd: OwnedFd = open_pinned_subpath(&canon_root, rel).map_err(|e| io_path(dir, e))?;
    write_private_at(dir_fd, dir, filename, contents, privilege)
}

pub(super) fn write_private_at(
    dir_fd: OwnedFd,
    dir: &Path,
    filename: &str,
    contents: &[u8],
    privilege: &PrivilegeStrategy,
) -> ForemandResult<PathBuf> {
    let tmp_name = format!(".{filename}.{}.tmp", uuid::Uuid::new_v4().simple());
    let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| ws_err("temp filename has NUL"))?;
    let c_dst = CString::new(filename.as_bytes()).map_err(|_| ws_err("filename has NUL"))?;
    let tmp_path = dir.join(&tmp_name);
    let dst_path = dir.join(filename);
    let write_res = (|| -> ForemandResult<()> {
        let fd = fcntl::openat(
            &dir_fd,
            c_tmp.as_c_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| io_path(&tmp_path, e.into()))?;
        let mut file = fs::File::from(fd);
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|e| io_path(&tmp_path, e))?;
        file.write_all(contents)
            .map_err(|e| io_path(&tmp_path, e))?;
        file.sync_all().map_err(|e| io_path(&tmp_path, e))?;
        if let PrivilegeStrategy::DropUidGid { uid, gid, .. } = privilege {
            unistd::fchown(&file, Some(Uid::from_raw(*uid)), Some(Gid::from_raw(*gid)))
                .map_err(|e| errno_err("fchown", &tmp_path, e))?;
            stat::fchmod(&file, Mode::from_bits_truncate(0o600))
                .map_err(|e| errno_err("fchmod", &tmp_path, e))?;
        }
        drop(file);
        fcntl::renameat(&dir_fd, c_tmp.as_c_str(), &dir_fd, c_dst.as_c_str())
            .map_err(|e| io_path(&dst_path, e.into()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = unistd::unlinkat(&dir_fd, c_tmp.as_c_str(), UnlinkatFlags::NoRemoveDir);
    }
    write_res?;
    Ok(dst_path)
}
