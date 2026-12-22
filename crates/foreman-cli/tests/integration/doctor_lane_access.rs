use std::cell::RefCell;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use serde_json::json;

use super::*;

fn identity(uid: u32) -> LaneIdentity {
    LaneIdentity {
        uid,
        #[cfg(target_os = "linux")]
        groups: vec![Gid::from_raw(1000)],
        #[cfg(target_os = "macos")]
        gid: Gid::from_raw(1000),
        #[cfg(target_os = "macos")]
        uuid: [0; 16],
    }
}

fn current_identity() -> LaneIdentity {
    let uid = nix::unistd::geteuid().as_raw();
    let lane = identity(uid);
    #[cfg(target_os = "macos")]
    let lane = LaneIdentity {
        uuid: acl::user_uuid(uid).unwrap(),
        ..lane
    };
    lane
}

#[test]
fn restricted_doctor_probes_sudo_once_per_installed_account_and_checks_each_required_path() {
    use CheckStatus::{Fail, Pass, Skip};
    for (users, primary, routed, sudo, inaccessible, expected, probed) in [
        (
            vec!["primary", "routed", "unexpected"],
            true,
            true,
            true,
            None,
            Fail,
            vec![],
        ),
        (vec![], true, true, true, None, Skip, vec![]),
        (
            vec!["primary", "routed"],
            true,
            false,
            true,
            None,
            Pass,
            vec!["primary"],
        ),
        (
            vec!["primary", "primary"],
            true,
            false,
            true,
            None,
            Pass,
            vec!["primary"],
        ),
        (
            vec!["primary", "routed"],
            false,
            true,
            true,
            None,
            Fail,
            vec!["routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            false,
            None,
            Fail,
            vec!["primary", "routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            true,
            Some("/srv/work"),
            Fail,
            vec!["primary", "routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            true,
            Some("/srv/git"),
            Fail,
            vec!["primary", "routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            true,
            Some("/srv/git/mirrors"),
            Fail,
            vec!["primary", "routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            true,
            Some("/srv/git/bases"),
            Fail,
            vec!["primary", "routed"],
        ),
        (
            vec!["primary", "routed"],
            true,
            true,
            true,
            None,
            Pass,
            vec!["primary", "routed"],
        ),
    ] {
        let status = json!({
            "lane_users": users, "workspaces_dir": "/srv/work", "mirrors_dir": "/srv/git", "bases_dir": "/srv/git",
        });
        let calls = RefCell::new(Vec::new());
        let result = probe_lane_root_access(
            Some(&status),
            |user| {
                Ok(match user {
                    "primary" if primary => Some(identity(1001)),
                    "routed" if routed => Some(identity(1002)),
                    _ => None,
                })
            },
            |user| {
                calls.borrow_mut().push(user.to_owned());
                probe_stop_signal_sudo(user, Duration::ZERO, |program, args, _| {
                    assert_eq!(program, "/usr/bin/sudo");
                    assert_eq!(
                        args,
                        [
                            "-n",
                            "-u",
                            user,
                            "--",
                            "/usr/bin/env",
                            "--",
                            "/bin/kill",
                            "-l"
                        ]
                    );
                    let status_ok = user != "routed" || sudo;
                    Ok(BoundedCmdOutput {
                        status_ok,
                        code: i32::from(!status_ok),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                })
            },
            |user, root| {
                if user.uid == 1002 && inaccessible.is_some_and(|path| root.path == Path::new(path))
                {
                    PathAccess::Inaccessible
                } else {
                    PathAccess::Accessible
                }
            },
        );
        assert_eq!(calls.into_inner(), probed);
        assert_eq!(result.status, expected, "{}", result.detail);
        assert_eq!(
            super::super::DoctorReport::from_checks(true, vec![result]).ok,
            expected != Fail
        );
    }
    let status = json!({"lane_users": ["primary", "routed"]});
    let result = probe_lane_root_access(
        Some(&status),
        |user| {
            if user == "primary" {
                Ok(Some(identity(1001)))
            } else {
                Err(io::Error::other("lookup failed"))
            }
        },
        |_| true,
        |_, _| PathAccess::Accessible,
    );
    assert_eq!(result.status, Fail);
}

#[test]
fn restricted_doctor_requires_trusted_workspace_ancestors() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap().join("shared");
    let workspaces = parent.join("workspaces");
    let mirrors = workspaces.join("mirrors");
    fs::create_dir_all(&mirrors).unwrap();
    fs::set_permissions(&mirrors, fs::Permissions::from_mode(0o755)).unwrap();
    let alias = tmp.path().join("workspace-link");
    symlink(&workspaces, &alias).unwrap();
    let status = json!({"lane_users": ["primary"], "workspaces_dir": alias, "mirrors_dir": alias});
    let roots = lane_roots(&status);
    let workspace_root = roots
        .iter()
        .find(|r| r.access == Access::TrustedSearch)
        .unwrap();

    let uid = current_identity().uid;
    for (parent_mode, workspace_mode, expected) in [
        (0o755, 0o755, PathAccess::Accessible),
        (0o755, 0o700, PathAccess::Accessible),
        (0o755, 0o600, PathAccess::Inaccessible),
        (0o777, 0o600, PathAccess::Inaccessible),
        (
            0o755,
            0o777,
            PathAccess::UntrustedAncestor(workspaces.clone()),
        ),
        (0o777, 0o755, PathAccess::UntrustedAncestor(parent.clone())),
        (0o777, 0o777, PathAccess::UntrustedAncestor(parent.clone())),
    ] {
        fs::set_permissions(&parent, fs::Permissions::from_mode(parent_mode)).unwrap();
        fs::set_permissions(&workspaces, fs::Permissions::from_mode(workspace_mode)).unwrap();
        assert_eq!(
            check_path_access(&current_identity(), workspace_root),
            expected,
            "parent {parent_mode:o}, workspace {workspace_mode:o}, lane UID {uid}"
        );
        let result = probe_lane_root_access(
            Some(&status),
            |_| Ok(Some(current_identity())),
            |_| true,
            check_path_access,
        );
        let expected_status = if expected == PathAccess::Accessible {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        };
        assert_eq!(result.status, expected_status, "{}", result.detail);
        match expected {
            PathAccess::UntrustedAncestor(ancestor) => {
                let ancestor = ancestor.to_str().unwrap();
                let owner = if cfg!(target_os = "macos") {
                    "root:wheel"
                } else {
                    "root:root"
                };
                assert!(result.detail.contains(ancestor), "{}", result.detail);
                let fix = result.remediation.unwrap();
                assert!(
                    fix.contains(ancestor) && fix.contains(owner) && fix.contains("0755"),
                    "{fix}"
                );
            }
            PathAccess::Inaccessible => {
                assert_eq!(result.remediation.as_deref(), Some(ACCESS_REPAIR))
            }
            _ => {}
        }
    }
    if uid != 0 {
        let parent = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let other_uid = if uid == 1 { 2 } else { 1 };
        assert_eq!(
            check_workspace_ancestors(&workspaces, other_uid, |_| None),
            PathAccess::UntrustedAncestor(parent)
        );
    }
}

#[test]
fn restricted_doctor_recommends_relocation_for_untrusted_homes() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    let project = home.join("project");
    let workspaces = project.join("workspaces");
    fs::create_dir_all(&workspaces).unwrap();
    fs::set_permissions(&project, fs::Permissions::from_mode(0o777)).unwrap();
    let home_alias = tmp.path().join("home-link");
    symlink(&home, &home_alias).unwrap();
    let status = json!({"lane_users": ["primary"], "workspaces_dir": workspaces});
    let roots = lane_roots(&status);
    let access = |lane: &LaneIdentity, root: &LaneRoot| {
        check_path_access_with_home(lane, root, |uid| {
            assert_eq!(uid, nix::unistd::geteuid());
            Some(home_alias.clone())
        })
    };

    for (home_mode, ancestor) in [(0o777, &home), (0o755, &project)] {
        fs::set_permissions(&home, fs::Permissions::from_mode(home_mode)).unwrap();
        assert_eq!(
            access(&current_identity(), &roots[0]),
            PathAccess::UntrustedHomeAncestor(ancestor.clone())
        );
        let result = probe_lane_root_access(
            Some(&status),
            |_| Ok(Some(current_identity())),
            |_| true,
            access,
        );
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(result.detail.contains(ancestor.to_str().unwrap()));
        let fix = result.remediation.unwrap();
        assert!(
            fix.contains("move workspaces_root") && fix.contains("outside any user home directory"),
            "{fix}"
        );
        for unsafe_repair in ["root:wheel", "root:root", "0755", "chown"] {
            assert!(!fix.contains(unsafe_repair), "{fix}");
        }
    }
    assert!(!is_in_owner_home(&workspaces, std::env::temp_dir()));
    assert!(!is_in_owner_home(&workspaces, PathBuf::from("/")));
}

#[test]
fn restricted_doctor_keeps_sudo_and_access_repairs_ahead_of_trust_repairs() {
    let status = json!({
        "lane_users": ["primary"],
        "workspaces_dir": "/srv/foreman/workspaces",
        "mirrors_dir": "/srv/foreman/z-mirrors",
    });
    for (sudo_ready, code_accessible, expected_repair) in
        [(false, true, SUDO_REPAIR), (true, false, ACCESS_REPAIR)]
    {
        let result = probe_lane_root_access(
            Some(&status),
            |_| Ok(Some(identity(1001))),
            |_| sudo_ready,
            |_, root| match root.access {
                Access::TrustedSearch => PathAccess::UntrustedAncestor("/srv/foreman".into()),
                Access::ReadAndSearch if !code_accessible => PathAccess::Inaccessible,
                _ => PathAccess::Accessible,
            },
        );
        assert_eq!(result.status, CheckStatus::Fail);
        let fix = result.remediation.unwrap();
        assert!(fix.contains(expected_repair), "{fix}");
    }
}

#[test]
fn lane_path_access_is_independent_of_founder_write_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("shared");
    let git = parent.join("git");
    for child in ["mirrors", "bases"] {
        let path = git.join(child);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
    }
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let roots = lane_roots(&json!({"mirrors_dir": git, "bases_dir": git}));
    let lane = current_identity();
    assert_eq!(roots.len(), 3);
    for root in roots {
        assert_eq!(
            check_path_access(&lane, &root),
            PathAccess::Accessible,
            "{}",
            root.path.display()
        );
    }
}
