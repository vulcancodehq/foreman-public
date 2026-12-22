//! Descriptor-pinned trusted configuration file loading and shared path/identifier helpers.
//!
//! Trusted reads pin the parent with [`open_trusted_dir_chain`] or `open_user_config_dir`.
//! They open the file with `O_NOFOLLOW` and `O_NONBLOCK` and validate the opened descriptor.
//! On macOS, user config callers supply `/private` paths for `/etc`, `/tmp`, and `/var`.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, renameat};
use nix::sys::stat::{Mode, SFlag, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::error::IpcError;
use crate::peer::current_euid;
use crate::privilege::{
    ConfigDirAccess, ConfinedDirChain, open_trusted_dir_chain, open_trusted_dir_chain_confined,
    open_user_config_dir,
};

const READ_FLAGS: OFlag = OFlag::O_NONBLOCK.union(OFlag::O_CLOEXEC);
const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY.union(OFlag::O_CLOEXEC);

/// Default maximum config file size (256 KiB).
pub const DEFAULT_MAX_CONFIG_BYTES: usize = 256 * 1024;

/// Ownership and permission rules enforced on a descriptor-pinned file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedFileMode {
    /// System/shared config: non-group/world-writable (`(mode & 0o022) == 0`).
    /// When `require_parent_owner` is true, the pinned parent dir must also be owned by
    /// `expected_uid` (or root if `allow_root_owner`).
    System { require_parent_owner: bool },
    /// Private user file: owner-only permissions (no group/other/special bits; `0600`/`0400`,
    /// or strictly `0600` when `exact_0600` is true).
    PrivateUser { exact_0600: bool },
}

/// Complete policy governing [`read_trusted_bytes`] and [`read_trusted_json`].
#[derive(Debug, Clone)]
pub struct TrustedFilePolicy<'a> {
    pub expected_uid: u32,
    pub allow_root_owner: bool,
    pub mode: TrustedFileMode,
    pub optional: bool,
    pub max_bytes: usize,
    pub reject_empty: bool,
    pub confine_dir: Option<&'a Path>,
}

impl<'a> TrustedFilePolicy<'a> {
    pub const fn system(expected_uid: u32) -> Self {
        Self {
            expected_uid,
            allow_root_owner: false,
            mode: TrustedFileMode::System {
                require_parent_owner: true,
            },
            optional: false,
            max_bytes: DEFAULT_MAX_CONFIG_BYTES,
            reject_empty: false,
            confine_dir: None,
        }
    }

    /// Owner-only private user config (`0600`/`0400`, no group/other/special bits, 256 KiB cap).
    pub const fn private_user(expected_uid: u32) -> Self {
        Self {
            expected_uid,
            allow_root_owner: false,
            mode: TrustedFileMode::PrivateUser { exact_0600: false },
            optional: false,
            max_bytes: DEFAULT_MAX_CONFIG_BYTES,
            reject_empty: false,
            confine_dir: None,
        }
    }

    /// Strict mode-`0600` non-empty secret file (1 MiB cap, optional confine directory).
    pub const fn private_secret(expected_uid: u32) -> Self {
        Self {
            expected_uid,
            allow_root_owner: false,
            mode: TrustedFileMode::PrivateUser { exact_0600: true },
            optional: false,
            max_bytes: 1024 * 1024,
            reject_empty: true,
            confine_dir: None,
        }
    }

    pub const fn optional(mut self, optional: bool) -> Self {
        self.optional = optional;
        self
    }

    pub const fn allow_root_owner(mut self, allow: bool) -> Self {
        self.allow_root_owner = allow;
        self
    }

    pub const fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub const fn require_parent_owner(mut self, require: bool) -> Self {
        if let TrustedFileMode::System {
            ref mut require_parent_owner,
        } = self.mode
        {
            *require_parent_owner = require;
        }
        self
    }

    pub const fn confine_dir(mut self, dir: Option<&'a Path>) -> Self {
        self.confine_dir = dir;
        self
    }
}

/// Errors produced by [`read_trusted_bytes`] and [`read_trusted_json`].
#[derive(Debug, Error)]
pub enum TrustedFileError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("unsafe path {path}: {reason}")]
    UnsafePath { path: PathBuf, reason: &'static str },
    #[error("file {path} is not a regular file")]
    NotRegularFile { path: PathBuf },
    #[error("file {path} is owned by uid {actual_uid}, expected uid {expected_uid}")]
    WrongOwner {
        path: PathBuf,
        expected_uid: u32,
        actual_uid: u32,
    },
    #[error("file {path} has unsafe mode {actual_mode:04o}: {reason}")]
    UnsafeMode {
        path: PathBuf,
        actual_mode: u32,
        reason: &'static str,
    },
    #[error("file {path} resolves outside trusted directory")]
    OutsideConfineDir { path: PathBuf },
    #[error("file {path} is empty or exceeds maximum size ({max_bytes} bytes)")]
    InvalidSize { path: PathBuf, max_bytes: usize },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

impl TrustedFileError {
    /// Reports `ELOOP` from an encountered symlink or a symlink loop.
    pub fn is_symlink_loop(&self) -> bool {
        matches!(self, Self::Io { source, .. } if source.raw_os_error() == Some(Errno::ELOOP as i32))
    }
}

/// Maps I/O and JSON errors with their sources and file-policy failures with their path and reason.
pub fn map_trusted_file_error<E>(
    error: TrustedFileError,
    io: impl FnOnce(PathBuf, io::Error) -> E,
    json: impl FnOnce(PathBuf, serde_json::Error) -> E,
    invalid: impl FnOnce(PathBuf, &'static str) -> E,
) -> E {
    use TrustedFileError::*;
    match error {
        Io { path, source } => io(path, source),
        Json { path, source } => json(path, source),
        UnsafePath { path, reason } | UnsafeMode { path, reason, .. } => invalid(path, reason),
        NotRegularFile { path } => invalid(path, "config path must be a regular file"),
        WrongOwner { path, .. } => invalid(path, "config file has unexpected owner"),
        OutsideConfineDir { path } => {
            invalid(path, "config path resolves outside trusted directory")
        }
        InvalidSize { path, .. } => invalid(path, "config file is empty or exceeds maximum size"),
    }
}

fn file_io(path: &Path) -> impl Fn(Errno) -> TrustedFileError {
    move |source| TrustedFileError::Io {
        path: path.to_path_buf(),
        source: source.into(),
    }
}

/// Reads a trusted regular file into caller-provided `out` (supporting `Zeroizing<Vec<u8>>`).
///
/// Returns `Ok(false)` when `policy.optional` is `true` and the file or its parent directory
/// does not exist (`ENOENT`); returns `Ok(true)` once bytes have been read into `out`.
pub fn read_trusted_bytes_into(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
    out: &mut Vec<u8>,
) -> Result<bool, TrustedFileError> {
    read_config_bytes_into(path, policy, out, |parent| {
        open_trusted_parent(path, parent, policy)
    })
}

fn read_config_bytes_into(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
    out: &mut Vec<u8>,
    open_parent: impl FnOnce(&Path) -> Result<Option<OwnedFd>, TrustedFileError>,
) -> Result<bool, TrustedFileError> {
    out.clear();
    let Some(mut file) = open_config_file(path, policy.optional, open_parent)? else {
        return Ok(false);
    };
    let meta_len = validate_file_metadata(&file, path, policy)?;
    read_bounded_file(&mut file, path, policy, meta_len, out)?;
    Ok(true)
}

fn open_config_file(
    path: &Path,
    optional: bool,
    open_parent: impl FnOnce(&Path) -> Result<Option<OwnedFd>, TrustedFileError>,
) -> Result<Option<File>, TrustedFileError> {
    if path.as_os_str().as_bytes().ends_with(b"/")
        || !matches!(path.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(TrustedFileError::UnsafePath {
            path: path.to_path_buf(),
            reason: "config path must end with a normal filename",
        });
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = path
        .file_name()
        .ok_or_else(|| TrustedFileError::UnsafePath {
            path: path.to_path_buf(),
            reason: "config path missing filename",
        })?;
    if leaf.as_bytes().contains(&0) {
        return Err(TrustedFileError::UnsafePath {
            path: path.to_path_buf(),
            reason: "config filename contains NUL",
        });
    }

    let Some(dir_fd) = open_parent(parent)? else {
        return Ok(None);
    };
    match openat(&dir_fd, leaf, READ_FLAGS | OFlag::O_NOFOLLOW, Mode::empty()) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(Errno::ENOENT) if optional => Ok(None),
        Err(Errno::ELOOP) => Err(TrustedFileError::UnsafePath {
            path: path.to_path_buf(),
            reason: "config path must not be a symlink",
        }),
        Err(err) => Err(file_io(path)(err)),
    }
}

fn open_trusted_parent(
    path: &Path,
    parent: &Path,
    policy: &TrustedFilePolicy<'_>,
) -> Result<Option<OwnedFd>, TrustedFileError> {
    let outside = || TrustedFileError::OutsideConfineDir {
        path: path.to_path_buf(),
    };
    let confined_dir = policy
        .confine_dir
        .map(|dir| open_trusted_dir_chain(dir, Some(policy.expected_uid)).map_err(|_| outside()))
        .transpose()?;
    let confined_to = confined_dir
        .as_ref()
        .map(|fd| {
            fstat(fd)
                .map(|st| (st.st_dev, st.st_ino))
                .map_err(|_| outside())
        })
        .transpose()?;

    let dir_fd =
        match open_trusted_dir_chain_confined(parent, Some(policy.expected_uid), confined_to) {
            Ok(ConfinedDirChain::Opened(fd, _)) => fd,
            Ok(ConfinedDirChain::OutsideConfine) => return Err(outside()),
            Err(IpcError::IoPath { source, .. })
                if policy.optional && source.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(IpcError::IoPath { path, source }) => {
                return Err(TrustedFileError::Io { path, source });
            }
            Err(IpcError::UnsafePath { path, reason }) => {
                return Err(TrustedFileError::UnsafePath { path, reason });
            }
            Err(_) => {
                return Err(TrustedFileError::UnsafePath {
                    path: parent.to_path_buf(),
                    reason: "untrusted config directory ownership or permissions",
                });
            }
        };

    if let TrustedFileMode::System {
        require_parent_owner: true,
    } = policy.mode
    {
        let dir_st = fstat(&dir_fd).map_err(file_io(parent))?;
        let parent_owner_ok =
            dir_st.st_uid == policy.expected_uid || (policy.allow_root_owner && dir_st.st_uid == 0);
        if !parent_owner_ok {
            return Err(TrustedFileError::UnsafePath {
                path: parent.to_path_buf(),
                reason: "untrusted config parent owner",
            });
        }
    }

    Ok(Some(dir_fd))
}

fn validate_file_metadata(
    file: &File,
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
) -> Result<u64, TrustedFileError> {
    let meta = file.metadata().map_err(|source| TrustedFileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(TrustedFileError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let owner_ok =
        meta.uid() == policy.expected_uid || (policy.allow_root_owner && meta.uid() == 0);
    if !owner_ok {
        return Err(TrustedFileError::WrongOwner {
            path: path.to_path_buf(),
            expected_uid: policy.expected_uid,
            actual_uid: meta.uid(),
        });
    }

    let mode = meta.mode() & 0o7777;
    match policy.mode {
        TrustedFileMode::System { .. } => {
            if (mode & 0o022) != 0 {
                return Err(TrustedFileError::UnsafeMode {
                    path: path.to_path_buf(),
                    actual_mode: mode,
                    reason: "system config must not be group- or world-writable",
                });
            }
        }
        TrustedFileMode::PrivateUser { exact_0600 } => {
            let ok = if exact_0600 {
                mode == 0o600
            } else {
                (mode & 0o7077) == 0 && matches!(mode & 0o0700, 0o400 | 0o600)
            };
            if !ok {
                return Err(TrustedFileError::UnsafeMode {
                    path: path.to_path_buf(),
                    actual_mode: mode,
                    reason: if exact_0600 {
                        "private secret mode must be 0600"
                    } else {
                        "private user file mode must be 0600 or 0400"
                    },
                });
            }
        }
    }

    let meta_len = meta.len();
    if meta_len > policy.max_bytes as u64 || (policy.reject_empty && meta_len == 0) {
        return Err(TrustedFileError::InvalidSize {
            path: path.to_path_buf(),
            max_bytes: policy.max_bytes,
        });
    }

    Ok(meta_len)
}

fn read_bounded_file(
    file: &mut File,
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
    meta_len: u64,
    out: &mut Vec<u8>,
) -> Result<(), TrustedFileError> {
    let max_cap = policy.max_bytes.saturating_add(1);
    let initial_alloc = (meta_len as usize).saturating_add(1).min(max_cap);
    out.resize(initial_alloc, 0);

    let mut pos = 0usize;
    loop {
        if pos == out.len() {
            if pos > policy.max_bytes {
                return Err(TrustedFileError::InvalidSize {
                    path: path.to_path_buf(),
                    max_bytes: policy.max_bytes,
                });
            }
            out.resize(max_cap, 0);
        }
        match file.read(&mut out[pos..]) {
            Ok(0) => break,
            Ok(n) => {
                pos += n;
                if pos > policy.max_bytes {
                    return Err(TrustedFileError::InvalidSize {
                        path: path.to_path_buf(),
                        max_bytes: policy.max_bytes,
                    });
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(TrustedFileError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    if pos > policy.max_bytes || (policy.reject_empty && pos == 0) {
        return Err(TrustedFileError::InvalidSize {
            path: path.to_path_buf(),
            max_bytes: policy.max_bytes,
        });
    }
    out.truncate(pos);
    Ok(())
}

/// Reads a trusted regular file into a freshly allocated `Vec<u8>`.
pub fn read_trusted_bytes(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
) -> Result<Option<Vec<u8>>, TrustedFileError> {
    let mut buf = Vec::new();
    if read_trusted_bytes_into(path, policy, &mut buf)? {
        Ok(Some(buf))
    } else {
        Ok(None)
    }
}

fn pinned_user_config_dir(path: &Path, access: ConfigDirAccess) -> io::Result<OwnedFd> {
    open_user_config_dir(path, access).map_err(|error| match error {
        IpcError::IoPath { source, .. } => source,
        error => io::Error::other(error),
    })
}

/// Reads a bounded user-owned config with no group or world write access. Parent modes
/// are unrestricted and all path components must be real directories up to the regular file.
pub fn read_user_config_bytes(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, TrustedFileError> {
    let policy = TrustedFilePolicy::system(current_euid())
        .require_parent_owner(false)
        .optional(true)
        .max_bytes(max_bytes);
    let mut bytes = Vec::new();
    let present =
        read_config_bytes_into(
            path,
            &policy,
            &mut bytes,
            |parent| match pinned_user_config_dir(parent, ConfigDirAccess::Read) {
                Ok(dir) => Ok(Some(dir)),
                Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(TrustedFileError::Io {
                    path: path.to_owned(),
                    source,
                }),
            },
        )?;
    Ok(present.then_some(bytes))
}

/// Creates missing directories and replaces a user config with mode `0600` under a
/// parent pinned by `open_user_config_dir`. Existing directories retain their permissions.
/// On macOS, use `/private` paths in place of the system aliases `/etc`, `/tmp`, and `/var`.
pub fn replace_user_config_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if matches!(
        path.as_os_str()
            .as_bytes()
            .rsplit(|&byte| byte == b'/')
            .next(),
        None | Some(b"" | b"." | b"..")
    ) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = pinned_user_config_dir(parent, ConfigDirAccess::Write)?;
    replace_regular_file_at(&dir, leaf, bytes, 0o600)
}

/// Publishes a synced replacement inode in the pinned directory. An existing destination must
/// be a regular file. Mode must be at most `0777` with no group or world write access.
/// Callers that need directory durability must sync the directory.
pub fn replace_regular_file_at(
    dir: &impl AsFd,
    leaf: &OsStr,
    bytes: &[u8],
    mode: u32,
) -> io::Result<()> {
    if matches!(leaf.as_bytes(), b"" | b"." | b"..")
        || leaf.as_bytes().iter().any(|&byte| matches!(byte, b'/' | 0))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if mode & !0o777 != 0 || mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "config mode must be <= 0777 and non-group/world-writable",
        ));
    }
    match fstatat(dir, leaf, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) if stat.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFREG.bits() => {}
        Err(Errno::ENOENT) => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "config must be a regular file",
            ));
        }
        Err(err) => return Err(err.into()),
    }
    let (temp, mut file) = create_replacement_at(dir)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        renameat(dir, temp.as_str(), dir, leaf)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(dir, temp.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    result
}

fn create_replacement_at(dir: &impl AsFd) -> io::Result<(String, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    loop {
        let temp = format!(
            ".foreman-config-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        match openat(dir, temp.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR) {
            Ok(fd) => return Ok((temp, File::from(fd))),
            Err(Errno::EEXIST) => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

fn read_opened_regular_file(
    file: File,
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, TrustedFileError> {
    let meta = file.metadata().map_err(|source| TrustedFileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(TrustedFileError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    if meta.len() > max_bytes as u64 {
        return Err(TrustedFileError::InvalidSize {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| TrustedFileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if buf.len() > max_bytes {
        return Err(TrustedFileError::InvalidSize {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    Ok(buf)
}

fn validate_single_segment(seg: &str, display_path: &Path) -> Result<(), TrustedFileError> {
    let reason = if seg.is_empty() || seg == "." || seg == ".." || seg.contains('/') {
        "segment must be a single normal filename"
    } else if seg.as_bytes().contains(&0) {
        "segment contains interior NUL byte"
    } else {
        return Ok(());
    };
    Err(TrustedFileError::UnsafePath {
        path: display_path.to_path_buf(),
        reason,
    })
}

fn open_file_path(
    path: &Path,
    flags: OFlag,
    nul_reason: &'static str,
) -> Result<OwnedFd, TrustedFileError> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(TrustedFileError::UnsafePath {
            path: path.to_path_buf(),
            reason: nul_reason,
        });
    }
    open(path, flags, Mode::empty()).map_err(file_io(path))
}

/// Opens a regular file and reads at most `max_bytes`. Rejects FIFOs without blocking.
pub fn read_regular_file_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, TrustedFileError> {
    let fd = open_file_path(path, READ_FLAGS, "path contains interior NUL byte")?;
    read_opened_regular_file(File::from(fd), path, max_bytes)
}

/// As with [`read_regular_file_bounded`], but also rejects a final symlink.
pub fn read_regular_file_bounded_nofollow(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, TrustedFileError> {
    let fd = open_file_path(
        path,
        READ_FLAGS | OFlag::O_NOFOLLOW,
        "path contains interior NUL byte",
    )?;
    read_opened_regular_file(File::from(fd), path, max_bytes)
}

/// Opens `base` and resolves normal directory names beneath it without following symlinks.
pub fn open_subdir_nofollow(base: &Path, rel_dirs: &[&str]) -> Result<OwnedFd, TrustedFileError> {
    let mut fd = open_file_path(base, DIR_FLAGS, "base path contains interior NUL byte")?;
    let mut path = base.to_path_buf();
    for &seg in rel_dirs {
        path.push(seg);
        validate_single_segment(seg, &path)?;
        fd = openat(&fd, seg, DIR_FLAGS | OFlag::O_NOFOLLOW, Mode::empty())
            .map_err(file_io(&path))?;
    }
    Ok(fd)
}

/// Reads at most `max_bytes` from a regular file named `leaf` in the pinned directory.
/// Rejects symlinks and FIFOs.
pub fn read_regular_file_at_nofollow(
    dir_fd: &OwnedFd,
    leaf: &str,
    display_path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, TrustedFileError> {
    validate_single_segment(leaf, display_path)?;
    let fd = openat(dir_fd, leaf, READ_FLAGS | OFlag::O_NOFOLLOW, Mode::empty())
        .map_err(file_io(display_path))?;
    read_opened_regular_file(File::from(fd), display_path, max_bytes)
}

/// Lists sorted UTF-8 entry names (excluding `.` and `..`) through a pinned directory.
pub fn read_dir_names_at(
    dir_fd: &OwnedFd,
    display_path: &Path,
) -> Result<Vec<String>, TrustedFileError> {
    let map_err = file_io(display_path);
    let dir = Dir::openat(dir_fd, ".", DIR_FLAGS, Mode::empty()).map_err(&map_err)?;
    let mut names = Vec::new();
    for entry in dir {
        let entry = entry.map_err(&map_err)?;
        if let Ok(name) = entry.file_name().to_str()
            && !matches!(name, "." | "..")
        {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// Reads and deserializes a trusted JSON file according to `policy`.
pub fn read_trusted_json<T: DeserializeOwned>(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
) -> Result<Option<T>, TrustedFileError> {
    let Some(buf) = read_trusted_bytes(path, policy)? else {
        return Ok(None);
    };
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|source| TrustedFileError::Json {
            path: path.to_path_buf(),
            source,
        })
}

/// Reads and deserializes a trusted JSON file into a `Zeroizing<Vec<u8>>` buffer so raw secret
/// bytes are scrubbed on drop (including when JSON parsing fails).
#[cfg(feature = "async-server")]
pub fn read_trusted_json_zeroized<T: DeserializeOwned>(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
) -> Result<Option<T>, TrustedFileError> {
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    if !read_trusted_bytes_into(path, policy, &mut buf)? {
        return Ok(None);
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|source| TrustedFileError::Json {
            path: path.to_path_buf(),
            source,
        })
}

/// Validates a model identifier passed to external CLIs (non-empty, not flag-like, `<= 128`
/// bytes, restricted to `[A-Za-z0-9-_.:/]`).
pub fn validate_model_id(raw: &str) -> Result<&str, &'static str> {
    let m = raw.trim();
    let ok = !m.is_empty()
        && !m.starts_with('-')
        && m.len() <= 128
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'));
    ok.then_some(m)
        .ok_or("model must be a safe non-flag identifier")
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalizes a socket path by rejecting empty paths and `..` components, canonicalizing its
/// parent directory when it exists, and falling back to lexical normalization otherwise.
pub fn normalize_socket_path(path: &Path) -> Result<PathBuf, IpcError> {
    if path.as_os_str().is_empty() {
        return Err(IpcError::UnsafePath {
            path: path.to_path_buf(),
            reason: "socket path must not be empty",
        });
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(IpcError::UnsafePath {
            path: path.to_path_buf(),
            reason: "socket path must not contain `..`",
        });
    }
    let file_name = path.file_name().ok_or_else(|| IpcError::UnsafePath {
        path: path.to_path_buf(),
        reason: "socket path missing filename",
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let norm_parent = match std::fs::canonicalize(parent) {
        Ok(canon) => canon,
        Err(_) => {
            let abs = if parent.is_absolute() {
                parent.to_path_buf()
            } else {
                std::env::current_dir()
                    .map_err(|source| IpcError::IoPath {
                        path: parent.to_path_buf(),
                        source,
                    })?
                    .join(parent)
            };
            normalize_lexical(&abs)
        }
    };
    Ok(norm_parent.join(file_name))
}

/// Trims UTF-8 path values and returns `None` if empty or whitespace-only.
pub fn non_empty_os_path(raw: Option<&OsStr>) -> Option<PathBuf> {
    let val = raw?;
    if val.is_empty() {
        return None;
    }
    if let Some(s) = val.to_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    }
    Some(PathBuf::from(val))
}

/// Returns a non-empty absolute directory path from an environment variable value.
pub fn non_empty_abs_dir(raw: Option<&OsStr>) -> Option<PathBuf> {
    non_empty_os_path(raw).filter(|p| p.is_absolute())
}

/// Resolves the Foreman state directory from `XDG_STATE_HOME` / `HOME`, returning `None` if
/// neither is set to an absolute path.
pub fn resolve_foreman_state_dir_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = non_empty_abs_dir(xdg_state_home) {
        return Some(xdg.join("foreman"));
    }
    if let Some(home_dir) = non_empty_abs_dir(home) {
        return Some(home_dir.join(".local/state/foreman"));
    }
    None
}

/// Resolves the default Foreman state directory from `XDG_STATE_HOME` / `HOME`, falling back to
/// `.local/state/foreman`.
pub fn default_foreman_state_dir_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    resolve_foreman_state_dir_from(xdg_state_home, home)
        .unwrap_or_else(|| PathBuf::from(".local/state/foreman"))
}

/// Resolves the default Foreman state directory from process environment variables.
pub fn default_foreman_state_dir() -> PathBuf {
    default_foreman_state_dir_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

#[cfg(feature = "async-server")]
#[derive(Debug, Error)]
pub enum HttpUrlError {
    #[error("invalid URL {url:?}: {source}")]
    Parse {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("unsupported URL scheme or missing host for {url:?}")]
    Unsupported { url: String },
}

/// Parses an HTTP(S) (and optionally `file://`) URL.
#[cfg(feature = "async-server")]
pub fn parse_http_url(
    raw: &str,
    allow_file: bool,
    require_host: bool,
) -> Result<url::Url, HttpUrlError> {
    let url = url::Url::parse(raw).map_err(|source| HttpUrlError::Parse {
        url: raw.to_owned(),
        source,
    })?;
    let scheme_ok =
        matches!(url.scheme(), "https" | "http") || (allow_file && url.scheme() == "file");
    let host_ok = !require_host || url.host_str().is_some();
    if !scheme_ok || !host_ok {
        return Err(HttpUrlError::Unsupported {
            url: raw.to_owned(),
        });
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[cfg(target_os = "macos")]
    use std::process::Command;

    use nix::unistd::mkfifo;
    use tempfile::TempDir;

    use super::*;
    use crate::peer::current_euid;

    fn write_with_mode(path: &Path, data: &[u8], mode: u32) {
        fs::write(path, data).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn atomic_replacement_refuses_unsafe_modes_without_touching_the_file() {
        let tmp = TempDir::new().unwrap();
        let directory = File::open(tmp.path()).unwrap();
        let leaf = OsStr::new("config.json");
        let path = tmp.path().join(leaf);
        write_with_mode(&path, b"current", 0o600);

        for mode in [0o777, 0o4755] {
            let error = replace_regular_file_at(&directory, leaf, b"replacement", mode)
                .expect_err("unsafe replacement mode");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "mode {mode:o}");
            assert_eq!(fs::read(&path).unwrap(), b"current");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o600
            );
        }
    }

    #[test]
    fn read_trusted_bytes_enforces_file_type_modes_sizes_confinement_and_buffer_clearing() {
        let tmp = TempDir::new().unwrap();
        let uid = current_euid();

        let missing = tmp.path().join("missing.json");
        let mut buf = vec![0xAA; 16];
        let opt_res = read_trusted_bytes_into(
            &missing,
            &TrustedFilePolicy::private_user(uid).optional(true),
            &mut buf,
        )
        .unwrap();
        assert!(!opt_res);
        assert!(buf.is_empty());
        assert!(matches!(
            read_trusted_bytes(&missing, &TrustedFilePolicy::private_user(uid)),
            Err(TrustedFileError::Io { .. })
        ));

        let real = tmp.path().join("real.json");
        write_with_mode(&real, br#"{"ok":true}"#, 0o600);
        let link = tmp.path().join("link.json");
        symlink(&real, &link).unwrap();
        let dangling = tmp.path().join("dangling.json");
        symlink(tmp.path().join("nonexistent.json"), &dangling).unwrap();
        for p in [&link, &dangling] {
            assert!(matches!(
                read_trusted_bytes(p, &TrustedFilePolicy::private_user(uid).optional(true)),
                Err(TrustedFileError::UnsafePath { .. })
            ));
        }

        let sub_dir = tmp.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        assert!(matches!(
            read_trusted_bytes(&sub_dir, &TrustedFilePolicy::system(uid)),
            Err(TrustedFileError::NotRegularFile { .. })
        ));

        let fifo = tmp.path().join("config.fifo");
        mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        assert!(matches!(
            read_trusted_bytes(&fifo, &TrustedFilePolicy::private_user(uid)),
            Err(TrustedFileError::NotRegularFile { .. })
        ));

        let mode_file = tmp.path().join("modes.dat");
        write_with_mode(&mode_file, b"payload", 0o600);
        for (mode, policy, expect_ok) in [
            (0o600, TrustedFilePolicy::private_user(uid), true),
            (0o400, TrustedFilePolicy::private_user(uid), true),
            (0o700, TrustedFilePolicy::private_user(uid), false),
            (0o640, TrustedFilePolicy::private_user(uid), false),
            (0o604, TrustedFilePolicy::private_user(uid), false),
            (0o4600, TrustedFilePolicy::private_user(uid), false),
            (0o2600, TrustedFilePolicy::private_user(uid), false),
            (0o1600, TrustedFilePolicy::private_user(uid), false),
            (0o600, TrustedFilePolicy::private_secret(uid), true),
            (0o400, TrustedFilePolicy::private_secret(uid), false),
            (0o644, TrustedFilePolicy::system(uid), true),
            (0o664, TrustedFilePolicy::system(uid), false),
            (0o646, TrustedFilePolicy::system(uid), false),
        ] {
            fs::set_permissions(&mode_file, fs::Permissions::from_mode(mode)).unwrap();
            let actual = fs::metadata(&mode_file).unwrap().mode() & 0o7777;
            #[cfg(target_os = "macos")]
            if (mode & 0o6000) != 0 && actual == (mode & !0o6000) {
                let probe = Command::new("/usr/bin/sandbox-exec")
                    .env_clear()
                    .args([
                        "-p",
                        "(version 1)(allow default)(deny file-write* (literal \"/\"))",
                        "/usr/bin/true",
                    ])
                    .output()
                    .unwrap();
                if !probe.status.success()
                    && probe.stderr == b"sandbox-exec: sandbox_apply: Operation not permitted\n"
                {
                    continue;
                }
            }
            assert_eq!(actual, mode, "mode {mode:04o}");
            let res = read_trusted_bytes(&mode_file, &policy);
            if expect_ok {
                assert_eq!(
                    res.unwrap().as_deref(),
                    Some(b"payload".as_slice()),
                    "mode {mode:04o}"
                );
            } else {
                assert!(
                    matches!(res, Err(TrustedFileError::UnsafeMode { .. })),
                    "expected UnsafeMode for mode {mode:04o}, got {res:?}"
                );
            }
        }
        fs::set_permissions(&mode_file, fs::Permissions::from_mode(0o600)).unwrap();

        let exact = tmp.path().join("exact.dat");
        write_with_mode(&exact, b"12345678", 0o600);
        assert_eq!(
            read_trusted_bytes(&exact, &TrustedFilePolicy::private_user(uid).max_bytes(8))
                .unwrap()
                .as_deref(),
            Some(b"12345678".as_slice())
        );
        assert!(matches!(
            read_trusted_bytes(&exact, &TrustedFilePolicy::private_user(uid).max_bytes(7)),
            Err(TrustedFileError::InvalidSize { .. })
        ));
        let empty = tmp.path().join("empty.dat");
        write_with_mode(&empty, b"", 0o600);
        assert_eq!(
            read_trusted_bytes(&empty, &TrustedFilePolicy::private_user(uid))
                .unwrap()
                .as_deref(),
            Some(b"".as_slice())
        );
        assert!(matches!(
            read_trusted_bytes(&empty, &TrustedFilePolicy::private_secret(uid)),
            Err(TrustedFileError::InvalidSize { .. })
        ));

        let mut prefilled = vec![0xFF; 32];
        assert!(
            read_trusted_bytes_into(
                &exact,
                &TrustedFilePolicy::private_user(uid),
                &mut prefilled
            )
            .unwrap()
        );
        assert_eq!(prefilled, b"12345678");

        let parsed: serde_json::Value =
            read_trusted_json(&real, &TrustedFilePolicy::private_user(uid))
                .unwrap()
                .unwrap();
        assert_eq!(parsed["ok"], true);
        #[cfg(feature = "async-server")]
        {
            let z: serde_json::Value =
                read_trusted_json_zeroized(&real, &TrustedFilePolicy::private_user(uid))
                    .unwrap()
                    .unwrap();
            assert_eq!(z["ok"], true);
        }

        let jail = tmp.path().join("jail");
        let nested = jail.join("nested");
        let outside = tmp.path().join("jail-outside");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let in_direct = jail.join("a.key");
        let in_nested = nested.join("b.key");
        let out_file = outside.join("c.key");
        write_with_mode(&in_direct, b"a", 0o600);
        write_with_mode(&in_nested, b"b", 0o600);
        write_with_mode(&out_file, b"c", 0o600);
        let jail_policy = TrustedFilePolicy::private_secret(uid).confine_dir(Some(&jail));
        assert_eq!(
            read_trusted_bytes(&in_direct, &jail_policy)
                .unwrap()
                .as_deref(),
            Some(b"a".as_slice())
        );
        assert_eq!(
            read_trusted_bytes(&in_nested, &jail_policy)
                .unwrap()
                .as_deref(),
            Some(b"b".as_slice())
        );
        assert!(matches!(
            read_trusted_bytes(&out_file, &jail_policy),
            Err(TrustedFileError::OutsideConfineDir { .. })
        ));
        let non_dir_policy = TrustedFilePolicy::private_secret(uid).confine_dir(Some(&real));
        assert!(matches!(
            read_trusted_bytes(&in_direct, &non_dir_policy),
            Err(TrustedFileError::OutsideConfineDir { .. })
        ));
        let jail_link = tmp.path().join("jail-link");
        symlink(&jail, &jail_link).unwrap();
        let sym_jail_policy = TrustedFilePolicy::private_secret(uid).confine_dir(Some(&jail_link));
        assert!(matches!(
            read_trusted_bytes(&in_direct, &sym_jail_policy),
            Err(TrustedFileError::OutsideConfineDir { .. })
        ));

        let opt_jail_policy = jail_policy.optional(true);
        assert_eq!(
            read_trusted_bytes(&jail.join("absent.key"), &opt_jail_policy).unwrap(),
            None
        );
        assert_eq!(
            read_trusted_bytes(&jail.join("missing-sub/absent.key"), &opt_jail_policy).unwrap(),
            None
        );
        assert!(matches!(
            read_trusted_bytes(&outside.join("absent.key"), &opt_jail_policy),
            Err(TrustedFileError::OutsideConfineDir { .. })
        ));
        assert!(matches!(
            read_trusted_bytes(
                &tmp.path().join("missing-outside/absent.key"),
                &opt_jail_policy
            ),
            Err(TrustedFileError::OutsideConfineDir { .. })
        ));
    }

    #[test]
    fn normalize_socket_path_rejects_traversal_and_empty_paths() {
        for bad in ["", "/", "/var/run/../foreman.sock", "a/../b.sock"] {
            assert!(
                matches!(
                    normalize_socket_path(Path::new(bad)),
                    Err(IpcError::UnsafePath { .. })
                ),
                "expected UnsafePath for {bad:?}"
            );
        }
        let tmp = TempDir::new().unwrap();
        let a = normalize_socket_path(&tmp.path().join("./x.sock")).unwrap();
        let b = normalize_socket_path(&tmp.path().join("x.sock")).unwrap();
        assert_eq!(a, b);
        assert!(a.ends_with("x.sock"));
    }

    #[test]
    fn read_regular_file_bounded_rejects_fifo_dir_and_oversize() {
        let tmp = TempDir::new().unwrap();
        let ok = tmp.path().join("ok.txt");
        fs::write(&ok, b"hello").unwrap();
        assert_eq!(read_regular_file_bounded(&ok, 16).unwrap(), b"hello");

        let big = tmp.path().join("big.txt");
        fs::write(&big, vec![b'a'; 32]).unwrap();
        assert!(matches!(
            read_regular_file_bounded(&big, 16),
            Err(TrustedFileError::InvalidSize { .. })
        ));
        assert!(matches!(
            read_regular_file_bounded(tmp.path(), 16),
            Err(TrustedFileError::NotRegularFile { .. })
        ));

        let fifo = tmp.path().join("pipe.fifo");
        mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        assert!(matches!(
            read_regular_file_bounded(&fifo, 16),
            Err(TrustedFileError::NotRegularFile { .. })
        ));
    }
}
