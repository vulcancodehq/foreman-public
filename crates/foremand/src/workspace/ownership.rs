use std::ffi::{CStr, OsStr};
use std::fs::{self, Permissions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use foreman_git::path_guard::{
    open_child_dir, open_single_link_file, openat_dir_nofollow, read_dir_names_at,
};
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{self, Mode};
use nix::unistd::{self, Gid, Uid};

use crate::error::ForemandResult;

use super::paths::{
    errno_err, io_path, normalize_lexical, open_dir_nofollow, open_pinned_subpath,
    resolve_workspace_rel, strip_from_roots, ws_err,
};

pub(super) fn verify_pinned_workspace_and_git(ws: &Path, root: &Path) -> Result<(), io::Error> {
    let Some((canon_root, rel)) = resolve_workspace_rel(ws, root) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "workspace {} is outside workspaces_root {}",
                ws.display(),
                root.display()
            ),
        ));
    };
    let ws_fd = open_pinned_subpath(&canon_root, rel)?;
    match stat::fstatat(&ws_fd, c".git", AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}/.git must be a non-symlink directory", ws.display()),
        )),
        Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn ensure_intermediate_dirs_traversable(ws: &Path, root: &Path) {
    let Some((cur, rel)) = resolve_workspace_rel(ws, root) else {
        return;
    };
    let euid = unistd::geteuid().as_raw();
    let Ok(mut fd) = open_dir_nofollow(&cur) else {
        return;
    };
    for name in rel.iter().take(rel.components().count().saturating_sub(1)) {
        if let Ok(meta) = fd.metadata()
            && meta.uid() == euid
        {
            let mode = meta.permissions().mode() & 0o7777;
            if (mode & 0o111) != 0o111 {
                let _ = fd.set_permissions(Permissions::from_mode(mode | 0o111));
            }
        }
        let Ok(next) = open_child_dir(&fd, name) else {
            break;
        };
        fd = fs::File::from(next);
    }
}

fn can_traverse(m: &fs::Metadata, uid: u32, gid: u32) -> bool {
    let mask = if m.uid() == uid {
        0o100
    } else if m.gid() == gid {
        0o010
    } else {
        0o001
    };
    (m.mode() & mask) != 0
}

pub(super) fn verify_ancestors_traversable(path: &Path, uid: u32, gid: u32) -> ForemandResult<()> {
    let Some(mut start) = path.parent() else {
        return Ok(());
    };
    while !start.as_os_str().is_empty() && !start.exists() {
        let Some(p) = start.parent() else { break };
        start = p;
    }
    let canon = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    for anc in canon.ancestors().filter(|a| !a.as_os_str().is_empty()) {
        let m = fs::metadata(anc).map_err(|e| ws_err(format!("stat {}: {e}", anc.display())))?;
        if !can_traverse(&m, uid, gid) {
            return Err(ws_err(format!(
                "ancestor {} not traversable",
                anc.display()
            )));
        }
    }
    Ok(())
}

/// Transfers ownership within `ws` after opening its path beneath `workspaces_root` without
/// following symlinks or allowing escapes. Symlinks within the tree are re-owned directly via
/// `fchownat(..., AT_SYMLINK_NOFOLLOW)`. Foreign owners, special files, and hardlinks are refused.
pub(super) fn chown_tree_pinned(
    ws: &Path,
    workspaces_root: &Path,
    uid: u32,
    gid: u32,
) -> ForemandResult<()> {
    let canon_root = fs::canonicalize(workspaces_root).map_err(|e| io_path(workspaces_root, e))?;
    let raw_root = normalize_lexical(workspaces_root);
    let rel = strip_from_roots(ws, &canon_root, Some(&raw_root)).ok_or_else(|| {
        ws_err(format!(
            "workspace {} escapes workspaces_root {}",
            ws.display(),
            workspaces_root.display()
        ))
    })?;
    let ws_fd = open_pinned_subpath(&canon_root, rel)
        .map_err(|e| ws_err(format!("open pinned {}: {e}", ws.display())))?;
    let ownership = Ownership {
        uid: Uid::from_raw(uid),
        gid: Gid::from_raw(gid),
        founder: unistd::geteuid(),
    };
    ownership.transfer_dir(&ws_fd, ws, true)
}

struct Ownership {
    uid: Uid,
    gid: Gid,
    founder: Uid,
}

impl Ownership {
    fn check(&self, owner: u32, kind: &str, path: &Path) -> ForemandResult<()> {
        if owner != self.founder.as_raw() && owner != self.uid.as_raw() {
            return Err(ws_err(format!(
                "refusing to chown foreign-owned {kind} {}",
                path.display()
            )));
        }
        Ok(())
    }

    fn transfer_dir(&self, dir: &OwnedFd, path: &Path, is_root: bool) -> ForemandResult<()> {
        let st = stat::fstat(dir).map_err(|e| errno_err("fstat", path, e))?;
        self.check(st.st_uid, "dir", path)?;
        for name in read_dir_names_at(dir, path)
            .map_err(|e| ws_err(format!("readdir({}): {e}", path.display())))?
        {
            let child = path.join(OsStr::from_bytes(name.as_bytes()));
            self.transfer_entry(dir, &name, &child)?;
        }
        let mode = if is_root {
            Mode::S_IRWXU
        } else {
            Mode::from_bits_truncate(st.st_mode & 0o777) | Mode::S_IRWXU
        };
        stat::fchmod(dir, mode).map_err(|e| errno_err("fchmod", path, e))?;
        unistd::fchown(dir, Some(self.uid), Some(self.gid))
            .map_err(|e| errno_err("fchown", path, e))
    }

    fn transfer_entry(&self, dir: &OwnedFd, name: &CStr, child: &Path) -> ForemandResult<()> {
        let st = stat::fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| errno_err("fstatat", child, e))?;
        match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                let sub = openat_dir_nofollow(dir, name, child)
                    .map_err(|e| ws_err(format!("openat({}): {e}", child.display())))?;
                self.transfer_dir(&sub, child, false)
            }
            libc::S_IFREG => self.transfer_file(dir, name, child),
            libc::S_IFLNK => {
                self.check(st.st_uid, "symlink", child)?;
                unistd::fchownat(
                    dir,
                    name,
                    Some(self.uid),
                    Some(self.gid),
                    AtFlags::AT_SYMLINK_NOFOLLOW,
                )
                .map_err(|e| errno_err("fchownat", child, e))
            }
            _ => Err(ws_err(format!("special file {}", child.display()))),
        }
    }

    fn transfer_file(&self, dir: &OwnedFd, name: &CStr, child: &Path) -> ForemandResult<()> {
        let (file, st) = open_single_link_file(dir, name)
            .map_err(|e| errno_err("open single-link file", child, e))?;
        self.check(st.st_uid, "file", child)?;
        unistd::fchown(&file, Some(self.uid), Some(self.gid))
            .map_err(|e| errno_err("fchown", child, e))?;
        let mode = Mode::from_bits_truncate(st.st_mode & 0o777) | Mode::S_IRUSR | Mode::S_IWUSR;
        stat::fchmod(&file, mode).map_err(|e| errno_err("fchmod", child, e))
    }
}
