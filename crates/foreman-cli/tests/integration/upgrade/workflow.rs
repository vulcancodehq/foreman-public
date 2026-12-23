use super::*;

#[test]
fn real_query_status_handles_missing_stale_and_live_sockets() {
    let tmp = TempDir::new().unwrap();
    let ops = RealUpgradeOps;

    for path in ["missing.sock", "missing/foremand.sock"] {
        let missing = tmp.path().join(path);
        let rpc_missing = RpcOptions {
            json: true,
            socket: Some(&missing),
            explicit_timeout: Some(Duration::from_secs(2)),
        };
        assert_eq!(ops.query_status(&rpc_missing).unwrap(), None);
    }

    let stale = tmp.path().join("stale.sock");
    let listener = UnixListener::bind(&stale).unwrap();
    drop(listener);
    assert!(fs::symlink_metadata(&stale).is_ok());
    let rpc_stale = RpcOptions {
        json: true,
        socket: Some(&stale),
        explicit_timeout: Some(Duration::from_secs(2)),
    };
    assert_eq!(ops.query_status(&rpc_stale).unwrap(), None);

    let live = tmp.path().join("live.sock");
    let listener = UnixListener::bind(&live).unwrap();
    let srv = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let frame = read_frame_sync(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .unwrap()
            .unwrap();
        let req: RpcRequest = serde_json::from_slice(&frame).unwrap();
        assert_eq!(req.op(), Some("status"));
        let resp = RpcResponse::ok(
            req.id,
            json!({
                "lanes": [
                    {"repo": "acme/a", "issue": 1, "state": "running"},
                    {"repo": "acme/a", "issue": 2, "state": "parked_armed"},
                    {"repo": "acme/b", "issue": 3, "state": "starting"},
                    {"repo": "acme/b", "issue": 4, "state": "resuming"},
                    {"repo": "acme/b", "issue": 5, "state": "exited"}
                ]
            }),
        );
        let encoded = serde_json::to_vec(&resp).unwrap();
        write_frame_sync(&mut stream, &encoded, MAX_CONTROL_FRAME_BYTES).unwrap();
    });

    let rpc_live = RpcOptions {
        json: true,
        socket: Some(&live),
        explicit_timeout: Some(Duration::from_secs(2)),
    };
    let active = extract_active_lanes(&ops.query_status(&rpc_live).unwrap().unwrap());
    srv.join().unwrap();
    assert_eq!(
        active,
        vec![
            ActiveLaneInfo {
                repo: "acme/a".to_owned(),
                issue: 1,
                state: "running".to_owned(),
            },
            ActiveLaneInfo {
                repo: "acme/b".to_owned(),
                issue: 3,
                state: "starting".to_owned(),
            },
            ActiveLaneInfo {
                repo: "acme/b".to_owned(),
                issue: 4,
                state: "resuming".to_owned(),
            },
        ]
    );
}

#[test]
fn active_lane_guard_refuses_running_lanes_unless_forced() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    *ops.status.borrow_mut() = Ok(Some(json!({
        "lanes": [{"repo": "acme/app", "issue": 42, "state": "running"}]
    })));

    let (out, code) = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap();
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(out.status, "blocked");
    assert_eq!(out.steps[0].step, "active-lanes");
    assert_eq!(out.steps[0].status, "blocked");
    assert!(!ops.calls.borrow().iter().any(|c| c == "download"));

    let mut forced = default_args();
    forced.force = true;
    let (out, code) = execute_upgrade(test_rpc(true), forced, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.status, "upgraded");
}

#[test]
fn up_to_date_reuses_the_local_distribution_and_force_reinstalls_binaries() {
    let tmp = TempDir::new().unwrap();
    let mut env = make_env(&tmp, Platform::MacOs);
    env.current_version = "0.266.6".to_owned();
    let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    let releases = tmp.path().join("releases");
    write_release(&lane_pair::release_root(&releases, "0.266.6"), "current");
    let mut args = default_args();
    args.releases_dir = Some(releases.clone());

    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.status, "up-to-date");
    assert_eq!(step_status(&out, "distribution-verify"), Some("ok"));
    assert_eq!(step_status(&out, "link-skills"), Some("ok"));
    assert_eq!(step_status(&out, "doctor"), Some("ok"));
    assert!(ops.downloaded_assets.borrow().is_empty());
    assert!(ops.host_calls.borrow().is_empty());

    let mut forced = default_args();
    forced.releases_dir = Some(releases);
    forced.force = true;
    let (out, code) = execute_upgrade(test_rpc(true), forced, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.status, "upgraded");
    assert!(ops.calls.borrow().iter().any(|c| c == "download"));
}

#[test]
fn upgrade_starts_an_unloaded_foremand_only_when_unreachable() {
    for (platform, running, same_version) in [
        (Platform::MacOs, false, true),
        (Platform::Linux, false, true),
        (Platform::MacOs, true, true),
        (Platform::Linux, true, false),
    ] {
        let tmp = TempDir::new().unwrap();
        let env = match platform {
            Platform::MacOs => super::rundir_checks::provisioned_env(&tmp),
            Platform::Linux => make_env(&tmp, platform),
        };
        let manifest = user_service_manifest_path(platform, env.home.as_deref()).unwrap();
        let (sidecar, program, command) = match platform {
            Platform::MacOs => (
                env.system_launchd_dir
                    .join("com.vulcancodehq.foreman.brokerd.plist"),
                "launchctl",
                vec![
                    "bootstrap".to_owned(),
                    format!("gui/{}", env.uid),
                    manifest.display().to_string(),
                ],
            ),
            Platform::Linux => (
                env.system_systemd_dir.join("foreman-brokerd.service"),
                "systemctl",
                ["--user", "start", "foremand.service"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
        };
        write_file(&sidecar, "", 0o644);
        if platform == Platform::Linux {
            write_file(&manifest, "", 0o644);
        }
        let target = detect_target_from(&env.host_os, &env.host_arch).unwrap();
        let version = if same_version {
            &env.current_version
        } else {
            "0.266.6"
        };
        let mut ops = FakeOps::new_happy(version, target);
        ops.loaded_services = Some(HashSet::new());
        ops.rundir = Some(env.rundir_roots.clone());
        let releases = tmp.path().join("releases");
        write_release(&lane_pair::release_root(&releases, version), "current");
        if !running {
            ops.status_outs.borrow_mut().push_back(Ok(None));
        }
        *ops.status.borrow_mut() = Ok(Some(json!({"lane_users": ["foreman-lane"]})));
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane-home"),
            &[HarnessKind::Claude],
        );
        let args = UpgradeArgs {
            releases_dir: Some(releases),
            ..default_args()
        };

        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

        assert_eq!(code, EXIT_OK, "{platform:?}");
        assert_eq!(
            out.status,
            if same_version {
                "up-to-date"
            } else {
                "upgraded"
            }
        );
        assert_eq!(step_status(&out, "service-brokerd"), Some("skipped"));
        assert_eq!(step_status(&out, "service-foremand"), Some("ok"));
        let expected = if running {
            vec![]
        } else {
            vec![(false, program.to_owned(), command)]
        };
        assert_eq!(
            *ops.service_calls.borrow(),
            expected,
            "{platform:?} running={running}"
        );
        assert_eq!(lane_record(&env).accounts, ["foreman-lane"]);
        assert!(ops.sleep_calls.borrow().is_empty());
    }
}

#[test]
fn configured_macos_lane_has_a_boot_provisioning_step() {
    for (platform, socket, skip_services, expected) in [
        (
            Platform::MacOs,
            "/var/run/foreman/lane/foremand-lane.sock",
            false,
            Some("planned"),
        ),
        (
            Platform::MacOs,
            "/var/run/foreman/lane/foremand-lane.sock",
            true,
            None,
        ),
        (
            Platform::MacOs,
            "/var/run/foreman/foremand-lane.sock",
            false,
            None,
        ),
        (
            Platform::Linux,
            "/var/run/foreman/lane/foremand-lane.sock",
            false,
            None,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let env = make_env(&tmp, platform);
        let target = detect_target_from(&env.host_os, &env.host_arch).unwrap();
        let ops = FakeOps::new_happy("0.266.6", target);
        *ops.status.borrow_mut() = Ok(Some(json!({"lane_socket_path": socket})));
        let mut args = default_args();
        args.mode.dry_run = true;
        args.skip_services = skip_services;

        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        assert_eq!(code, EXIT_OK);
        assert_eq!(step_status(&out, "rundir-helper"), expected);
        assert_eq!(step_status(&out, "rundir"), expected);
        assert!(ops.service_calls.borrow().is_empty());
    }
}

#[test]
fn check_degrades_gracefully_offline_and_dry_run_fails_closed_on_draft_or_error() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    let broker = env
        .system_launchd_dir
        .join("com.vulcancodehq.foreman.brokerd.plist");
    let agent = user_service_manifest_path(Platform::MacOs, env.home.as_deref()).unwrap();
    write_file(&broker, "", 0o644);
    write_file(&agent, "", 0o644);
    let release = ops
        .release_result
        .replace(Err("offline".to_owned()))
        .unwrap();

    let mut check_args = default_args();
    check_args.mode.check = true;
    let (out, code) = execute_upgrade(test_rpc(true), check_args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.mode, "check");
    assert_eq!(out.status, "skipped");
    assert_eq!(out.target_version, None);
    assert!(!ops.calls.borrow().iter().any(|c| c == "download"));

    let mut dry_args = default_args();
    dry_args.mode.dry_run = true;
    assert!(execute_upgrade(test_rpc(true), dry_args, &env, &ops).is_err());

    *ops.release_result.borrow_mut() = Ok(GhReleaseInfo {
        is_draft: true,
        ..release.clone()
    });
    let mut dry_args = default_args();
    dry_args.mode.dry_run = true;
    assert!(execute_upgrade(test_rpc(true), dry_args, &env, &ops).is_err());

    *ops.release_result.borrow_mut() = Ok(release);
    let mut dry_args = default_args();
    dry_args.mode.dry_run = true;
    let (out, code) = execute_upgrade(test_rpc(true), dry_args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(out.mode, "dry-run");
    assert_eq!(out.status, "planned");
    assert!(out.dry_run);
    for (service, sudo, domain, plist) in [
        ("brokerd", "sudo ", "system", broker),
        ("foremand", "", "gui/501", agent),
    ] {
        let name = format!("service-{service}");
        let step = out.steps.iter().find(|step| step.step == name).unwrap();
        let plist = quote_posix_argv(&[plist.display().to_string()]);
        let bootout =
            format!("{sudo}launchctl bootout {domain}/com.vulcancodehq.foreman.{service}");
        let bootstrap = format!("{sudo}launchctl bootstrap {domain} {plist}");
        assert_eq!(step.status, "planned");
        let (unload, _) = step.detail.split_once(&bootstrap).unwrap();
        assert!(unload.contains(&bootout), "{}", step.detail);
    }
    assert!(!ops.calls.borrow().iter().any(|c| c == "download"));
    assert!(ops.sudo_installs.borrow().is_empty());
    assert!(ops.service_calls.borrow().is_empty());
}

#[test]
fn link_skills_doctor_and_plugin_plan_error_paths_propagate_exit_codes() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);

    let mut ops_ls1 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops_ls1.node_link_out = CmdOutput {
        exit_code: 1,
        stdout: json!({
            "dryRun": false,
            "root": "/dist",
            "links": [
                {"skill": "shape-product", "path": "/h/.claude/skills/shape-product", "target": "/dist", "status": "refused", "detail": "operator-owned", "fix": "move aside"}
            ]
        })
        .to_string(),
        stderr: String::new(),
    };
    let mut a1 = default_args();
    a1.prefix = Some(tmp.path().join("p-ls1"));
    a1.releases_dir = Some(tmp.path().join("r-ls1"));
    a1.skip_services = true;
    let (out, code) = execute_upgrade(test_rpc(true), a1, &env, &ops_ls1).unwrap();
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(out.status, "findings");
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "link-skills" && s.status == "findings")
    );

    let mut ops_ls2 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops_ls2.node_link_out = CmdOutput {
        exit_code: 2,
        stdout: String::new(),
        stderr: "invalid args".to_owned(),
    };
    let mut a2 = default_args();
    a2.prefix = Some(tmp.path().join("p-ls2"));
    a2.releases_dir = Some(tmp.path().join("r-ls2"));
    a2.skip_services = true;
    let (out, code) = execute_upgrade(test_rpc(true), a2, &env, &ops_ls2).unwrap();
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(out.status, "failed");
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "link-skills" && s.status == "failed")
    );

    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.doctor_out = CmdOutput {
        exit_code: EXIT_FINDINGS,
        stdout: json!({"ok": false, "summary": {"pass": 11, "warn": 1, "fail": 1, "skip": 0}})
            .to_string(),
        stderr: String::new(),
    };
    let mut args = default_args();
    args.prefix = Some(tmp.path().join("p1"));
    args.releases_dir = Some(tmp.path().join("r1"));
    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(out.status, "findings");
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "doctor" && s.status == "findings")
    );

    let mut ops2 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops2.doctor_out = CmdOutput {
        exit_code: EXIT_USAGE_OR_ERROR,
        stdout: String::new(),
        stderr: "doctor crashed".to_owned(),
    };
    let mut args2 = default_args();
    args2.prefix = Some(tmp.path().join("p2"));
    args2.releases_dir = Some(tmp.path().join("r2"));
    let (out2, code2) = execute_upgrade(test_rpc(true), args2, &env, &ops2).unwrap();
    assert_eq!(code2, EXIT_USAGE_OR_ERROR);
    assert_eq!(out2.status, "failed");

    let mut ops3 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops3.host_cmd_fail_on = Some("pair@vulcancode-local".to_owned());
    let mut args3 = default_args();
    args3.prefix = Some(tmp.path().join("p3"));
    args3.releases_dir = Some(tmp.path().join("r3"));
    args3.skip_doctor = true;
    args3.skip_services = true;
    let (out3, code3) = execute_upgrade(test_rpc(true), args3, &env, &ops3).unwrap();
    assert_eq!(code3, EXIT_USAGE_OR_ERROR);
    assert_eq!(out3.status, "failed");
    let claude_step = out3
        .steps
        .iter()
        .find(|s| s.step == "plugin-claude")
        .unwrap();
    assert_eq!(claude_step.status, "failed");
    assert!(claude_step.detail.contains("/prev/claude"));

    let mut ops3b = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops3b.host_cmd_fail_on = Some("/dist/agy/plugins/pair".to_owned());
    let mut args3b = default_args();
    args3b.prefix = Some(tmp.path().join("p3b"));
    args3b.releases_dir = Some(tmp.path().join("r3b"));
    args3b.skip_doctor = true;
    args3b.skip_services = true;
    let (out3b, code3b) = execute_upgrade(test_rpc(true), args3b, &env, &ops3b).unwrap();
    assert_eq!(code3b, EXIT_USAGE_OR_ERROR);
    assert_eq!(out3b.status, "failed");
    let agy_step = out3b.steps.iter().find(|s| s.step == "plugin-agy").unwrap();
    assert_eq!(agy_step.status, "failed");
    assert!(agy_step.detail.contains("/prev/agy/plugins/pair"));

    let mut ops4 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops4.node_plan_outs.insert(
        "claude".to_owned(),
        CmdOutput {
            exit_code: 0,
            stdout: json!({"install": [["sh", "-c", "evil"]], "rollback": []}).to_string(),
            stderr: String::new(),
        },
    );
    let mut args4 = default_args();
    args4.prefix = Some(tmp.path().join("p4"));
    args4.releases_dir = Some(tmp.path().join("r4"));
    args4.skip_doctor = true;
    args4.skip_services = true;
    let (out4, code4) = execute_upgrade(test_rpc(true), args4, &env, &ops4).unwrap();
    assert_eq!(code4, EXIT_USAGE_OR_ERROR);
    assert!(
        out4.steps
            .iter()
            .any(|s| s.step == "plugin-claude" && s.status == "failed")
    );
    assert!(
        !ops4
            .host_calls
            .borrow()
            .iter()
            .any(|(argv, _)| argv.first().map(String::as_str) == Some("sh"))
    );
}

#[test]
fn post_restart_doctor_retries_transient_daemon_socket_failures_only_when_services_restarted() {
    let tmp = TempDir::new().unwrap();
    let env = super::rundir_checks::provisioned_env(&tmp);
    let brokerd_plist = env
        .system_launchd_dir
        .join("com.vulcancodehq.foreman.brokerd.plist");
    fs::create_dir_all(brokerd_plist.parent().unwrap()).unwrap();
    fs::write(&brokerd_plist, "<plist/>").unwrap();

    let transient_foremand_fail = CmdOutput {
        exit_code: EXIT_FINDINGS,
        stdout: json!({
            "ok": false,
            "strict": false,
            "summary": {"pass": 11, "warn": 0, "fail": 1, "skip": 1},
            "checks": [
                {"name": "foremand_socket", "category": "control_plane", "status": "fail", "detail": "connecting"}
            ]
        })
        .to_string(),
        stderr: String::new(),
    };
    let transient_broker_fail = CmdOutput {
        exit_code: EXIT_FINDINGS,
        stdout: json!({
            "ok": false,
            "strict": false,
            "summary": {"pass": 12, "warn": 0, "fail": 1, "skip": 0},
            "checks": [
                {"name": "sidecar_broker", "category": "sidecars", "status": "fail", "detail": "connecting"}
            ]
        })
        .to_string(),
        stderr: String::new(),
    };
    let un_restarted_sidecar_fail = CmdOutput {
        exit_code: EXIT_FINDINGS,
        stdout: json!({
            "ok": false,
            "strict": false,
            "summary": {"pass": 12, "warn": 0, "fail": 1, "skip": 0},
            "checks": [
                {"name": "sidecar_relay", "category": "sidecars", "status": "fail", "detail": "missing"}
            ]
        })
        .to_string(),
        stderr: String::new(),
    };
    let non_daemon_fail = CmdOutput {
        exit_code: EXIT_FINDINGS,
        stdout: json!({
            "ok": false,
            "strict": false,
            "summary": {"pass": 11, "warn": 0, "fail": 2, "skip": 0},
            "checks": [
                {"name": "run_dir", "category": "sidecars", "status": "fail", "detail": "bad mode"},
                {"name": "macos_seatbelt", "category": "sandbox", "status": "fail", "detail": "failed"}
            ]
        })
        .to_string(),
        stderr: String::new(),
    };
    let healthy = CmdOutput {
        exit_code: EXIT_OK,
        stdout: json!({
            "ok": true,
            "strict": false,
            "summary": {"pass": 12, "warn": 1, "fail": 0, "skip": 0},
            "checks": []
        })
        .to_string(),
        stderr: String::new(),
    };

    let mut ops = FakeOps::new_happy("0.267.1", "aarch64-apple-darwin");
    ops.rundir = Some(env.rundir_roots.clone());
    *ops.status.borrow_mut() = Ok(Some(json!({})));
    ops.doctor_outs.borrow_mut().extend(
        std::iter::repeat_n(transient_foremand_fail.clone(), 2)
            .chain([transient_broker_fail, healthy]),
    );
    let mut args = default_args();
    args.prefix = Some(tmp.path().join("p1"));
    args.releases_dir = Some(tmp.path().join("r1"));
    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(code, EXIT_OK);
    assert_eq!(ops.doctor_calls.borrow().len(), 4);
    assert_eq!(
        *ops.sleep_calls.borrow(),
        [POST_RESTART_DOCTOR_RETRY_DELAY; 3]
    );
    assert!(
        out.steps
            .iter()
            .any(|s| s.step == "doctor" && s.status == "ok")
    );

    for (idx, doctor_out) in [non_daemon_fail, un_restarted_sidecar_fail]
        .into_iter()
        .enumerate()
    {
        let mut ops_no_retry = FakeOps::new_happy("0.267.1", "aarch64-apple-darwin");
        ops_no_retry.rundir = Some(env.rundir_roots.clone());
        *ops_no_retry.status.borrow_mut() = Ok(Some(json!({})));
        ops_no_retry.doctor_out = doctor_out;
        let mut args_no_retry = default_args();
        args_no_retry.prefix = Some(tmp.path().join(format!("p2-{idx}")));
        args_no_retry.releases_dir = Some(tmp.path().join(format!("r2-{idx}")));
        let (_, code_no_retry) =
            execute_upgrade(test_rpc(true), args_no_retry, &env, &ops_no_retry).unwrap();
        assert_eq!(code_no_retry, EXIT_FINDINGS);
        assert_eq!(ops_no_retry.doctor_calls.borrow().len(), 1);
        assert!(ops_no_retry.sleep_calls.borrow().is_empty());
    }

    let mut ops3 = FakeOps::new_happy("0.267.1", "aarch64-apple-darwin");
    ops3.doctor_out = transient_foremand_fail.clone();
    let mut args3 = default_args();
    args3.prefix = Some(tmp.path().join("p3"));
    args3.releases_dir = Some(tmp.path().join("r3"));
    args3.skip_services = true;
    let (_, code3) = execute_upgrade(test_rpc(true), args3, &env, &ops3).unwrap();
    assert_eq!(code3, EXIT_FINDINGS);
    assert_eq!(ops3.doctor_calls.borrow().len(), 1);
    assert!(ops3.sleep_calls.borrow().is_empty());
    assert_eq!(
        ops3.calls
            .borrow()
            .iter()
            .filter(|call| *call == "query_status")
            .count(),
        1
    );

    let mut ops4 = FakeOps::new_happy("0.267.1", "aarch64-apple-darwin");
    ops4.rundir = Some(env.rundir_roots.clone());
    *ops4.status.borrow_mut() = Ok(Some(json!({})));
    ops4.doctor_outs
        .borrow_mut()
        .extend(std::iter::repeat_n(transient_foremand_fail, 7));
    let mut args4 = default_args();
    args4.prefix = Some(tmp.path().join("p4"));
    args4.releases_dir = Some(tmp.path().join("r4"));
    let (out4, code4) = execute_upgrade(test_rpc(true), args4, &env, &ops4).unwrap();
    assert_eq!(code4, EXIT_FINDINGS);
    assert_eq!(ops4.doctor_calls.borrow().len(), 7);
    assert_eq!(
        *ops4.sleep_calls.borrow(),
        [POST_RESTART_DOCTOR_RETRY_DELAY; 6]
    );
    assert!(
        out4.steps
            .iter()
            .any(|s| s.step == "doctor" && s.status == "findings")
    );
}
