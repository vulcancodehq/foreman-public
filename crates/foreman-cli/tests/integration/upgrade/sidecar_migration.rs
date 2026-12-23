use super::assets::{plist_asset, plist_name};
use super::rundir_checks::{SOCKET, rundir_env, write_launchagent};
use super::*;

pub(super) const VERSION: &str = "0.266.6";
const FLAT_SOCKET: &str = "/var/run/foreman/foremand-lane.sock";
pub(super) const SERVICES: [&str; 5] = ["brokerd", "relayd", "reviewerd", "qad", "diagd"];

fn template(dir: &str, service: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(root.join(dir).join(plist_name(service))).unwrap()
}

pub(super) fn root_launched(service: &str) -> String {
    template("tests/fixtures/launchd-0.318.0", service)
}

pub(super) fn bundled(service: &str) -> String {
    template("../../scripts/launchd", service)
}

pub(super) fn edited(plist: String) -> String {
    plist.replace("<string>Standard</string>", "<string>Adaptive</string>")
}

pub(super) struct Host {
    pub(super) env: UpgradeEnv,
    pub(super) ops: FakeOps,
    pub(super) prefix: PathBuf,
    pub(super) skip_doctor: bool,
    pub(super) force: bool,
    releases: PathBuf,
}

impl Host {
    pub(super) fn upgrading_from_root_sidecars(tmp: &TempDir, lane_socket: Option<&str>) -> Self {
        let env = rundir_env(tmp);
        fs::remove_file(services::foremand_launchagent(env.home.as_deref()).unwrap()).unwrap();
        fs::remove_dir_all(env.home.as_deref().unwrap().join(".config")).unwrap();
        let mut ops = FakeOps::new_happy(VERSION, "aarch64-apple-darwin");
        ops.rundir = Some(env.rundir_roots.clone());
        ops.absent_account = None;
        if let Some(socket) = lane_socket {
            *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": socket})));
        }
        let host = Self {
            env,
            prefix: tmp.path().join("prefix"),
            skip_doctor: false,
            force: false,
            releases: tmp.path().join("releases"),
            ops,
        };
        host.with_share(root_launched)
    }

    pub(super) fn with_binaries_already_installed(mut self) -> Self {
        self.env.current_version = VERSION.to_owned();
        write_release(&lane_pair::release_root(&self.releases, VERSION), "current");
        write_file(
            &self.prefix.join(BUNDLED_RUNDIR_HELPER),
            "rundir-helper",
            0o755,
        );
        self.with_share(bundled)
    }

    pub(super) fn with_share(mut self, plist: fn(&str) -> String) -> Self {
        for service in SERVICES {
            let asset = plist_asset(service);
            write_file(&self.prefix.join(&asset), &plist(service), 0o644);
            self.ops.native_assets.insert(asset, bundled(service));
        }
        self
    }

    pub(super) fn manifest(&self, service: &str) -> PathBuf {
        self.env.system_launchd_dir.join(plist_name(service))
    }

    pub(super) fn install(&self, service: &str, plist: &str) {
        let bin = format!("{}/bin/", self.prefix.display());
        let plist = plist.replace("/usr/local/bin/foreman-", &format!("{bin}foreman-"));
        write_file(&self.manifest(service), &plist, 0o644);
    }

    fn user_name(&self, service: &str) -> Option<String> {
        let plist = plist::Value::from_file(self.manifest(service)).unwrap();
        let user = plist.as_dictionary().unwrap().get("UserName")?;
        user.as_string().map(str::to_owned)
    }

    fn flat(&self, name: &str) -> PathBuf {
        self.env.rundir_roots.run_dir.join(name)
    }

    pub(super) fn leave_dead_flat_socket(&self, name: &str) {
        create_dirs(&self.env.rundir_roots.run_dir);
        drop(UnixListener::bind(self.flat(name)).unwrap());
        write_file(&self.flat(&format!("{name}.lock")), "", 0o600);
    }

    pub(super) fn load_foremand(&self) {
        let agent = services::foremand_launchagent(self.env.home.as_deref()).unwrap();
        write_launchagent(&agent, vec!["/prefix/bin/foremand"]);
    }

    pub(super) fn release_plist(&mut self, service: &str, plist: String) {
        self.ops.native_assets.insert(plist_asset(service), plist);
    }

    pub(super) fn upgrade(&self, mode: UpgradeModeFlags) -> (UpgradeOutput, i32) {
        self.try_upgrade(mode).unwrap()
    }

    fn try_upgrade(&self, mode: UpgradeModeFlags) -> Result<(UpgradeOutput, i32), CliError> {
        let args = UpgradeArgs {
            mode,
            releases_dir: Some(self.releases.clone()),
            skip_doctor: self.skip_doctor,
            force: self.force,
            ..default_args()
        };
        execute_upgrade(test_rpc(true), args, &self.env, &self.ops)
    }

    pub(super) fn launchctl_calls(&self, service: &str) -> Vec<String> {
        let label = format!("com.vulcancodehq.foreman.{service}");
        self.ops
            .service_calls
            .borrow()
            .iter()
            .filter(|(_, program, args)| {
                program == "launchctl" && args.iter().any(|arg| arg.contains(&label))
            })
            .map(|(_, _, args)| args[0].clone())
            .collect()
    }
}

const CHECK: UpgradeModeFlags = UpgradeModeFlags {
    check: true,
    dry_run: false,
};
pub(super) const DRY_RUN: UpgradeModeFlags = UpgradeModeFlags {
    check: false,
    dry_run: true,
};
pub(super) const APPLY: UpgradeModeFlags = UpgradeModeFlags {
    check: false,
    dry_run: false,
};

#[test]
fn sidecars_leave_root_only_after_their_directories_are_provisioned() {
    for socket in [SOCKET, FLAT_SOCKET, "/elsewhere/lane.sock"] {
        let tmp = TempDir::new().unwrap();
        let host = Host::upgrading_from_root_sidecars(&tmp, Some(socket));
        host.install("brokerd", &root_launched("brokerd"));

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{socket}: {:#?}", out.steps);
        assert_eq!(host.user_name("brokerd").as_deref(), Some("foreman-broker"));
        let calls = host.ops.service_calls.take();
        let provisioned = calls.iter().find(|(_, _, args)| args[0] == "--run-dir");
        assert_eq!(
            provisioned.unwrap().2.contains(&"--lane-dir".to_owned()),
            socket == SOCKET
        );
        let RundirRoots {
            run_dir, log_dir, ..
        } = &host.env.rundir_roots;
        assert!(run_dir.join("broker").is_dir() && log_dir.join("brokerd").is_dir());
        assert_eq!(run_dir.join("lane").exists(), socket == SOCKET);
        let (out, _) = host.upgrade(CHECK);
        for name in ["rundir-helper", "rundir", "plist-brokerd"] {
            assert_eq!(step_status(&out, name), Some("current"), "{socket} {name}");
        }
    }
}

#[test]
fn the_new_binary_migrates_untouched_0_318_sidecars_after_a_skipped_refresh() {
    let tmp = TempDir::new().unwrap();
    let host = Host::upgrading_from_root_sidecars(&tmp, Some(FLAT_SOCKET))
        .with_binaries_already_installed();
    for service in SERVICES {
        host.install(service, &root_launched(service));
    }
    host.install("relayd", &edited(root_launched("relayd")));
    let edited_plist = fs::read(host.manifest("relayd")).unwrap();
    host.load_foremand();
    let flat = [
        ("brokerd", "broker.sock"),
        ("relayd", "relay.sock"),
        ("reviewerd", "reviewer.sock"),
        ("qad", "qa-lane.sock"),
        ("qad", "qa-founder.sock"),
        ("diagd", "diag.sock"),
    ];
    for (_, name) in flat {
        host.leave_dead_flat_socket(name);
    }
    let (out, _) = host.upgrade(CHECK);
    let step = |out: &UpgradeOutput, service| {
        step_status(out, &format!("plist-{service}")).map(str::to_owned)
    };
    for service in SERVICES {
        assert_eq!(step(&out, service).as_deref(), Some("differs"));
    }
    assert!(host.ops.service_calls.borrow().is_empty());

    let (out, code) = host.upgrade(APPLY);

    assert_eq!(
        (code, out.status),
        (EXIT_OK, "up-to-date"),
        "{:#?}",
        out.steps
    );
    let calls = host.ops.service_calls.borrow().clone();
    let position = |found: &dyn Fn(&str, &[String]) -> bool| {
        calls
            .iter()
            .position(|(_, program, args)| found(program, args))
            .unwrap()
    };
    let provisioned = position(&|_, args| args[0] == "--run-dir");
    for service in SERVICES.into_iter().filter(|service| *service != "relayd") {
        assert_eq!(step(&out, service).as_deref(), Some("ok"), "{service}");
        let manifest = host.manifest(service).display().to_string();
        let replaced =
            position(&|program, args| program == "/bin/mv" && args.last() == Some(&manifest));
        assert!(provisioned < replaced, "{service}: {calls:?}");
        assert_eq!(host.launchctl_calls(service), ["bootout", "bootstrap"]);
        assert!(host.user_name(service).is_some(), "{service}");
    }
    assert_eq!(host.launchctl_calls("foremand"), ["bootout", "bootstrap"]);
    let foremand = position(&|program, args| {
        program == "launchctl" && args.iter().any(|arg| arg.contains("foreman.foremand"))
    });
    let cleaned = position(&|_, args| args[0] == "--remove-flat-sockets");
    assert!(provisioned < foremand && foremand < cleaned, "{calls:?}");
    assert_eq!(step(&out, "relayd").as_deref(), Some("differs"));
    assert_eq!(fs::read(host.manifest("relayd")).unwrap(), edited_plist);
    assert!(host.launchctl_calls("relayd").is_empty());
    assert_eq!(step_status(&out, "legacy-sockets"), Some("ok"));
    for (service, name) in flat {
        let kept = service == "relayd";
        assert_eq!(host.flat(name).exists(), kept, "{name}");
        assert_eq!(host.flat(&format!("{name}.lock")).exists(), kept, "{name}");
    }

    host.ops.service_calls.take();
    let (_, code) = host.upgrade(APPLY);
    assert_eq!(code, EXIT_OK);
    assert!(host.ops.service_calls.borrow().is_empty());
}

#[test]
fn a_retried_migration_reloads_an_older_foremand_before_removing_its_sockets() {
    let reload = &["bootout", "bootstrap"][..];
    for (running, qad_blocked, reloads) in [
        ("0.318.0", false, reload),
        ("0.318.0", true, reload),
        (VERSION, false, &[]),
    ] {
        let case = format!("{running}, qad_blocked={qad_blocked}");
        let tmp = TempDir::new().unwrap();
        let mut host = Host::upgrading_from_root_sidecars(&tmp, Some(FLAT_SOCKET))
            .with_binaries_already_installed();
        host.install("brokerd", &root_launched("brokerd"));
        host.load_foremand();
        host.leave_dead_flat_socket("broker.sock");
        host.ops.foremand_version = running.to_owned();
        let qa_sockets = ["qa-lane.sock", "qa-founder.sock"];
        if qad_blocked {
            host.ops.absent_account = Some("vulcan-qa");
            host.install("qad", &root_launched("qad"));
            for name in qa_sockets {
                host.leave_dead_flat_socket(name);
            }
        }
        let qad_plist = fs::read(host.manifest("qad")).ok();
        let distribution = host.releases.join(VERSION);
        let complete = tmp.path().join("complete");
        fs::rename(&distribution, &complete).unwrap();
        let downloads = host.ops.download_files.take();

        assert!(host.try_upgrade(APPLY).is_err(), "{case}");
        assert!(host.user_name("brokerd").is_some(), "{case}");
        assert!(host.launchctl_calls("foremand").is_empty(), "{case}");
        assert!(host.flat("broker.sock").exists(), "{case}");

        host.ops.service_calls.take();
        host.ops.download_files.replace(downloads);
        fs::remove_dir_all(&distribution).unwrap();
        fs::rename(&complete, &distribution).unwrap();
        let (out, code) = host.upgrade(APPLY);

        let (expected_code, qad_step) = if qad_blocked {
            (EXIT_USAGE_OR_ERROR, Some("failed"))
        } else {
            (EXIT_OK, None)
        };
        assert_eq!(code, expected_code, "{case}: {:#?}", out.steps);
        assert_eq!(step_status(&out, "plist-qad"), qad_step, "{case}");
        assert_eq!(fs::read(host.manifest("qad")).ok(), qad_plist, "{case}");
        assert!(host.launchctl_calls("qad").is_empty(), "{case}");
        for name in qa_sockets {
            assert_eq!(host.flat(name).exists(), qad_blocked, "{case}: {name}");
        }
        assert!(host.launchctl_calls("brokerd").is_empty(), "{case}");
        assert_eq!(host.launchctl_calls("foremand"), reloads, "{case}");
        assert!(!host.flat("broker.sock").exists(), "{case}");
        let calls = host.ops.service_calls.borrow();
        let last = calls.last().unwrap();
        assert_eq!(last.2[0], "--remove-flat-sockets", "{case}: {calls:?}");
    }
}

#[test]
fn unprovisioned_directories_leave_every_installed_sidecar_untouched() {
    type Break = fn(&mut Host);
    let cases: [(&str, Option<&str>, Break); 4] = [
        ("helper not installed", Some(FLAT_SOCKET), |host| {
            host.ops.service_fail_on = Some(host.env.rundir_helper.display().to_string());
        }),
        ("symlinked directory", Some(SOCKET), |host| {
            symlink(&host.env.temp_dir, host.flat("broker")).unwrap();
        }),
        (
            "reserved lane directory",
            Some("/var/run/foreman/broker/foremand-lane.sock"),
            |_| {},
        ),
        ("unknown lane socket", None, |_| {}),
    ];
    let plists = [
        ("previous", root_launched("brokerd")),
        ("current", bundled("brokerd")),
        ("edited", edited(bundled("brokerd"))),
    ];
    for (case, socket, break_host) in cases {
        for (kind, plist) in &plists {
            for converge in [false, true] {
                let tmp = TempDir::new().unwrap();
                let mut host = Host::upgrading_from_root_sidecars(&tmp, socket);
                if converge {
                    host = host.with_binaries_already_installed();
                }
                host.install("brokerd", plist);
                host.leave_dead_flat_socket("broker.sock");
                if socket.is_some() {
                    host.load_foremand();
                }
                host.ops.foremand_version = "0.318.0".to_owned();
                break_host(&mut host);
                let before = fs::read(host.manifest("brokerd")).unwrap();

                let (out, code) = host.upgrade(APPLY);

                let case = format!("{case}, {kind}, converge={converge}");
                assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
                assert_eq!(step_status(&out, "rundir"), Some("failed"), "{case}");
                assert!(host.launchctl_calls("brokerd").is_empty(), "{case}");
                assert_eq!(fs::read(host.manifest("brokerd")).unwrap(), before);
                assert_eq!(step_status(&out, "legacy-sockets"), None, "{case}");
                assert!(host.flat("broker.sock").exists(), "{case}");
                assert!(host.flat("broker.sock.lock").exists(), "{case}");
                if *kind == "previous" {
                    assert_eq!(step_status(&out, "plist-brokerd"), Some("failed"), "{case}");
                } else {
                    assert_eq!(
                        step_status(&out, "service-brokerd"),
                        Some("failed"),
                        "{case}"
                    );
                }
                if !converge || socket.is_none() {
                    continue;
                }
                assert!(host.launchctl_calls("foremand").is_empty(), "{case}");

                host.ops.service_fail_on = None;
                *host.ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": FLAT_SOCKET})));
                if host.flat("broker").is_symlink() {
                    fs::remove_file(host.flat("broker")).unwrap();
                }
                let (out, code) = host.upgrade(APPLY);

                assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
                assert_eq!(host.launchctl_calls("foremand"), ["bootout", "bootstrap"]);
            }
        }
    }
}

#[test]
fn a_broker_left_on_its_old_plist_keeps_an_older_foremand_running_until_a_retry() {
    for (cause, absent_account, bootstrap_failures) in [
        ("rolled back", None, 4),
        ("no service account", Some("foreman-broker"), 0),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut host = Host::upgrading_from_root_sidecars(&tmp, Some(FLAT_SOCKET))
            .with_binaries_already_installed();
        for (service, socket) in [("brokerd", "broker.sock"), ("diagd", "diag.sock")] {
            host.install(service, &root_launched(service));
            host.leave_dead_flat_socket(socket);
        }
        host.load_foremand();
        host.ops.foremand_version = "0.318.0".to_owned();
        host.ops.absent_account = absent_account;
        host.ops.bootstrap_failures.set(bootstrap_failures);

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{cause}: {:#?}", out.steps);
        assert_eq!(step_status(&out, "plist-brokerd"), Some("failed"));
        assert_eq!(host.user_name("brokerd"), None, "{cause}");
        assert!(host.user_name("diagd").is_some(), "{cause}");
        assert!(host.launchctl_calls("foremand").is_empty(), "{cause}");
        assert!(host.flat("broker.sock").exists(), "{cause}");
        assert!(!host.flat("diag.sock").exists(), "{cause}");

        host.ops.absent_account = None;
        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{cause}: {:#?}", out.steps);
        assert!(host.user_name("brokerd").is_some(), "{cause}");
        assert_eq!(host.launchctl_calls("foremand"), ["bootout", "bootstrap"]);
        assert!(!host.flat("broker.sock").exists(), "{cause}");
    }
}

#[test]
fn a_sidecar_without_its_service_account_fails_but_does_not_block_the_others() {
    for (plist, failed) in [
        (root_launched("qad"), "plist-qad"),
        (bundled("qad"), "service-qad"),
        (edited(bundled("qad")), "service-qad"),
    ] {
        for (converge, loaded) in [(false, true), (true, true), (false, false), (true, false)] {
            let tmp = TempDir::new().unwrap();
            let mut host = Host::upgrading_from_root_sidecars(&tmp, Some(FLAT_SOCKET));
            if converge {
                host = host.with_binaries_already_installed();
            }
            host.ops.absent_account = Some("vulcan-qa");
            let services =
                ["brokerd", "qad"].map(|name| format!("com.vulcancodehq.foreman.{name}"));
            host.ops.loaded_services = Some(
                services[..if loaded { 2 } else { 1 }]
                    .iter()
                    .cloned()
                    .collect(),
            );
            host.install("brokerd", &root_launched("brokerd"));
            host.install("qad", &plist);
            host.leave_dead_flat_socket("broker.sock");
            host.leave_dead_flat_socket("qa-lane.sock");
            let before = fs::read(host.manifest("qad")).unwrap();

            let (out, code) = host.upgrade(APPLY);

            let case = format!("{failed}, converge={converge}, loaded={loaded}");
            assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
            assert_eq!(step_status(&out, failed), Some("failed"), "{case}");
            assert_eq!(fs::read(host.manifest("qad")).unwrap(), before, "{case}");
            assert!(host.launchctl_calls("qad").is_empty(), "{case}");
            assert!(host.flat("qa-lane.sock").exists(), "{case}");
            assert_eq!(step_status(&out, "rundir"), Some("ok"), "{case}");
            assert_eq!(step_status(&out, "plist-brokerd"), Some("ok"), "{case}");
            assert_eq!(host.launchctl_calls("brokerd"), ["bootout", "bootstrap"]);
            assert!(!host.flat("broker.sock").exists(), "{case}");
        }
    }
}

#[test]
fn flat_socket_cleanup_reports_what_it_keeps() {
    let tmp = TempDir::new().unwrap();
    let host = Host::upgrading_from_root_sidecars(&tmp, Some(SOCKET));
    for service in ["brokerd", "relayd", "diagd"] {
        host.install(service, &root_launched(service));
    }
    for name in ["broker.sock", "foremand-lane.sock", "reviewer.sock"] {
        host.leave_dead_flat_socket(name);
    }
    let live = UnixListener::bind(host.flat("relay.sock")).unwrap();
    let victim = tmp.path().join("victim.sock");
    drop(UnixListener::bind(&victim).unwrap());
    symlink(&victim, host.flat("diag.sock")).unwrap();
    let names = || {
        let mut names: Vec<_> = fs::read_dir(&host.env.rundir_roots.run_dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| !entry.file_type().unwrap().is_dir())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let before = names();

    let (out, _) = host.upgrade(DRY_RUN);
    assert_eq!(step_status(&out, "legacy-sockets"), Some("planned"));
    assert_eq!(names(), before);

    let (out, code) = host.upgrade(APPLY);
    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    let step = out.steps.iter().find(|step| step.step == "legacy-sockets");
    let step = step.unwrap();
    assert_eq!(step.status, "ok");
    for name in ["broker.sock", "relay.sock", "diag.sock"] {
        assert!(step.detail.contains(host.flat(name).to_str().unwrap()));
    }
    let kept = [
        "diag.sock",
        "foremand-lane.sock",
        "foremand-lane.sock.lock",
        "relay.sock",
        "reviewer.sock",
        "reviewer.sock.lock",
    ];
    assert_eq!(names(), kept);
    assert!(victim.exists());

    drop(live);
    let (_, code) = host.upgrade(APPLY);
    assert_eq!(code, EXIT_OK);
    assert!(!host.flat("relay.sock").exists());
}
