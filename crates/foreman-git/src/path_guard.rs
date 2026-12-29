//! Shared filesystem containment, symlink rejection, descriptor-pinned destination
//! pinning, permission helpers, and descriptor-pinned recursive deletion.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{self, AtFlags, OFlag};
use nix::sys::stat::{self, Mode};
use nix::unistd::{self, UnlinkatFlags};

use crate::error::{GitError, GitResult};

const OWNER_RWX: Mode = Mode::S_IRWXU;
const DIR_DEFAULT_MODE: Mode = Mode::from_bits_truncate(0o755);
const DIR_OFLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

pub(crate) fn io_errno(path: &Path, err: Errno) -> GitError {
    GitError::io_path(path, err.into())
}

/// Descriptor-pinned destination leaf whose ancestor chain was opened with `O_NOFOLLOW`.
pub(crate) struct PinnedDestination {
    pub(crate) parent_fd: OwnedFd,
    pub(crate) parent_path: PathBuf,
    pub(crate) leaf_name: CString,
    pub(crate) full_path: PathBuf,
}

fn split_parent_leaf(path: &Path) -> Option<(&Path, &OsStr)> {
    let leaf = path.file_name()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Some((parent, leaf))
}

pub(crate) fn canonicalize_existing_root(root: &Path) -> GitResult<PathBuf> {
    verify_existing_non_symlink_dir(root)?;
    fs::canonicalize(root).map_err(|s| GitError::io_path(root, s))
}

fn verify_existing_non_symlink_dir(path: &Path) -> GitResult<()> {
    let meta = fs::symlink_metadata(path).map_err(|s| GitError::io_path(path, s))?;
    if meta.file_type().is_symlink() {
        return Err(GitError::SymlinkNotAllowed {
            path: path.to_path_buf(),
        });
    }
    if !meta.is_dir() {
        return Err(GitError::io_path(
            path,
            io::Error::new(ErrorKind::NotADirectory, "expected directory component"),
        ));
    }
    Ok(())
}

fn ensure_single_dir(path: &Path, recursive: bool) -> GitResult<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => verify_existing_non_symlink_dir(path),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let res = if recursive {
                fs::create_dir_all(path)
            } else {
                fs::create_dir(path)
            };
            match res {
                Ok(()) => Ok(()),
                Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {
                    verify_existing_non_symlink_dir(path)
                }
                Err(s) => Err(GitError::io_path(path, s)),
            }
        }
        Err(s) => Err(GitError::io_path(path, s)),
    }
}

/// Ensures `root` exists as a non-symlink directory and returns its canonical path.
pub fn ensure_dir_root(root: &Path) -> GitResult<PathBuf> {
    ensure_single_dir(root, true)?;
    canonicalize_existing_root(root)
}

fn extract_relative_to_root(root: &Path, canon_root: &Path, target: &Path) -> GitResult<PathBuf> {
    if let Ok(rel) = target
        .strip_prefix(root)
        .or_else(|_| target.strip_prefix(canon_root))
    {
        return Ok(rel.to_path_buf());
    }
    let mut prefix = PathBuf::new();
    let components: Vec<_> = target.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        prefix.push(comp);
        if fs::canonicalize(&prefix).is_ok_and(|p| p == canon_root) {
            return Ok(components[idx + 1..].iter().collect());
        }
    }
    Err(GitError::PathEscape {
        root: root.to_path_buf(),
        path: target.to_path_buf(),
    })
}

fn parse_contained_normal_components(
    root: &Path,
    canon_root: &Path,
    target: &Path,
) -> GitResult<Vec<std::ffi::OsString>> {
    let escape = || GitError::PathEscape {
        root: root.to_path_buf(),
        path: target.to_path_buf(),
    };
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(escape());
    }
    let rel = extract_relative_to_root(root, canon_root, target)?;
    let mut names = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(n) => names.push(n.to_os_string()),
            _ => return Err(escape()),
        }
    }
    if names.is_empty() {
        return Err(escape());
    }
    Ok(names)
}

/// Ensures every component of `rel_components` under `root` exists without traversing symlinks.
pub(crate) fn ensure_symlink_free_dir(root: &Path, rel_components: &[&str]) -> GitResult<PathBuf> {
    let mut cur = ensure_dir_root(root)?;
    for comp in rel_components {
        cur.push(comp);
        ensure_single_dir(&cur, false)?;
    }
    Ok(cur)
}

/// Seals descendants bottom-up while preserving the root directory's mode.
pub(crate) fn make_tree_children_readonly(root: &Path) -> GitResult<()> {
    for entry in fs::read_dir(root).map_err(|s| GitError::io_path(root, s))? {
        let entry = entry.map_err(|s| GitError::io_path(root, s))?;
        make_tree_readonly(&entry.path())?;
    }
    Ok(())
}

/// Applies read-only permissions bottom-up (`0o555` dirs/executables, `0o444` regular files).
pub(crate) fn make_tree_readonly(root: &Path) -> GitResult<()> {
    let meta = fs::symlink_metadata(root).map_err(|s| GitError::io_path(root, s))?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        make_tree_children_readonly(root)?;
        fs::set_permissions(root, Permissions::from_mode(0o555))
            .map_err(|s| GitError::io_path(root, s))?;
    } else if meta.is_file() {
        let mode = if meta.permissions().mode() & 0o111 != 0 {
            0o555
        } else {
            0o444
        };
        fs::set_permissions(root, Permissions::from_mode(mode))
            .map_err(|s| GitError::io_path(root, s))?;
    }
    Ok(())
}

/// Opens an existing non-symlink directory pinned by fd (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`).
pub fn open_pinned_dir(path: &Path) -> GitResult<OwnedFd> {
    open_dir_path(path, true)?.ok_or_else(|| {
        GitError::io_path(
            path,
            io::Error::new(ErrorKind::NotFound, "directory does not exist"),
        )
    })
}

fn check_device(parent: libc::dev_t, child: libc::dev_t) -> nix::Result<()> {
    if child != parent {
        return Err(Errno::EXDEV);
    }
    Ok(())
}

// The fd used for descent or chmod must be the one checked. On Linux the
// kernel also rejects same-device bind mounts during lookup. No openat fallback
// on kernels without openat2, which would silently weaken confinement.
fn open_child(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    flags: OFlag,
) -> nix::Result<(OwnedFd, stat::FileStat)> {
    if Path::new(name).file_name() != Some(name) {
        return Err(Errno::EINVAL);
    }
    let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    let fd = fcntl::openat2(
        parent,
        name,
        fcntl::OpenHow::new()
            .flags(flags)
            .resolve(fcntl::ResolveFlag::RESOLVE_NO_XDEV),
    )?;
    #[cfg(not(target_os = "linux"))]
    let fd = fcntl::openat(parent, name, flags, Mode::empty())?;
    let st = stat::fstat(&fd)?;
    check_device(stat::fstat(parent)?.st_dev, st.st_dev)?;
    if flags.contains(OFlag::O_DIRECTORY) && st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(Errno::ENOTDIR);
    }
    Ok((fd, st))
}

/// Inspect a directory entry without crossing a mount or following a link.
/// O_PATH also works for unreadable files and symlinks, and lets openat2
/// enforce the mount boundary even for a bind-mounted regular file.
pub fn child_stat_nofollow(parent: impl AsFd, name: &CStr) -> nix::Result<stat::FileStat> {
    let parent = parent.as_fd();
    #[cfg(target_os = "linux")]
    {
        open_child(parent, OsStr::from_bytes(name.to_bytes()), OFlag::O_PATH).map(|(_, st)| st)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let st = stat::fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        check_device(stat::fstat(parent)?.st_dev, st.st_dev)?;
        Ok(st)
    }
}

/// Pin one directory without crossing a mount or following a symlink.
pub fn open_child_dir(parent: impl AsFd, name: &OsStr) -> nix::Result<OwnedFd> {
    open_child(parent.as_fd(), name, DIR_OFLAGS).map(|(fd, _)| fd)
}

/// Pin the child of a trusted root that may only permit search, not listing.
pub fn open_partition(path: &Path) -> io::Result<OwnedFd> {
    let (parent, name) = split_parent_leaf(path).ok_or(ErrorKind::InvalidInput)?;
    #[cfg(target_os = "linux")]
    let flags = DIR_OFLAGS | OFlag::O_PATH;
    #[cfg(target_os = "macos")]
    let flags = DIR_OFLAGS | OFlag::from_bits_retain(libc::O_SEARCH);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags = DIR_OFLAGS;
    let parent = fcntl::open(parent, flags, Mode::empty())?;
    Ok(open_child_dir(parent, name)?)
}

/// A file being made writable or transferred must be private to this tree.
pub fn open_single_link_file(
    parent: impl AsFd,
    name: &CStr,
) -> nix::Result<(OwnedFd, stat::FileStat)> {
    let (fd, st) = open_child(
        parent.as_fd(),
        OsStr::from_bytes(name.to_bytes()),
        OFlag::O_RDONLY | OFlag::O_NONBLOCK,
    )?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG || st.st_nlink != 1 {
        return Err(Errno::EMLINK);
    }
    Ok((fd, st))
}

/// Opens direct child directory `name` inside `parent_fd` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
pub fn openat_dir_nofollow(
    parent_fd: impl AsFd,
    name: &CStr,
    display_path: &Path,
) -> GitResult<OwnedFd> {
    let parent_fd = parent_fd.as_fd();
    open_child_dir(parent_fd, OsStr::from_bytes(name.to_bytes()))
        .or_else(|err| classify_openat_dir_error(parent_fd, name, display_path, err))
}

pub(crate) fn read_dir_entries(dir: &mut Dir, display_path: &Path) -> GitResult<Vec<CString>> {
    let mut names = Vec::new();
    for entry in dir.iter() {
        let entry = entry.map_err(|e| io_errno(display_path, e))?;
        let name = entry.file_name();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Duplicates `dir_fd` (`F_DUPFD_CLOEXEC`) and reads non-`.`/non-`..` child entry names.
pub fn read_dir_names_at(dir_fd: impl AsFd, display_path: &Path) -> GitResult<Vec<CString>> {
    let dup = dir_fd
        .as_fd()
        .try_clone_to_owned()
        .map_err(|s| GitError::io_path(display_path, s))?;
    let mut dir = Dir::from_fd(dup).map_err(|e| io_errno(display_path, e))?;
    read_dir_entries(&mut dir, display_path)
}

pub(crate) fn open_pinned_base_tree(path: &Path) -> GitResult<(OwnedFd, CString)> {
    let invalid = || GitError::InvalidBaseTree {
        path: path.to_path_buf(),
    };
    let Some((parent, file_name)) = split_parent_leaf(path) else {
        return Err(invalid());
    };
    let Some(parent_fd) = open_dir_path(parent, false)? else {
        return Err(invalid());
    };
    let leaf_cstr = os_str_to_cstring(file_name, path)?;
    let st = match stat::fstatat(
        &parent_fd,
        leaf_cstr.as_c_str(),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Err(invalid()),
        Err(e) => return Err(io_errno(path, e)),
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFLNK => Err(GitError::SymlinkNotAllowed {
            path: path.to_path_buf(),
        }),
        libc::S_IFDIR => Ok((parent_fd, leaf_cstr)),
        _ => Err(invalid()),
    }
}

fn walk_pinned_parent(
    root: &Path,
    target: &Path,
    create_missing: bool,
) -> GitResult<PinnedDestination> {
    let canon_root = if create_missing {
        ensure_dir_root(root)?
    } else {
        canonicalize_existing_root(root)?
    };
    let names = parse_contained_normal_components(root, &canon_root, target)?;
    let mut cur_fd = open_pinned_dir(&canon_root)?;
    let mut cur_path = canon_root;
    for dir_name in &names[..names.len() - 1] {
        cur_path.push(dir_name);
        let c_name = os_str_to_cstring(dir_name, &cur_path)?;
        cur_fd = if create_missing {
            open_or_create_pinned_subdir(cur_fd.as_fd(), &c_name, &cur_path)?
        } else {
            openat_dir_nofollow(&cur_fd, &c_name, &cur_path)?
        };
    }
    let parent_path = cur_path.clone();
    let leaf_name = &names[names.len() - 1];
    cur_path.push(leaf_name);
    let leaf_cstr = os_str_to_cstring(leaf_name, &cur_path)?;
    Ok(PinnedDestination {
        parent_fd: cur_fd,
        parent_path,
        leaf_name: leaf_cstr,
        full_path: cur_path,
    })
}

pub(crate) fn pin_new_destination(
    workspaces_root: &Path,
    destination: &Path,
) -> GitResult<PinnedDestination> {
    let pinned = walk_pinned_parent(workspaces_root, destination, true)?;
    match stat::fstatat(
        &pinned.parent_fd,
        pinned.leaf_name.as_c_str(),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
            Err(GitError::SymlinkNotAllowed {
                path: pinned.full_path,
            })
        }
        Ok(_) => Err(GitError::DestinationExists {
            path: pinned.full_path,
        }),
        Err(Errno::ENOENT) => Ok(pinned),
        Err(e) => Err(io_errno(&pinned.full_path, e)),
    }
}

fn open_or_create_pinned_subdir(
    parent_fd: BorrowedFd<'_>,
    c_name: &CStr,
    display_path: &Path,
) -> GitResult<OwnedFd> {
    match open_child_dir(parent_fd, OsStr::from_bytes(c_name.to_bytes())) {
        Ok(fd) => Ok(fd),
        Err(Errno::ENOENT) => {
            match stat::mkdirat(parent_fd, c_name, DIR_DEFAULT_MODE) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(io_errno(display_path, e)),
            }
            openat_dir_nofollow(parent_fd, c_name, display_path)
        }
        Err(e) => classify_openat_dir_error(parent_fd, c_name, display_path, e),
    }
}

fn classify_openat_dir_error(
    parent_fd: BorrowedFd<'_>,
    c_name: &CStr,
    display_path: &Path,
    err: Errno,
) -> GitResult<OwnedFd> {
    if matches!(err, Errno::ELOOP | Errno::ENOTDIR)
        && stat::fstatat(parent_fd, c_name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFLNK)
    {
        return Err(GitError::SymlinkNotAllowed {
            path: display_path.to_path_buf(),
        });
    }
    Err(io_errno(display_path, err))
}

/// Restores owner write permissions (`u+w`, plus `u+rx` on dirs) top-down without following symlinks.
pub(crate) fn make_tree_writable_at(
    parent_fd: &OwnedFd,
    leaf_name: &CStr,
    display_path: &Path,
) -> GitResult<()> {
    let dir_fd = openat_dir_nofollow(parent_fd, leaf_name, display_path)?;
    make_dir_fd_writable(dir_fd, display_path)
}

/// Restore checkout modes from a pinned, checked root without following links.
pub fn make_dir_fd_writable(dir_fd: OwnedFd, display_path: &Path) -> GitResult<()> {
    ensure_dir_fd_rwx(&dir_fd, display_path)?;
    let mut dir = Dir::from_fd(dir_fd).map_err(|e| io_errno(display_path, e))?;
    for name in read_dir_entries(&mut dir, display_path)? {
        let child_display = display_path.join(OsStr::from_bytes(name.as_bytes()));
        let st = stat::fstatat(&dir, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| io_errno(&child_display, e))?;
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => continue,
            libc::S_IFDIR => {
                let child_fd = openat_dir_nofollow(&dir, &name, &child_display)?;
                make_dir_fd_writable(child_fd, &child_display)?;
            }
            libc::S_IFREG => {
                let (file_fd, pinned) =
                    open_single_link_file(&dir, &name).map_err(|e| io_errno(&child_display, e))?;
                let current = Mode::from_bits_truncate(pinned.st_mode);
                let target = current | Mode::S_IWUSR;
                if target != current {
                    stat::fchmod(&file_fd, target).map_err(|e| io_errno(&child_display, e))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Pins ancestors below `workspaces_root` with `O_NOFOLLOW` before renaming a non-symlink leaf into trash.
pub(crate) fn rename_contained_to_dir(
    workspaces_root: &Path,
    target: &Path,
    trash_root_fd: &OwnedFd,
    trash_root: &Path,
    dest_name: &OsStr,
) -> GitResult<PathBuf> {
    let pinned = walk_pinned_parent(workspaces_root, target, false)?;
    let st = stat::fstatat(
        &pinned.parent_fd,
        pinned.leaf_name.as_c_str(),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    )
    .map_err(|e| io_errno(&pinned.full_path, e))?;
    check_device(
        stat::fstat(&pinned.parent_fd)
            .map_err(|e| io_errno(&pinned.full_path, e))?
            .st_dev,
        st.st_dev,
    )
    .map_err(|e| io_errno(&pinned.full_path, e))?;
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return Err(GitError::SymlinkNotAllowed {
            path: pinned.full_path,
        });
    }
    let dest_path = trash_root.join(dest_name);
    let dest_cstr = os_str_to_cstring(dest_name, &dest_path)?;
    rename_entry_at(
        &pinned.parent_fd,
        &pinned.leaf_name,
        trash_root_fd,
        &dest_cstr,
    )
    .map_err(|e| io_errno(&pinned.full_path, e))?;
    Ok(dest_path)
}

/// Renames the entry `name` of `from` to `dest` in `to`, without following a link. A read-only
/// directory is given owner write only if the kernel refuses to move it without.
pub(crate) fn rename_entry_at(
    from: &OwnedFd,
    name: &CStr,
    to: &OwnedFd,
    dest: &CStr,
) -> nix::Result<()> {
    let rename = || fcntl::renameat(from, name, to, dest);
    match rename() {
        Err(Errno::EACCES)
            if child_stat_nofollow(from, name)
                .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR) =>
        {
            with_owner_writable_dir(from.as_fd(), name, rename)
        }
        result => result,
    }
}

// Moving a directory to another parent rewrites its `..` entry, so the kernel
// requires write permission on the directory itself. macOS 15 requires it even
// when the parent stays the same.
fn with_owner_writable_dir(
    parent: BorrowedFd<'_>,
    name: &CStr,
    rename: impl FnOnce() -> nix::Result<()>,
) -> nix::Result<()> {
    let (dir_fd, st) = open_child(parent, OsStr::from_bytes(name.to_bytes()), DIR_OFLAGS)?;
    let original = Mode::from_bits_truncate(st.st_mode);
    if original.contains(Mode::S_IWUSR) {
        return Err(Errno::EACCES);
    }
    stat::fchmod(&dir_fd, original | Mode::S_IWUSR)?;
    rename().inspect_err(|_| {
        let _ = stat::fchmod(&dir_fd, original);
    })
}

/// Descriptor-pinned forced removal of a file, symlink, or tree (including `0o555`/`0o000` dirs).
pub(crate) fn remove_tree_force(path: &Path) -> GitResult<()> {
    let Some((parent, file_name)) = split_parent_leaf(path) else {
        return Err(GitError::io_path(
            path,
            io::Error::new(
                ErrorKind::InvalidInput,
                "cannot remove path without a leaf component",
            ),
        ));
    };
    let Some(parent_fd) = open_dir_path(parent, false)? else {
        return Ok(());
    };
    let leaf_cstr = os_str_to_cstring(file_name, path)?;
    remove_child_at(parent_fd.as_fd(), &leaf_cstr, path)
}

/// Removes direct child `entry_name` inside pinned directory `dir_fd`.
pub fn remove_entry_in_dir_fd(
    dir_fd: impl AsFd,
    dir_path: &Path,
    entry_name: &OsStr,
) -> GitResult<()> {
    let display_path = dir_path.join(entry_name);
    let entry_cstr = os_str_to_cstring(entry_name, &display_path)?;
    remove_child_at(dir_fd.as_fd(), &entry_cstr, &display_path)
}

/// Unlinks the file or symlink `entry_name` inside `dir_fd`. Refuses a directory and treats a
/// missing entry as removed.
pub fn unlink_entry_in_dir_fd(
    dir_fd: impl AsFd,
    dir_path: &Path,
    entry_name: &OsStr,
) -> GitResult<()> {
    let display_path = dir_path.join(entry_name);
    let entry_cstr = os_str_to_cstring(entry_name, &display_path)?;
    unlink_at_ignore_missing(
        dir_fd.as_fd(),
        &entry_cstr,
        UnlinkatFlags::NoRemoveDir,
        &display_path,
    )
}

/// Removes the directory `entry_name` inside `dir_fd` only if it is empty. Returns whether it is
/// gone, which includes a missing entry.
pub fn remove_empty_dir_in_dir_fd(
    dir_fd: impl AsFd,
    dir_path: &Path,
    entry_name: &OsStr,
) -> GitResult<bool> {
    let display_path = dir_path.join(entry_name);
    let entry_cstr = os_str_to_cstring(entry_name, &display_path)?;
    match unistd::unlinkat(dir_fd, entry_cstr.as_c_str(), UnlinkatFlags::RemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(true),
        Err(Errno::ENOTEMPTY | Errno::EEXIST) => Ok(false),
        Err(e) => Err(io_errno(&display_path, e)),
    }
}

/// Removes direct child `entry_cstr` inside pinned directory `dir_fd`.
pub fn remove_entry_cstr_in_dir_fd(
    dir_fd: impl AsFd,
    dir_path: &Path,
    entry_cstr: &CStr,
) -> GitResult<()> {
    let display_path = dir_path.join(OsStr::from_bytes(entry_cstr.to_bytes()));
    remove_child_at(dir_fd.as_fd(), entry_cstr, &display_path)
}

/// Removes every direct child inside `dir_fd`, collecting per-entry errors without aborting.
pub(crate) fn sweep_directory_entries_fd(
    dir_fd: &OwnedFd,
    dir_path: &Path,
) -> GitResult<Vec<(PathBuf, GitError)>> {
    let mut failures = Vec::new();
    for name in read_dir_names_at(dir_fd, dir_path)? {
        let child_display = dir_path.join(OsStr::from_bytes(name.as_bytes()));
        if let Err(err) = remove_child_at(dir_fd.as_fd(), &name, &child_display) {
            failures.push((child_display, err));
        }
    }
    Ok(failures)
}

pub(crate) fn read_link_at(
    dir_fd: impl AsFd,
    name: &CStr,
    display_path: &Path,
) -> GitResult<CString> {
    let target = fcntl::readlinkat(dir_fd, name).map_err(|e| io_errno(display_path, e))?;
    if target.as_bytes().len() > 64 * 1024 {
        return Err(GitError::io_path(
            display_path,
            io::Error::new(
                ErrorKind::InvalidData,
                "symlink target exceeds maximum length",
            ),
        ));
    }
    os_str_to_cstring(&target, display_path)
}

pub fn os_str_to_cstring(name: &OsStr, display_path: &Path) -> GitResult<CString> {
    CString::new(name.as_bytes()).map_err(|_| {
        GitError::io_path(
            display_path,
            io::Error::new(
                ErrorKind::InvalidInput,
                "path component contains interior NUL byte",
            ),
        )
    })
}

fn open_dir_path(path: &Path, nofollow: bool) -> GitResult<Option<OwnedFd>> {
    let c_path = os_str_to_cstring(path.as_os_str(), path)?;
    let mut flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    if nofollow {
        flags |= OFlag::O_NOFOLLOW;
    }
    match fcntl::open(c_path.as_c_str(), flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::ENOENT) => Ok(None),
        Err(Errno::ELOOP | Errno::ENOTDIR)
            if nofollow && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) =>
        {
            Err(GitError::SymlinkNotAllowed {
                path: path.to_path_buf(),
            })
        }
        Err(e) => Err(io_errno(path, e)),
    }
}

fn remove_child_at(parent_fd: BorrowedFd<'_>, name: &CStr, display_path: &Path) -> GitResult<()> {
    let st = match stat::fstatat(parent_fd, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(io_errno(display_path, e)),
    };
    check_device(
        stat::fstat(parent_fd)
            .map_err(|e| io_errno(display_path, e))?
            .st_dev,
        st.st_dev,
    )
    .map_err(|e| io_errno(display_path, e))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return unlink_at_ignore_missing(parent_fd, name, UnlinkatFlags::NoRemoveDir, display_path);
    }
    let child_fd = match repair_dir(parent_fd, OsStr::from_bytes(name.to_bytes())) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result.map_err(|e| GitError::io_path(display_path, e))?,
    };
    let mut dir = Dir::from_fd(child_fd).map_err(|e| io_errno(display_path, e))?;
    for child in read_dir_entries(&mut dir, display_path)? {
        let child_display = display_path.join(OsStr::from_bytes(child.as_bytes()));
        remove_child_at(dir.as_fd(), &child, &child_display)?;
    }
    drop(dir);
    unlink_at_ignore_missing(parent_fd, name, UnlinkatFlags::RemoveDir, display_path)
}

/// Open one directory for staging or removal. After an EACCES repair, reopen
/// and recheck the descriptor's type and device before returning it.
pub fn repair_dir(parent: impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    let parent = parent.as_fd();
    let fd = match open_child_dir(parent, name) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Err(Errno::EACCES) => {
            unlock_dir_at(parent, name)?;
            open_child_dir(parent, name)?
        }
        result => result?,
    };
    stat::fchmod(&fd, OWNER_RWX)?;
    Ok(fd)
}

fn ensure_dir_fd_rwx(dir_fd: &OwnedFd, display_path: &Path) -> GitResult<()> {
    let st = stat::fstat(dir_fd).map_err(|e| io_errno(display_path, e))?;
    let current = Mode::from_bits_truncate(st.st_mode);
    let target = current | OWNER_RWX;
    if target != current {
        stat::fchmod(dir_fd, target).map_err(|e| io_errno(display_path, e))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn unlock_dir_at(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    let st = stat::fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => {}
        libc::S_IFLNK => return Err(Errno::ELOOP.into()),
        _ => return Err(Errno::ENOTDIR.into()),
    }
    check_device(stat::fstat(parent)?.st_dev, st.st_dev)?;
    chmod_directory_at(parent, name)
}

// Darwin can deny even O_EVTONLY on a mode-000 directory. Enforce both
// constraints in the chmod lookup itself in case the checked entry was swapped:
// a trailing slash requires a directory, and no symlink may be traversed.
#[cfg(target_os = "macos")]
fn chmod_directory_at(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // Darwin <sys/fcntl.h>. The locked libc and nix omit this flag.
    const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
    if Path::new(name).file_name() != Some(name) {
        return Err(Errno::EINVAL.into());
    }
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(b'/');
    let path = CString::new(bytes)?;
    // SAFETY: parent stays open and path is NUL-terminated for the call.
    let rc = unsafe {
        libc::fchmodat(
            parent.as_raw_fd(),
            path.as_ptr(),
            OWNER_RWX.bits(),
            AT_SYMLINK_NOFOLLOW_ANY,
        )
    };
    Errno::result(rc)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn unlock_dir_at(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    let (fd, _) = open_child(parent, name, DIR_OFLAGS | OFlag::O_PATH)?;
    fs::set_permissions(
        format!("/proc/self/fd/{}", fd.as_raw_fd()),
        Permissions::from_mode(0o700),
    )
}

fn unlink_at_ignore_missing(
    parent_fd: BorrowedFd<'_>,
    name: &CStr,
    flags: UnlinkatFlags,
    display_path: &Path,
) -> GitResult<()> {
    match unistd::unlinkat(parent_fd, name, flags) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(io_errno(display_path, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    #[test]
    fn ensure_symlink_free_dir_handles_concurrent_creation_of_shared_ancestors() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join("shared-root");
        let thread_count = 16;
        let barrier = Arc::new(Barrier::new(thread_count));

        let handles: Vec<_> = (0..thread_count)
            .map(|_| {
                let r = root.clone();
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    ensure_symlink_free_dir(&r, &["mirrors", "shared-owner", "nested"])
                })
            })
            .collect();

        let expected = fs::canonicalize(tmp.path())
            .unwrap()
            .join("shared-root/mirrors/shared-owner/nested");
        for h in handles {
            let path = h
                .join()
                .expect("thread join")
                .expect("concurrent dir creation");
            assert_eq!(path, expected);
        }
    }

    #[test]
    fn descent_refuses_different_devices() {
        assert_eq!(check_device(11, 11), Ok(()));
        assert_eq!(check_device(11, 12), Err(Errno::EXDEV));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn directory_repair_rejects_file_and_link_substitutions() {
        let tmp = TempDir::new().unwrap();
        let parent = open_pinned_dir(tmp.path()).unwrap();
        let target = tmp.path().join("file");
        fs::write(&target, b"keep").unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o400)).unwrap();
        let locked = tmp.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        symlink(&locked, tmp.path().join("sym")).unwrap();

        // Exercise the EACCES retry directly, including the case where a
        // directory has been replaced between the first open and the retry.
        for name in ["file", "hard", "sym"] {
            if name == "hard" {
                fs::hard_link(&target, tmp.path().join(name)).unwrap();
            }
            assert!(unlock_dir_at(parent.as_fd(), OsStr::new(name)).is_err());
            #[cfg(target_os = "macos")]
            {
                // Bypass the pre-check to model a substitution just before fchmodat.
                let err = chmod_directory_at(parent.as_fd(), OsStr::new(name)).unwrap_err();
                let expected = if name == "sym" {
                    libc::ELOOP
                } else {
                    libc::ENOTDIR
                };
                assert_eq!(err.raw_os_error(), Some(expected), "{name}");
            }
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o400
            );
            assert_eq!(
                fs::metadata(&locked).unwrap().permissions().mode() & 0o777,
                0
            );
        }
        #[cfg(target_os = "macos")]
        {
            // Exercise the fallback even when the test UID can open mode 000.
            unlock_dir_at(parent.as_fd(), OsStr::new("locked")).unwrap();
            assert_eq!(
                fs::metadata(&locked).unwrap().permissions().mode() & 0o777,
                0o700
            );
            fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        }
        let fd = repair_dir(&parent, OsStr::new("locked")).unwrap();
        let st = stat::fstat(fd).unwrap();
        assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFDIR);
        assert_eq!(st.st_mode & 0o777, 0o700);
    }

    #[test]
    fn owner_write_is_scoped_to_a_failed_rename_and_refuses_substitutions() {
        let tmp = TempDir::new().unwrap();
        let parent = open_pinned_dir(tmp.path()).unwrap();
        let mode = |name: &str| {
            fs::metadata(tmp.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let locked = tmp.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o555)).unwrap();
        symlink(&locked, tmp.path().join("sym")).unwrap();
        fs::write(tmp.path().join("file"), b"keep").unwrap();
        fs::set_permissions(tmp.path().join("file"), Permissions::from_mode(0o444)).unwrap();

        for name in [c"sym", c"file"] {
            let result = with_owner_writable_dir(parent.as_fd(), name, || Ok(()));
            assert!(result.is_err(), "{name:?}");
            assert_eq!((mode("locked"), mode("file")), (0o555, 0o444), "{name:?}");
        }

        let result = with_owner_writable_dir(parent.as_fd(), c"locked", || {
            assert_eq!(mode("locked"), 0o755);
            Err(Errno::ENOSPC)
        });
        assert_eq!(result, Err(Errno::ENOSPC));
        assert_eq!(mode("locked"), 0o555);
    }

    #[test]
    fn remove_tree_force_unlinks_top_level_symlink_without_descending() {
        let tmp = TempDir::new().expect("tempdir");
        let external = tmp.path().join("external");
        fs::create_dir(&external).unwrap();
        let sentinel = external.join("keep.txt");
        fs::write(&sentinel, b"untouched").unwrap();

        let top_symlink = tmp.path().join("top-link");
        symlink(&external, &top_symlink).unwrap();
        remove_tree_force(&top_symlink).expect("removes symlink itself without descending");
        assert!(fs::symlink_metadata(&top_symlink).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
    }
}
