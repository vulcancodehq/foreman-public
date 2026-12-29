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

fn sudo_probe(foremand: Option<&Path>) -> LaneSudoProbe<'_> {
    LaneSudoProbe {
        primary_user: Some("primary"),
        caches_dir: Some(Path::new("/srv/caches")),
        sandbox_profile: Some("(profile)".to_owned()),
        foremand,
        home_of: |_| Ok(Some("/Users/lane".into())),
        timeout: Duration::ZERO,
    }
}

/// Splits the arguments after `env --` into the credential wrapper and the lane cache directory.
fn probe_parts<'a>(args: &[&'a str]) -> (String, &'a str) {
    let locale = format!("LC_ALL={LANE_DEFAULT_LC_ALL}");
    let zdotdir = format!("ZDOTDIR={LANE_ZDOTDIR}");
    assert_eq!(args[..2], [locale.as_str(), zdotdir.as_str()]);
    let shell = args.iter().position(|arg| *arg == "/bin/sh").unwrap();
    let [_, _, script, _, home, cache, profile, ref names @ ..] = args[shell..] else {
        panic!("unexpected probe {args:?}");
    };
    assert_eq!(script, LANE_PROBE_SCRIPT);
    assert_eq!((home, profile), ("/Users/lane", "(profile)"));
    assert!(LANE_TOOLCHAIN_CACHES.iter().map(|(name, _)| name).eq(names));
    (args[2..shell].join(" "), cache)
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
            None,
            |user| {
                Ok(match user {
                    "primary" if primary => Some(identity(1001)),
                    "routed" if routed => Some(identity(1002)),
                    _ => None,
                })
            },
            |user, credentials| {
                calls.borrow_mut().push(user.to_owned());
                sudo_probe(Some(Path::new("/opt/foremand")))
                    .check(user, credentials, |program, args, _| {
                        assert_eq!(program, "/usr/bin/sudo");
                        assert_eq!(args[..6], ["-n", "-u", user, "--", "/usr/bin/env", "--"]);
                        let (wrapper, cache) = probe_parts(&args[6..]);
                        assert_eq!(wrapper.is_empty(), user == "primary");
                        assert_eq!(cache, format!("/srv/caches/{user}"));
                        let status_ok = user != "routed" || sudo;
                        Ok(BoundedCmdOutput {
                            status_ok,
                            code: i32::from(!status_ok),
                            stdout: String::new(),
                            stderr: String::new(),
                        })
                    })
                    .map(drop)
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
        None,
        |user| {
            if user == "primary" {
                Ok(Some(identity(1001)))
            } else {
                Err(io::Error::other("lookup failed"))
            }
        },
        |_, _| Ok(()),
        |_, _| PathAccess::Accessible,
    );
    assert_eq!(result.status, Fail);
}

#[test]
fn routed_credentials_are_checked_inside_the_single_sudo_probe() {
    use CheckStatus::{Fail, Pass};
    const PRIMARY: &str = "must not set OPENAI_API_KEY, which belongs to a primary account";
    const REFUSED: &str = "model credential file /Users/lane/m.json: ACME_KEY is required";
    let keys = BTreeSet::from(["ACME_KEY".to_owned(), "OPENROUTER_API_KEY".to_owned()]);
    let kill = "";
    let unkeyed = "/opt/foremand lane-exec --home /Users/lane --provider-keys-only --";
    let keyed = "/opt/foremand lane-exec --home /Users/lane --required-credential ACME_KEY=ACME_KEY --required-credential OPENROUTER_API_KEY=OPENROUTER_API_KEY --";
    let refusal = format!("foremand: {REFUSED}\n");
    let refused_primary = format!("foremand: {PRIMARY}\n");
    let two = &["primary", "routed"][..];
    let one = &["primary", "primary"][..];
    for (users, installed, has_routes, foremand, routed_exit, probes, status, detail) in [
        (
            two,
            true,
            false,
            true,
            (0, ""),
            &[kill, unkeyed][..],
            Pass,
            "",
        ),
        (
            two,
            true,
            false,
            false,
            (0, ""),
            &[kill],
            Fail,
            "foremand is not installed",
        ),
        (
            two,
            true,
            false,
            true,
            (2, refused_primary.as_str()),
            &[kill, unkeyed],
            Fail,
            PRIMARY,
        ),
        (two, false, false, false, (0, ""), &[kill], Pass, ""),
        (two, true, true, true, (0, ""), &[kill, keyed], Pass, ""),
        (
            two,
            true,
            true,
            true,
            (2, refusal.as_str()),
            &[kill, keyed],
            Fail,
            REFUSED,
        ),
        (
            two,
            true,
            true,
            true,
            (127, "env: gone"),
            &[kill, keyed],
            Fail,
            "exited with 127",
        ),
        (
            two,
            true,
            true,
            true,
            (1, "sudo: no"),
            &[kill, keyed],
            Fail,
            "with sudo -n",
        ),
        (
            two,
            true,
            true,
            false,
            (0, ""),
            &[kill],
            Fail,
            "foremand is not installed",
        ),
        (two, false, false, true, (0, ""), &[kill], Pass, ""),
        (
            two,
            false,
            true,
            true,
            (0, ""),
            &[kill],
            Fail,
            "routed, which does not exist",
        ),
        (
            &["primary"],
            true,
            true,
            true,
            (0, ""),
            &[kill],
            Fail,
            "need a routed lane user",
        ),
        (one, true, false, true, (0, ""), &[kill], Pass, ""),
        (one, true, false, false, (0, ""), &[kill], Pass, ""),
        (
            one,
            true,
            true,
            false,
            (0, ""),
            &[],
            Fail,
            "foremand is not installed",
        ),
        (one, true, true, true, (0, ""), &[keyed], Pass, ""),
    ] {
        let calls = RefCell::new(Vec::new());
        let result = probe_lane_root_access(
            Some(&json!({"lane_users": users})),
            has_routes.then_some(&keys),
            |user| Ok((user == "primary" || installed).then(|| identity(1001))),
            |user, credentials| {
                let foremand = foremand.then_some(Path::new("/opt/foremand"));
                sudo_probe(foremand)
                    .check(user, credentials, |_, args, _| {
                        assert_eq!(args[..6], ["-n", "-u", user, "--", "/usr/bin/env", "--"]);
                        calls.borrow_mut().push(probe_parts(&args[6..]).0);
                        let (code, stderr) = if user == "routed" {
                            routed_exit
                        } else {
                            (0, "")
                        };
                        Ok(BoundedCmdOutput {
                            status_ok: code == 0,
                            code,
                            stdout: String::new(),
                            stderr: stderr.to_owned(),
                        })
                    })
                    .map(drop)
            },
            |_, _| PathAccess::Accessible,
        );
        assert_eq!(calls.into_inner(), probes, "{users:?}: {}", result.detail);
        assert_eq!(result.status, status, "{}", result.detail);
        assert!(result.detail.contains(detail), "{}", result.detail);
        assert_eq!(result.remediation.is_some(), status == Fail);
    }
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
            None,
            |_| Ok(Some(current_identity())),
            |_, _| Ok(()),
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
            None,
            |_| Ok(Some(current_identity())),
            |_, _| Ok(()),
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
            None,
            |_| Ok(Some(identity(1001))),
            |_, _| sudo_ready.then_some(()).ok_or(LaneProbeFailure::Sudo),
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

#[test]
fn lane_probe_script_reports_each_environment_problem() {
    let tmp = tempfile::tempdir().unwrap();
    let [caches, missing, locked] = ["caches", "missing", "locked"].map(|dir| tmp.path().join(dir));
    fs::create_dir_all(caches.join("primary")).unwrap();
    let gopath = locked.join("primary/gopath");
    fs::create_dir_all(&gopath).unwrap();
    fs::set_permissions(&gopath, fs::Permissions::from_mode(0o000)).unwrap();
    let root = Uid::effective().is_root();
    let unreadable: &[&str] = if root { &[] } else { &["cache"] };
    let comments = Some("# note\n\n  # indented\n");
    let export = Some("# note\nexport PROSPECTOR_DATABASE_PORT=1\n");
    for (zshenv, caches_dir, profile, expected) in [
        (None, None, None, &[][..]),
        (comments, Some(&caches), None, &[]),
        (export, Some(&caches), None, &["zshenv"]),
        (None, Some(&missing), None, &["cache"]),
        (None, Some(&locked), None, unreadable),
        (None, None, Some("(invalid"), &["sandbox"]),
    ] {
        let startup = tmp.path().join(".zshenv");
        let _ = fs::remove_file(&startup);
        if let Some(text) = zshenv {
            fs::write(&startup, text).unwrap();
        }
        let probe = LaneSudoProbe {
            caches_dir: caches_dir.map(|dir| dir.as_path()),
            sandbox_profile: profile.map(str::to_owned),
            home_of: |_| Ok(None),
            ..sudo_probe(None)
        };
        let findings = probe.check("PRIMARY", None, |_, sudo_args, _| {
            let mut own: Vec<_> = sudo_args[5..].iter().map(|arg| (*arg).to_owned()).collect();
            let home_arg = own.len() - 3 - LANE_TOOLCHAIN_CACHES.len();
            assert_eq!(own[home_arg], "");
            own[home_arg] = tmp.path().to_str().unwrap().to_owned();
            let out = std::process::Command::new("/usr/bin/env")
                .args(own)
                .output()?;
            Ok(BoundedCmdOutput {
                status_ok: out.status.success(),
                code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::new(),
            })
        });
        let mut words: Vec<_> = findings.unwrap().iter().map(|found| found.0).collect();
        words.retain(|word| *word != "locale");
        assert_eq!(words, expected, "{zshenv:?} {caches_dir:?}");
    }
    assert_eq!(parse_findings("zshenv\n"), [LANE_FINDINGS[2], INCOMPLETE]);
}
