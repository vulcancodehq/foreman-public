use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use foreman_git::path_guard::open_child_dir;
use foreman_protocol::LaneAccount;
use foreman_runtime::validate_posix_username;
use nix::errno::Errno;
use nix::unistd;
use uuid::Uuid;

use crate::config::map_ipc_dir_err;
use crate::error::{ForemandError, ForemandResult};

pub(super) fn open_dir_nofollow(path: &Path) -> ForemandResult<fs::File> {
    foreman_ipc::open_dir_nofollow(path)
        .map(fs::File::from)
        .map_err(|e| map_ipc_dir_err(e, "workspace"))
}

pub(super) fn ws_err(reason: impl Into<String>) -> ForemandError {
    ForemandError::WorkspaceProvision {
        reason: reason.into(),
    }
}
pub(super) fn io_path(path: &Path, source: io::Error) -> ForemandError {
    ForemandError::IoPath {
        path: path.to_path_buf(),
        source,
    }
}
pub(super) fn create_err(path: &Path, err: Errno) -> ForemandError {
    let source = io_path(path, err.into());
    if err == Errno::EEXIST {
        ForemandError::WorkspaceEntryExists(Box::new(source))
    } else {
        source
    }
}
pub(super) fn errno_err(op: &str, path: &Path, err: Errno) -> ForemandError {
    ws_err(format!(
        "{op}({}): {}",
        path.display(),
        io::Error::from(err)
    ))
}
pub(super) fn path_utf8(path: &Path) -> ForemandResult<&str> {
    path.to_str()
        .ok_or_else(|| ws_err(format!("non-UTF-8 path {}", path.display())))
}
pub(super) fn normalize_lexical(path: &Path) -> PathBuf {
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

pub(super) fn clean_abs_utf8(path: &Path) -> ForemandResult<&str> {
    if !is_clean_abs_path(path) {
        return Err(ws_err(format!("unsafe lane path {}", path.display())));
    }
    path_utf8(path)
}

pub(super) fn plain_lane_name(name: &str) -> ForemandResult<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ws_err(format!("unsafe lane file name {name:?}")));
    }
    Ok(name)
}

/// The partition of `workspaces_root` that holds `account`'s workspaces.
pub fn account_dir(account: LaneAccount) -> &'static str {
    match account {
        LaneAccount::Primary => "primary",
        LaneAccount::Routed => "routed",
    }
}

pub(crate) fn lane_tmp_prefix(attempt_id: Uuid) -> String {
    format!(".{:06x}", attempt_id.as_u128() >> 104)
}

fn is_dotted_hex(bytes: &[u8], digits: usize) -> bool {
    bytes.strip_prefix(b".").is_some_and(|hex| {
        hex.len() == digits && hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(crate) fn is_lane_tmp_name(name: &OsStr) -> bool {
    is_dotted_hex(name.as_bytes(), 8)
}

pub(super) fn is_lane_tmp_prefix(prefix: &str) -> bool {
    is_dotted_hex(prefix.as_bytes(), 6)
}

/// Validates that `target_user` is a valid non-root POSIX username.
pub fn validate_restricted_target_user(user: &str) -> ForemandResult<()> {
    validate_posix_username(user).map_err(|e| ForemandError::LaneIdentity {
        reason: format!("invalid user {user:?}: {e}"),
    })?;
    if user.eq_ignore_ascii_case("root") {
        return Err(ForemandError::LaneIdentity {
            reason: "refusing restricted op as root".into(),
        });
    }
    Ok(())
}

fn validate_lane_uid(user: &str, uid: u32, euid: u32) -> ForemandResult<u32> {
    if uid == 0 || uid == euid {
        return Err(ForemandError::LaneIdentity {
            reason: format!("lane user {user:?} has forbidden uid {uid}"),
        });
    }
    Ok(uid)
}

pub(super) fn resolve_restricted_user_uid_gid(user: &str) -> ForemandResult<(u32, u32)> {
    validate_restricted_target_user(user)?;
    let euid = unistd::geteuid().as_raw();
    let u = nix::unistd::User::from_name(user)
        .map_err(|e| ForemandError::LaneIdentity {
            reason: format!("lookup {user:?}: {e}"),
        })?
        .ok_or_else(|| ForemandError::LaneIdentity {
            reason: format!("OS user {user:?} missing"),
        })?;
    let uid = validate_lane_uid(user, u.uid.as_raw(), euid)?;
    Ok((uid, u.gid.as_raw()))
}

pub(super) fn is_clean_abs_path(p: &Path) -> bool {
    p.is_absolute()
        && !p.as_os_str().as_bytes().contains(&0)
        && !p
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

pub(super) fn account_relative<'a>(root: &Path, path: &'a Path) -> ForemandResult<&'a Path> {
    strip_from_roots(path, root, None).ok_or_else(|| ws_err("path outside account"))
}

pub(super) fn strip_from_roots<'a>(
    ws: &'a Path,
    canon_root: &Path,
    raw_root: Option<&Path>,
) -> Option<&'a Path> {
    if !is_clean_abs_path(ws) {
        return None;
    }
    let rel = ws
        .strip_prefix(canon_root)
        .ok()
        .or_else(|| raw_root.and_then(|r| ws.strip_prefix(r).ok()))?;
    if rel.as_os_str().is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(rel)
}

pub(super) fn resolve_workspace_rel<'a>(ws: &'a Path, root: &Path) -> Option<(PathBuf, &'a Path)> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let raw_root = normalize_lexical(root);
    let rel = strip_from_roots(ws, &canon_root, Some(&raw_root))?;
    Some((canon_root, rel))
}

pub(super) fn open_pinned_subpath(root: &Path, rel: &Path) -> Result<OwnedFd, io::Error> {
    let root_file = open_dir_nofollow(root).map_err(|e| match e {
        ForemandError::IoPath { source, .. } => source,
        other => io::Error::other(other.to_string()),
    })?;
    open_subpath(root_file.into(), rel)
}

pub(super) fn open_subpath(mut fd: OwnedFd, rel: &Path) -> io::Result<OwnedFd> {
    for name in rel.iter() {
        fd = open_child_dir(fd, name)?;
    }
    Ok(fd)
}

pub(super) fn grant_uid(
    user: &str,
    optional: bool,
    lookup: Result<Option<u32>, foreman_ipc::IpcError>,
) -> ForemandResult<Option<u32>> {
    let Some(uid) = lookup.map_err(|err| ForemandError::LaneIdentity {
        reason: format!("lookup {user:?}: {err}"),
    })?
    else {
        if optional {
            return Ok(None);
        }
        return Err(ForemandError::LaneIdentity {
            reason: format!("OS user {user:?} missing"),
        });
    };
    Ok(Some(validate_lane_uid(
        user,
        uid,
        unistd::geteuid().as_raw(),
    )?))
}
