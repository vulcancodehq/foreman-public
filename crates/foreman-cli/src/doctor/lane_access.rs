#[cfg(target_os = "linux")]
#[path = "lane_access/linux.rs"]
mod acl;
#[cfg(target_os = "macos")]
#[path = "lane_access/macos.rs"]
mod acl;

use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_protocol::fs::{is_trusted_ancestor_meta, is_trusted_test_dir};
#[cfg(target_os = "linux")]
use nix::unistd::getgrouplist;
use nix::unistd::{Gid, Uid, User};
use serde_json::Value;

use super::{BoundedCmdOutput, CheckStatus, DoctorCheck, check};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Access {
    Search,
    TrustedSearch,
    ReadAndSearch,
}

impl Access {
    fn bits(self) -> u8 {
        match self {
            Self::Search | Self::TrustedSearch => 0o1,
            Self::ReadAndSearch => 0o5,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Search | Self::TrustedSearch => "traverse to",
            Self::ReadAndSearch => "read",
        }
    }
}

pub(super) struct LaneIdentity {
    uid: u32,
    #[cfg(target_os = "linux")]
    groups: Vec<Gid>,
    #[cfg(target_os = "macos")]
    gid: Gid,
    #[cfg(target_os = "macos")]
    uuid: acl::Uuid,
}

impl LaneIdentity {
    fn mode_access(&self, meta: &Metadata, wanted: u8) -> io::Result<bool> {
        let shift = if self.uid == meta.uid() {
            6
        } else if self.in_group(meta.gid())? {
            3
        } else {
            0
        };
        Ok((meta.mode() >> shift) & u32::from(wanted) == u32::from(wanted))
    }

    fn in_group(&self, gid: u32) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        return Ok(self.groups.contains(&Gid::from_raw(gid)));
        #[cfg(target_os = "macos")]
        {
            if self.gid.as_raw() == gid {
                return Ok(true);
            }
            acl::in_group(&self.uuid, gid)
        }
    }
}

pub(super) fn lookup_lane(name: &str) -> io::Result<Option<LaneIdentity>> {
    let Some(user) = User::from_name(name)? else {
        return Ok(None);
    };
    let uid = user.uid.as_raw();
    #[cfg(target_os = "linux")]
    let groups = getgrouplist(&CString::new(user.name)?, user.gid)?;
    Ok(Some(LaneIdentity {
        uid,
        #[cfg(target_os = "linux")]
        groups,
        #[cfg(target_os = "macos")]
        gid: user.gid,
        #[cfg(target_os = "macos")]
        uuid: acl::user_uuid(uid)?,
    }))
}

pub(super) fn probe_stop_signal_sudo(
    user: &str,
    timeout: Duration,
    run: impl FnOnce(&str, &[&str], Duration) -> io::Result<BoundedCmdOutput>,
) -> bool {
    run(
        "/usr/bin/sudo",
        &[
            "-n",
            "-u",
            user,
            "--",
            "/usr/bin/env",
            "--",
            "/bin/kill",
            "-l",
        ],
        timeout,
    )
    .is_ok_and(|out| out.status_ok)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PathAccess {
    Accessible,
    Inaccessible,
    UntrustedAncestor(PathBuf),
    UntrustedHomeAncestor(PathBuf),
}

pub(super) fn check_path_access(lane: &LaneIdentity, root: &LaneRoot) -> PathAccess {
    check_path_access_with_home(lane, root, |uid| {
        User::from_uid(uid).ok().flatten().map(|user| user.dir)
    })
}

fn check_path_access_with_home(
    lane: &LaneIdentity,
    root: &LaneRoot,
    owner_home: impl FnOnce(Uid) -> Option<PathBuf>,
) -> PathAccess {
    let Ok(canonical) = fs::canonicalize(&root.path) else {
        return PathAccess::Inaccessible;
    };
    let permits = |dir: &Path, access: Access| {
        fs::metadata(dir).is_ok_and(|meta| {
            meta.is_dir() && acl::permits(dir, &meta, lane, access.bits()).unwrap_or(false)
        })
    };
    if !permits(&canonical, root.access)
        || !canonical
            .ancestors()
            .skip(1)
            .chain(
                root.path
                    .ancestors()
                    .skip(1)
                    .filter(|dir| !canonical.starts_with(dir)),
            )
            .all(|dir| permits(dir, Access::Search))
    {
        return PathAccess::Inaccessible;
    }
    if root.access == Access::TrustedSearch {
        check_workspace_ancestors(&canonical, lane.uid, owner_home)
    } else {
        PathAccess::Accessible
    }
}

fn check_workspace_ancestors(
    canonical: &Path,
    lane_uid: u32,
    owner_home: impl FnOnce(Uid) -> Option<PathBuf>,
) -> PathAccess {
    let ancestors: Vec<_> = canonical.ancestors().collect();
    for dir in ancestors.into_iter().rev() {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return PathAccess::Inaccessible;
        };
        if !meta.is_dir() {
            return PathAccess::Inaccessible;
        }
        if dir != canonical && is_trusted_test_dir(meta.dev(), meta.ino()) {
            continue;
        }
        if !is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), Some(lane_uid)) {
            let home = owner_home(Uid::from_raw(meta.uid()));
            return if home.is_some_and(|home| is_in_owner_home(dir, home)) {
                PathAccess::UntrustedHomeAncestor(dir.to_path_buf())
            } else {
                PathAccess::UntrustedAncestor(dir.to_path_buf())
            };
        }
    }
    PathAccess::Accessible
}

fn is_in_owner_home(dir: &Path, home: PathBuf) -> bool {
    if !home.is_absolute() {
        return false;
    }
    let home = home.canonicalize().unwrap_or(home);
    home != Path::new("/")
        && dir.starts_with(&home)
        && !home
            .symlink_metadata()
            .is_ok_and(|meta| is_trusted_test_dir(meta.dev(), meta.ino()))
}

pub(super) struct LaneRoot {
    path: PathBuf,
    access: Access,
}

fn lane_roots(status: &Value) -> Vec<LaneRoot> {
    let mut roots = BTreeSet::new();
    for (field, child) in [
        ("workspaces_dir", None),
        ("mirrors_dir", Some("mirrors")),
        ("bases_dir", Some("bases")),
    ] {
        let Some(path) = status
            .get(field)
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(path);
        if let Some(child) = child {
            roots.insert((path.join(child), Access::ReadAndSearch));
            roots.insert((path, Access::ReadAndSearch));
        } else {
            roots.insert((path, Access::TrustedSearch));
        }
    }
    roots
        .into_iter()
        .map(|(path, access)| LaneRoot { path, access })
        .collect()
}

const SUDO_REPAIR: &str = "NOPASSWD: SETENV: /usr/bin/env";
const ACCESS_REPAIR: &str = "keep mirrors_root, bases_root and workspaces_root outside any home directory the lane users cannot traverse, then restart foremand so it grants them read access";

fn workspace_ancestor_repair(access: PathAccess) -> Option<String> {
    match access {
        PathAccess::UntrustedHomeAncestor(_) => Some(
            "move workspaces_root to a root-owned shared directory outside any user home directory"
                .to_owned(),
        ),
        PathAccess::UntrustedAncestor(dir) => {
            let owner = if cfg!(target_os = "macos") {
                "root:wheel"
            } else {
                "root:root"
            };
            Some(format!(
                "set ownership of {} to {owner} and mode to 0755 on this directory only",
                dir.display()
            ))
        }
        PathAccess::Accessible | PathAccess::Inaccessible => None,
    }
}

fn configured_lanes(status: Option<&Value>) -> Result<(&Value, &[Value]), DoctorCheck> {
    let Some(status) = status else {
        return Err(report(
            CheckStatus::Skip,
            "foremand status unavailable".to_owned(),
            None,
        ));
    };
    let Some(users) = status
        .get("lane_users")
        .and_then(Value::as_array)
        .filter(|u| !u.is_empty())
    else {
        return Err(report(
            CheckStatus::Skip,
            "lane identity is not restricted_users".to_owned(),
            None,
        ));
    };
    if users.len() > 2 {
        return Err(report(
            CheckStatus::Fail,
            "foremand reported more than two lane users".to_owned(),
            None,
        ));
    }
    Ok((status, users))
}

fn report(status: CheckStatus, detail: String, fix: Option<String>) -> DoctorCheck {
    check("filesystem", "lane_root_access", status, detail, fix)
}

pub(super) fn probe_lane_root_access(
    status: Option<&Value>,
    lookup: impl Fn(&str) -> io::Result<Option<LaneIdentity>>,
    ready: impl Fn(&str) -> bool,
    accessible: impl Fn(&LaneIdentity, &LaneRoot) -> PathAccess,
) -> DoctorCheck {
    let (status, users) = match configured_lanes(status) {
        Ok(configured) => configured,
        Err(finding) => return finding,
    };
    let roots = lane_roots(status);
    let mut failures = Vec::new();
    let mut checked = Vec::new();
    let mut fix = None;
    let mut untrusted_ancestor = None;
    for (index, user) in users.iter().enumerate() {
        let Some(user) = user
            .as_str()
            .filter(|name| foreman_runtime::validate_posix_username(name).is_ok())
        else {
            failures.push("invalid lane user in foremand status".to_owned());
            continue;
        };
        if checked.contains(&user) {
            continue;
        }
        let lane = match lookup(user) {
            Ok(Some(lane)) => lane,
            Ok(None) if index == 1 => continue,
            Ok(None) => {
                failures.push(format!("required lane user {user} does not exist"));
                continue;
            }
            Err(err) => {
                failures.push(format!("cannot resolve lane user {user}: {err}"));
                continue;
            }
        };
        checked.push(user);
        if !ready(user) {
            failures.push(format!(
                "cannot run the stop-signal helper as {user} with sudo -n"
            ));
            fix.get_or_insert_with(|| {
                format!("add the sudoers rule <founder> ALL = ({user}) {SUDO_REPAIR}")
            });
        }
        for root in &roots {
            let access = accessible(&lane, root);
            match &access {
                PathAccess::Accessible => {}
                PathAccess::Inaccessible => {
                    failures.push(format!(
                        "{user} cannot {} {}",
                        root.access.verb(),
                        root.path.display()
                    ));
                    fix.get_or_insert_with(|| ACCESS_REPAIR.to_owned());
                }
                PathAccess::UntrustedAncestor(ancestor)
                | PathAccess::UntrustedHomeAncestor(ancestor) => {
                    failures.push(format!(
                        "workspaces_dir {} has an untrusted path component {} for {user}",
                        root.path.display(),
                        ancestor.display()
                    ));
                    untrusted_ancestor.get_or_insert(access);
                }
            }
        }
    }
    if failures.is_empty() {
        report(
            CheckStatus::Pass,
            format!(
                "{} can run the stop-signal helper, traverse to workspaces_dir and read mirrors_dir and bases_dir and their code directories",
                checked.join(", ")
            ),
            None,
        )
    } else {
        let fix = fix.or_else(|| untrusted_ancestor.and_then(workspace_ancestor_repair));
        report(CheckStatus::Fail, failures.join("; "), fix)
    }
}

#[cfg(test)]
#[path = "../../tests/integration/doctor_lane_access.rs"]
mod tests;
