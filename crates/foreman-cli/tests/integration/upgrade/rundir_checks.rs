use super::*;
use crate::upgrade::install::parse_elevated;
use crate::upgrade::rundir::{Rundir, discover_lane_socket, plist_path};

pub(super) const SOCKET: &str = "/var/run/foreman/lane/foremand-lane.sock";
const PRIVATE_SOCKET: &str = "/private/var/run/foreman/lane/foremand-lane.sock";

#[test]
fn rundir_discovery_uses_the_running_daemon_then_its_launchagent_or_config_home() {
    let tmp = TempDir::new().unwrap();
    let mut env = make_env(&tmp, Platform::MacOs);
    env.uid = current_euid();
    let home = env.home.as_deref().unwrap();
    let default = home.join(".config/foreman/foremand.yaml");
    let explicit = home.join("custom config.yml");
    let xdg = home.join("xdg");
    let xdg_config = xdg.join("foreman/foremand.yaml");
    let agent = services::foremand_launchagent(Some(home)).unwrap();
    write_file(&default, &format!("lane_socket_path: {SOCKET}\n"), 0o600);
    write_file(
        &explicit,
        &format!("lane_socket_path: '{PRIVATE_SOCKET}'\n"),
        0o600,
    );
    write_file(
        &xdg_config,
        "lane_socket_path: /elsewhere/lane.sock\n",
        0o600,
    );
    let discover = |status: Option<&Value>, xdg: Option<&Path>| {
        discover_lane_socket(status, Some(home), xdg, env.uid)
    };

    let found = |path: &str| Ok(Some(PathBuf::from(path)));
    assert_eq!(discover(None, None), found(SOCKET));
    assert_eq!(discover(None, Some(&xdg)), found("/elsewhere/lane.sock"));
    for args in [
        vec![
            "/prefix/bin/foremand",
            "--config",
            explicit.to_str().unwrap(),
        ],
        vec![
            "/prefix/bin/foremand",
            &format!("--config={}", explicit.display()),
        ],
    ] {
        write_launchagent(&agent, args);
        assert_eq!(discover(None, Some(&xdg)), found(PRIVATE_SOCKET));
    }

    assert_eq!(
        discover(Some(&json!({"lane_socket_path": SOCKET})), None),
        found(SOCKET)
    );
    assert_eq!(discover(Some(&json!({})), None), found(PRIVATE_SOCKET));
    assert_eq!(
        discover(Some(&json!({"lane_socket_path": null})), None),
        Ok(None)
    );
    fs::remove_file(&explicit).unwrap();
    assert!(discover(None, None).is_err());
    symlink(&default, &explicit).unwrap();
    assert!(discover(None, None).is_err());

    write_launchagent(&agent, vec!["/prefix/bin/foremand"]);
    assert_eq!(discover(None, None), found(SOCKET));
    fs::write(&default, "{").unwrap();
    assert!(discover(None, None).is_err());
    fs::remove_file(&default).unwrap();
    assert_eq!(discover(None, None), Ok(None));
    fs::write(&default, "lane_socket_path: null\n").unwrap();
    fs::set_permissions(&default, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(discover(None, None), Ok(None));
    fs::write(&default, "lane_socket_path: ''\n").unwrap();
    assert!(discover(None, None).is_err());
    fs::remove_file(&default).unwrap();
    let moved = xdg_config.display().to_string();
    let duplicate = format!("--config={moved}");
    write_launchagent(&agent, vec!["/prefix/bin/foremand", "--config", &moved]);
    assert_eq!(discover(None, None), found("/elsewhere/lane.sock"));
    for args in [
        vec![],
        vec!["/prefix/bin/foremand", "--config"],
        vec!["/prefix/bin/foremand", "--config", ""],
        vec!["/prefix/bin/foremand", "--config="],
        vec!["/prefix/bin/foremand", "--config", "foremand.yaml"],
        vec!["/prefix/bin/foremand", "--config", &moved, "--config"],
        vec!["/prefix/bin/foremand", "--config", &moved, &duplicate],
        vec![""],
        vec!["", "--config", &moved],
        vec![" ", "--config", &moved],
        vec!["/bin/sh", "-c", "exec foremand"],
    ] {
        write_launchagent(&agent, args.clone());
        assert!(discover(None, None).is_err(), "{args:?}");
    }
    for plist in [
        "<dict><key>Program</key><string>/bin/sh</string><key>ProgramArguments</key>\
         <array><string>foremand</string></array></dict>",
        "<array/>",
        "<dict/>",
        "<dict><key>ProgramArguments</key><string>foremand</string></dict>",
        "<dict><key>ProgramArguments</key><array><string>foremand</string><true/></array></dict>",
    ] {
        fs::write(&agent, format!("<plist version=\"1.0\">{plist}</plist>")).unwrap();
        assert!(discover(None, None).is_err(), "{plist}");
    }
    for value in [
        json!(""),
        json!(7),
        json!(true),
        json!(["/elsewhere/lane.sock"]),
    ] {
        let status = json!({"lane_socket_path": value});
        assert!(discover(Some(&status), None).is_err(), "{status}");
    }
    fs::remove_file(&agent).unwrap();
    assert!(discover(None, None).is_err());
}

#[test]
fn rundir_only_matches_plain_children_of_either_macos_run_dir_alias() {
    let tmp = TempDir::new().unwrap();
    let sidecars = tmp.path().join("LaunchDaemons");
    write_file(
        &sidecars.join("com.vulcancodehq.foreman.relayd.plist"),
        "<plist/>",
        0o644,
    );
    let managed = |socket: &str, launchd_dir: &Path| {
        let rundir = Rundir::new(
            Ok(Some(socket.into())),
            DirOwner { uid: 501, gid: 20 },
            RundirRoots::system(),
            Path::new(rundir::HELPER_PATH),
            launchd_dir,
        );
        (rundir.is_managed(), rundir.manages_lane())
    };
    for (socket, matches) in [
        (SOCKET, true),
        (PRIVATE_SOCKET, true),
        ("/var/run/foreman/lane_1-test/socket", true),
        ("/var/run/foreman/foremand-lane.sock", false),
        ("/var/run/foreman/lane/other/foremand-lane.sock", false),
        ("/var/run/foreman/lane/../foremand-lane.sock", false),
        ("/var/run/foreman/./lane/foremand-lane.sock", false),
        ("/var/run/foreman/-lane/foremand-lane.sock", false),
        ("/var/run/foreman/lane/..", false),
        ("/var/run/foreman-other/lane/foremand-lane.sock", false),
        ("/tmp/foreman/lane/foremand-lane.sock", false),
        ("/var/run/foreman/broker/foremand-lane.sock", false),
        ("/private/var/run/foreman/QA/foremand-lane.sock", false),
    ] {
        assert_eq!(managed(socket, tmp.path()), (matches, matches), "{socket}");
    }
    for (socket, expected) in [
        (SOCKET, (true, true)),
        ("/var/run/foreman/foremand-lane.sock", (true, false)),
        ("/tmp/foreman/lane/foremand-lane.sock", (true, false)),
        ("/var/run/foreman/broker/foremand-lane.sock", (false, false)),
        ("/var/run/foreman/lane/..", (false, false)),
    ] {
        assert_eq!(managed(socket, &sidecars), expected, "{socket}");
    }
}

#[derive(Debug)]
enum Drift {
    Mode(u32),
    Group(u32),
    Acl(&'static str),
}

impl Drift {
    fn apply(&self, path: &Path) {
        match self {
            Self::Mode(mode) => {
                fs::set_permissions(path, fs::Permissions::from_mode(*mode)).unwrap();
            }
            Self::Group(gid) => chown(path, None, Some(*gid)).unwrap(),
            Self::Acl(entry) => {
                let status = Command::new("/bin/chmod")
                    .args(["+a", entry])
                    .arg(path)
                    .status();
                assert!(status.unwrap().success(), "{entry}");
            }
        }
    }
}

fn other_group() -> Option<u32> {
    let groups = Command::new("id").arg("-G").output().unwrap();
    String::from_utf8(groups.stdout)
        .unwrap()
        .split_whitespace()
        .map(|gid| gid.parse().unwrap())
        .find(|&gid| gid != current_egid())
}

fn boot_plist(program: &str, args: &[&str]) -> String {
    let command: String = std::iter::once(&program)
        .chain(args)
        .map(|arg| format!("<string>{arg}</string>"))
        .collect();
    format!(
        r#"<plist version="1.0"><dict>
        <key>Label</key><string>com.vulcancodehq.foreman.rundir</string>
        <key>ProgramArguments</key><array>{command}</array>
        <key>RunAtLoad</key><true/><key>ProcessType</key><string>Standard</string>
        </dict></plist>"#
    )
}

fn legacy_args<'a>(lane_dir: &'a str, uid: &'a str, gid: &'a str) -> [&'a str; 10] {
    [
        "__foreman-install-release",
        "ensure-rundir",
        "--run-dir",
        "/var/run/foreman",
        "--lane-dir",
        lane_dir,
        "--uid",
        uid,
        "--gid",
        gid,
    ]
}

#[test]
fn upgrade_replaces_the_legacy_rundir_job_and_repairs_only_drift() {
    let tmp = TempDir::new().unwrap();
    let env = rundir_env(&tmp);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": PRIVATE_SOCKET})));
    ops.rundir = Some(env.rundir_roots.clone());
    let prefix = tmp.path().join("prefix");
    let bin = prefix.join("bin");
    create_dirs(&bin);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o775)).unwrap();
    let plist = plist_path(&env.system_launchd_dir);
    let helper = env.rundir_helper.display().to_string();
    let RundirRoots {
        run_dir, log_dir, ..
    } = &env.rundir_roots;
    let lane = run_dir.join("lane");
    let (uid, gid) = (env.uid.to_string(), env.gid.to_string());
    let legacy_args = legacy_args("/var/run/foreman/lane", &uid, &gid);
    assert_eq!(
        parse_elevated(legacy_args[1..].iter().map(Into::into)).unwrap(),
        ElevatedOperation::EnsureRundir {
            run_dir: "/var/run/foreman".into(),
            lane_dir: "/var/run/foreman/lane".into(),
            uid: env.uid,
            gid: env.gid,
        }
    );
    let legacy = boot_plist(prefix.join("bin/foreman").to_str().unwrap(), &legacy_args);
    write_file(&plist, &legacy, 0o644);
    let upgrade = |check, skip_services| {
        let mut args = default_args();
        args.prefix = Some(prefix.clone());
        args.mode.check = check;
        args.skip_services = skip_services;
        args.force = true;
        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        let calls = ops.service_calls.take();
        let sudo: Vec<_> = calls
            .iter()
            .filter(|(sudo, _, _)| *sudo)
            .map(|(_, program, args)| {
                let target = args.last().unwrap().clone();
                (program.clone(), target)
            })
            .collect();
        (out, code, calls, sudo)
    };
    let unchanged = || {
        assert_eq!(fs::read_to_string(&plist).unwrap(), legacy);
        assert!(!run_dir.exists() && !log_dir.exists() && !env.rundir_helper.exists());
    };

    let (out, code, calls, _) = upgrade(true, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir-helper"), Some("unknown"));
    let step = out.steps.iter().find(|step| step.step == "rundir").unwrap();
    assert_eq!(step.status, "differs");
    for reason in [
        run_dir.to_str().unwrap(),
        log_dir.to_str().unwrap(),
        plist.to_str().unwrap(),
        helper.as_str(),
        "foreman upgrade",
    ] {
        assert!(step.detail.contains(reason), "{}", step.detail);
    }
    assert!(calls.is_empty());
    unchanged();

    let (out, code, calls, _) = upgrade(false, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir-helper"), None);
    assert_eq!(step_status(&out, "rundir"), None);
    assert!(calls.is_empty());
    unchanged();

    *ops.status.borrow_mut() = Ok(None);
    let (out, code, calls, _) = upgrade(false, false);
    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    assert_eq!(step_status(&out, "rundir-helper"), Some("ok"));
    assert_eq!(step_status(&out, "rundir"), Some("ok"));
    let args = [
        "--run-dir",
        "/var/run/foreman",
        "--log-dir",
        "/var/log/foreman",
        "--lane-dir",
        "/var/run/foreman/lane",
        "--uid",
        &uid,
        "--gid",
        &gid,
    ];
    assert_eq!(
        calls
            .iter()
            .map(|(sudo, program, args)| (*sudo, program.as_str(), args[0].as_str()))
            .collect::<Vec<_>>(),
        [
            (true, "/usr/bin/install", "-d"),
            (true, "/usr/bin/install", "-o"),
            (true, "/bin/mv", "-f"),
            (true, "/usr/bin/install", "-o"),
            (true, "/bin/mv", "-f"),
            (true, helper.as_str(), "--run-dir"),
            (false, "launchctl", "bootout"),
            (false, "launchctl", "bootstrap"),
        ]
    );
    let libexec = env.rundir_helper.parent().unwrap();
    assert_eq!(
        calls[0].2[8..],
        [libexec.parent().unwrap(), libexec].map(|dir| dir.display().to_string())
    );
    assert_eq!(calls[1].2[..7], ["-o", "0", "-g", "0", "-m", "0755", "--"]);
    assert_eq!(calls[5].2, args);
    assert_eq!(calls[3].2[..7], ["-o", "0", "-g", "0", "-m", "0644", "--"]);
    assert_eq!(fs::read_to_string(&helper).unwrap(), "rundir-helper");
    let owner = env.rundir_roots.owner;
    for (path, uid, mode) in [
        (&env.rundir_helper, owner.uid, 0o755),
        (&plist, owner.uid, 0o644),
        (run_dir, owner.uid, 0o755),
        (&lane, env.uid, 0o755),
        (&run_dir.join("broker"), owner.uid, 0o755),
        (log_dir, owner.uid, 0o755),
        (&log_dir.join("brokerd"), owner.uid, 0o700),
    ] {
        let meta = fs::symlink_metadata(path).unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (uid, owner.gid, mode),
            "{path:?}"
        );
    }
    assert!(!run_dir.join("qa").exists() && !log_dir.join("qad").exists());
    let installed = plist::Value::from_file(&plist).unwrap();
    let installed = installed.as_dictionary().unwrap();
    assert_eq!(
        installed["Label"].as_string(),
        Some("com.vulcancodehq.foreman.rundir")
    );
    assert_eq!(installed["RunAtLoad"].as_boolean(), Some(true));
    assert_eq!(installed["ProcessType"].as_string(), Some("Standard"));
    assert!(!installed.contains_key("KeepAlive"));
    let argv: Vec<_> = installed["ProgramArguments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_string().unwrap())
        .collect();
    assert_eq!(argv[0], helper);
    assert_eq!(argv[1..], args);

    let replaced = ["/usr/bin/install", "/bin/mv"].as_slice();
    let provisioned = [helper.as_str()];
    let logs = log_dir.join("brokerd");
    let mut drifts = vec![
        (None, "current", "current", [].as_slice()),
        (
            Some((&env.rundir_helper, Drift::Mode(0o775))),
            "differs",
            "differs",
            replaced,
        ),
        (
            Some((&plist, Drift::Mode(0o600))),
            "current",
            "differs",
            replaced,
        ),
        (
            Some((&logs, Drift::Mode(0o755))),
            "current",
            "differs",
            &provisioned,
        ),
    ];
    if let Some(group) = other_group() {
        drifts.extend([
            (
                Some((&env.rundir_helper, Drift::Group(group))),
                "differs",
                "differs",
                replaced,
            ),
            (
                Some((&plist, Drift::Group(group))),
                "current",
                "differs",
                replaced,
            ),
            (
                Some((run_dir, Drift::Group(group))),
                "current",
                "differs",
                &provisioned,
            ),
        ]);
    }
    if cfg!(target_os = "macos") {
        drifts.extend([
            (
                Some((&env.rundir_helper, Drift::Acl("everyone allow write"))),
                "differs",
                "differs",
                replaced,
            ),
            (
                Some((&plist, Drift::Acl("everyone allow write"))),
                "current",
                "differs",
                replaced,
            ),
            (
                Some((&logs, Drift::Acl("everyone allow list"))),
                "current",
                "differs",
                &provisioned,
            ),
        ]);
    }
    for (drift, helper_status, rundir_status, programs) in drifts {
        if let Some((path, drift)) = &drift {
            drift.apply(path);
        }
        let (out, code, calls, _) = upgrade(true, false);
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            [
                step_status(&out, "rundir-helper"),
                step_status(&out, "rundir")
            ],
            [Some(helper_status), Some(rundir_status)],
            "{drift:?}"
        );
        assert!(calls.is_empty());
        let (out, code, _, sudo) = upgrade(false, false);
        assert_eq!(code, EXIT_OK, "{drift:?} {:#?}", out.steps);
        assert_eq!(
            sudo.iter()
                .map(|(program, _)| program.as_str())
                .collect::<Vec<_>>(),
            programs,
            "{drift:?}"
        );
        let (out, _, _, _) = upgrade(true, false);
        for step in ["rundir-helper", "rundir"] {
            assert_eq!(step_status(&out, step), Some("current"), "{drift:?}");
        }
    }

    fs::remove_dir(&lane).unwrap();
    symlink(&prefix, &lane).unwrap();
    let migrated = fs::read(&plist).unwrap();
    write_file(&plist, &legacy, 0o644);
    let (out, code, calls, _) = upgrade(false, false);
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(step_status(&out, "rundir"), Some("failed"));
    assert_eq!(step_status(&out, "service-foremand"), Some("ok"));
    assert!(calls.iter().any(|(_, program, _)| program == "launchctl"));
    assert_eq!(fs::read(&plist).unwrap(), migrated);
}

#[test]
fn upgrade_leaves_the_boot_job_alone_unless_the_helper_matches_the_release() {
    #[derive(Debug, PartialEq)]
    enum Failure {
        NoSource,
        Replace,
        UntrustedParent,
    }
    use Failure::{NoSource, Replace, UntrustedParent};

    let mut cases = vec![
        (None, NoSource, "skipped"),
        (Some(0o755), NoSource, "skipped"),
        (Some(0o775), Replace, "failed"),
        (Some(0o755), Replace, "failed"),
    ];
    if cfg!(target_os = "macos") {
        cases.push((Some(0o755), UntrustedParent, "failed"));
    }
    for (installed, failure, helper_status) in cases {
        let tmp = TempDir::new().unwrap();
        let env = rundir_env(&tmp);
        let plist = plist_path(&env.system_launchd_dir);
        write_file(&plist, "<plist/>", 0o644);
        if let Some(mode) = installed {
            write_file(&env.rundir_helper, "stale", mode);
        }
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        match failure {
            NoSource => {
                ops.native_assets.remove(BUNDLED_RUNDIR_HELPER);
            }
            Replace => ops.service_fail_on = Some(env.rundir_helper.display().to_string()),
            UntrustedParent => Drift::Acl("everyone allow add_file,delete_child")
                .apply(env.rundir_helper.parent().unwrap()),
        }

        let (out, code) = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap();

        let case = format!("{installed:?} {failure:?}");
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
        assert_eq!(
            step_status(&out, "rundir-helper"),
            Some(helper_status),
            "{case}"
        );
        assert_eq!(step_status(&out, "rundir"), Some("failed"), "{case}");
        for independent in ["foreman-skills", "service-foremand", "doctor"] {
            assert_eq!(step_status(&out, independent), Some("ok"), "{case}");
        }
        let helper = env.rundir_helper.to_str().unwrap();
        let calls = ops.service_calls.borrow();
        assert!(
            calls.iter().all(|(_, program, args)| program != helper
                && !args.contains(&plist.display().to_string())),
            "{case}"
        );
        assert_eq!(fs::read_to_string(&plist).unwrap(), "<plist/>", "{case}");
        assert!(!env.rundir_roots.run_dir.exists(), "{case}");
        if installed.is_some() {
            assert_eq!(fs::read_to_string(helper).unwrap(), "stale", "{case}");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn installed_root_files_do_not_keep_an_inherited_acl() {
    let tmp = TempDir::new().unwrap();
    let env = rundir_env(&tmp);
    let libexec = env.rundir_helper.parent().unwrap();
    create_dirs(libexec);
    Drift::Acl("everyone allow read,file_inherit").apply(libexec);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.rundir = Some(env.rundir_roots.clone());

    let (out, code) = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap();

    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    let helper = fs::File::open(&env.rundir_helper).unwrap();
    assert!(!foreman_ipc::privilege::has_extended_acl(&helper).unwrap());
    let calls = ops.service_calls.borrow();
    let position = |name| calls.iter().position(|(_, program, _)| program == name);
    assert!(position("/bin/chmod").unwrap() < position("/bin/mv").unwrap());
}

#[test]
fn upgrade_retires_a_legacy_boot_job_that_no_lane_directory_needs() {
    const RESERVED: &str = "/var/run/foreman/broker/foremand-lane.sock";
    const ALIASED: &str = "/private/var/run/foreman/Broker/foremand-lane.sock";
    const MOVED: &str = "/elsewhere/lane.sock";
    enum Job {
        Legacy,
        Helper,
        Other,
    }
    use Job::{Helper, Legacy, Other};

    for (socket, job, remove_fails, checked, applied, removed) in [
        (
            Some(MOVED),
            Legacy,
            false,
            Some("differs"),
            Some("ok"),
            true,
        ),
        (
            Some(MOVED),
            Legacy,
            true,
            Some("differs"),
            Some("failed"),
            false,
        ),
        (Some(MOVED), Helper, false, None, None, false),
        (
            Some(MOVED),
            Other,
            false,
            Some("differs"),
            Some("failed"),
            false,
        ),
        (
            Some(RESERVED),
            Legacy,
            false,
            Some("differs"),
            Some("failed"),
            true,
        ),
        (
            Some(ALIASED),
            Legacy,
            false,
            Some("differs"),
            Some("failed"),
            true,
        ),
        (
            Some(RESERVED),
            Helper,
            false,
            Some("differs"),
            Some("failed"),
            false,
        ),
        (None, Legacy, false, Some("differs"), Some("failed"), false),
        (None, Helper, false, None, None, false),
    ] {
        let tmp = TempDir::new().unwrap();
        let env = rundir_env(&tmp);
        let plist = plist_path(&env.system_launchd_dir);
        let helper = env.rundir_helper.to_str().unwrap();
        write_file(&env.rundir_helper, "helper", 0o755);
        let lane_dir = match socket {
            Some(RESERVED) => "/var/run/foreman/broker",
            _ => "/var/run/foreman/lane",
        };
        let legacy_args = legacy_args(lane_dir, "501", "20");
        let helper_args = [
            "--run-dir",
            "/var/run/foreman",
            "--log-dir",
            "/var/log/foreman",
            "--lane-dir",
            "/var/run/foreman/lane",
            "--uid",
            "501",
            "--gid",
            "20",
        ];
        let contents = match job {
            Legacy => boot_plist("/opt/homebrew/bin/foreman", &legacy_args),
            Helper => boot_plist(helper, &helper_args),
            Other => boot_plist(helper, &helper_args[..8]),
        };
        write_file(&plist, &contents, 0o644);
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        ops.service_fail_on = remove_fails.then(|| plist.display().to_string());
        match socket {
            Some(socket) => {
                *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": socket})));
            }
            None => {
                let home = env.home.as_deref().unwrap();
                fs::remove_file(home.join(".config/foreman/foremand.yml")).unwrap();
            }
        }
        let upgrade = |mode| {
            let args = UpgradeArgs {
                mode,
                ..default_args()
            };
            let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
            (out, code, ops.service_calls.take())
        };
        let detail = |out: &UpgradeOutput| {
            let step = out.steps.iter().find(|step| step.step == "rundir");
            step.map(|step| step.detail.clone()).unwrap_or_default()
        };
        let reserved = matches!(socket, Some(RESERVED | ALIASED));

        for (mode, expected) in [
            (
                UpgradeModeFlags {
                    check: true,
                    ..Default::default()
                },
                checked,
            ),
            (
                UpgradeModeFlags {
                    dry_run: true,
                    ..Default::default()
                },
                checked.map(|_| "planned"),
            ),
        ] {
            let (out, code, calls) = upgrade(mode);
            assert_eq!(code, EXIT_OK);
            assert_eq!(step_status(&out, "rundir"), expected, "{socket:?}");
            assert_eq!(detail(&out).contains("reserved"), reserved);
            assert!(calls.is_empty());
            assert_eq!(fs::read_to_string(&plist).unwrap(), contents);
        }

        let (out, code, calls) = upgrade(UpgradeModeFlags::default());
        assert_eq!(step_status(&out, "rundir-helper"), None);
        assert_eq!(step_status(&out, "rundir"), applied, "{:#?}", out.steps);
        assert_eq!(code == EXIT_OK, applied != Some("failed"));
        assert_eq!(detail(&out).contains("reserved"), reserved);
        assert_eq!(plist.exists(), !removed, "{socket:?}");
        let unloaded = calls.iter().any(|(sudo, program, args)| {
            *sudo
                && program == "launchctl"
                && args[..] == ["bootout", "system/com.vulcancodehq.foreman.rundir"]
        });
        assert_eq!(unloaded, removed, "{socket:?}");
        assert!(!env.rundir_roots.run_dir.exists());
        if removed && !reserved {
            let (out, code, _) = upgrade(UpgradeModeFlags::default());
            assert_eq!((code, step_status(&out, "rundir")), (EXIT_OK, None));
        }
    }
}

#[test]
fn upgrade_preserves_a_boot_job_it_cannot_identify_trust_or_prove_unneeded() {
    type Tamper = fn(&UpgradeEnv, &FakeOps, &Path);
    fn rewrite(plist: &Path, from: &str, to: &str) {
        let contents = fs::read_to_string(plist).unwrap();
        assert!(contents.contains(from), "{from}");
        fs::write(plist, contents.replacen(from, to, 1)).unwrap();
    }
    fn report(ops: &FakeOps, socket: Value) {
        *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": socket})));
    }
    fn agent(env: &UpgradeEnv) -> PathBuf {
        services::foremand_launchagent(env.home.as_deref()).unwrap()
    }

    const PROGRAM: &str = "<string>/opt/homebrew/bin/foreman</string>";
    let mut cases: Vec<(&str, Tamper)> = vec![
        ("other executable", |_, _, plist| {
            rewrite(plist, PROGRAM, "<string>/usr/local/bin/other</string>");
        }),
        ("relative executable", |_, _, plist| {
            rewrite(plist, PROGRAM, "<string>bin/foreman</string>");
        }),
        ("leading argument", |_, _, plist| {
            rewrite(plist, "<array>", "<array><string>/bin/sh</string>");
        }),
        ("non-string argument", |_, _, plist| {
            rewrite(plist, "</array>", "<true/></array>");
        }),
        ("other operation", |_, _, plist| {
            rewrite(plist, "ensure-rundir", "native");
        }),
        ("program override", |_, _, plist| {
            rewrite(
                plist,
                "<key>RunAtLoad</key>",
                "<key>Program</key><string>/usr/local/bin/other</string><key>RunAtLoad</key>",
            );
        }),
        ("extra key", |_, _, plist| {
            rewrite(
                plist,
                "<key>RunAtLoad</key>",
                "<key>StandardErrorPath</key><string>/tmp/log</string><key>RunAtLoad</key>",
            );
        }),
        ("disabled at load", |_, _, plist| {
            rewrite(plist, "<true/>", "<false/>")
        }),
        ("other process type", |_, _, plist| {
            rewrite(plist, ">Standard<", ">Background<");
        }),
        ("extra argument", |_, _, plist| {
            rewrite(plist, "</array>", "<string>--verbose</string></array>");
        }),
        ("missing flag", |_, _, plist| {
            rewrite(plist, "<string>--gid</string><string>20</string>", "");
        }),
        ("root user", |_, _, plist| rewrite(plist, ">501<", ">0<")),
        ("other lane directory", |_, _, plist| {
            rewrite(plist, "/var/run/foreman/lane", "/var/run/foreman/../lane");
        }),
        ("other label", |_, _, plist| {
            rewrite(plist, "foreman.rundir", "foreman.other");
        }),
        ("not a plist", |_, _, plist| fs::write(plist, "{").unwrap()),
        ("writable file", |_, _, plist| {
            Drift::Mode(0o666).apply(plist);
        }),
        ("writable directory", |env, _, _| {
            Drift::Mode(0o777).apply(&env.system_launchd_dir);
        }),
        ("symlinked directory", |env, _, _| {
            let elsewhere = env.system_launchd_dir.with_extension("elsewhere");
            fs::rename(&env.system_launchd_dir, &elsewhere).unwrap();
            symlink(&elsewhere, &env.system_launchd_dir).unwrap();
        }),
        ("numeric socket", |_, ops, _| report(ops, json!(7))),
        ("empty socket", |_, ops, _| report(ops, json!(""))),
        ("root socket", |_, ops, _| report(ops, json!("/"))),
        ("relative socket", |_, ops, _| {
            report(ops, json!("lane.sock"))
        }),
        ("traversing socket", |_, ops, _| {
            report(
                ops,
                json!("/elsewhere/../var/run/foreman/lane/foremand-lane.sock"),
            );
        }),
        ("unnormalized socket", |_, ops, _| {
            report(ops, json!("/var/run/foreman//lane/foremand-lane.sock"));
        }),
        ("empty LaunchAgent", |env, ops, _| {
            *ops.status.borrow_mut() = Ok(None);
            fs::write(agent(env), "<plist version=\"1.0\"><dict/></plist>").unwrap();
        }),
        ("empty executable", |env, ops, _| {
            *ops.status.borrow_mut() = Ok(None);
            write_launchagent(&agent(env), vec![""]);
        }),
        ("bare --config", |env, ops, _| {
            *ops.status.borrow_mut() = Ok(None);
            write_launchagent(&agent(env), vec!["/prefix/bin/foremand", "--config"]);
        }),
        ("trailing --config", |env, ops, _| {
            *ops.status.borrow_mut() = Ok(None);
            let config = env.home.as_deref().unwrap().join("moved.yaml");
            write_file(&config, "lane_socket_path: /elsewhere/lane.sock\n", 0o600);
            let args = vec![
                "/prefix/bin/foremand",
                "--config",
                config.to_str().unwrap(),
                "--config",
            ];
            write_launchagent(&agent(env), args);
        }),
        ("wrapped foremand", |env, ops, _| {
            *ops.status.borrow_mut() = Ok(None);
            write_launchagent(&agent(env), vec!["/bin/sh", "-c", "exec foremand"]);
        }),
    ];
    if cfg!(target_os = "macos") {
        cases.extend([
            (
                "directory ACL",
                (|env, _, _| {
                    Drift::Acl("everyone allow add_file,delete_child")
                        .apply(&env.system_launchd_dir);
                }) as Tamper,
            ),
            ("file ACL", |_, _, plist| {
                Drift::Acl("everyone allow write").apply(plist);
            }),
        ]);
    }
    for (case, tamper) in cases {
        let tmp = TempDir::new().unwrap();
        let env = rundir_env(&tmp);
        let plist = plist_path(&env.system_launchd_dir);
        let args = legacy_args("/var/run/foreman/lane", "501", "20");
        write_file(
            &plist,
            &boot_plist("/opt/homebrew/bin/foreman", &args),
            0o644,
        );
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        report(&ops, json!("/elsewhere/lane.sock"));
        tamper(&env, &ops, &plist);
        let before = fs::read(&plist).unwrap();

        for check in [true, false] {
            let mut args = default_args();
            args.mode.check = check;
            let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
            let (status, exit) = if check {
                ("differs", EXIT_OK)
            } else {
                ("failed", EXIT_USAGE_OR_ERROR)
            };
            assert_eq!(step_status(&out, "rundir"), Some(status), "{case}");
            assert_eq!(code, exit, "{case}");
        }

        assert_eq!(fs::read(&plist).unwrap(), before, "{case}");
        assert!(
            ops.service_calls.borrow().iter().all(|(_, program, args)| {
                program != "/bin/rm" && args.iter().all(|arg| !arg.contains("foreman.rundir"))
            }),
            "{case}"
        );
    }
}

#[test]
fn upgrade_refuses_to_manage_a_boot_plist_in_an_untrusted_directory() {
    type Tamper = fn(&Path);
    let mut cases: Vec<(&str, Tamper)> = vec![
        ("mode", |dir| Drift::Mode(0o777).apply(dir)),
        ("symlink", |dir| {
            let elsewhere = dir.with_extension("elsewhere");
            fs::rename(dir, &elsewhere).unwrap();
            symlink(&elsewhere, dir).unwrap();
        }),
    ];
    if cfg!(target_os = "macos") {
        cases.push(("ACL", |dir| {
            Drift::Acl("everyone allow add_file,delete_child").apply(dir);
        }));
    }
    for (case, tamper) in cases {
        let tmp = TempDir::new().unwrap();
        let env = rundir_env(&tmp);
        let plist = plist_path(&env.system_launchd_dir);
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        let upgrade = |check| {
            let mut args = default_args();
            args.mode.check = check;
            args.force = true;
            let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
            let sudo: Vec<_> = ops
                .service_calls
                .take()
                .into_iter()
                .filter(|(sudo, _, _)| *sudo)
                .collect();
            (step_status(&out, "rundir").map(str::to_owned), code, sudo)
        };
        assert_eq!(upgrade(false).1, EXIT_OK);
        assert_eq!(upgrade(true).0.as_deref(), Some("current"));
        let before = fs::read(&plist).unwrap();

        tamper(&env.system_launchd_dir);
        assert_eq!(upgrade(true).0.as_deref(), Some("differs"), "{case}");
        let (status, code, sudo) = upgrade(false);
        assert_eq!(status.as_deref(), Some("failed"), "{case}");
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
        assert!(sudo.is_empty(), "{case}: {sudo:?}");
        assert_eq!(fs::read(&plist).unwrap(), before, "{case}");
    }
}

#[test]
fn upgrade_recovers_the_lane_record_after_foremand_restarts() {
    for (same_version, first_probe, timeout) in [
        (
            true,
            Err("connection reset".to_owned()),
            Some(Duration::from_secs(2)),
        ),
        (false, Ok(None), None),
    ] {
        let version = "0.266.6";
        let tmp = TempDir::new().unwrap();
        let mut env = rundir_env(&tmp);
        let releases = tmp.path().join("releases");
        if same_version {
            env.current_version = version.to_owned();
            write_release(&lane_pair::release_root(&releases, version), "current");
            let prefix = tmp.path().join("prefix/share/foreman");
            write_file(
                &prefix.join("libexec/foreman-roles-helper"),
                "current",
                0o755,
            );
            write_file(&env.roles_helper, "current", 0o755);
            write_file(
                &prefix.join("libexec/foreman-rundir-helper"),
                "current",
                0o755,
            );
            let sidecar = "com.vulcancodehq.foreman.brokerd.plist";
            let plist = r#"<plist version="1.0"><dict><key>RunAtLoad</key><true/></dict></plist>"#;
            write_file(&prefix.join("launchd").join(sidecar), plist, 0o644);
            write_file(&env.system_launchd_dir.join(sidecar), plist, 0o644);
            fs::set_permissions(prefix.parent().unwrap(), fs::Permissions::from_mode(0o775))
                .unwrap();
        }
        let record = env
            .home
            .as_ref()
            .unwrap()
            .join(".local/state/foreman")
            .join(lane_pair::RECORD_FILE);
        write_file(
            &record,
            r#"{"release":"0.266.4","accounts":[],"failed":[]}"#,
            0o600,
        );
        let mut ops = FakeOps::new_happy(version, "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        *ops.status.borrow_mut() = Ok(Some(
            json!({"lane_socket_path": PRIVATE_SOCKET, "lane_users": ["foreman-lane"]}),
        ));
        ops.status_outs.borrow_mut().extend([Ok(None), first_probe]);
        ops.doctor_lane_record = Some((
            record,
            lane_pair::LaneRecord {
                release: version.to_owned(),
                accounts: vec!["foreman-lane".to_owned()],
                failed: Vec::new(),
                gh_wrapper_checked: true,
            },
        ));
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane-home"),
            &[HarnessKind::Claude],
        );
        let args = || UpgradeArgs {
            releases_dir: Some(releases.clone()),
            ..default_args()
        };

        let rpc = RpcOptions {
            explicit_timeout: timeout,
            ..test_rpc(true)
        };
        let (out, code) = execute_upgrade(rpc, args(), &env, &ops).unwrap();

        assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
        assert_eq!(
            out.status,
            if same_version {
                "up-to-date"
            } else {
                "upgraded"
            }
        );
        let launchctl: Vec<_> = ops
            .service_calls
            .borrow()
            .iter()
            .filter(|(_, program, _)| program == "launchctl")
            .map(|(_, _, args)| args.clone())
            .collect();
        if same_version {
            assert_eq!(
                launchctl,
                [vec![
                    "kickstart".to_owned(),
                    "-k".to_owned(),
                    format!("gui/{}/com.vulcancodehq.foreman.foremand", env.uid),
                ]]
            );
        } else {
            assert_eq!(
                launchctl
                    .iter()
                    .map(|args| args[0].as_str())
                    .collect::<Vec<_>>(),
                ["bootout", "bootstrap"]
            );
        }
        assert!(env.rundir_roots.run_dir.join("lane").is_dir());
        assert!(plist_path(&env.system_launchd_dir).is_file());
        let record = lane_record(&env);
        assert_eq!(record.release, version);
        assert_eq!(record.accounts, ["foreman-lane"]);
        assert!(record.failed.is_empty());
        assert_eq!(*ops.sleep_calls.borrow(), [POST_RESTART_DOCTOR_RETRY_DELAY]);
        let retry_timeout = Some(timeout.unwrap_or(Duration::from_secs(5)));
        assert_eq!(
            *ops.status_timeouts.borrow(),
            [timeout, retry_timeout, retry_timeout]
        );
        let step_index = |name| out.steps.iter().position(|step| step.step == name).unwrap();
        assert!(step_index("rundir") < step_index("service-foremand"));
        assert!(step_index("service-foremand") < step_index("plugin-claude@foreman-lane"));
        assert_eq!(out.steps.last().unwrap().step, "doctor");
        assert_eq!(step_status(&out, "doctor"), Some("ok"));

        if same_version {
            ops.calls.take();
            ops.service_calls.take();
            ops.sleep_calls.take();
            ops.lanes.calls.take();
            let (out, code) = execute_upgrade(test_rpc(true), args(), &env, &ops).unwrap();
            assert_eq!((code, out.status), (EXIT_OK, "up-to-date"));
            for name in [
                "roles-helper",
                "plist-brokerd",
                "rundir-helper",
                "rundir",
                "service-brokerd",
                "service-foremand",
                "plugin-claude@foreman-lane",
                "doctor",
            ] {
                assert_eq!(step_status(&out, name), Some("ok"), "{name}");
            }
            assert!(ops.downloaded_assets.borrow().is_empty());
            assert!(ops.service_calls.borrow().is_empty());
            assert!(ops.sudo_installs.borrow().is_empty());
            assert!(ops.sleep_calls.borrow().is_empty());
            assert!(
                !lane_commands(&ops)
                    .iter()
                    .any(|cmd| cmd.contains(" plugin install "))
            );
            assert_eq!(
                ops.calls
                    .borrow()
                    .iter()
                    .filter(|call| *call == "query_status")
                    .count(),
                1
            );
        }
    }
}

pub(super) fn provisioned_env_without_launchagent(tmp: &TempDir) -> UpgradeEnv {
    let env = provisioned_env(tmp);
    fs::remove_file(services::foremand_launchagent(env.home.as_deref()).unwrap()).unwrap();
    env
}

pub(super) fn provisioned_env(tmp: &TempDir) -> UpgradeEnv {
    let env = rundir_env(tmp);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.rundir = Some(env.rundir_roots.clone());
    ops.absent_account = None;
    let (out, code) = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    env
}

pub(super) fn rundir_env(tmp: &TempDir) -> UpgradeEnv {
    let mut env = make_env(tmp, Platform::MacOs);
    env.uid = current_euid().max(1);
    for dir in [&env.rundir_roots.run_dir, &env.rundir_roots.log_dir] {
        create_dirs(dir.parent().unwrap());
    }
    env.gid = env.rundir_roots.owner.gid;
    let home = env.home.as_deref().unwrap();
    let config = home.join(".config/foreman/foremand.yml");
    write_file(
        &config,
        &format!("lane_socket_path: {PRIVATE_SOCKET}\n"),
        0o600,
    );
    write_launchagent(
        &services::foremand_launchagent(Some(home)).unwrap(),
        vec!["/prefix/bin/foremand", "--config", config.to_str().unwrap()],
    );
    env
}

pub(super) fn write_launchagent(path: &Path, args: Vec<&str>) {
    create_dirs(path.parent().unwrap());
    let mut manifest = plist::Dictionary::new();
    manifest.insert(
        "ProgramArguments".to_owned(),
        plist::Value::Array(
            args.into_iter()
                .map(|arg| plist::Value::String(arg.to_owned()))
                .collect(),
        ),
    );
    plist::Value::Dictionary(manifest)
        .to_file_xml(path)
        .unwrap();
}
