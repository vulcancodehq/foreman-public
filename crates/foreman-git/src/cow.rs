//! Copy-on-write workspace provisioning (macOS APFS `clonefileat(2)`, Linux `FICLONE`,
//! and descriptor-pinned portable recursive copy fallback).

use std::ffi::{CStr, OsStr};
use std::fs::File;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::AsRawFd;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{self, AtFlags, OFlag};
use nix::sys::stat::{self, Mode};
use nix::unistd;
use serde::{Deserialize, Serialize};

use crate::error::{GitError, GitResult};
use crate::path_guard::{
    PinnedDestination, io_errno, make_tree_writable_at, open_pinned_base_tree, openat_dir_nofollow,
    pin_new_destination, read_dir_entries, read_link_at, remove_entry_cstr_in_dir_fd,
};

#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;
#[cfg(target_os = "macos")]
const CLONE_NOOWNERCOPY: u32 = 0x0002;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn clonefileat(
        src_dirfd: libc::c_int,
        src: *const libc::c_char,
        dst_dirfd: libc::c_int,
        dst: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
}

/// Options controlling CoW workspace provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionOptions {
    /// Configured workspaces root that `destination` must remain strictly inside.
    pub workspaces_root: PathBuf,
    /// Restore owner write permissions (`u+w`) on the cloned workspace while leaving
    /// the read-only source base tree untouched.
    pub make_writable: bool,
}

impl ProvisionOptions {
    /// Creates options rooted at `workspaces_root` with `make_writable = true`.
    pub fn new(workspaces_root: impl Into<PathBuf>) -> Self {
        Self {
            workspaces_root: workspaces_root.into(),
            make_writable: true,
        }
    }

    /// Overrides whether owner write permissions are restored on the cloned tree.
    pub fn with_make_writable(mut self, make_writable: bool) -> Self {
        self.make_writable = make_writable;
        self
    }
}

/// Reason macOS `clonefileat(2)` with `CLONE_NOOWNERCOPY` fell back to a secondary path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneFallbackReason {
    PermissionDenied,
    NotSupported,
    CrossDevice,
}

/// Method used when `CLONE_NOOWNERCOPY` could not be applied directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackCloneMethod {
    SameUidClonefile,
    RecursiveCopy,
}

/// Reason non-macOS provisioning fell back to a regular recursive copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyFallbackReason {
    ReflinkUnsupported,
    CrossDevice,
    PlatformUnsupported,
}

/// Discriminated strategy describing how a workspace was provisioned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum CloneStrategy {
    /// Native macOS APFS `clonefileat(2)` with `CLONE_NOFOLLOW | CLONE_NOOWNERCOPY`.
    ApfsClonefile,
    /// macOS fallback when `CLONE_NOOWNERCOPY` returned `EPERM`/`EACCES`/`ENOTSUP`/`EXDEV`.
    SameUidMirrorFallback {
        reason: CloneFallbackReason,
        method: FallbackCloneMethod,
    },
    /// Linux `FICLONE` ioctl reflink per regular file.
    LinuxReflink,
    /// Portable recursive filesystem copy preserving symlinks and permissions.
    RecursiveCopy { reason: CopyFallbackReason },
}

/// Outcome of provisioning a writable workspace from a read-only base tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionResult {
    pub destination: PathBuf,
    pub strategy: CloneStrategy,
    pub clone_time: Duration,
    pub mode_restore_time: Duration,
}

struct PinnedSource<'a> {
    parent_fd: &'a OwnedFd,
    leaf_name: &'a CStr,
    full_path: &'a Path,
}

/// Provisions a fresh workspace at `destination` from an immutable `base_tree`.
///
/// Guarantees:
/// - Pins both source and destination ancestor directories via `O_NOFOLLOW | O_DIRECTORY`
///   descriptors throughout cloning, permission restoration, and error cleanup.
/// - Rejects symlinked or non-directory `base_tree`.
/// - Rejects `destination` paths containing `..`, symlink components, or escaping
///   `options.workspaces_root`.
/// - Refuses to overwrite an existing `destination` (`GitError::DestinationExists`).
/// - Leaves `base_tree` unmodified and read-only.
pub fn provision_workspace(
    base_tree: &Path,
    destination: &Path,
    options: &ProvisionOptions,
) -> GitResult<ProvisionResult> {
    provision_with_cloner(base_tree, destination, options, clone_tree_platform)
}

fn provision_with_cloner<F>(
    base_tree: &Path,
    destination: &Path,
    options: &ProvisionOptions,
    cloner: F,
) -> GitResult<ProvisionResult>
where
    F: FnOnce(&PinnedSource<'_>, &PinnedDestination) -> GitResult<CloneStrategy>,
{
    let (src_parent_fd, src_leaf_name) = open_pinned_base_tree(base_tree)?;
    let dst = pin_new_destination(&options.workspaces_root, destination)?;
    let src = PinnedSource {
        parent_fd: &src_parent_fd,
        leaf_name: &src_leaf_name,
        full_path: base_tree,
    };

    let cloning = Instant::now();
    let strategy = match cloner(&src, &dst) {
        Ok(strategy) => strategy,
        Err(err) => {
            if !matches!(err, GitError::DestinationExists { .. }) {
                let _ =
                    remove_entry_cstr_in_dir_fd(&dst.parent_fd, &dst.parent_path, &dst.leaf_name);
            }
            return Err(err);
        }
    };

    let clone_time = cloning.elapsed();

    let restoring = Instant::now();
    if options.make_writable
        && let Err(err) = make_tree_writable_at(&dst.parent_fd, &dst.leaf_name, &dst.full_path)
    {
        let _ = remove_entry_cstr_in_dir_fd(&dst.parent_fd, &dst.parent_path, &dst.leaf_name);
        return Err(err);
    }

    Ok(ProvisionResult {
        destination: dst.full_path,
        strategy,
        clone_time,
        mode_restore_time: restoring.elapsed(),
    })
}

#[cfg(target_os = "macos")]
fn clone_tree_platform(
    src: &PinnedSource<'_>,
    dst: &PinnedDestination,
) -> GitResult<CloneStrategy> {
    clone_macos_with(src, dst, call_clonefileat)
}

#[cfg(target_os = "macos")]
fn clone_macos_with<F>(
    src: &PinnedSource<'_>,
    dst: &PinnedDestination,
    invoke: F,
) -> GitResult<CloneStrategy>
where
    F: Fn(&PinnedSource<'_>, &PinnedDestination, u32) -> std::io::Result<()>,
{
    let map_clone_err = |err: std::io::Error| {
        if err.raw_os_error() == Some(libc::EEXIST) {
            GitError::DestinationExists {
                path: dst.full_path.clone(),
            }
        } else {
            GitError::CloneFailed {
                src: src.full_path.to_path_buf(),
                dst: dst.full_path.clone(),
                source: err,
            }
        }
    };

    match invoke(src, dst, CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) {
        Ok(()) => Ok(CloneStrategy::ApfsClonefile),
        Err(first_err) => {
            let Some(reason) = classify_macos_clone_fallback(&first_err) else {
                return Err(map_clone_err(first_err));
            };
            match invoke(src, dst, CLONE_NOFOLLOW) {
                Ok(()) => Ok(CloneStrategy::SameUidMirrorFallback {
                    reason,
                    method: FallbackCloneMethod::SameUidClonefile,
                }),
                Err(second_err) if classify_macos_clone_fallback(&second_err).is_some() => {
                    recursive_copy_tree_at(src, dst)?;
                    Ok(CloneStrategy::SameUidMirrorFallback {
                        reason,
                        method: FallbackCloneMethod::RecursiveCopy,
                    })
                }
                Err(second_err) => Err(map_clone_err(second_err)),
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn classify_macos_clone_fallback(err: &std::io::Error) -> Option<CloneFallbackReason> {
    match err.raw_os_error()? {
        libc::EPERM | libc::EACCES => Some(CloneFallbackReason::PermissionDenied),
        libc::ENOTSUP | libc::EOPNOTSUPP => Some(CloneFallbackReason::NotSupported),
        libc::EXDEV => Some(CloneFallbackReason::CrossDevice),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn call_clonefileat(
    src: &PinnedSource<'_>,
    dst: &PinnedDestination,
    flags: u32,
) -> std::io::Result<()> {
    // SAFETY: Both parent descriptors stay open and both CStr names remain live and NUL-terminated.
    let rc = unsafe {
        clonefileat(
            src.parent_fd.as_raw_fd(),
            src.leaf_name.as_ptr(),
            dst.parent_fd.as_raw_fd(),
            dst.leaf_name.as_ptr(),
            flags,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(any(target_os = "linux", test))]
fn classify_linux_reflink_errno(raw_errno: i32) -> Option<CopyFallbackReason> {
    if raw_errno == libc::EXDEV {
        Some(CopyFallbackReason::CrossDevice)
    } else if [
        libc::EOPNOTSUPP,
        libc::ENOTSUP,
        libc::ENOTTY,
        libc::EINVAL,
        libc::ENOSYS,
        libc::EPERM,
        libc::EACCES,
    ]
    .contains(&raw_errno)
    {
        Some(CopyFallbackReason::ReflinkUnsupported)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn clone_tree_platform(
    src: &PinnedSource<'_>,
    dst: &PinnedDestination,
) -> GitResult<CloneStrategy> {
    let mut fallback_reason: Option<CopyFallbackReason> = None;
    let src_fd = openat_dir_nofollow(src.parent_fd, src.leaf_name, src.full_path)?;
    copy_dir_fd_at(
        src_fd,
        dst.parent_fd.as_fd(),
        &dst.leaf_name,
        CopyPaths {
            source: src.full_path,
            destination: &dst.full_path,
        },
        CopyMode::LinuxReflink(&mut fallback_reason),
    )?;
    match fallback_reason {
        None => Ok(CloneStrategy::LinuxReflink),
        Some(reason) => Ok(CloneStrategy::RecursiveCopy { reason }),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_tree_platform(
    src: &PinnedSource<'_>,
    dst: &PinnedDestination,
) -> GitResult<CloneStrategy> {
    recursive_copy_tree_at(src, dst)?;
    Ok(CloneStrategy::RecursiveCopy {
        reason: CopyFallbackReason::PlatformUnsupported,
    })
}

#[cfg(any(not(target_os = "linux"), test))]
fn recursive_copy_tree_at(src: &PinnedSource<'_>, dst: &PinnedDestination) -> GitResult<()> {
    let src_fd = openat_dir_nofollow(src.parent_fd, src.leaf_name, src.full_path)?;
    copy_dir_fd_at(
        src_fd,
        dst.parent_fd.as_fd(),
        &dst.leaf_name,
        CopyPaths {
            source: src.full_path,
            destination: &dst.full_path,
        },
        CopyMode::PlainCopy,
    )
}

enum CopyMode<'a> {
    #[cfg(any(not(target_os = "linux"), test))]
    PlainCopy,
    #[cfg(target_os = "linux")]
    LinuxReflink(&'a mut Option<CopyFallbackReason>),
    #[cfg(not(target_os = "linux"))]
    _Phantom(std::marker::PhantomData<&'a ()>),
}

impl CopyMode<'_> {
    fn reborrow(&mut self) -> CopyMode<'_> {
        match self {
            #[cfg(any(not(target_os = "linux"), test))]
            CopyMode::PlainCopy => CopyMode::PlainCopy,
            #[cfg(target_os = "linux")]
            CopyMode::LinuxReflink(reason) => CopyMode::LinuxReflink(reason),
            #[cfg(not(target_os = "linux"))]
            CopyMode::_Phantom(p) => CopyMode::_Phantom(*p),
        }
    }
}

struct CopyPaths<'a> {
    source: &'a Path,
    destination: &'a Path,
}

fn copy_dir_fd_at(
    src_dir_fd: OwnedFd,
    dst_parent_fd: BorrowedFd<'_>,
    dst_leaf: &CStr,
    paths: CopyPaths<'_>,
    mut mode: CopyMode<'_>,
) -> GitResult<()> {
    let CopyPaths {
        source: src_display,
        destination: dst_display,
    } = paths;
    let src_st = stat::fstat(&src_dir_fd).map_err(|e| io_errno(src_display, e))?;
    match stat::mkdirat(dst_parent_fd, dst_leaf, Mode::S_IRWXU) {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            return Err(GitError::DestinationExists {
                path: dst_display.to_path_buf(),
            });
        }
        Err(e) => return Err(io_errno(dst_display, e)),
    }
    let dst_dir_fd = openat_dir_nofollow(dst_parent_fd, dst_leaf, dst_display)?;
    let mut dir = Dir::from_fd(src_dir_fd).map_err(|e| io_errno(src_display, e))?;

    for name in read_dir_entries(&mut dir, src_display)? {
        let child_os = OsStr::from_bytes(name.as_bytes());
        let child_src_display = src_display.join(child_os);
        let child_dst_display = dst_display.join(child_os);
        let child_st = stat::fstatat(&dir, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| io_errno(&child_src_display, e))?;

        match child_st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                let target = read_link_at(&dir, &name, &child_src_display)?;
                unistd::symlinkat(target.as_c_str(), &dst_dir_fd, name.as_c_str())
                    .map_err(|e| io_errno(&child_dst_display, e))?;
            }
            libc::S_IFDIR => {
                let child_src_fd = openat_dir_nofollow(&dir, &name, &child_src_display)?;
                copy_dir_fd_at(
                    child_src_fd,
                    dst_dir_fd.as_fd(),
                    &name,
                    CopyPaths {
                        source: &child_src_display,
                        destination: &child_dst_display,
                    },
                    mode.reborrow(),
                )?;
            }
            libc::S_IFREG => copy_file_at(
                (dir.as_fd(), dst_dir_fd.as_fd()),
                &name,
                Mode::from_bits_truncate(child_st.st_mode),
                CopyPaths {
                    source: &child_src_display,
                    destination: &child_dst_display,
                },
                mode.reborrow(),
            )?,
            _ => {}
        }
    }

    stat::fchmod(&dst_dir_fd, Mode::from_bits_truncate(src_st.st_mode))
        .map_err(|e| io_errno(dst_display, e))?;
    Ok(())
}

fn copy_file_at(
    (src_dir_fd, dst_dir_fd): (BorrowedFd<'_>, BorrowedFd<'_>),
    name: &CStr,
    src_mode: Mode,
    paths: CopyPaths<'_>,
    mode: CopyMode<'_>,
) -> GitResult<()> {
    let CopyPaths {
        source: src_display,
        destination: dst_display,
    } = paths;
    let src_fd = match fcntl::openat(
        src_dir_fd,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::ELOOP) => {
            return Err(GitError::SymlinkNotAllowed {
                path: src_display.to_path_buf(),
            });
        }
        Err(e) => return Err(io_errno(src_display, e)),
    };
    let mut src_file = File::from(src_fd);

    let dst_fd = match fcntl::openat(
        dst_dir_fd,
        name,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    ) {
        Ok(fd) => fd,
        Err(Errno::EEXIST) => {
            return Err(GitError::DestinationExists {
                path: dst_display.to_path_buf(),
            });
        }
        Err(e) => return Err(io_errno(dst_display, e)),
    };
    let mut dst_file = File::from(dst_fd);

    #[cfg(target_os = "linux")]
    let needs_copy = if let CopyMode::LinuxReflink(fallback_reason) = mode
        && fallback_reason.is_none()
    {
        // SAFETY: FICLONE takes the source fd by value. Both descriptors belong to live Files.
        let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), libc::FICLONE, src_file.as_raw_fd()) };
        if rc == 0 {
            false
        } else {
            let err = std::io::Error::last_os_error();
            if let Some(reason) = err.raw_os_error().and_then(classify_linux_reflink_errno) {
                *fallback_reason = Some(reason);
                true
            } else {
                return Err(GitError::CloneFailed {
                    src: src_display.to_path_buf(),
                    dst: dst_display.to_path_buf(),
                    source: err,
                });
            }
        }
    } else {
        true
    };
    #[cfg(not(target_os = "linux"))]
    let needs_copy = {
        let _ = mode;
        true
    };

    if needs_copy {
        std::io::copy(&mut src_file, &mut dst_file)
            .map_err(|s| GitError::io_path(dst_display, s))?;
    }

    stat::fchmod(&dst_file, src_mode).map_err(|e| io_errno(dst_display, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_guard::{make_tree_readonly, remove_tree_force};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    #[test]
    fn linux_reflink_errno_classification_handles_enotty_and_non_fallback_errors() {
        assert_eq!(
            classify_linux_reflink_errno(libc::EXDEV),
            Some(CopyFallbackReason::CrossDevice)
        );
        for code in [
            libc::ENOTTY,
            libc::EOPNOTSUPP,
            libc::ENOTSUP,
            libc::EINVAL,
            libc::ENOSYS,
            libc::EPERM,
            libc::EACCES,
        ] {
            assert_eq!(
                classify_linux_reflink_errno(code),
                Some(CopyFallbackReason::ReflinkUnsupported),
                "errno {code} must fall back to copy"
            );
        }
        assert_eq!(classify_linux_reflink_errno(libc::EIO), None);
    }

    #[test]
    fn descriptor_pinned_recursive_copy_preserves_symlinks_without_following() {
        let tmp = TempDir::new().expect("tempdir");
        let src = tmp.path().join("base");
        let ws_root = tmp.path().join("workspaces");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/file.txt"), b"hello").unwrap();
        symlink("/nonexistent/outside", src.join("dangling-link")).unwrap();
        make_tree_readonly(&src).unwrap();

        let opts = ProvisionOptions::new(&ws_root);
        let res = provision_with_cloner(
            &src,
            &ws_root.join("lane/output/cloned"),
            &opts,
            |pinned_src, pinned_dst| {
                recursive_copy_tree_at(pinned_src, pinned_dst)?;
                Ok(CloneStrategy::RecursiveCopy {
                    reason: CopyFallbackReason::PlatformUnsupported,
                })
            },
        )
        .expect("descriptor-pinned recursive copy succeeds");

        let link_meta = fs::symlink_metadata(res.destination.join("dangling-link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(res.destination.join("dangling-link")).unwrap(),
            PathBuf::from("/nonexistent/outside")
        );
        assert_eq!(
            fs::read(res.destination.join("sub/file.txt")).unwrap(),
            b"hello"
        );

        let _ = remove_tree_force(&src);
    }

    #[test]
    fn provision_with_cloner_cleans_partial_via_pinned_parent_without_touching_external_symlink() {
        let tmp = TempDir::new().expect("tempdir");
        let base = tmp.path().join("base");
        let workspaces_root = tmp.path().join("workspaces");
        let external = tmp.path().join("external");
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::write(base.join("sub/data.txt"), b"original").unwrap();
        fs::create_dir(&external).unwrap();
        let sentinel = external.join("keep.txt");
        fs::write(&sentinel, b"external intact").unwrap();
        make_tree_readonly(&base).unwrap();

        let opts = ProvisionOptions::new(&workspaces_root);
        let fail_dst = workspaces_root.join("lane/output/fail-lane");
        let err = provision_with_cloner(&base, &fail_dst, &opts, |_s, d| {
            fs::create_dir(&d.full_path).unwrap();
            fs::write(d.full_path.join("partial.txt"), b"half").unwrap();
            symlink(&external, d.full_path.join("ext-link")).unwrap();
            Err(GitError::CloneFailed {
                src: base.clone(),
                dst: d.full_path.clone(),
                source: std::io::Error::from_raw_os_error(libc::EIO),
            })
        })
        .unwrap_err();
        assert!(matches!(err, GitError::CloneFailed { .. }));
        assert!(!fail_dst.exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"external intact");

        let _ = remove_tree_force(&base);
    }

    #[test]
    fn mode_restoration_follows_the_pinned_parent_when_its_path_is_replaced() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("base");
        fs::create_dir(&base).unwrap();
        fs::write(base.join("file"), b"payload").unwrap();
        make_tree_readonly(&base).unwrap();
        let root = tmp.path().join("workspaces");
        let (parent, moved) = (root.join("lane"), root.join("moved"));

        let opts = ProvisionOptions::new(&root);
        provision_with_cloner(&base, &parent.join("ws"), &opts, |src, dst| {
            recursive_copy_tree_at(src, dst)?;
            fs::rename(&parent, &moved).unwrap();
            fs::create_dir_all(parent.join("ws")).unwrap();
            fs::write(parent.join("ws/file"), b"decoy").unwrap();
            make_tree_readonly(&parent.join("ws")).unwrap();
            Ok(CloneStrategy::ApfsClonefile)
        })
        .unwrap();

        for (dir, write_bit) in [(&moved, 0o200), (&parent, 0)] {
            let file = fs::metadata(dir.join("ws/file")).unwrap();
            assert_eq!(file.permissions().mode() & 0o200, write_bit);
        }
        remove_tree_force(&base).unwrap();
        remove_tree_force(&parent).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_clone_fallbacks_cover_eperm_exdev_and_enotsup() {
        let cases = [
            (
                libc::EPERM,
                true,
                CloneFallbackReason::PermissionDenied,
                FallbackCloneMethod::SameUidClonefile,
            ),
            (
                libc::EXDEV,
                false,
                CloneFallbackReason::CrossDevice,
                FallbackCloneMethod::RecursiveCopy,
            ),
            (
                libc::ENOTSUP,
                false,
                CloneFallbackReason::NotSupported,
                FallbackCloneMethod::RecursiveCopy,
            ),
        ];
        for (raw_err, same_uid_fallback, reason, method) in cases {
            let tmp = TempDir::new().expect("tempdir");
            let base = tmp.path().join("base");
            let ws_root = tmp.path().join("workspaces");
            fs::create_dir(&base).unwrap();
            fs::write(base.join("a.txt"), b"payload").unwrap();

            let opts = ProvisionOptions::new(&ws_root);
            let res = provision_with_cloner(&base, &ws_root.join("ws"), &opts, |s, d| {
                clone_macos_with(s, d, |ps, pd, flags| {
                    if same_uid_fallback && flags & CLONE_NOOWNERCOPY == 0 {
                        recursive_copy_tree_at(ps, pd)
                            .map_err(|_| std::io::Error::other("copy failed"))
                    } else {
                        Err(std::io::Error::from_raw_os_error(raw_err))
                    }
                })
            })
            .expect("fallback succeeds");

            assert_eq!(
                res.strategy,
                CloneStrategy::SameUidMirrorFallback { reason, method }
            );
            assert_eq!(fs::read(res.destination.join("a.txt")).unwrap(), b"payload");
        }
    }
}
