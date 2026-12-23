use std::ffi::OsStr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
#[cfg(target_os = "linux")]
use nix::fcntl::AT_FDCWD;
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, openat};
#[cfg(not(target_os = "linux"))]
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
};
use nix::sys::stat::{FchmodatFlags, FileStat, Mode, fchmod, fchmodat, fstat, fstatat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, fchownat, unlinkat};

use super::cred_drop::with_effective_target_creds;
use super::fs_trust::permissions;
use super::{
    TargetUser, ensure_trusted_runtime_dir, io_path, open_trusted_dir_chain, syscall, unsafe_path,
};
use crate::error::IpcError;
use crate::peer::current_euid;

/// Maximum usable byte length for a Unix socket path excluding NUL (103 macOS, 107 Linux).
pub const MAX_SUN_PATH_BYTES: usize = std::mem::size_of::<libc::sockaddr_un>()
    - std::mem::offset_of!(libc::sockaddr_un, sun_path)
    - 1;

/// Validates that `path` is non-empty, NUL-free, and fits within `sockaddr_un.sun_path`.
pub fn validate_sun_path(path: &Path) -> Result<(), IpcError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(unsafe_path(
            path,
            "Unix socket path must be non-empty and NUL-free",
        ));
    }
    if bytes.len() > MAX_SUN_PATH_BYTES {
        return Err(IpcError::SunPathTooLong {
            path: path.to_path_buf(),
            len: bytes.len(),
            max: MAX_SUN_PATH_BYTES,
        });
    }
    Ok(())
}

fn stat_entry(dir: &OwnedFd, name: &OsStr) -> nix::Result<FileStat> {
    fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
}

fn lock_socket(
    dir: &OwnedFd,
    socket_path: &Path,
    leaf: &OsStr,
    allowed_uid: Option<u32>,
    owner: Option<&TargetUser>,
) -> Result<Flock<OwnedFd>, IpcError> {
    let mut name = leaf.to_os_string();
    name.push(".lock");
    let path = socket_path.with_file_name(&name);
    let flags =
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = openat(dir, name.as_os_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR).map_err(
        |err| match err {
            Errno::ELOOP => unsafe_path(&path, "socket lockfile is a symlink"),
            other => io_path(&path, other),
        },
    )?;
    let st = fstat(&fd).map_err(|e| io_path(&path, e))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG
        || st.st_nlink != 1
        || !(st.st_uid == 0 || allowed_uid == Some(st.st_uid))
    {
        return Err(unsafe_path(
            &path,
            "socket lockfile failed regularity/link/owner validation",
        ));
    }

    let guard = Flock::lock(fd, FlockArg::LockExclusiveNonblock).map_err(|(_, err)| {
        if err == Errno::EWOULDBLOCK {
            IpcError::SocketInUse {
                path: socket_path.to_path_buf(),
            }
        } else {
            io_path(&path, err)
        }
    })?;
    fchmod(&*guard, Mode::S_IRUSR | Mode::S_IWUSR).map_err(|e| io_path(&path, e))?;
    if let Some(target) = owner
        && current_euid() == 0
        && (st.st_uid != target.uid || st.st_gid != target.gid)
    {
        fchown(
            &*guard,
            Some(Uid::from_raw(target.uid)),
            Some(Gid::from_raw(target.gid)),
        )
        .map_err(syscall("fchown lockfile"))?;
    }
    Ok(guard)
}

/// RAII guard keeping the exclusive socket `flock` held and unlinking the pinned socket inode on drop.
#[derive(Debug)]
pub struct SocketCleanupGuard {
    path: PathBuf,
    dir_fd: OwnedFd,
    file_name: std::ffi::OsString,
    dev: libc::dev_t,
    ino: libc::ino_t,
    _lock: Flock<OwnedFd>,
    unlink_on_drop: bool,
}

impl SocketCleanupGuard {
    /// Returns the filesystem path of the bound socket.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Controls whether dropping this guard unlinks the socket entry.
    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.unlink_on_drop = unlink;
    }
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        if self.unlink_on_drop
            && let Ok(st) = stat_entry(&self.dir_fd, &self.file_name)
            && st.st_mode & libc::S_IFMT == libc::S_IFSOCK
            && (st.st_dev, st.st_ino) == (self.dev, self.ino)
        {
            let _ = unlinkat(
                &self.dir_fd,
                self.file_name.as_os_str(),
                UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

/// A Unix domain socket that has been created, bound, permission-hardened, and chowned,
/// but has not yet called `listen(2)`.
///
/// Split from [`BoundUnixSocket`] so root-launched daemons can pre-bind inside a root-owned
/// runtime directory (e.g. `/var/run/foreman`) and then call [`Self::listen`] *after*
/// [`super::drop_privileges_permanently`], ensuring kernel peer credentials (`getpeereid` / `SO_PEERCRED`)
/// report the non-root target user rather than `root`.
#[derive(Debug)]
pub struct PreboundUnixSocket {
    fd: OwnedFd,
    cleanup: SocketCleanupGuard,
}

impl PreboundUnixSocket {
    /// Returns the filesystem path of the pre-bound socket.
    pub fn path(&self) -> &Path {
        self.cleanup.path()
    }

    /// Transitions the bound socket into the listening state with `backlog`,
    /// enables non-blocking mode, and returns a [`BoundUnixSocket`].
    pub fn listen(self, backlog: std::ffi::c_int) -> Result<BoundUnixSocket, IpcError> {
        self.start_listening(backlog)?;
        self.into_bound_after_listen()
    }

    fn start_listening(&self, backlog: std::ffi::c_int) -> Result<(), IpcError> {
        let result = if let Ok(backlog) = Backlog::new(backlog) {
            listen(&self.fd, backlog)
        } else {
            // SAFETY: fd is an open bound stream socket. Only the kernel can interpret
            // backlog values outside nix's compile-time bounds.
            Errno::result(unsafe { libc::listen(self.fd.as_raw_fd(), backlog) }).map(drop)
        };
        result.map_err(|e| io_path(self.path(), e))
    }

    fn into_bound_after_listen(self) -> Result<BoundUnixSocket, IpcError> {
        let listener = StdUnixListener::from(self.fd);
        listener
            .set_nonblocking(true)
            .map_err(|e| io_path(self.cleanup.path(), e))?;
        Ok(BoundUnixSocket {
            listener,
            cleanup: self.cleanup,
        })
    }
}

/// Pre-bound, non-blocking, permission-hardened Unix socket paired with its RAII cleanup guard.
#[derive(Debug)]
pub struct BoundUnixSocket {
    listener: StdUnixListener,
    cleanup: SocketCleanupGuard,
}

impl BoundUnixSocket {
    /// Returns the filesystem path of the bound socket.
    pub fn path(&self) -> &Path {
        self.cleanup.path()
    }

    /// Borrows the underlying non-blocking [`StdUnixListener`].
    pub fn listener(&self) -> &StdUnixListener {
        &self.listener
    }

    /// Controls whether dropping the socket / cleanup guard unlinks the socket file.
    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.cleanup.set_unlink_on_drop(unlink);
    }

    /// Splits into the synchronous listener and its [`SocketCleanupGuard`].
    pub fn into_parts(self) -> (StdUnixListener, SocketCleanupGuard) {
        (self.listener, self.cleanup)
    }

    /// Converts into a Tokio [`tokio::net::UnixListener`] alongside its [`SocketCleanupGuard`].
    #[cfg(feature = "async-server")]
    pub fn into_tokio_listener(
        self,
    ) -> Result<(tokio::net::UnixListener, SocketCleanupGuard), IpcError> {
        let listener = tokio::net::UnixListener::from_std(self.listener)
            .map_err(|e| io_path(self.cleanup.path(), e))?;
        Ok((listener, self.cleanup))
    }
}

impl SocketCleanupGuard {
    #[cfg(target_os = "linux")]
    fn chmod(&self, mode: Mode) -> Result<(), IpcError> {
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd = openat(
            &self.dir_fd,
            self.file_name.as_os_str(),
            flags,
            Mode::empty(),
        )
        .map_err(syscall("openat O_PATH socket"))?;
        let st = fstat(&fd).map_err(|e| io_path(self.path(), e))?;
        if st.st_mode & libc::S_IFMT != libc::S_IFSOCK
            || (st.st_dev, st.st_ino) != (self.dev, self.ino)
        {
            return Err(unsafe_path(
                self.path(),
                "socket inode changed before chmod",
            ));
        }
        let proc_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        fchmodat(
            AT_FDCWD,
            proc_path.as_str(),
            mode,
            FchmodatFlags::FollowSymlink,
        )
        .map_err(syscall("chmod /proc/self/fd"))
    }

    #[cfg(not(target_os = "linux"))]
    fn chmod(&self, mode: Mode) -> Result<(), IpcError> {
        fchmodat(
            &self.dir_fd,
            self.file_name.as_os_str(),
            mode,
            FchmodatFlags::NoFollowSymlink,
        )
        .map_err(syscall("fchmodat"))
    }
}

pub(crate) fn unix_stream_socket(nonblocking: bool) -> nix::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        let mut flags = SockFlag::SOCK_CLOEXEC;
        flags.set(SockFlag::SOCK_NONBLOCK, nonblocking);
        socket(AddressFamily::Unix, SockType::Stream, flags, None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(test)]
        let _spawn_guard = crate::test_spawn_guard::socket_bind();
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )?;
        fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        if nonblocking {
            fcntl(&fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        }
        Ok(fd)
    }
}

fn remove_stale_socket(dir_fd: &OwnedFd, leaf: &OsStr, path: &Path) -> Result<(), IpcError> {
    match stat_entry(dir_fd, leaf) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFSOCK => {
            unlinkat(dir_fd, leaf, UnlinkatFlags::NoRemoveDir).map_err(|e| io_path(path, e))?;
        }
        Ok(_) => return Err(unsafe_path(path, "refusing to replace non-socket path")),
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(io_path(path, e)),
    }
    Ok(())
}

fn open_socket_dir(
    dir: &Path,
    owner: Option<&TargetUser>,
    create_mode: Option<u32>,
) -> Result<OwnedFd, IpcError> {
    let euid = current_euid();
    let target = owner.filter(|_| euid != 0);
    if let Some(target) = target
        && euid != target.uid
    {
        return Err(IpcError::NotRoot {
            euid,
            target_uid: target.uid,
        });
    }
    let dir_fd = match create_mode {
        Some(mode) => ensure_trusted_runtime_dir(dir, mode, None)?,
        None => open_trusted_dir_chain(dir, (euid != 0).then_some(euid))?,
    };
    if let Some(target) = target
        && fstat(&dir_fd).map_err(|e| io_path(dir, e))?.st_uid != target.uid
    {
        return Err(unsafe_path(
            dir,
            "socket directory is not owned by the service account",
        ));
    }
    Ok(dir_fd)
}

/// Validates `path`, pins its parent dir, acquires an exclusive `flock`, removes any stale socket,
/// binds a Unix stream socket without calling `listen(2)`, and applies pinned permission and
/// ownership hardening.
///
/// When called as `root` with `owner: Some(target)` during single-threaded pre-Tokio daemon
/// startup, `socket(2)` is executed under temporary effective credentials of `target` (so XNU
/// records `so_cred = target` at creation time), effective `root` credentials are immediately
/// restored before `bind(2)` into the root-owned runtime directory, and the caller must invoke
/// [`PreboundUnixSocket::listen`] after [`super::drop_privileges_permanently`] so both macOS and Linux
/// cache `target` as the listening socket's peer credentials.
///
/// When called without root and with `owner: Some(target)`, the process must already run as
/// `target`, and `target` must own the parent directory.
///
/// Daemons running as root should set `umask(0o077)` before calling this function so the socket
/// is never briefly group- or world-accessible between `bind(2)` and `chmod`.
pub fn bind_unix_socket_unlistening(
    path: &Path,
    mode: u32,
    owner: Option<&TargetUser>,
    create_parent_mode: Option<u32>,
) -> Result<PreboundUnixSocket, IpcError> {
    validate_sun_path(path)?;
    if (mode & !0o777) != 0 {
        return Err(unsafe_path(
            path,
            "socket mode must only contain 0o777 permission bits",
        ));
    }
    if path.as_os_str().as_bytes().ends_with(b"/")
        || !matches!(path.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(unsafe_path(
            path,
            "socket path must end with a normal filename",
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = path
        .file_name()
        .ok_or_else(|| unsafe_path(path, "socket path missing filename"))?;
    if let Some(t) = owner
        && t.uid == 0
    {
        return Err(IpcError::RootTargetForbidden);
    }
    let is_root = current_euid() == 0;
    let dir_fd = open_socket_dir(parent, owner, create_parent_mode)?;
    let lock_allowed_uid = if is_root {
        owner.map(|u| u.uid)
    } else {
        Some(current_euid())
    };
    let lock = lock_socket(&dir_fd, path, leaf, lock_allowed_uid, owner)?;

    remove_stale_socket(&dir_fd, leaf, path)?;

    let addr = UnixAddr::new(path).map_err(|e| io_path(path, e))?;
    let create = || unix_stream_socket(false).map_err(|e| io_path(path, e));
    let fd = if let Some(t) = owner
        && is_root
    {
        with_effective_target_creds(t, create)?
    } else {
        create()?
    };
    bind(fd.as_raw_fd(), &addr).map_err(|e| io_path(path, e))?;

    let bound_st = stat_entry(&dir_fd, leaf).map_err(|e| io_path(path, e))?;
    if bound_st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(unsafe_path(path, "bound entry is not a Unix domain socket"));
    }
    let cleanup = SocketCleanupGuard {
        path: path.to_path_buf(),
        dir_fd,
        file_name: leaf.to_os_string(),
        dev: bound_st.st_dev,
        ino: bound_st.st_ino,
        _lock: lock,
        unlink_on_drop: true,
    };
    cleanup.chmod(permissions(mode))?;
    if let Some(t) = owner
        && is_root
    {
        fchownat(
            &cleanup.dir_fd,
            leaf,
            Some(Uid::from_raw(t.uid)),
            Some(Gid::from_raw(t.gid)),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(syscall("fchownat"))?;
    }
    Ok(PreboundUnixSocket { fd, cleanup })
}

/// Validates `path`, pins its parent dir, acquires an exclusive `flock`, removes any stale socket,
/// binds a non-blocking Unix listener, and applies pinned permission and ownership hardening.
///
/// Daemons running as root should set `umask(0o077)` before calling this function so the socket
/// is never briefly group- or world-accessible between `bind(2)` and `chmod`.
///
/// Root-launched daemons that permanently drop privileges should prefer
/// [`crate::prebind_and_drop_privileges`] (or [`bind_unix_socket_unlistening`] followed by
/// [`super::drop_privileges_permanently`] and [`PreboundUnixSocket::listen`]).
pub fn bind_unix_socket(
    path: &Path,
    mode: u32,
    owner: Option<&TargetUser>,
    create_parent_mode: Option<u32>,
) -> Result<BoundUnixSocket, IpcError> {
    let prebound = bind_unix_socket_unlistening(path, mode, owner, create_parent_mode)?;
    if let Some(t) = owner
        && current_euid() == 0
    {
        with_effective_target_creds(t, || prebound.start_listening(128))?;
        prebound.into_bound_after_listen()
    } else {
        prebound.listen(128)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rebind_after_drop_succeeds_while_a_copy_of_the_lock_fd_is_open() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("svc.sock");
        let bound = bind_unix_socket(&sock, 0o600, None, None).unwrap();
        // A child forked by another thread holds such a copy until it execs.
        let copy = bound.cleanup._lock.try_clone().unwrap();
        drop(bound);
        assert!(!sock.exists());
        drop(bind_unix_socket(&sock, 0o600, None, None).unwrap());
        drop(copy);
    }
}
