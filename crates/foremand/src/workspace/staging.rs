use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use foreman_git::path_guard::{open_child_dir, read_dir_names_at, repair_dir};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::stat::{self, Mode};

use crate::error::ForemandResult;

use super::paths::plain_lane_name;

pub(super) const STAGE_DIR_NAME: &str = ".trash";
pub(super) const PROVISION_STAGE_PREFIX: &str = "provision-";

pub(super) fn stage_directory(account: &OwnedFd, create: bool) -> io::Result<OwnedFd> {
    if create {
        match stat::mkdirat(account, STAGE_DIR_NAME, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    repair_dir(account, OsStr::new(STAGE_DIR_NAME))
}

pub(super) fn create_provision_stage(
    account: &OwnedFd,
    name: &str,
) -> ForemandResult<(OwnedFd, Flock<OwnedFd>)> {
    let name = plain_lane_name(name)?;
    let trash = stage_directory(account, true)?;
    let trash = lock(trash, FlockArg::LockExclusive)?;
    stat::mkdirat(&*trash, name, Mode::S_IRWXU).map_err(io::Error::from)?;
    let stage = open_child_dir(&*trash, OsStr::new(name)).map_err(io::Error::from)?;
    let stage = lock(stage, FlockArg::LockExclusive)?;
    let trash = trash.unlock().map_err(|(_, e)| io::Error::from(e))?;
    Ok((trash, stage))
}

/// Serialize the sweep's snapshot with creation of provision stages and their locks.
pub(super) fn stage_snapshot(trash: &OwnedFd, path: &Path) -> ForemandResult<Vec<CString>> {
    let trash = lock(trash.try_clone()?, FlockArg::LockShared)?;
    Ok(read_dir_names_at(&*trash, path)?)
}

pub(super) fn lock_provision_stage(
    trash: &OwnedFd,
    name: &CStr,
) -> io::Result<Option<Flock<OwnedFd>>> {
    let fd = repair_dir(trash, OsStr::from_bytes(name.to_bytes()))?;
    match lock(fd, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(Some(lock)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

fn lock(fd: OwnedFd, arg: FlockArg) -> io::Result<Flock<OwnedFd>> {
    Flock::lock(fd, arg).map_err(|(_, e)| e.into())
}
