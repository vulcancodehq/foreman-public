use super::*;

const BUNDLE_HELPER: &str = "share/foreman/libexec/foreman-roles-helper";
const CELLAR_RELEASE: &str = "Cellar/foreman/0.266.6";
const CELLAR_SHARE_LINK: &str = "../Cellar/foreman/0.266.6/share/foreman";

pub(super) fn plist_name(service: &str) -> String {
    format!("com.vulcancodehq.foreman.{service}.plist")
}

pub(super) fn plist_asset(service: &str) -> String {
    format!("share/foreman/launchd/{}", plist_name(service))
}

fn plist(service: &str, prefix: &Path, properties: &str) -> String {
    format!(
        "<plist version=\"1.0\"><dict><key>ProgramArguments</key><array><string>{}/bin/foreman-{service}</string></array>{properties}</dict></plist>",
        prefix.display(),
    )
}

fn step<'a>(out: &'a UpgradeOutput, name: &str) -> &'a UpgradeStep {
    out.steps.iter().find(|step| step.step == name).unwrap()
}

fn step_index(out: &UpgradeOutput, name: &str) -> usize {
    out.steps.iter().position(|step| step.step == name).unwrap()
}

#[test]
fn same_version_repairs_a_homebrew_installation_from_its_cellar_assets() {
    let tmp = TempDir::new().unwrap();
    let mut env = super::rundir_checks::rundir_env(&tmp);
    env.current_version = "0.266.6".to_owned();
    let home = env.home.as_deref().unwrap();
    let prefix = tmp.path().join("prefix");
    let share = prefix.join("share");
    let cellar = prefix.join(CELLAR_RELEASE);
    let release = tmp.path().join("releases");
    let template = r#"<plist version="1.0"><dict><key>RunAtLoad</key><true/></dict></plist>"#;
    write_file(&cellar.join(BUNDLE_HELPER), "bundled", 0o755);
    write_file(&env.roles_helper, "drifted", 0o700);
    write_file(&cellar.join(BUNDLED_RUNDIR_HELPER), "bundled", 0o755);
    for service in ["foremand", "brokerd"] {
        write_file(&cellar.join(plist_asset(service)), template, 0o644);
    }
    write_file(
        &env.system_launchd_dir.join(plist_name("brokerd")),
        template,
        0o644,
    );
    write_file(
        &cellar.join(crate::skills::SHARE).join("foreman/SKILL.md"),
        "---\nname: foreman\n---\n",
        0o644,
    );
    create_dirs(&share);
    fs::set_permissions(&share, fs::Permissions::from_mode(0o775)).unwrap();
    symlink(CELLAR_SHARE_LINK, share.join("foreman")).unwrap();
    write_release(
        &lane_pair::release_root(&release, &env.current_version),
        "current",
    );
    let mut ops = FakeOps::new_happy(&env.current_version, "aarch64-apple-darwin");
    ops.rundir = Some(env.rundir_roots.clone());
    ops.status = lane_status(&["foreman-lane"]);
    ops.status_outs.borrow_mut().push_back(Ok(None));
    ops.lanes.account(
        "foreman-lane",
        &tmp.path().join("lane-home"),
        &[HarnessKind::Claude],
    );
    ops.doctor_lane_record = Some((
        home.join(".local/state/foreman")
            .join(lane_pair::RECORD_FILE),
        lane_pair::LaneRecord {
            release: env.current_version.clone(),
            accounts: vec!["foreman-lane".to_owned()],
            failed: Vec::new(),
            gh_wrapper_checked: true,
        },
    ));
    let args = UpgradeArgs {
        releases_dir: Some(release),
        ..default_args()
    };

    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

    assert_eq!(
        (code, out.status),
        (EXIT_OK, "up-to-date"),
        "{:#?}",
        out.steps
    );
    for name in [
        "roles-helper",
        "plist-brokerd",
        "foreman-skills",
        "rundir-helper",
        "rundir",
        "service-foremand",
        "plugin-claude@foreman-lane",
        "doctor",
    ] {
        assert_eq!(step_status(&out, name), Some("ok"), "{name}");
    }
    for helper in [&env.roles_helper, &env.rundir_helper] {
        assert_eq!(fs::read_to_string(helper).unwrap(), "bundled");
    }
    assert!(
        home.join(crate::skills::host_dir(HarnessKind::Codex))
            .join("foreman/SKILL.md")
            .is_file()
    );
    assert!(env.rundir_roots.run_dir.join("lane").is_dir());
    assert_eq!(
        fs::read_link(share.join("foreman")).unwrap(),
        Path::new(CELLAR_SHARE_LINK)
    );
    assert!(ops.downloaded_assets.borrow().is_empty());
    assert!(ops.sudo_installs.borrow().is_empty());
}

#[test]
fn same_version_refuses_untrusted_share_assets_before_any_repairs() {
    #[derive(Debug)]
    enum Drift {
        Mode(u32),
        Symlink,
        HardLink,
        RelativeEscape,
        CellarLink { mode: u32, chained: bool },
    }
    use Drift::*;

    for (asset, drift) in [
        (BUNDLE_HELPER, Mode(0o775)),
        (BUNDLE_HELPER, Mode(0o757)),
        (BUNDLE_HELPER, Mode(0o4755)),
        (BUNDLE_HELPER, Symlink),
        (BUNDLE_HELPER, HardLink),
        (&plist_asset("foremand"), Mode(0o664)),
        (&plist_asset("foremand"), HardLink),
        (&plist_asset("brokerd"), Symlink),
        ("share/foreman/libexec", Mode(0o775)),
        ("share/foreman/launchd", Symlink),
        ("share/foreman", Mode(0o775)),
        ("share/foreman", Symlink),
        ("share/foreman", RelativeEscape),
        (
            "share/foreman",
            CellarLink {
                mode: 0o777,
                chained: false,
            },
        ),
        (
            "share/foreman",
            CellarLink {
                mode: 0o775,
                chained: false,
            },
        ),
        (
            "share/foreman",
            CellarLink {
                mode: 0o755,
                chained: true,
            },
        ),
        ("share", Mode(0o777)),
        ("share", Symlink),
    ] {
        let tmp = TempDir::new().unwrap();
        let env = make_env(&tmp, Platform::MacOs);
        let prefix = tmp.path().join("prefix");
        let agent = user_service_manifest_path(env.platform, env.home.as_deref()).unwrap();
        let sidecar = env.system_launchd_dir.join(plist_name("brokerd"));
        let old = r#"<plist version="1.0"><dict/></plist>"#;
        let template = r#"<plist version="1.0"><dict><key>RunAtLoad</key><true/></dict></plist>"#;
        write_file(&env.roles_helper, "installed", 0o755);
        write_file(&agent, old, 0o644);
        write_file(&sidecar, old, 0o644);
        write_file(&prefix.join(BUNDLE_HELPER), "bundled", 0o755);
        for service in ["foremand", "brokerd"] {
            write_file(&prefix.join(plist_asset(service)), template, 0o644);
        }
        crate::upgrade::install::SharedAssets::open(&prefix)
            .unwrap()
            .validate()
            .unwrap();
        let altered = prefix.join(asset);
        let other = tmp.path().join("other");
        match drift {
            Mode(mode) => {
                fs::set_permissions(&altered, fs::Permissions::from_mode(mode)).unwrap();
                let actual = fs::metadata(&altered).unwrap().mode() & 0o7777;
                #[cfg(target_os = "macos")]
                if (mode, actual) == (0o4755, 0o755) {
                    let probe = Command::new(foreman_runtime::SANDBOX_EXEC_BIN_PATH)
                        .env_clear()
                        .args([
                            "-p",
                            "(version 1)(allow default)(deny file-write* (literal \"/\"))",
                            "/usr/bin/true",
                        ])
                        .output()
                        .unwrap();
                    // macOS Seatbelt can strip set-ID bits even when chmod succeeds.
                    if !probe.status.success()
                        && probe.stderr == b"sandbox-exec: sandbox_apply: Operation not permitted\n"
                    {
                        eprintln!("Seatbelt stripped setuid from the 04755 share asset fixture");
                        continue;
                    }
                }
                assert_eq!(actual, mode, "{asset}");
            }
            Symlink => {
                fs::rename(&altered, &other).unwrap();
                symlink(&other, &altered).unwrap();
            }
            HardLink => fs::hard_link(&altered, &other).unwrap(),
            RelativeEscape => {
                fs::rename(&altered, &other).unwrap();
                symlink("../../other", &altered).unwrap();
            }
            CellarLink { mode, chained } => {
                let target = prefix.join(CELLAR_RELEASE).join("share/foreman");
                create_dirs(target.parent().unwrap());
                fs::rename(&altered, &target).unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
                if chained {
                    let inside = prefix.join("linked-assets");
                    fs::rename(&target, &inside).unwrap();
                    symlink(inside, target).unwrap();
                }
                symlink(CELLAR_SHARE_LINK, &altered).unwrap();
            }
        }
        let releases = tmp.path().join("releases");
        let ops = FakeOps::new_happy(&env.current_version, "aarch64-apple-darwin");
        let args = UpgradeArgs {
            prefix: Some(prefix),
            releases_dir: Some(releases.clone()),
            ..default_args()
        };

        let result = execute_upgrade(test_rpc(true), args, &env, &ops);

        assert!(
            matches!(result, Err(CliError::Runtime { .. })),
            "{asset} {drift:?}: {result:?}"
        );
        assert!(ops.service_calls.borrow().is_empty());
        assert!(ops.sudo_installs.borrow().is_empty());
        assert!(ops.downloaded_assets.borrow().is_empty());
        assert!(ops.node_calls.borrow().is_empty());
        assert!(!releases.exists());
        assert!(fs::read_dir(&env.temp_dir).unwrap().next().is_none());
        assert_eq!(fs::read_to_string(&agent).unwrap(), old);
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), old);
        assert_eq!(fs::read_to_string(&env.roles_helper).unwrap(), "installed");
    }
}

#[test]
fn roles_helper_apply_refreshes_only_existing_helpers_and_reports_failures() {
    enum Installed {
        Absent,
        File(&'static str, u32),
        Symlink,
    }
    use Installed::{Absent, File, Symlink};

    for (platform, old, release, fail_move, same_version, expected) in [
        (
            Platform::Linux,
            File("old", 0o755),
            true,
            false,
            false,
            "ok",
        ),
        (
            Platform::MacOs,
            File("new", 0o700),
            true,
            false,
            false,
            "ok",
        ),
        (
            Platform::Linux,
            File("new", 0o755),
            true,
            false,
            false,
            "ok",
        ),
        (Platform::Linux, Absent, true, false, false, "skipped"),
        (
            Platform::Linux,
            File("old", 0o755),
            false,
            false,
            false,
            "skipped",
        ),
        (Platform::Linux, Symlink, true, false, false, "failed"),
        (
            Platform::Linux,
            File("old", 0o755),
            true,
            true,
            false,
            "failed",
        ),
        (Platform::MacOs, File("old", 0o700), true, false, true, "ok"),
        (
            Platform::MacOs,
            File("old", 0o755),
            true,
            true,
            true,
            "failed",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, platform);
        let target = tmp.path().join("symlink-target");
        match old {
            Absent => {}
            File(bytes, mode) => write_file(&env.roles_helper, bytes, mode),
            Symlink => {
                write_file(&target, "local", 0o755);
                symlink(&target, &env.roles_helper).unwrap();
            }
        }
        let before = fs::symlink_metadata(&env.roles_helper)
            .ok()
            .map(|meta| meta.ino());
        let target_platform =
            super::super::paths::detect_target_from(&env.host_os, &env.host_arch).unwrap();
        let version = "0.266.6";
        let mut ops = FakeOps::new_happy(version, target_platform);
        let mut args = default_args();
        args.skip_services = true;
        if same_version {
            env.current_version = version.to_owned();
            let releases = tmp.path().join("releases");
            write_release(&lane_pair::release_root(&releases, version), "current");
            write_file(&tmp.path().join("prefix").join(BUNDLE_HELPER), "new", 0o755);
            args.releases_dir = Some(releases);
        }
        if release {
            ops.native_assets
                .insert(BUNDLE_HELPER.to_owned(), "new".to_owned());
        }
        if fail_move {
            ops.service_fail_on = Some(env.roles_helper.display().to_string());
        }
        let (out, exit) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        assert_eq!(
            exit,
            if expected == "failed" {
                EXIT_USAGE_OR_ERROR
            } else {
                EXIT_OK
            }
        );
        assert_eq!(step(&out, "roles-helper").status, expected);
        let helper_index = step_index(&out, "roles-helper");
        assert_eq!(
            helper_index,
            step_index(
                &out,
                if same_version {
                    "apply"
                } else {
                    "install-binaries"
                }
            ) + 1
        );
        assert_eq!(helper_index + 1, step_index(&out, "foreman-skills"));
        assert_eq!(step(&out, "doctor").status, "ok");
        if same_version {
            assert!(ops.downloaded_assets.borrow().is_empty());
            assert_eq!(step_status(&out, "foreman-skills"), Some("skipped"));
        }
        let calls = ops.service_calls.borrow();
        match old {
            File("old", _) | File(_, 0o700) if release => {
                let (sudo, program, args) = &calls[0];
                assert!(*sudo);
                assert_eq!(program, "/usr/bin/install");
                assert_eq!(args[..7], ["-o", "0", "-g", "0", "-m", "0755", "--"]);
                let temp = Path::new(&args[8]);
                assert_eq!(temp.parent(), env.roles_helper.parent());
                assert!(!temp.exists());
                assert_eq!(calls[1].2[..2], ["-f", "--"]);
                if fail_move {
                    assert_eq!(calls[2].1, "/bin/rm");
                    assert_eq!(fs::read_to_string(&env.roles_helper).unwrap(), "old");
                } else {
                    assert_eq!(fs::read_to_string(&env.roles_helper).unwrap(), "new");
                    assert_eq!(
                        fs::metadata(&env.roles_helper).unwrap().mode() & 0o7777,
                        0o755
                    );
                }
            }
            _ => {
                assert!(calls.is_empty());
                assert_eq!(
                    fs::symlink_metadata(&env.roles_helper)
                        .ok()
                        .map(|meta| meta.ino()),
                    before
                );
                if matches!(old, Symlink) {
                    assert_eq!(fs::read_to_string(target).unwrap(), "local");
                }
            }
        }
    }
}

#[test]
fn roles_helper_is_optional_but_must_have_a_trusted_parent_once_installed() {
    for (installed, status, exit) in [
        (false, "skipped", EXIT_OK),
        (true, "failed", EXIT_USAGE_OR_ERROR),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, Platform::Linux);
        env.roles_helper = tmp.path().join("shared/roles-helper");
        let parent = env.roles_helper.parent().unwrap();
        create_dirs(parent);
        if installed {
            write_file(&env.roles_helper, "new", 0o755);
        }
        fs::set_permissions(parent, fs::Permissions::from_mode(0o777)).unwrap();
        let mut ops = FakeOps::new_happy("0.266.6", "x86_64-unknown-linux-gnu");
        ops.native_assets
            .insert(BUNDLE_HELPER.to_owned(), "new".to_owned());

        let (out, code) = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap();

        assert_eq!(step(&out, "roles-helper").status, status);
        assert_eq!(code, exit);
    }
}

#[test]
fn check_and_dry_run_report_only_existing_manifest_and_helper_work() {
    let tmp = TempDir::new().unwrap();
    let mut env = super::rundir_checks::provisioned_env_without_launchagent(&tmp);
    let prefix = tmp.path().join("Foreman's prefix");
    let agent = user_service_manifest_path(Platform::MacOs, env.home.as_deref()).unwrap();
    let broker = env.system_launchd_dir.join(plist_name("brokerd"));
    let relay = env.system_launchd_dir.join(plist_name("relayd"));
    let reviewer = env.system_launchd_dir.join(plist_name("reviewerd"));
    let broker_contents = plist("brokerd", &prefix, "");
    write_file(&agent, "<plist/>", 0o644);
    write_file(&broker, &broker_contents, 0o644);
    write_file(&relay, "unparseable", 0o644);
    write_file(&reviewer, "<plist/>", 0o644);
    symlink(&broker, env.system_launchd_dir.join(plist_name("diagd"))).unwrap();
    write_file(
        &prefix.join(plist_asset("brokerd")),
        &plist("brokerd", Path::new("/usr/local"), ""),
        0o644,
    );
    write_file(
        &prefix.join(plist_asset("relayd")),
        &plist("relayd", Path::new("/usr/local"), ""),
        0o644,
    );
    write_file(&prefix.join(BUNDLED_RUNDIR_HELPER), "rundir-helper", 0o755);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.rundir = Some(env.rundir_roots.clone());

    for (check, skip_services, helper, helper_status) in [
        (true, false, None, "absent"),
        (true, true, Some(("old", 0o755, false)), "unknown"),
        (true, true, Some(("new", 0o755, true)), "current"),
        (true, true, Some(("old", 0o755, true)), "differs"),
        (true, true, Some(("new", 0o700, true)), "differs"),
        (false, false, Some(("new", 0o755, true)), "planned"),
        (false, true, Some(("new", 0o755, true)), "planned"),
        (false, true, None, "skipped"),
    ] {
        if let Some((bytes, mode, local_release)) = helper {
            write_file(&env.roles_helper, bytes, mode);
            if local_release {
                write_file(&prefix.join(BUNDLE_HELPER), "new", 0o755);
            }
        } else if env.roles_helper.exists() {
            fs::remove_file(&env.roles_helper).unwrap();
        }
        let mut args = default_args();
        args.prefix = Some(prefix.clone());
        args.mode.check = check;
        args.mode.dry_run = !check;
        args.skip_services = skip_services;
        let (out, exit) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        assert_eq!(exit, EXIT_OK);
        assert_eq!(step(&out, "roles-helper").status, helper_status);
        if helper_status == "differs" {
            assert!(
                step(&out, "roles-helper")
                    .detail
                    .contains("`foreman upgrade`")
            );
        }
        for (service, status) in [
            ("brokerd", "current"),
            ("relayd", "differs"),
            ("reviewerd", "unknown"),
        ] {
            assert_eq!(
                step_status(&out, &format!("plist-{service}")),
                if check {
                    Some(status)
                } else {
                    (!skip_services).then_some("planned")
                }
            );
        }
        assert_eq!(
            step_status(&out, "refresh-service-foremand"),
            (!skip_services).then_some(if check { "present" } else { "planned" })
        );
        assert_eq!(step_status(&out, "plist-qad"), None);
        assert_eq!(step_status(&out, "plist-diagd"), None);
        if check {
            let quote = |path: PathBuf| crate::posix::quote_posix_arg(path.to_str().unwrap());
            let dest = quote(relay.clone());
            let source = quote(prefix.join(plist_asset("relayd")));
            let program = quote(prefix.join("bin/foreman-relayd"));
            let detail = &step(&out, "plist-relayd").detail;
            let commands = [
                format!("sudo install -o 0 -g 0 -m 0644 -- {source} {dest}"),
                format!("sudo plutil -remove ProgramArguments.0 -- {dest}"),
                format!("sudo plutil -insert ProgramArguments.0 -string {program} -- {dest}"),
                "sudo launchctl bootout system/com.vulcancodehq.foreman.relayd".to_owned(),
                format!("sudo launchctl bootstrap system {dest}"),
            ];
            assert_eq!(
                detail.lines().skip(1).collect::<Vec<_>>(),
                commands,
                "{detail}"
            );
        } else {
            assert_eq!(
                step_index(&out, "roles-helper"),
                step_index(&out, "install-binaries") + 1
            );
            let planned: Vec<_> = out
                .steps
                .iter()
                .filter(|s| s.step.starts_with("plist-"))
                .map(|s| s.step.as_str())
                .collect();
            assert_eq!(
                planned.as_slice(),
                if skip_services {
                    &[][..]
                } else {
                    &["plist-brokerd", "plist-relayd", "plist-reviewerd"][..]
                }
            );
        }
    }
    assert!(ops.service_calls.borrow().is_empty());
    assert!(!ops.calls.borrow().iter().any(|call| call == "download"));
    assert_eq!(fs::read_to_string(&broker).unwrap(), broker_contents);
    assert_eq!(fs::read_to_string(&relay).unwrap(), "unparseable");

    env.current_version = "0.266.6".to_owned();
    *ops.status.borrow_mut() = Ok(Some(
        json!({"lane_socket_path": super::rundir_checks::SOCKET}),
    ));
    let releases = tmp.path().join("releases");
    write_release(
        &lane_pair::release_root(&releases, &env.current_version),
        "current",
    );
    let args = UpgradeArgs {
        prefix: Some(prefix),
        releases_dir: Some(releases),
        ..default_args()
    };
    let (out, exit) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!((exit, out.status), (EXIT_OK, "up-to-date"));
    assert_eq!(step_status(&out, "plist-brokerd"), Some("ok"));
    assert_eq!(step_status(&out, "plist-relayd"), Some("differs"));
    assert_eq!(step_status(&out, "plist-reviewerd"), Some("skipped"));
    assert!(ops.service_calls.borrow().is_empty());
    assert_eq!(fs::read_to_string(&relay).unwrap(), "unparseable");
}

#[test]
fn sidecar_apply_reloads_or_restores_the_installed_definition() {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Case {
        Reloaded,
        BootoutInProgress,
        Inactive,
        Current,
        Edited,
        Skipped,
        ServicesSkipped,
        BootstrapFailed,
        RecoveryFailed,
        UnloadTimedOut,
        UnloadedDuringRollback,
    }
    use Case::*;

    for case in [
        Reloaded,
        BootoutInProgress,
        Inactive,
        Current,
        Edited,
        Skipped,
        ServicesSkipped,
        BootstrapFailed,
        RecoveryFailed,
        UnloadTimedOut,
        UnloadedDuringRollback,
    ] {
        let tmp = TempDir::new().unwrap();
        let env = super::rundir_checks::provisioned_env_without_launchagent(&tmp);
        let prefix = tmp.path().join("prefix");
        let broker = env.system_launchd_dir.join(plist_name("brokerd"));
        let before = "<key>KeepAlive</key><false/>";
        let after = "<key>KeepAlive</key><true/>";
        let installed = plist(
            "brokerd",
            &prefix,
            match case {
                Current => after,
                Edited => "<key>UserName</key><string>local</string>",
                _ => before,
            },
        );
        write_file(&broker, &installed, 0o644);
        let inode = fs::metadata(&broker).unwrap().ino();
        write_file(
            &prefix.join(plist_asset("brokerd")),
            &plist("brokerd", Path::new("/usr/local"), before),
            0o644,
        );
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        *ops.status.borrow_mut() = Ok(Some(
            json!({"lane_socket_path": super::rundir_checks::SOCKET}),
        ));
        if case != Skipped {
            ops.native_assets.insert(
                plist_asset("brokerd"),
                plist("brokerd", Path::new("/usr/local"), after),
            );
        }
        ops.loaded_services = Some(if case == Inactive {
            HashSet::new()
        } else {
            HashSet::from(["com.vulcancodehq.foreman.brokerd".to_owned()])
        });
        ops.bootout_error = matches!(case, BootoutInProgress | UnloadTimedOut)
            .then_some("launchctl bootout exited 36 (EINPROGRESS)");
        ops.unload_polls = match case {
            UnloadTimedOut => 100,
            UnloadedDuringRollback => 63,
            _ => 2,
        };
        ops.bootstrap_failures.set(match case {
            BootstrapFailed => 4,
            RecoveryFailed => 8,
            _ => 0,
        });
        if case == Reloaded {
            ops.doctor_outs.borrow_mut().push_back(CmdOutput {
                exit_code: EXIT_FINDINGS,
                stdout: json!({"checks": [{"category": "sidecars", "name": "sidecar_broker", "status": "fail"}]}).to_string(),
                stderr: String::new(),
            });
        }
        let mut args = default_args();
        args.prefix = Some(prefix.clone());
        args.skip_services = case == ServicesSkipped;
        let (out, exit) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        if case == ServicesSkipped {
            assert_eq!(exit, EXIT_OK);
            assert_eq!(step_status(&out, "plist-brokerd"), None);
            assert_eq!(step_status(&out, "service-brokerd"), None);
            assert_eq!(fs::read_to_string(&broker).unwrap(), installed);
            assert!(
                fs::read_to_string(prefix.join(plist_asset("brokerd")))
                    .unwrap()
                    .contains(after)
            );
            assert!(ops.service_calls.borrow().is_empty());
            continue;
        }
        let (status, launchctl, writes) = match case {
            Reloaded | BootoutInProgress => ("ok", vec!["bootout", "bootstrap"], 1),
            Inactive => ("ok", vec![], 1),
            Current => ("ok", vec!["bootout", "bootstrap"], 0),
            Edited => ("differs", vec!["bootout", "bootstrap"], 0),
            Skipped => ("skipped", vec!["bootout", "bootstrap"], 0),
            BootstrapFailed => (
                "failed",
                ["bootout"].into_iter().chain(["bootstrap"; 5]).collect(),
                2,
            ),
            RecoveryFailed => (
                "failed",
                ["bootout"].into_iter().chain(["bootstrap"; 8]).collect(),
                2,
            ),
            UnloadTimedOut => ("failed", vec!["bootout"], 2),
            UnloadedDuringRollback => ("failed", vec!["bootout", "bootstrap"], 2),
            ServicesSkipped => unreachable!(),
        };
        assert_eq!(step(&out, "plist-brokerd").status, status, "{case:?}");
        assert_eq!(
            exit,
            if status == "failed" {
                EXIT_USAGE_OR_ERROR
            } else {
                EXIT_OK
            },
            "{case:?}"
        );
        let first = step_index(&out, "roles-helper");
        assert_eq!(
            ["rundir-helper", "rundir", "plist-brokerd", "foreman-skills"]
                .map(|name| step_index(&out, name)),
            [1, 2, 3, 4].map(|offset| first + offset)
        );
        assert_eq!(step(&out, "doctor").status, "ok");
        let calls = ops.service_calls.borrow();
        assert_eq!(
            calls
                .iter()
                .filter(|(_, program, _)| program == "launchctl")
                .map(|(_, _, args)| args[0].as_str())
                .collect::<Vec<_>>(),
            launchctl
        );
        let installs = calls
            .iter()
            .filter(|(_, program, _)| program == "/usr/bin/install")
            .collect::<Vec<_>>();
        assert_eq!(installs.len(), writes);
        for (sudo, _, args) in installs {
            assert!(*sudo);
            assert_eq!(args[..7], ["-o", "0", "-g", "0", "-m", "0644", "--"]);
            assert!(!args[8].ends_with(".plist"));
            assert!(!Path::new(&args[8]).exists());
        }
        let result = fs::read_to_string(&broker).unwrap();
        if writes == 1 {
            assert!(result.contains(&format!("{}/bin/foreman-brokerd", prefix.display())));
            assert!(result.contains("<true/>"));
            assert_eq!(fs::metadata(&broker).unwrap().mode() & 0o7777, 0o644);
        } else {
            assert_eq!(result, installed);
            if writes == 0 {
                assert_eq!(fs::metadata(&broker).unwrap().ino(), inode);
            }
        }
        match case {
            Reloaded => {
                assert_eq!(step(&out, "service-brokerd").status, "ok");
                assert!(step(&out, "service-brokerd").detail.contains("reloaded"));
                assert_eq!(ops.doctor_calls.borrow().len(), 2);
                assert_eq!(*ops.sleep_calls.borrow(), [Duration::from_millis(500); 3]);
            }
            BootoutInProgress => {
                assert_eq!(step(&out, "service-brokerd").status, "ok");
                assert_eq!(*ops.sleep_calls.borrow(), [Duration::from_millis(500); 2]);
            }
            Inactive => assert_eq!(step(&out, "service-brokerd").status, "skipped"),
            BootstrapFailed | UnloadedDuringRollback => assert!(
                step(&out, "plist-brokerd")
                    .detail
                    .contains("Rollback succeeded")
            ),
            RecoveryFailed | UnloadTimedOut => {
                let detail = &step(&out, "plist-brokerd").detail;
                assert!(detail.contains("Rollback incomplete"), "{detail}");
                let bootstrap = format!(
                    "sudo launchctl bootstrap system {}",
                    crate::posix::quote_posix_arg(broker.to_str().unwrap())
                );
                assert!(detail.lines().any(|line| line == bootstrap), "{detail}");
                assert!(
                    detail.lines().any(|line| line
                        == "sudo launchctl print system/com.vulcancodehq.foreman.brokerd"),
                    "{detail}"
                );
                assert!(!detail.contains("Rollback succeeded"), "{detail}");
            }
            _ => {}
        }
        if case == UnloadTimedOut {
            assert!(step(&out, "plist-brokerd").detail.contains("exited 36"));
            assert_eq!(*ops.sleep_calls.borrow(), [Duration::from_millis(500); 64]);
        }
        if case == UnloadedDuringRollback {
            let restored = calls
                .iter()
                .rposition(|(_, program, _)| program == "/bin/mv")
                .unwrap();
            let bootstrapped = calls
                .iter()
                .position(|(_, program, args)| program == "launchctl" && args[0] == "bootstrap")
                .unwrap();
            assert!(restored < bootstrapped);
            assert_eq!(*ops.sleep_calls.borrow(), [Duration::from_millis(500); 62]);
        }
    }
}

#[test]
fn foremand_agent_refresh_preserves_log_paths_and_local_arguments() {
    let tmp = TempDir::new().unwrap();
    let mut env = make_env(&tmp, Platform::MacOs);
    let prefix = tmp.path().join("prefix");
    let agent = user_service_manifest_path(Platform::MacOs, env.home.as_deref()).unwrap();
    let stock =
        "<key>ProgramArguments</key><array><string>/usr/local/bin/foremand</string></array>";
    let installed = stock.replace(
        "</array>",
        "<string>--config</string><string>/local/config</string></array>",
    );
    let local = "<key>StandardOutPath</key><string>/local/out</string><key>StandardErrorPath</key><string>/local/err</string>";
    let previous =
        "<key>EnvironmentVariables</key><dict><key>PATH</key><string>/old</string></dict>";
    let latest = "<key>EnvironmentVariables</key><dict><key>PATH</key><string>/new</string></dict><key>StandardOutPath</key><string>/example/out</string><key>StandardErrorPath</key><string>/example/err</string>";
    let xml = |args, settings, log| {
        format!("<plist version=\"1.0\"><dict>{args}{settings}{log}</dict></plist>")
    };
    write_file(&agent, &xml(installed.as_str(), previous, local), 0o644);
    write_file(
        &prefix.join(plist_asset("foremand")),
        &xml(stock, previous, ""),
        0o644,
    );
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.native_assets
        .insert(plist_asset("foremand"), xml(stock, latest, ""));
    *ops.status.borrow_mut() = Ok(Some(json!({})));
    ops.bootout_error = Some("launchctl bootout exited 36 (EINPROGRESS)");
    ops.unload_polls = 2;
    let mut args = default_args();
    args.prefix = Some(prefix.clone());
    let (out, exit) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(exit, EXIT_OK);
    assert_eq!(step(&out, "service-foremand").status, "ok");
    let actual = plist::Value::from_file(&agent).unwrap();
    let updated_settings = previous.replace("/old", "/new");
    let expected = xml(installed.as_str(), &updated_settings, local).replace(
        "/usr/local/bin/foremand",
        &format!("{}/bin/foremand", prefix.display()),
    );
    assert_eq!(
        actual,
        plist::Value::from_reader_xml(expected.as_bytes()).unwrap()
    );
    assert!(matches!(ops.service_calls.take().as_slice(),
        [(false, bootout, first), (false, bootstrap, second)]
        if bootout == "launchctl" && first[0] == "bootout" && bootstrap == "launchctl" && second[0] == "bootstrap"
    ));
    assert_eq!(ops.sleep_calls.take(), [Duration::from_millis(500); 2]);

    env.current_version = "0.266.6".to_owned();
    let keepalive = "<key>KeepAlive</key><true/>";
    write_file(
        &prefix.join(plist_asset("foremand")),
        &xml(stock, previous, keepalive),
        0o644,
    );
    let args = || UpgradeArgs {
        prefix: Some(prefix.clone()),
        ..default_args()
    };
    let (out, exit) = execute_upgrade(test_rpc(true), args(), &env, &ops).unwrap();
    assert_eq!((exit, out.status), (EXIT_OK, "up-to-date"));
    let expected = expected.replace("</dict></plist>", &format!("{keepalive}</dict></plist>"));
    assert_eq!(
        plist::Value::from_file(&agent).unwrap(),
        plist::Value::from_reader_xml(expected.as_bytes()).unwrap()
    );
    assert_eq!(
        ops.service_calls
            .take()
            .iter()
            .map(|(_, _, argv)| argv[0].as_str())
            .collect::<Vec<_>>(),
        ["bootout", "bootstrap"]
    );
    assert_eq!(ops.sleep_calls.take(), [Duration::from_millis(500); 2]);
    let inode = fs::metadata(&agent).unwrap().ino();
    let (_, exit) = execute_upgrade(test_rpc(true), args(), &env, &ops).unwrap();
    assert_eq!(exit, EXIT_OK);
    assert_eq!(fs::metadata(&agent).unwrap().ino(), inode);
    assert!(ops.service_calls.borrow().is_empty());
}
