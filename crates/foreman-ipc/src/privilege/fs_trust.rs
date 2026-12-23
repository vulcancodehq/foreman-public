use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use foreman_protocol::fs::is_trusted_test_dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, readlinkat};
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, fchown};

use super::acl::grants_write;
use super::dir_tree::traversable_mode;
use super::{TargetUser, io_path, syscall, unsafe_path};
use crate::error::IpcError;
use crate::peer::{current_egid, current_euid};

pub(super) const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
#[cfg(target_os = "linux")]
const SEARCH_DIR_FLAGS: OFlag = DIR_FLAGS.union(OFlag::O_PATH);
#[cfg(target_os = "macos")]
const SEARCH_DIR_FLAGS: OFlag = DIR_FLAGS.union(OFlag::O_SEARCH);
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const SEARCH_DIR_FLAGS: OFlag = DIR_FLAGS;

type DirIdentity = (libc::dev_t, libc::ino_t);

pub use foreman_protocol::fs::{is_trusted_ancestor_meta, is_trusted_macos_system_group_dir};

/// Opens a directory without following a symlink at the final component.
pub fn open_dir_nofollow(dir: &Path) -> Result<OwnedFd, IpcError> {
    if dir.as_os_str().as_bytes().contains(&0) {
        return Err(unsafe_path(dir, "NUL in path"));
    }
    open(dir, DIR_FLAGS, Mode::empty()).map_err(|err| match err {
        Errno::ELOOP => unsafe_path(dir, "directory must not be a symlink"),
        other => io_path(dir, other),
    })
}

pub(super) fn permissions(mode: u32) -> Mode {
    Mode::from_bits_truncate(mode as _)
}

fn dir_identity(st: &FileStat) -> DirIdentity {
    (st.st_dev, st.st_ino)
}

pub(super) fn st_mode(st: &FileStat) -> u32 {
    st.st_mode as _
}

pub(super) fn refuse_write_acl(
    path: &Path,
    dir: &OwnedFd,
    uid: Option<u32>,
) -> Result<(), IpcError> {
    if grants_write(dir, &[0, uid.unwrap_or(0)]).map_err(|err| io_path(path, err))? {
        return Err(unsafe_path(path, "extended ACL grants write access"));
    }
    Ok(())
}

fn validate_ancestor(
    path: &Path,
    dir: &OwnedFd,
    st: &FileStat,
    uid: Option<u32>,
) -> Result<(), IpcError> {
    if is_trusted_test_dir(st.st_dev as _, st.st_ino as _) {
        return Ok(());
    }
    refuse_write_acl(path, dir, uid)?;
    if !is_trusted_ancestor_meta(st.st_uid, st.st_gid, st_mode(st), uid) {
        return Err(unsafe_path(
            path,
            "untrusted ancestor ownership or permissions",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum ConfigDirAccess {
    Read,
    Write,
}

#[derive(Clone, Copy)]
pub(super) enum LeafPolicy<'a> {
    Read(Option<u32>),
    Ancestor(Option<u32>),
    UserConfig(ConfigDirAccess),
    Runtime {
        mode: u32,
        owner: Option<&'a TargetUser>,
    },
    Private,
    PrivateTree,
    PrivateLeaf,
    Traversable,
}

impl LeafPolicy<'_> {
    fn shared_tree(self) -> bool {
        matches!(self, Self::PrivateLeaf | Self::Traversable)
    }

    fn allows_root(self) -> bool {
        matches!(
            self,
            Self::Read(_)
                | Self::Ancestor(_)
                | Self::UserConfig(_)
                | Self::PrivateTree
                | Self::Traversable
        )
    }

    fn existing_flags(self, is_leaf: bool) -> OFlag {
        if !is_leaf && (self.shared_tree() || matches!(self, Self::PrivateTree)) {
            SEARCH_DIR_FLAGS
        } else {
            DIR_FLAGS
        }
    }

    fn new_mode(self, is_leaf: bool) -> Option<u32> {
        match (self, is_leaf) {
            (Self::Read(_) | Self::Ancestor(_) | Self::UserConfig(ConfigDirAccess::Read), _) => {
                None
            }
            (Self::UserConfig(ConfigDirAccess::Write), _) => Some(0o700),
            (Self::PrivateTree, _) | (Self::Private | Self::PrivateLeaf, true) => Some(0o700),
            (Self::Runtime { mode, .. }, true) => Some(mode),
            _ => Some(0o755),
        }
    }

    fn finish(
        self,
        dir: &Path,
        fd: &OwnedFd,
        st: &FileStat,
        created: bool,
    ) -> Result<(), IpcError> {
        let euid = current_euid();
        let actual_mode = st_mode(st) & 0o7777;
        let mode = match self {
            Self::Read(uid) => {
                validate_leaf(dir, fd, st, uid)?;
                None
            }
            Self::Ancestor(uid) => {
                validate_ancestor(dir, fd, st, uid)?;
                None
            }
            Self::UserConfig(access) => {
                validate_config_dir(dir, st, access, true)?;
                None
            }
            Self::Runtime { mode, owner } => {
                let allowed = if euid == 0 {
                    owner.map(|target| target.uid)
                } else {
                    Some(euid)
                };
                validate_leaf(dir, fd, st, allowed)?;
                Some(mode)
            }
            Self::Private | Self::PrivateTree | Self::PrivateLeaf => {
                if st.st_uid != euid {
                    return Err(unsafe_path(
                        dir,
                        "private directory is not owned by current user",
                    ));
                }
                if !matches!(self, Self::PrivateLeaf) && actual_mode & 0o022 != 0 {
                    return Err(unsafe_path(
                        dir,
                        "private directory must not be group- or world-writable",
                    ));
                }
                match self {
                    Self::PrivateLeaf => Some(0o700),
                    _ if created => Some(0o700),
                    Self::Private if actual_mode & 0o077 != 0 => Some(actual_mode & 0o700),
                    _ => None,
                }
            }
            Self::Traversable if created => Some(0o755),
            Self::Traversable => traversable_mode(dir, st, true, false)?,
        };
        if let Some(mode) = mode
            && actual_mode != mode
        {
            fchmod(fd, permissions(mode)).map_err(|e| io_path(dir, e))?;
        }
        if let Self::Runtime {
            owner: Some(target),
            ..
        } = self
            && euid == 0
            && (st.st_uid != target.uid || st.st_gid != target.gid)
        {
            fchown(
                fd,
                Some(Uid::from_raw(target.uid)),
                Some(Gid::from_raw(target.gid)),
            )
            .map_err(syscall("fchown"))?;
        }
        Ok(())
    }
}

fn validate_leaf(
    dir: &Path,
    fd: &OwnedFd,
    st: &FileStat,
    uid: Option<u32>,
) -> Result<(), IpcError> {
    refuse_write_acl(dir, fd, uid)?;
    if (st.st_uid != 0 && uid != Some(st.st_uid)) || st_mode(st) & 0o022 != 0 {
        return Err(unsafe_path(
            dir,
            "untrusted leaf directory ownership or permissions",
        ));
    }
    Ok(())
}

fn validate_config_dir(
    dir: &Path,
    st: &FileStat,
    access: ConfigDirAccess,
    leaf: bool,
) -> Result<(), IpcError> {
    if matches!(access, ConfigDirAccess::Read) {
        return Ok(());
    }
    let mode = st_mode(st);
    let owned_by_user = st.st_uid == current_euid();
    let permitted_write_bits = if !leaf && mode & 0o1000 != 0 {
        0o022
    } else if !leaf && owned_by_user && st.st_gid == current_egid() {
        0o020
    } else {
        0
    };
    if (st.st_uid != 0 && !owned_by_user) || mode & 0o022 & !permitted_write_bits != 0 {
        return Err(io_path(
            dir,
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "untrusted config directory owner or permissions",
            ),
        ));
    }
    Ok(())
}

fn create_dir_at(parent: &OwnedFd, name: &OsStr) -> nix::Result<bool> {
    match mkdirat(parent, name, Mode::S_IRWXU) {
        Ok(()) => Ok(true),
        Err(Errno::EEXIST) => Ok(false),
        Err(other) => Err(other),
    }
}

fn open_system_alias(
    parent: &OwnedFd,
    path: &mut PathBuf,
    name: &OsStr,
    ancestor_uid: Option<u32>,
) -> Result<(OwnedFd, Option<DirIdentity>), IpcError> {
    if cfg!(target_os = "macos") && matches!(path.to_str(), Some("/var" | "/etc" | "/tmp")) {
        let target = readlinkat(parent, name).map_err(|e| io_path(path, e))?;
        let relative = Path::new("private").join(name);
        let absolute = Path::new("/").join(&relative);
        if target != absolute.as_os_str() && target != relative.as_os_str() {
            return Err(unsafe_path(path, "untrusted root symlink target"));
        }
        let private = openat(parent, "private", DIR_FLAGS, Mode::empty())
            .map_err(|e| io_path(Path::new("/private"), e))?;
        let st = fstat(&private).map_err(|e| io_path(Path::new("/private"), e))?;
        validate_ancestor(Path::new("/private"), &private, &st, ancestor_uid)?;
        *path = absolute;
        let fd = openat(&private, name, DIR_FLAGS, Mode::empty()).map_err(|e| io_path(path, e))?;
        return Ok((fd, Some(dir_identity(&st))));
    }
    if cfg!(target_os = "linux") && path == Path::new("/var/run") {
        let target = readlinkat(parent, name).map_err(|e| io_path(path, e))?;
        if target != "/run" && target != "../run" {
            return Err(unsafe_path(path, "untrusted /var/run symlink target"));
        }
        *path = PathBuf::from("/run");
        return Ok((open_dir_nofollow(path)?, None));
    }
    Err(unsafe_path(path, "untrusted symlink in directory chain"))
}

fn logical_components(path: &Path, allow_parents: bool) -> Result<Vec<&OsStr>, IpcError> {
    path.components()
        .filter_map(|component| match component {
            Component::RootDir | Component::CurDir => None,
            Component::Normal(name) => Some(Ok(name)),
            Component::ParentDir if allow_parents => Some(Ok(component.as_os_str())),
            Component::ParentDir | Component::Prefix(_) => {
                Some(Err(unsafe_path(path, "path traversal component forbidden")))
            }
        })
        .collect()
}

struct DirStep<'a> {
    policy: LeafPolicy<'a>,
    is_leaf: bool,
    create_mode: Option<u32>,
}

struct OpenedStep {
    fd: OwnedFd,
    created: bool,
    alias_parent: Option<DirIdentity>,
}

impl OpenedStep {
    fn finish(
        self,
        path: &Path,
        step: &DirStep<'_>,
        ancestor_uid: Option<u32>,
        root_identity: Option<DirIdentity>,
    ) -> Result<(OwnedFd, DirIdentity), IpcError> {
        let st = fstat(&self.fd).map_err(|e| io_path(path, e))?;
        let identity = dir_identity(&st);
        if self.created && st.st_uid != current_euid() {
            return Err(unsafe_path(path, "created directory has unexpected owner"));
        }
        if step.is_leaf {
            if !step.policy.allows_root() && root_identity == Some(identity) {
                return Err(unsafe_path(path, "refusing to modify root directory"));
            }
            step.policy.finish(path, &self.fd, &st, self.created)?;
        } else if let LeafPolicy::UserConfig(access) = step.policy {
            validate_config_dir(path, &st, access, false)?;
        } else {
            if !step.policy.shared_tree() {
                validate_ancestor(path, &self.fd, &st, ancestor_uid)?;
            }
            if self.created
                && let Some(mode) = step.create_mode
                && st_mode(&st) & 0o7777 != mode
            {
                fchmod(&self.fd, permissions(mode)).map_err(|e| io_path(path, e))?;
            }
        }
        Ok((self.fd, identity))
    }
}

impl DirStep<'_> {
    fn open(
        &self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &mut PathBuf,
        ancestor_uid: Option<u32>,
    ) -> Result<Option<OpenedStep>, IpcError> {
        if name.as_bytes().contains(&0) {
            return Err(unsafe_path(path, "NUL byte in path"));
        }
        let flags = self.policy.existing_flags(self.is_leaf);
        let (fd, created, alias_parent) = match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        {
            Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFLNK => {
                if st.st_uid != 0
                    || matches!(self.policy, LeafPolicy::UserConfig(_))
                    || self.is_leaf
                        && !matches!(self.policy, LeafPolicy::Read(_) | LeafPolicy::Ancestor(_))
                {
                    return Err(unsafe_path(path, "untrusted symlink in directory chain"));
                }
                let (fd, alias_parent) = if self.policy.shared_tree() {
                    let fd = openat(parent, name, flags - OFlag::O_NOFOLLOW, Mode::empty())
                        .map_err(|e| io_path(path, e))?;
                    (fd, None)
                } else {
                    open_system_alias(parent, path, name, ancestor_uid)?
                };
                (fd, false, alias_parent)
            }
            Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
                let fd =
                    openat(parent, name, flags, Mode::empty()).map_err(|e| io_path(path, e))?;
                (fd, false, None)
            }
            Ok(_) => return Err(unsafe_path(path, "path component is not a directory")),
            Err(Errno::ENOENT) if self.create_mode.is_some() => {
                let created = create_dir_at(parent, name).map_err(|e| io_path(path, e))?;
                let flags = if created { DIR_FLAGS } else { flags };
                let fd =
                    openat(parent, name, flags, Mode::empty()).map_err(|e| io_path(path, e))?;
                (fd, created, None)
            }
            Err(Errno::ENOENT) => return Ok(None),
            Err(err) => return Err(io_path(path, err)),
        };
        Ok(Some(OpenedStep {
            fd,
            created,
            alias_parent,
        }))
    }
}

pub(crate) enum ConfinedDirChain {
    Opened(OwnedFd, PathBuf),
    OutsideConfine,
}

fn walk_dir_chain(
    dir: &Path,
    ancestor_uid: Option<u32>,
    leaf: LeafPolicy<'_>,
    confined_to: Option<DirIdentity>,
) -> Result<ConfinedDirChain, IpcError> {
    let input = if dir.as_os_str().is_empty() && matches!(leaf, LeafPolicy::Read(_)) {
        Path::new(".")
    } else {
        dir
    };
    let abs = std::path::absolute(input).map_err(|e| io_path(dir, e))?;
    let components = logical_components(&abs, leaf.shared_tree())?;
    let after_parents = components
        .iter()
        .rposition(|name| *name == "..")
        .map_or(0, |i| i + 1);
    let mut path = PathBuf::from("/");
    let mut fd = open(
        &path,
        leaf.existing_flags(components.is_empty()),
        Mode::empty(),
    )
    .map_err(|e| io_path(&path, e))?;
    let root_identity = (confined_to.is_some() || matches!(leaf, LeafPolicy::PrivateLeaf))
        .then(|| {
            fstat(&fd)
                .map(|st| dir_identity(&st))
                .map_err(|e| io_path(&path, e))
        })
        .transpose()?;
    let mut confined = confined_to.is_none() || confined_to == root_identity;
    if components.is_empty() && !leaf.allows_root() {
        return Err(unsafe_path(dir, "refusing to modify root directory"));
    }

    for (index, name) in components.iter().copied().enumerate() {
        let is_leaf = index + 1 == components.len();
        if name == ".." {
            path.pop();
        } else {
            path.push(name);
        }
        let step = DirStep {
            policy: leaf,
            is_leaf,
            create_mode: leaf.new_mode(is_leaf).filter(|_| index >= after_parents),
        };
        let Some(opened) = step.open(&fd, name, &mut path, ancestor_uid)? else {
            return if confined {
                Err(io_path(&path, Errno::ENOENT))
            } else {
                Ok(ConfinedDirChain::OutsideConfine)
            };
        };
        confined |= confined_to.is_some() && confined_to == opened.alias_parent;
        let (next, identity) = opened.finish(&path, &step, ancestor_uid, root_identity)?;
        fd = next;
        confined |= confined_to == Some(identity);
    }
    if components.is_empty() && !matches!(leaf, LeafPolicy::Read(_) | LeafPolicy::UserConfig(_)) {
        let st = fstat(&fd).map_err(|e| io_path(&path, e))?;
        leaf.finish(&path, &fd, &st, false)?;
    }
    if confined {
        Ok(ConfinedDirChain::Opened(fd, path))
    } else {
        Ok(ConfinedDirChain::OutsideConfine)
    }
}

pub(super) fn open_unconfined(
    dir: &Path,
    ancestor_uid: Option<u32>,
    leaf: LeafPolicy<'_>,
) -> Result<(OwnedFd, PathBuf), IpcError> {
    match walk_dir_chain(dir, ancestor_uid, leaf, None)? {
        ConfinedDirChain::Opened(fd, path) => Ok((fd, path)),
        ConfinedDirChain::OutsideConfine => unreachable!("no confinement requested"),
    }
}

/// Opens every component from the root with a pinned descriptor, verifying ownership and permissions.
pub fn open_trusted_dir_chain(
    dir: &Path,
    allowed_owner_uid: Option<u32>,
) -> Result<OwnedFd, IpcError> {
    open_unconfined(dir, allowed_owner_uid, LeafPolicy::Read(allowed_owner_uid)).map(|(fd, _)| fd)
}

// macOS ships /var/run as a root-owned, group-writable directory.
pub(super) fn open_trusted_parent(
    dir: &Path,
    allowed_owner_uid: Option<u32>,
) -> Result<OwnedFd, IpcError> {
    open_unconfined(
        dir,
        allowed_owner_uid,
        LeafPolicy::Ancestor(allowed_owner_uid),
    )
    .map(|(fd, _)| fd)
}

pub(crate) fn open_user_config_dir(
    dir: &Path,
    access: ConfigDirAccess,
) -> Result<OwnedFd, IpcError> {
    open_unconfined(dir, None, LeafPolicy::UserConfig(access)).map(|(fd, _)| fd)
}

pub(crate) fn open_trusted_dir_chain_confined(
    dir: &Path,
    allowed_owner_uid: Option<u32>,
    confined_to: Option<DirIdentity>,
) -> Result<ConfinedDirChain, IpcError> {
    walk_dir_chain(
        dir,
        allowed_owner_uid,
        LeafPolicy::Read(allowed_owner_uid),
        confined_to,
    )
}

/// Validates the directory chain and creates missing parents at `0755`. The leaf has the
/// requested mode and, when run as root with a target, is owned by that target.
pub fn ensure_trusted_runtime_dir(
    dir: &Path,
    mode: u32,
    owner: Option<&TargetUser>,
) -> Result<OwnedFd, IpcError> {
    if mode & 0o022 != 0 || mode & !0o777 != 0 {
        return Err(unsafe_path(
            dir,
            "runtime directory mode must be <= 0777 and non-group/world-writable",
        ));
    }
    let euid = current_euid();
    open_unconfined(
        dir,
        (euid != 0).then_some(euid),
        LeafPolicy::Runtime { mode, owner },
    )
    .map(|(fd, _)| fd)
}

/// Creates missing parents at `0755` and the leaf at `0700`. Existing leaves must be owned
/// by the current user. Group and other permissions are removed without widening access.
pub fn ensure_private_dir(dir: &Path) -> Result<OwnedFd, IpcError> {
    open_unconfined(dir, Some(current_euid()), LeafPolicy::Private).map(|(fd, _)| fd)
}
