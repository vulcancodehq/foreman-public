use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::sys::stat::{FileStat, fchmod, fstat};

use super::fs_trust::{
    LeafPolicy, is_trusted_ancestor_meta, open_dir_nofollow, open_unconfined, permissions, st_mode,
};
use super::{io_path, unsafe_path};
use crate::error::IpcError;
use crate::peer::current_euid;

/// Creates missing directories at `0700` and returns the canonical path. Resolves existing
/// ancestor aliases before validating the canonical ancestors. The leaf must be a non-symlink
/// owned by the current user, with no group or world write bits.
pub fn ensure_private_dir_tree(dir: &Path) -> Result<PathBuf, IpcError> {
    let path = resolve_private_tree_path(dir)?;
    open_unconfined(&path, Some(current_euid()), LeafPolicy::PrivateTree).map(|(_, path)| path)
}

fn resolve_private_tree_path(dir: &Path) -> Result<PathBuf, IpcError> {
    let absolute = std::path::absolute(dir).map_err(|err| io_path(dir, err))?;
    if absolute.ends_with("..") {
        return fs::canonicalize(&absolute).map_err(|err| io_path(dir, err));
    }

    let parent = absolute.parent().unwrap_or(&absolute);
    for prefix in parent.ancestors() {
        match fs::canonicalize(prefix) {
            Ok(resolved) => {
                let tail = absolute
                    .strip_prefix(prefix)
                    .map_err(|_| unsafe_path(dir, "invalid directory prefix"))?;
                if tail
                    .components()
                    .any(|component| component == Component::ParentDir)
                {
                    return Err(io_path(dir, Errno::ENOENT));
                }
                return Ok(resolved.join(tail));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_path(prefix, err)),
        }
    }
    Err(io_path(dir, Errno::ENOENT))
}

/// Creates missing directories at `0755` and ensures the leaf is traversable.
/// Accepts existing parent permissions and root-owned ancestor symlinks.
pub fn ensure_traversable_dir_tree(dir: &Path) -> Result<(), IpcError> {
    open_unconfined(dir, Some(current_euid()), LeafPolicy::Traversable).map(drop)
}

/// Uses the ancestor policy of [`ensure_traversable_dir_tree`] and limits the
/// current user's leaf to mode `0700`.
pub fn ensure_private_leaf_dir_tree(dir: &Path) -> Result<(), IpcError> {
    open_unconfined(dir, Some(current_euid()), LeafPolicy::PrivateLeaf).map(drop)
}

/// Verifies every strict ancestor above an already-canonical path.
pub fn verify_trusted_ancestors(
    canonical_dir: &Path,
    allowed_uid: Option<u32>,
) -> Result<(), IpcError> {
    for anc in canonical_dir.ancestors().skip(1) {
        let meta = std::fs::symlink_metadata(anc).map_err(|e| io_path(anc, e))?;
        if !meta.is_dir() {
            return Err(unsafe_path(anc, "ancestor path is not a directory"));
        }
        if !is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), allowed_uid) {
            return Err(unsafe_path(
                anc,
                "untrusted ancestor ownership or permissions",
            ));
        }
    }
    Ok(())
}

pub(super) fn traversable_mode(
    dir: &Path,
    st: &FileStat,
    allow_widen: bool,
    allow_sticky: bool,
) -> Result<Option<u32>, IpcError> {
    let mode = st_mode(st) & 0o7777;
    if st.st_uid != current_euid() && st.st_uid != 0 {
        return Err(unsafe_path(dir, "shared directory has untrusted owner"));
    }
    if mode & 0o022 != 0 && !(allow_sticky && mode & 0o1000 != 0) {
        return Err(unsafe_path(dir, "shared directory is group/world-writable"));
    }
    if st.st_uid == 0 {
        if mode & 0o011 == 0 {
            return Err(unsafe_path(
                dir,
                "root-owned shared directory is not traversable",
            ));
        }
        return Ok(None);
    }
    Ok((allow_widen && mode & 0o011 != 0o011).then_some((mode & !0o022) | 0o755))
}

/// Checks ownership and permissions of the leaf. An owned, non-root directory's permissions can
/// be widened when requested. A writable shared directory is allowed only with the sticky bit.
pub fn ensure_owned_dir_traversable(
    dir: &Path,
    allow_widen: bool,
    allow_sticky: bool,
) -> Result<(), IpcError> {
    let fd = open_dir_nofollow(dir)?;
    let st = fstat(&fd).map_err(|e| io_path(dir, e))?;
    if let Some(mode) = traversable_mode(dir, &st, allow_widen, allow_sticky)? {
        fchmod(&fd, permissions(mode)).map_err(|e| io_path(dir, e))?;
    }
    Ok(())
}
