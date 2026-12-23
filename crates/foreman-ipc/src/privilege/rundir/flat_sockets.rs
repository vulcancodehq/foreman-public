use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use foreman_protocol::{RUN_DIR, SIDECAR_DIRS, SidecarDirs, SocketEndpoint};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use super::super::fs_trust::open_trusted_dir_chain;
use super::super::io_path;
use super::{PRIVATE_RUN_DIR, RundirRoots, require_system_dir, utf8_args};
use crate::error::IpcError;

pub(super) const FLAG: &str = "--remove-flat-sockets";
const LOCK_FLAGS: OFlag = OFlag::O_NOFOLLOW
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);

/// Sidecars whose unused sockets directly under the runtime directory may be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatSocketRequest {
    sidecars: Vec<SidecarDirs>,
}

impl FlatSocketRequest {
    pub fn new(sidecars: Vec<SidecarDirs>) -> Self {
        Self { sidecars }
    }

    /// Parses exactly the arguments that [`Self::to_args`] produces.
    pub fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let args = utf8_args(args)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let [FLAG, "--run-dir", run_dir, ref services @ ..] = args[..] else {
            return Err(format!("expected {FLAG} --run-dir PATH SERVICE..."));
        };
        require_system_dir("--run-dir", run_dir, [RUN_DIR, PRIVATE_RUN_DIR])?;
        let sidecar = |service: &&str| {
            SIDECAR_DIRS
                .into_iter()
                .find(|dirs| dirs.log_dir == *service)
                .ok_or_else(|| format!("{service} is not a sidecar"))
        };
        let sidecars: Vec<_> = services.iter().map(sidecar).collect::<Result<_, _>>()?;
        if sidecars.is_empty() {
            return Err("name at least one sidecar".to_owned());
        }
        Ok(Self::new(sidecars))
    }

    pub fn to_args(&self) -> Vec<String> {
        [FLAG, "--run-dir", RUN_DIR]
            .into_iter()
            .chain(self.sidecars.iter().map(|dirs| dirs.log_dir))
            .map(str::to_owned)
            .collect()
    }

    /// Removes each flat socket that refuses connections, together with its lock file.
    ///
    /// Leaves both in place if another process holds the lock, the socket accepts connections, or
    /// either name is not the expected kind of file.
    pub fn remove(&self, roots: &RundirRoots) -> Result<(), IpcError> {
        let dir = match open_trusted_dir_chain(&roots.run_dir, Some(roots.owner.uid)) {
            Err(IpcError::IoPath { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(());
            }
            opened => opened?,
        };
        SocketEndpoint::SIDECARS
            .into_iter()
            .filter(|endpoint| {
                self.sidecars
                    .iter()
                    .any(|dirs| endpoint.socket_subdir() == Some(dirs.socket_dir))
            })
            .try_for_each(|endpoint| {
                remove_unused(&dir, &endpoint.path_in(&roots.run_dir), refuses_connections)
            })
    }
}

fn stat(dir: &OwnedFd, name: &str) -> nix::Result<Option<FileStat>> {
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::ENOENT) => Ok(None),
        Err(err) => Err(err),
    }
}

fn is_type(stat: &FileStat, file_type: libc::mode_t) -> bool {
    stat.st_mode & libc::S_IFMT == file_type
}

struct SocketLock {
    guard: Flock<OwnedFd>,
    created: bool,
}

impl SocketLock {
    fn try_acquire(dir: &OwnedFd, name: &str) -> nix::Result<Option<Self>> {
        let open = |flags, mode| openat(dir, name, LOCK_FLAGS | flags, mode);
        let (file, created) = match open(OFlag::O_RDONLY, Mode::empty()) {
            Ok(file) => (file, false),
            Err(Errno::ELOOP) => return Ok(None),
            Err(Errno::ENOENT) => {
                let create = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL;
                match open(create, Mode::S_IRUSR | Mode::S_IWUSR) {
                    Ok(file) => (file, true),
                    Err(Errno::EEXIST) => return Ok(None),
                    Err(err) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        let opened = fstat(&file)?;
        if !is_type(&opened, libc::S_IFREG) || opened.st_nlink != 1 {
            return Ok(None);
        }
        let guard = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(guard) => guard,
            Err((_, Errno::EWOULDBLOCK)) => return Ok(None),
            Err((_, err)) => return Err(err),
        };
        let still_named = stat(dir, name)?
            .is_some_and(|named| (named.st_dev, named.st_ino) == (opened.st_dev, opened.st_ino));
        Ok(still_named.then_some(Self { guard, created }))
    }
}

pub(super) fn remove_unused(
    dir: &OwnedFd,
    socket: &Path,
    refuses_connections: impl Fn(&Path) -> bool,
) -> Result<(), IpcError> {
    let Some(name) = socket.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let lock_name = format!("{name}.lock");
    let is_unused = |stat: &FileStat| is_type(stat, libc::S_IFSOCK) && refuses_connections(socket);
    let unlink = |name: &str| unlinkat(dir, name, UnlinkatFlags::NoRemoveDir);
    let remove = || {
        let unused = stat(dir, name)?.map(|stat| is_unused(&stat));
        if unused == Some(false) || (unused.is_none() && stat(dir, &lock_name)?.is_none()) {
            return Ok(());
        }
        let Some(lock) = SocketLock::try_acquire(dir, &lock_name)? else {
            return Ok(());
        };
        let unused = stat(dir, name)?.map(|stat| is_unused(&stat));
        if unused == Some(true) {
            unlink(name)?;
        }
        if unused != Some(false) || lock.created {
            unlink(&lock_name)?;
        }
        drop(lock.guard);
        Ok(())
    };
    remove().map_err(|err: Errno| io_path(socket, err))
}

pub(super) fn refuses_connections(socket: &Path) -> bool {
    UnixStream::connect(socket).is_err_and(|err| err.kind() == io::ErrorKind::ConnectionRefused)
}
