use std::ffi::CString;
use std::path::PathBuf;

use nix::unistd::{Gid, Uid, User, setegid, seteuid, setgid, setuid};
#[cfg(not(target_os = "macos"))]
use nix::unistd::{getgroups, setgroups};

use super::syscall;
use crate::error::IpcError;
use crate::peer::{current_egid, current_euid, current_gid, current_uid};

/// Resolved non-root OS user target for directory ownership and permanent privilege drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

impl TargetUser {
    /// Resolves `name` via the OS user database and rejects uid 0 (root).
    pub fn resolve(name: &str) -> Result<Self, IpcError> {
        if name.is_empty() || name.contains('\0') {
            return Err(IpcError::UserNotFound(name.to_owned()));
        }
        let user = User::from_name(name)
            .map_err(|source| IpcError::UserLookup {
                user: name.to_owned(),
                source,
            })?
            .ok_or_else(|| IpcError::UserNotFound(name.to_owned()))?;
        let uid = user.uid.as_raw();
        if uid == 0 {
            return Err(IpcError::RootTargetForbidden);
        }
        Ok(Self {
            name: user.name,
            uid,
            gid: user.gid.as_raw(),
            home: user.dir,
        })
    }
}

/// Outcome of [`drop_privileges_permanently`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeDropOutcome {
    Dropped,
    AlreadyTarget,
}

fn init_user_groups(target: &TargetUser) -> Result<(), IpcError> {
    let user = CString::new(target.name.as_str())
        .map_err(|_| IpcError::UserNotFound(target.name.clone()))?;
    #[cfg(target_os = "macos")]
    // SAFETY: Nix omits group mutation on Apple targets. The username is NUL-terminated
    // and this process-wide syscall runs during single-threaded startup.
    let result = nix::errno::Errno::result(unsafe {
        libc::initgroups(user.as_ptr(), target.gid.cast_signed())
    })
    .map(drop);
    #[cfg(not(target_os = "macos"))]
    let result = nix::unistd::initgroups(&user, Gid::from_raw(target.gid));
    result.map_err(syscall("initgroups"))
}

#[cfg(target_os = "macos")]
fn getgroups() -> nix::Result<Vec<libc::gid_t>> {
    use nix::errno::Errno;

    // SAFETY: Passing zero asks Darwin for the group count without writing to the pointer.
    let count = Errno::result(unsafe { libc::getgroups(0, std::ptr::null_mut()) })?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut groups = vec![0; count as usize];
    // SAFETY: The buffer is writable for exactly count group IDs.
    let actual = Errno::result(unsafe { libc::getgroups(count, groups.as_mut_ptr()) })?;
    groups.truncate(actual as usize);
    Ok(groups)
}

#[cfg(target_os = "macos")]
fn setgroups(groups: &[libc::gid_t]) -> nix::Result<()> {
    use nix::errno::Errno;

    let count = i32::try_from(groups.len()).map_err(|_| Errno::EINVAL)?;
    let dummy: libc::gid_t = 0;
    let ptr = if groups.is_empty() {
        &dummy
    } else {
        groups.as_ptr()
    };
    // SAFETY: The pointer is valid for count group IDs, including the zero-count case.
    Errno::result(unsafe { libc::setgroups(count, ptr) }).map(drop)
}

struct EffectiveCredGuard {
    egid: Gid,
    #[cfg(target_os = "macos")]
    groups: Vec<libc::gid_t>,
    #[cfg(not(target_os = "macos"))]
    groups: Vec<Gid>,
}

impl Drop for EffectiveCredGuard {
    fn drop(&mut self) {
        let restored = seteuid(Uid::from_raw(0))
            .map_err(syscall("seteuid restore"))
            .and_then(|()| setgroups(&self.groups).map_err(syscall("setgroups")))
            .and_then(|()| setegid(self.egid).map_err(syscall("setegid restore")));
        if let Err(err) = restored {
            eprintln!("foreman-ipc: fatal: failed to restore effective credentials: {err}");
            std::process::abort();
        }
    }
}

pub(super) fn with_effective_target_creds<T>(
    target: &TargetUser,
    f: impl FnOnce() -> Result<T, IpcError>,
) -> Result<T, IpcError> {
    if target.uid == 0 {
        return Err(IpcError::RootTargetForbidden);
    }
    let euid = current_euid();
    if euid != 0 {
        return Err(IpcError::NotRoot {
            euid,
            target_uid: target.uid,
        });
    }
    let egid = Gid::effective();
    let groups = getgroups().map_err(syscall("getgroups"))?;
    init_user_groups(target)?;
    let _guard = EffectiveCredGuard { egid, groups };
    setegid(Gid::from_raw(target.gid)).map_err(syscall("setegid"))?;
    seteuid(Uid::from_raw(target.uid)).map_err(syscall("seteuid"))?;
    f()
}

fn verify_no_privilege_escalation(target_gid: u32) -> Result<(), IpcError> {
    if seteuid(Uid::from_raw(0)).is_ok() || (target_gid != 0 && setegid(Gid::from_raw(0)).is_ok()) {
        return Err(IpcError::PrivilegeEscalationStillPossible);
    }
    Ok(())
}

/// Permanently drops root privileges to `target` before starting a multi-threaded Tokio runtime.
pub fn drop_privileges_permanently(target: &TargetUser) -> Result<PrivilegeDropOutcome, IpcError> {
    if target.uid == 0 {
        return Err(IpcError::RootTargetForbidden);
    }
    let (euid, uid, egid, gid) = (current_euid(), current_uid(), current_egid(), current_gid());
    if euid != 0 {
        if (euid, uid, egid, gid) == (target.uid, target.uid, target.gid, target.gid) {
            verify_no_privilege_escalation(target.gid)?;
            return Ok(PrivilegeDropOutcome::AlreadyTarget);
        }
        return Err(IpcError::NotRoot {
            euid,
            target_uid: target.uid,
        });
    }

    init_user_groups(target)?;

    setgid(Gid::from_raw(target.gid)).map_err(syscall("setgid"))?;
    setuid(Uid::from_raw(target.uid)).map_err(syscall("setuid"))?;

    let actual = (current_euid(), current_uid(), current_egid(), current_gid());
    if actual != (target.uid, target.uid, target.gid, target.gid) {
        return Err(IpcError::PrivilegeDropVerification {
            expected_uid: target.uid,
            expected_gid: target.gid,
            actual,
        });
    }
    verify_no_privilege_escalation(target.gid)?;
    crate::daemon::set_private_umask();
    Ok(PrivilegeDropOutcome::Dropped)
}
