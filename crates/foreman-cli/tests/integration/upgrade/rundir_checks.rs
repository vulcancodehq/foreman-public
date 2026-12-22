use std::io::Read;

use super::*;
use crate::upgrade::install::parse_elevated;
use crate::upgrade::rundir::{Rundir, discover_lane_socket, plist_path};

const SOCKET: &str = "/var/run/foreman/lane/foremand-lane.sock";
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

    assert_eq!(discover(None, None).as_deref(), Some(Path::new(SOCKET)));
    assert_eq!(
        discover(None, Some(&xdg)).as_deref(),
        Some(Path::new("/elsewhere/lane.sock"))
    );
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
        assert_eq!(
            discover(None, Some(&xdg)).as_deref(),
            Some(Path::new(PRIVATE_SOCKET))
        );
    }

    assert_eq!(
        discover(Some(&json!({"lane_socket_path": SOCKET})), None).as_deref(),
        Some(Path::new(SOCKET))
    );
    assert_eq!(
        discover(Some(&json!({})), None).as_deref(),
        Some(Path::new(PRIVATE_SOCKET))
    );
    assert!(discover(Some(&json!({"lane_socket_path": null})), None).is_none());
    fs::remove_file(&explicit).unwrap();
    symlink(&default, &explicit).unwrap();
    assert!(discover(None, None).is_none());
}

#[test]
fn rundir_only_matches_plain_children_of_either_macos_run_dir_alias() {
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
    ] {
        assert_eq!(
            Rundir::for_socket(
                Path::new(socket),
                Path::new("/usr/local"),
                Path::new("/Library/LaunchDaemons"),
                501,
                20
            )
            .is_some(),
            matches,
            "{socket}"
        );
    }
}

#[test]
fn upgrade_provisions_rundir_before_restarting_foremand_and_repairs_only_drift() {
    let tmp = TempDir::new().unwrap();
    let env = rundir_env(&tmp);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": PRIVATE_SOCKET})));
    ops.rundir = Some(env.system_run_dir.clone());
    let prefix = tmp.path().join("prefix");
    let bin = prefix.join("bin");
    create_dirs(&bin);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o775)).unwrap();
    let plist = plist_path(&env.system_launchd_dir);
    let lane = env.system_run_dir.join("lane");
    let upgrade = |prefix: &Path, check, skip_services| {
        let mut args = default_args();
        args.prefix = Some(prefix.to_owned());
        args.mode.check = check;
        args.skip_services = skip_services;
        args.force = true;
        let result = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        (result, ops.service_calls.take())
    };

    let ((out, code), calls) = upgrade(&prefix, true, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("differs"));
    let step = out.steps.iter().find(|step| step.step == "rundir").unwrap();
    for reason in [
        "/var/run/foreman/lane",
        "com.vulcancodehq.foreman.rundir.plist",
        "foreman upgrade",
    ] {
        assert!(step.detail.contains(reason), "{}", step.detail);
    }
    assert!(calls.is_empty());
    assert!(!lane.exists() && !plist.exists());

    let ((out, code), calls) = upgrade(&prefix, false, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), None);
    assert!(calls.is_empty());
    assert!(!lane.exists() && !plist.exists());

    *ops.status.borrow_mut() = Ok(None);
    let ((out, code), calls) = upgrade(&prefix, false, false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("ok"));
    let uid = env.uid.to_string();
    let gid = env.gid.to_string();
    let args = [
        "__foreman-install-release",
        "ensure-rundir",
        "--run-dir",
        "/var/run/foreman",
        "--lane-dir",
        "/var/run/foreman/lane",
        "--uid",
        &uid,
        "--gid",
        &gid,
    ];
    assert_eq!(
        calls[0],
        (
            true,
            prefix.join("bin/foreman").display().to_string(),
            args.map(str::to_owned).to_vec()
        )
    );
    assert_eq!(
        (calls[1].0, calls[1].1.as_str()),
        (true, "/usr/bin/install")
    );
    assert_eq!(&calls[1].2[..7], ["-o", "0", "-g", "0", "-m", "0644", "--"]);
    assert_eq!((calls[2].0, calls[2].1.as_str()), (true, "/bin/mv"));
    assert_eq!(
        calls[3..]
            .iter()
            .map(|(sudo, program, args)| (*sudo, program.as_str(), args[0].as_str()))
            .collect::<Vec<_>>(),
        [
            (false, "launchctl", "bootout"),
            (false, "launchctl", "bootstrap")
        ]
    );
    assert_eq!(fs::metadata(&plist).unwrap().mode() & 0o7777, 0o644);
    let lane_meta = fs::metadata(&lane).unwrap();
    assert_eq!(
        (lane_meta.uid(), lane_meta.gid(), lane_meta.mode() & 0o7777),
        (env.uid, env.gid, 0o755)
    );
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
    assert_eq!(argv[0], prefix.join("bin/foreman").to_str().unwrap());
    assert_eq!(&argv[1..], args);
    assert_eq!(
        parse_elevated(argv[2..].iter().copied().map(Into::into)).unwrap(),
        ElevatedOperation::EnsureRundir {
            run_dir: "/var/run/foreman".into(),
            lane_dir: "/var/run/foreman/lane".into(),
            uid: env.uid,
            gid: env.gid,
        }
    );

    let ((out, code), calls) = upgrade(&prefix, true, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("current"));
    assert!(calls.is_empty());
    let ((out, code), calls) = upgrade(&prefix, false, false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("ok"));
    assert!(!calls.iter().any(|(sudo, _, _)| *sudo));

    let new_prefix = tmp.path().join("new prefix");
    let original = fs::read(&plist).unwrap();
    let mut open_plist = fs::File::open(&plist).unwrap();
    let ((out, code), calls) = upgrade(&new_prefix, true, false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("differs"));
    assert!(calls.is_empty());
    assert_eq!(fs::read(&plist).unwrap(), original);

    let ((out, code), calls) = upgrade(&new_prefix, false, false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(step_status(&out, "rundir"), Some("ok"));
    assert_eq!(
        calls
            .iter()
            .filter(|(sudo, _, _)| *sudo)
            .map(|(_, program, _)| program.as_str())
            .collect::<Vec<_>>(),
        ["/usr/bin/install", "/bin/mv"]
    );
    let mut previous_bytes = Vec::new();
    open_plist.read_to_end(&mut previous_bytes).unwrap();
    assert_eq!(previous_bytes, original);
    assert_ne!(fs::read(&plist).unwrap(), original);
    let ((out, _), _) = upgrade(&new_prefix, true, false);
    assert_eq!(step_status(&out, "rundir"), Some("current"));

    fs::remove_dir(&lane).unwrap();
    symlink(&new_prefix, &lane).unwrap();
    let ((out, code), calls) = upgrade(&new_prefix, false, false);
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(step_status(&out, "rundir"), Some("failed"));
    assert_eq!(step_status(&out, "service-foremand"), Some("ok"));
    assert!(calls.iter().any(|(_, program, _)| program == "launchctl"));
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
        ops.rundir = Some(env.system_run_dir.clone());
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
        assert!(env.system_run_dir.join("lane").is_dir());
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

pub(super) fn rundir_env(tmp: &TempDir) -> UpgradeEnv {
    let mut env = make_env(tmp, Platform::MacOs);
    env.uid = current_euid().max(1);
    create_dirs(env.system_run_dir.parent().unwrap());
    env.gid = if current_euid() == 0 {
        current_egid()
    } else {
        fs::metadata(env.system_run_dir.parent().unwrap())
            .unwrap()
            .gid()
    };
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

fn write_launchagent(path: &Path, args: Vec<&str>) {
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
