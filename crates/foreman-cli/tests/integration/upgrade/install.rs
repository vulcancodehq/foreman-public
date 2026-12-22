use super::*;
use crate::upgrade::install::{
    replace_installed, stage_in, validate_elevated_installer, validate_rundir,
};

#[test]
fn staged_share_preserves_only_executable_status() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("nested dir");
    create_dirs(&dir);
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let executable = dir.join("tool");
    let data = dir.join("data");
    for (path, mode) in [(&executable, 0o700), (&data, 0o600)] {
        fs::write(path, []).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let copied = tmp.path().join("share");
    copy_dir_recursive(&dir, &copied).unwrap();
    let executable = copied.join("tool");
    let data = copied.join("data");
    for (path, mode) in [
        (copied.as_path(), 0o755),
        (&executable, 0o755),
        (&data, 0o644),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().mode() & 0o7777,
            mode,
            "{path:?}"
        );
    }
}

#[test]
fn rundir_provisions_and_repairs_directories_without_following_symlinks() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let run = root.join("foreman");
    let lane = run.join("lane");
    let uid = current_euid().max(1);
    let gid = if current_euid() == 0 {
        current_egid()
    } else {
        fs::metadata(&root).unwrap().gid()
    };
    let provision = || ensure_rundir_at(&run, "lane", uid, gid);

    provision().unwrap();
    let lane_meta = fs::symlink_metadata(&lane).unwrap();
    assert_eq!((lane_meta.uid(), lane_meta.gid()), (uid, gid));
    if current_euid() == 0 {
        let run_meta = fs::symlink_metadata(&run).unwrap();
        assert_eq!((run_meta.uid(), run_meta.gid()), (0, 0));
    }
    for path in [&run, &lane] {
        assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o7777, 0o755);
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    provision().unwrap();
    for path in [&run, &lane] {
        assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o7777, 0o755);
    }
    assert_eq!(fs::symlink_metadata(&lane).unwrap().ino(), lane_meta.ino());

    let target = root.join("untouched");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    for path in [&lane, &run] {
        fs::remove_dir(path).unwrap();
        symlink(&target, path).unwrap();
        assert!(provision().is_err());
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().mode() & 0o7777,
            0o700
        );
        fs::remove_file(path).unwrap();
        fs::write(path, b"regular file").unwrap();
        assert!(provision().is_err());
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn elevated_rundir_rejects_paths_and_ids_outside_its_authority() {
    for run_dir in [foreman_protocol::RUN_DIR, rundir::PRIVATE_RUN_DIR] {
        let lane = Path::new(run_dir).join("lane_1-test");
        assert_eq!(
            validate_rundir(Path::new(run_dir), &lane, 501, 20).unwrap(),
            "lane_1-test"
        );
    }
    for (run, lane, uid, gid) in [
        ("/tmp/foreman", "/tmp/foreman/lane", 501, 20),
        ("/var/run/./foreman", "/var/run/foreman/lane", 501, 20),
        ("/var/run/foreman\0", "/var/run/foreman/lane", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/.", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/..", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/a/../lane", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/a/lane", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/lane/", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/-lane", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/lane\0", 501, 20),
        ("/var/run/foreman", "/private/var/run/foreman/lane", 501, 20),
        ("/var/run/foreman", "/var/run/foreman/lane", 0, 20),
        ("/var/run/foreman", "/var/run/foreman/lane", 501, u32::MAX),
    ] {
        assert!(
            validate_rundir(Path::new(run), Path::new(lane), uid, gid).is_err(),
            "{run:?} {lane:?} {uid}:{gid}"
        );
    }
}

#[test]
fn writable_install_rolls_back_all_binaries_if_share_swap_fails() {
    let tmp = TempDir::new().unwrap();
    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(bundle.join("bin")).unwrap();
    fs::create_dir_all(bundle.join("share/foreman")).unwrap();
    for bin in NATIVE_BINARIES {
        let p = bundle.join("bin").join(bin);
        fs::write(&p, format!("NEW-{bin}")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(bundle.join("share/foreman/data.txt"), "NEW-SHARE").unwrap();

    let prefix = tmp.path().join("prefix");
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("share/foreman")).unwrap();
    for bin in NATIVE_BINARIES {
        fs::write(prefix.join("bin").join(bin), format!("OLD-{bin}")).unwrap();
    }
    fs::write(prefix.join("share/foreman/data.txt"), "OLD-SHARE").unwrap();

    fs::remove_file(prefix.join("bin/foreman-diagd")).unwrap();
    fs::create_dir_all(prefix.join("bin/foreman-diagd")).unwrap();
    assert!(install_native_writable(&bundle, &prefix).is_err());

    for bin in &NATIVE_BINARIES[..NATIVE_BINARIES.len() - 1] {
        assert_eq!(
            fs::read_to_string(prefix.join("bin").join(bin)).unwrap(),
            format!("OLD-{bin}")
        );
    }
    assert_eq!(
        fs::read_to_string(prefix.join("share/foreman/data.txt")).unwrap(),
        "OLD-SHARE"
    );
    let leftovers: Vec<_> = fs::read_dir(prefix.join("bin"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover staging files: {leftovers:?}"
    );
}

#[test]
fn full_writable_upgrade_installs_all_8_binaries_share_plugins_macos_services_and_doctor() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let prefix = tmp.path().join("prefix");
    let releases = tmp.path().join("releases");

    fs::create_dir_all(prefix.join("share/foreman/old")).unwrap();
    fs::write(prefix.join("share/foreman/old/stale.txt"), "stale").unwrap();
    for ver in ["0.266.9", "0.266.10"] {
        let d = releases
            .join(ver)
            .join(format!("foreman-distribution-{ver}"));
        write_file(&d.join("install.mjs"), "// prev\n", 0o644);
        write_file(&d.join("release.json"), "{}\n", 0o644);
    }

    let incomplete = releases.join("0.266.11/foreman-distribution-0.266.11");
    write_file(&incomplete.join("install.mjs"), "// incomplete\n", 0o644);
    let expected_prev = releases.join("0.266.10/foreman-distribution-0.266.10");

    for svc in ["brokerd", "diagd", "qad"] {
        fs::write(
            env.system_launchd_dir
                .join(format!("com.vulcancodehq.foreman.{svc}.plist")),
            "<plist/>",
        )
        .unwrap();
    }
    let agent_dir = env.home.as_ref().unwrap().join("Library/LaunchAgents");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("com.vulcancodehq.foreman.foremand.plist"),
        "<plist/>",
    )
    .unwrap();

    let mut ops = FakeOps::new_happy("0.266.12", "aarch64-apple-darwin");
    ops.loaded_services = Some(
        [
            "com.vulcancodehq.foreman.brokerd".to_owned(),
            "com.vulcancodehq.foreman.foremand".to_owned(),
        ]
        .into_iter()
        .collect(),
    );
    let mut args = default_args();
    args.prefix = Some(prefix.clone());
    args.releases_dir = Some(releases.clone());

    let sock = tmp.path().join("custom.sock");
    let rpc = RpcOptions {
        json: true,
        socket: Some(&sock),
        explicit_timeout: Some(Duration::from_millis(12_345)),
    };
    let (out, code) = execute_upgrade(rpc, args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.status, "upgraded");
    assert!(!out.dry_run);
    assert_eq!(out.target_version.as_deref(), Some("0.266.12"));

    for host in HarnessKind::ALL {
        let user = env.home.as_ref().unwrap();
        let link = user.join(crate::skills::host_dir(*host)).join("foreman");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            user.join(".local/state/foreman/rendered-skills")
                .join(host.as_str())
                .join("foreman")
        );
        assert!(link.join("SKILL.md").is_file());
    }

    for bin in NATIVE_BINARIES {
        let p = prefix.join("bin").join(bin);
        let meta = fs::symlink_metadata(&p).unwrap();
        assert!(meta.file_type().is_file(), "missing binary {bin}");
        assert_eq!(meta.mode() & 0o777, 0o755);
    }
    assert!(
        prefix
            .join("share/foreman/scripts/qa/capture-shim.mjs")
            .is_file()
    );
    assert!(!prefix.join("share/foreman/old/stale.txt").exists());
    assert!(ops.sudo_installs.borrow().is_empty());

    assert_eq!(fs::read_dir(&env.temp_dir).unwrap().count(), 0);

    let node_calls = ops.node_calls.borrow();
    let expected_bin_prefix = format!("{}:", prefix.join("bin").display());
    assert!(
        node_calls
            .iter()
            .all(|(_, p)| p.starts_with(&expected_bin_prefix))
    );
    assert!(node_calls.iter().any(|(a, _)| {
        a.first().map(String::as_str) == Some("plan")
            && a.get(1).map(String::as_str) == Some("claude")
            && a.contains(&"--previous".to_owned())
            && a.contains(&expected_prev.display().to_string())
    }));
    assert!(node_calls.iter().any(|(a, _)| {
        a.first().map(String::as_str) == Some("plan")
            && a.get(1).map(String::as_str) == Some("agy")
            && a.contains(&"--previous".to_owned())
            && a.contains(&expected_prev.display().to_string())
    }));
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "plugin-agy" && s.status == "ok")
    );
    assert!(ops.host_calls.borrow().iter().any(|(argv, _)| {
        argv == &vec![
            "agy".to_owned(),
            "plugin".to_owned(),
            "install".to_owned(),
            "/dist/agy/plugins/pair".to_owned(),
        ]
    }));

    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "service-diagd" && s.status == "skipped")
    );
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "service-qad" && s.status == "skipped")
    );
    let expected_calls: Vec<_> = [
        (true, "system", "brokerd", &env.system_launchd_dir),
        (false, "gui/501", "foremand", &agent_dir),
    ]
    .into_iter()
    .flat_map(|(sudo, domain, name, dir)| {
        let label = format!("com.vulcancodehq.foreman.{name}");
        [
            (
                sudo,
                "launchctl".to_owned(),
                vec!["bootout".to_owned(), format!("{domain}/{label}")],
            ),
            (
                sudo,
                "launchctl".to_owned(),
                vec![
                    "bootstrap".to_owned(),
                    domain.to_owned(),
                    dir.join(format!("{label}.plist")).display().to_string(),
                ],
            ),
        ]
    })
    .collect();
    assert_eq!(*ops.service_calls.borrow(), expected_calls);

    let doctor_calls = ops.doctor_calls.borrow();
    assert_eq!(doctor_calls.len(), 1);
    assert_eq!(doctor_calls[0].bin, prefix.join("bin/foreman"));
    assert_eq!(doctor_calls[0].socket.as_deref(), Some(sock.as_path()));
    assert_eq!(doctor_calls[0].timeout_ms, Some(12_345));
}

#[test]
fn non_writable_prefix_uses_sudo_and_linux_systemd_reloads_active_sidecars_first() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::Linux);
    let prefix = tmp.path().join("root-prefix");
    let releases = tmp.path().join("releases");

    let user_unit_dir = env.home.as_ref().unwrap().join(".config/systemd/user");
    fs::create_dir_all(&user_unit_dir).unwrap();
    fs::write(user_unit_dir.join("foremand.service"), "[Unit]\n").unwrap();
    fs::write(
        env.system_systemd_dir.join("foreman-relayd.service"),
        "[Unit]\n",
    )
    .unwrap();
    fs::write(
        env.system_systemd_dir.join("foreman-diagd.service"),
        "[Unit]\n",
    )
    .unwrap();

    let mut ops = FakeOps::new_happy("0.266.6", "x86_64-unknown-linux-gnu");
    ops.prefix_writable = false;
    ops.host_bins.remove("codex");
    ops.host_bins.remove("agy");

    ops.loaded_services = Some(
        [
            "foreman-relayd.service".to_owned(),
            "foremand.service".to_owned(),
        ]
        .into_iter()
        .collect(),
    );

    let mut args = default_args();
    args.prefix = Some(prefix.clone());
    args.releases_dir = Some(releases);

    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.status, "upgraded");
    assert_eq!(ops.sudo_installs.borrow().len(), 1);
    assert!(matches!(
        &ops.sudo_installs.borrow()[0],
        ElevatedOperation::Native { prefix: installed, .. } if installed == &prefix
    ));
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "plugin-codex" && s.status == "skipped")
    );
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "plugin-agy" && s.status == "skipped")
    );
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "service-diagd" && s.status == "skipped")
    );

    let svc_calls = ops.service_calls.borrow();
    assert_eq!(svc_calls.len(), 2);
    assert_eq!(
        svc_calls[0],
        (
            true,
            "systemctl".to_owned(),
            vec!["restart".to_owned(), "foreman-relayd.service".to_owned()]
        )
    );
    assert_eq!(
        svc_calls[1],
        (
            false,
            "systemctl".to_owned(),
            vec![
                "--user".to_owned(),
                "restart".to_owned(),
                "foremand.service".to_owned()
            ]
        )
    );
}

#[test]
fn elevated_native_install_uses_a_trusted_executable_before_replacing_it() {
    for (sudo_ok, bin_mode) in [(true, 0o755), (false, 0o755), (true, 0o775)] {
        let tmp = TempDir::new().unwrap();
        let env = make_env(&tmp, Platform::Linux);
        let prefix = tmp.path().join("prefix");
        let binary = prefix.join("bin/foreman");
        write_file(&binary, "old binary", 0o755);
        fs::set_permissions(prefix.join("bin"), fs::Permissions::from_mode(bin_mode)).unwrap();
        let mut ops = FakeOps::new_happy("0.266.6", "x86_64-unknown-linux-gnu");
        ops.prefix_writable = false;
        ops.sudo_install_ok = sudo_ok;
        #[cfg(target_os = "linux")]
        let running = fs::File::open(&binary).unwrap();
        #[cfg(target_os = "linux")]
        let running_link = PathBuf::from(format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&running)
        ));
        #[cfg(target_os = "linux")]
        let observed = running_link.clone();
        #[cfg(not(target_os = "linux"))]
        let observed = binary.clone();
        ops.observe_elevated_exe = Some(observed);
        let mut args = default_args();
        args.prefix = Some(prefix.clone());
        args.skip_services = true;
        args.skip_doctor = true;
        let result = execute_upgrade(test_rpc(true), args, &env, &ops);
        assert_eq!(
            result.is_ok(),
            sudo_ok,
            "bin mode={bin_mode:o}: {:?}",
            result.as_ref().err()
        );
        let elevated_contents = if bin_mode == 0o775 {
            "#!/bin/sh\necho foreman\n"
        } else {
            "old binary"
        };
        assert_eq!(
            ops.elevated_exe_contents.borrow().as_slice(),
            [Some(elevated_contents.to_owned())]
        );
        assert!(matches!(ops.sudo_installs.borrow().as_slice(), [
            ElevatedOperation::Native { prefix: actual, .. }
        ] if actual == &prefix));
        let installed = fs::read_to_string(&binary).unwrap();
        assert_eq!(installed == "old binary", !sudo_ok);
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::read_link(&running_link)
                .unwrap()
                .canonicalize()
                .is_err(),
            sudo_ok
        );
    }
}

#[test]
fn existing_group_writable_prefixes_allow_installation_without_following_symlinks() {
    for (mode, link, passes) in [
        (0o775, false, true),
        (0o777, false, false),
        (0o775, true, false),
    ] {
        let tmp = TempDir::new().unwrap();
        let bundle = native_fixture(tmp.path());
        let prefix = tmp.path().join("prefix");
        let other = tmp.path().join("other-bin");
        create_dirs(&prefix.join("share"));
        create_dirs(&other);
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(prefix.join("share"), fs::Permissions::from_mode(0o775)).unwrap();
        if link {
            symlink(&other, prefix.join("bin")).unwrap();
        } else {
            create_dirs(&prefix.join("bin"));
            fs::set_permissions(prefix.join("bin"), fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(
            install_native_writable(&bundle, &prefix).is_ok(),
            passes,
            "mode={mode:o}, link={link}"
        );
        assert_eq!(prefix.join("bin/foreman").is_file(), passes);
        assert!(!other.join("foreman").exists());
    }
}

#[test]
fn elevated_installer_selects_only_trusted_binaries() {
    let tmp = TempDir::new().unwrap();
    let installed_bin = tmp.path().join("prefix/bin");
    let installed = installed_bin.join("foreman");
    write_file(&installed, "installed", 0o755);
    let stage = stage_in(tmp.path()).unwrap();
    let bundle = native_fixture(stage.path());
    verify_extracted_native_bundle(&bundle).unwrap();
    let staged = bundle.join("bin/foreman");

    for (installed_mode, staged_mode, expected) in [
        (0o755, 0o755, Some(&installed)),
        (0o775, 0o755, Some(&staged)),
        (0o775, 0o775, None),
    ] {
        fs::set_permissions(&installed_bin, fs::Permissions::from_mode(installed_mode)).unwrap();
        fs::set_permissions(bundle.join("bin"), fs::Permissions::from_mode(staged_mode)).unwrap();
        assert_eq!(
            validate_elevated_installer(&installed).is_ok(),
            installed_mode == 0o755
        );
        let resolved = resolve_elevated_installer(Ok(installed.clone()), &bundle);
        if let Some(expected) = expected {
            assert_eq!(resolved.as_ref().unwrap(), expected);
        } else {
            assert!(resolved.unwrap_err().contains("sudo foreman upgrade"));
        }
    }
}

#[test]
fn existing_install_rejects_group_writable_directories() {
    let tmp = TempDir::new().unwrap();
    let ancestor = tmp.path().join("ancestor");
    let bin = ancestor.join("bin");
    create_dirs(&bin);
    let installed = bin.join("foreman");
    let source = tmp.path().join("source");
    write_file(&source, "new", 0o755);
    let uid = foreman_ipc::current_euid();
    if uid == 0 {
        let gid = nix::unistd::Gid::from_raw(1000);
        for dir in [&ancestor, &bin] {
            nix::unistd::chown(dir, None, Some(gid)).unwrap();
        }
    }
    for (ancestor_mode, leaf_mode, accepted) in [
        (0o755, 0o755, true),
        (0o775, 0o755, false),
        (0o755, 0o775, false),
        (0o755, 0o777, false),
    ] {
        write_file(&installed, "old", 0o755);
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(ancestor_mode)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(leaf_mode)).unwrap();
        assert_eq!(
            validate_elevated_installer(&installed).is_ok(),
            accepted,
            "ancestor={ancestor_mode:o}, leaf={leaf_mode:o}"
        );
        let result = replace_installed(&source, &installed, 0o755, uid);
        if accepted {
            assert!(result.unwrap());
        } else {
            assert!(
                result.is_err(),
                "ancestor={ancestor_mode:o}, leaf={leaf_mode:o}"
            );
        }
        assert_eq!(
            fs::read_to_string(&installed).unwrap(),
            if accepted { "new" } else { "old" }
        );
    }
}

#[test]
fn new_multi_segment_prefix_has_fixed_modes_under_group_umask() {
    const CHILD: &str = "FOREMAN_PHASE53_TEST_GROUP_UMASK";
    if std::env::var_os(CHILD).is_none() {
        let name = module_path!().split_once("::").unwrap().1;
        let output = Command::new("/bin/sh")
            .args(["-c", r#"umask 002; exec "$@""#, "_"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{name}::new_multi_segment_prefix_has_fixed_modes_under_group_umask"),
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let tmp = TempDir::new().unwrap();
    let bundle = native_fixture(tmp.path());
    let prefix = tmp.path().join("opt/missing/prefix");
    install_native_writable(&bundle, &prefix).unwrap();
    for dir in [
        tmp.path().join("opt"),
        tmp.path().join("opt/missing"),
        prefix.clone(),
        prefix.join("bin"),
        prefix.join("share"),
    ] {
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o755);
    }
}

fn native_fixture(root: &Path) -> PathBuf {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let bundle = root.join("bundle");
    for name in NATIVE_BINARIES {
        write_file(&bundle.join("bin").join(name), name, 0o755);
    }
    write_file(&bundle.join("share/foreman/contents"), "new share", 0o644);
    bundle
}

#[test]
fn a_changed_launchd_manifest_retries_bootstrap_without_repeating_bootout() {
    for failed_bootstraps in [0, 1, 3, 4] {
        let tmp = TempDir::new().unwrap();
        let env = make_env(&tmp, Platform::MacOs);
        let manifest = user_service_manifest_path(Platform::MacOs, env.home.as_deref()).unwrap();
        write_file(&manifest, "<plist/>", 0o644);
        let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.bootstrap_failures.set(failed_bootstraps);
        let args = default_args();
        let run = UpgradeRun::prepare(test_rpc(true), args, &env, &ops).unwrap();
        let mut steps = Vec::new();
        let changed = super::super::services::ManifestChanges {
            foremand: true,
            ..Default::default()
        };
        let restarted = services::restart(
            &run,
            &changed,
            services::ServiceMode::Upgrade,
            true,
            &mut steps,
        )
        .unwrap();
        assert_eq!(
            steps.last().unwrap().status,
            if failed_bootstraps == 4 {
                "failed"
            } else {
                "ok"
            }
        );
        assert_eq!(
            restarted.contains("service-foremand"),
            failed_bootstraps < 4
        );
        let calls = ops.service_calls.borrow();
        assert_eq!(calls[0].2[0], "bootout");
        assert_eq!(calls.len(), 1 + (failed_bootstraps + 1).min(4));
        assert!(calls[1..].iter().all(|(_, _, args)| args[0] == "bootstrap"));
        assert_eq!(ops.sleep_calls.borrow().len(), failed_bootstraps.min(3));
    }
}
