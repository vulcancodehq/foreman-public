use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown, symlink};

use std::fs;
use std::io;
use std::path::Path;

use foreman_ipc::PeerCredentials;
use foreman_protocol::SocketEndpoint;
use serde_json::json;

use super::control::{report_rundir_findings, validate_logical_ancestors};
use super::sidecars::{Sidecar, probe_sidecar_socket, sidecar_ping_check};
use super::webhooks::{FunnelRoute, funnel_webhook_route_json, funnel_webhook_route_text};
use super::*;
use crate::lane_pair::LaneRecord;
use crate::upgrade::rundir::{Rundir, plist_path};

#[test]
fn macos_foremand_checks_report_missing_and_drifted_boot_provisioning() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let run_dir = tmp.path().join("foreman");
    let boot_plist = plist_path(tmp.path());
    let owner = current_euid();
    let uid = owner.max(1);
    let gid = foreman_ipc::current_egid();
    let rundir = Rundir::for_socket(
        Path::new("/var/run/foreman/lane/foremand-lane.sock"),
        &prefix,
        tmp.path(),
        uid,
        gid,
    )
    .unwrap();
    let opts = DoctorOptions {
        socket: Some(tmp.path().join("foremand.sock")),
        run_dir: run_dir.clone(),
        ..DoctorOptions::default()
    };
    let (mut foremand, _) = probe_foremand_socket(&opts, uid);
    let mut lane = probe_foremand_lane_socket(&opts, None, uid);
    report_rundir_findings(&mut foremand, &mut lane, &rundir, &run_dir, owner);
    assert_eq!(foremand.status, CheckStatus::Fail);
    assert!(foremand.detail.contains("/var/run/foreman/lane"));
    let repair = foremand.remediation.unwrap();
    assert!(repair.contains("`foreman upgrade`") && !repair.contains("--force"));

    let expected = format!(
        r#"<plist version="1.0"><dict>
        <key>Label</key><string>com.vulcancodehq.foreman.rundir</string>
        <key>ProgramArguments</key><array>
        <string>{}/bin/foreman</string><string>__foreman-install-release</string>
        <string>ensure-rundir</string>
        <string>--run-dir</string><string>/var/run/foreman</string>
        <string>--lane-dir</string><string>/var/run/foreman/lane</string>
        <string>--uid</string><string>{uid}</string><string>--gid</string><string>{gid}</string>
        </array>
        <key>RunAtLoad</key><true/>
        <key>ProcessType</key><string>Standard</string>
        </dict></plist>"#,
        prefix.display(),
    );
    let drifted = expected.replace("<string>Standard</string>", "<string>Background</string>");
    let mismatched_owner = if owner == 0 { 1 } else { 0 };
    for (contents, plist_owner, expected_status) in [
        (None, owner, CheckStatus::Warn),
        (Some(drifted.as_str()), owner, CheckStatus::Warn),
        (Some(expected.as_str()), mismatched_owner, CheckStatus::Warn),
        (Some(expected.as_str()), owner, CheckStatus::Pass),
    ] {
        if let Some(contents) = contents {
            fs::write(&boot_plist, contents).unwrap();
            fs::set_permissions(&boot_plist, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut foremand = check(
            "control_plane",
            "foremand_socket",
            CheckStatus::Pass,
            "",
            None,
        );
        let mut lane = check(
            "control_plane",
            "foremand_lane_socket",
            CheckStatus::Pass,
            "",
            None,
        );
        report_rundir_findings(&mut foremand, &mut lane, &rundir, &run_dir, plist_owner);
        assert_eq!(foremand.status, CheckStatus::Pass);
        assert_eq!(lane.status, expected_status);
        assert_eq!(
            lane.remediation
                .as_deref()
                .is_some_and(|fix| fix.contains("foreman upgrade")),
            expected_status == CheckStatus::Warn,
        );
        assert_eq!(
            DoctorReport::from_checks(true, vec![foremand, lane]).exit_code(),
            if expected_status == CheckStatus::Pass {
                EXIT_OK
            } else {
                EXIT_FINDINGS
            },
        );
    }
}

#[test]
fn github_sync_reports_configuration_and_tolerates_older_daemons() {
    for (status, expected) in [
        (
            Some(json!({"github_sync_configured": false})),
            CheckStatus::Fail,
        ),
        (
            Some(json!({"github_sync_configured": true})),
            CheckStatus::Pass,
        ),
        (Some(json!({})), CheckStatus::Warn),
        (None, CheckStatus::Skip),
    ] {
        let result = probe_github_sync(status.as_ref());
        assert_eq!(result.category, "control_plane");
        assert_eq!(result.name, "github_sync");
        assert_eq!(result.status, expected, "{status:?}");
        match expected {
            CheckStatus::Fail => {
                let fix = result.remediation.as_deref().unwrap();
                for reference in [
                    "FOREMAN_GITHUB_TOKEN",
                    "--github-token-env",
                    "docs/setup.md",
                    "LaunchAgent",
                ] {
                    assert!(fix.contains(reference), "{fix}");
                }
                assert_eq!(
                    DoctorReport::from_checks(false, vec![result]).exit_code(),
                    EXIT_FINDINGS
                );
            }
            CheckStatus::Warn => assert!(result.remediation.is_some()),
            _ => assert!(result.remediation.is_none()),
        }
    }
}

#[test]
fn recent_launch_failures_warn_only_when_present() {
    for (summary, expected, count_phrase) in [
        (json!({"count": 0}), CheckStatus::Pass, ""),
        (
            json!({"count": 1, "latest_issue": "acme/app#42", "latest_cause": "workspace_provision_failed: denied"}),
            CheckStatus::Warn,
            "1 pre-spawn launch failure in the last 24h",
        ),
        (
            json!({"count": 3, "latest_issue": "acme/app#42"}),
            CheckStatus::Warn,
            "3 pre-spawn launch failures in the last 24h",
        ),
        (serde_json::Value::Null, CheckStatus::Skip, ""),
    ] {
        let cause = summary
            .get("latest_cause")
            .and_then(serde_json::Value::as_str);
        let status = json!({"recent_launch_failures": summary});
        let finding = probe_recent_launch_failures(Some(&status));
        assert_eq!(finding.status, expected);
        if expected == CheckStatus::Warn {
            assert!(finding.detail.contains(count_phrase));
            assert!(finding.detail.contains("acme/app#42"));
            if let Some(cause) = cause {
                assert!(finding.detail.contains(cause));
            }
            assert!(
                finding
                    .remediation
                    .as_deref()
                    .is_some_and(|fix| fix.contains("foreman lanes acme/app --all"))
            );
        }
        assert_eq!(
            DoctorReport::from_checks(true, vec![finding]).ok,
            expected != CheckStatus::Warn
        );
    }
}

#[test]
fn lane_caches_skip_unconfigured_and_check_installed_account_permissions() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = &fs::canonicalize(tmp.path()).unwrap();
    let euid = current_euid();
    let uid = euid.max(1);
    let other_uid = if uid == 1 { 2 } else { 1 };
    let primary = root.join("primary");
    let routed = root.join("routed");
    let gomodcache = primary.join("gomodcache");
    fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(&primary).unwrap();
    fs::set_permissions(&primary, fs::Permissions::from_mode(0o711)).unwrap();
    fs::create_dir(&gomodcache).unwrap();
    fs::set_permissions(&gomodcache, fs::Permissions::from_mode(0o755)).unwrap();
    if euid == 0 {
        chown(&primary, Some(uid), None).unwrap();
        chown(&gomodcache, Some(uid), None).unwrap();
    }
    let disabled = json!({"lane_users": ["primary-test", "routed-test"]});
    let enabled = json!({"caches_dir": root, "lane_users": ["primary-test", "routed-test"]});
    let single_account =
        json!({"caches_dir": root, "lane_users": ["primary-test", "primary-test"]});
    let case_alias = json!({"caches_dir": root, "lane_users": ["primary-test", "Primary-Test"]});
    let inspect = |status, primary_uid, routed_uid| {
        probe_lane_caches(status, euid, |user| {
            Ok(match user {
                "primary-test" => primary_uid,
                "routed-test" => routed_uid,
                _ => panic!("unexpected lane user {user}"),
            })
        })
    };
    for (status, primary_uid, routed_uid, expected) in [
        (None, None, None, CheckStatus::Skip),
        (Some(&disabled), None, None, CheckStatus::Skip),
        (Some(&enabled), Some(uid), None, CheckStatus::Pass),
        (Some(&single_account), Some(uid), None, CheckStatus::Pass),
        (Some(&case_alias), Some(uid), None, CheckStatus::Pass),
        (
            Some(&single_account),
            Some(other_uid),
            None,
            CheckStatus::Fail,
        ),
        (Some(&enabled), None, None, CheckStatus::Fail),
        (Some(&enabled), Some(0), None, CheckStatus::Fail),
        (Some(&enabled), Some(other_uid), None, CheckStatus::Fail),
        (Some(&enabled), Some(uid), Some(uid), CheckStatus::Fail),
        (
            Some(&enabled),
            Some(uid),
            Some(other_uid),
            CheckStatus::Fail,
        ),
    ] {
        let result = inspect(status, primary_uid, routed_uid);
        assert_eq!(result.status, expected);
        assert_eq!(
            DoctorReport::from_checks(true, vec![result]).ok,
            expected != CheckStatus::Fail
        );
    }
    assert_eq!(fs::metadata(&gomodcache).unwrap().mode() & 0o7777, 0o755);
    symlink(&primary, routed).unwrap();
    symlink(root, primary.join("cargo")).unwrap();
    assert_eq!(
        inspect(Some(&enabled), Some(uid), None).status,
        CheckStatus::Fail
    );
    fs::remove_file(primary.join("cargo")).unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        inspect(Some(&enabled), Some(uid), None).status,
        CheckStatus::Fail
    );
}

#[test]
fn doctor_report_exit_codes_respect_strict_and_findings() {
    let pass_only = DoctorReport::from_checks(
        false,
        vec![
            check("a", "p", CheckStatus::Pass, "ok", None),
            check("a", "s", CheckStatus::Skip, "skip", None),
        ],
    );
    assert!(pass_only.ok);
    assert_eq!(pass_only.exit_code(), EXIT_OK);

    let warn_non_strict = DoctorReport::from_checks(
        false,
        vec![check(
            "a",
            "w",
            CheckStatus::Warn,
            "warn",
            Some("fix".into()),
        )],
    );
    assert!(warn_non_strict.ok);
    assert_eq!(warn_non_strict.exit_code(), EXIT_OK);

    let warn_strict = DoctorReport::from_checks(
        true,
        vec![check(
            "a",
            "w",
            CheckStatus::Warn,
            "warn",
            Some("fix".into()),
        )],
    );
    assert!(!warn_strict.ok);
    assert_eq!(warn_strict.exit_code(), EXIT_FINDINGS);

    let fail_non_strict = DoctorReport::from_checks(
        false,
        vec![check("a", "f", CheckStatus::Fail, "fail", None)],
    );
    assert!(!fail_non_strict.ok);
    assert_eq!(fail_non_strict.exit_code(), EXIT_FINDINGS);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn spotlight_skips_configured_roots_on_non_macos() {
    let daemon = json!({
        "workspaces_dir": "/foreman/workspaces",
        "mirrors_dir": "/foreman/git",
        "bases_dir": "/foreman/git",
        "trash_dir": "/foreman/trash",
    });
    let finding = probe_spotlight(Some(&daemon));
    assert_eq!(finding.status, CheckStatus::Skip);
    assert_eq!(finding.remediation, None);
    assert_eq!(
        DoctorReport::from_checks(true, vec![finding]).exit_code(),
        EXIT_OK
    );
}

#[test]
fn lane_checks_use_the_installed_release_and_report_only_their_own_failures() {
    use CheckStatus::{Fail, Pass, Skip};
    let both = json!({"lane_users": ["foreman-lane", "foreman-routed"]});
    let record = |release: &str, accounts: &[&str], failed: &[&str]| {
        Ok(Some(LaneRecord {
            release: release.to_owned(),
            accounts: accounts.iter().map(|a| (*a).to_owned()).collect(),
            failed: failed.iter().map(|f| (*f).to_owned()).collect(),
            gh_wrapper_checked: true,
        }))
    };
    let tmp = tempfile::tempdir().unwrap();
    let legacy = tmp.path().join("lane-pair.json");
    fs::write(
        &legacy,
        r#"{"release":"9.9.9","accounts":["foreman-lane","foreman-routed"],"failed":[]}"#,
    )
    .unwrap();
    let current = &["foreman-lane", "foreman-routed"];
    for (name, status, record, routed_exists, expected) in [
        (
            "current",
            Some(&both),
            record("9.9.9", current, &[]),
            true,
            [Pass, Pass],
        ),
        ("never checked", Some(&both), Ok(None), true, [Fail, Fail]),
        (
            "legacy record",
            Some(&both),
            read_lane_record(&legacy),
            true,
            [Pass, Fail],
        ),
        (
            "older release",
            Some(&both),
            record("9.9.8", current, &[]),
            true,
            [Fail, Fail],
        ),
        (
            "failed host",
            Some(&both),
            record("9.9.9", current, &["plugin-codex@foreman-routed"]),
            true,
            [Fail, Pass],
        ),
        (
            "failed wrapper",
            Some(&both),
            record("9.9.9", current, &["gh-wrapper@foreman-lane"]),
            true,
            [Pass, Fail],
        ),
        (
            "routed added later",
            Some(&both),
            record("9.9.9", &["foreman-lane"], &[]),
            true,
            [Fail, Fail],
        ),
        (
            "routed absent",
            Some(&both),
            record("9.9.9", &["foreman-lane"], &[]),
            false,
            [Pass, Pass],
        ),
        (
            "failure of a removed routed account",
            Some(&both),
            record(
                "9.9.9",
                &["foreman-lane"],
                &["plugin-codex@foreman-routed", "gh-wrapper@foreman-routed"],
            ),
            false,
            [Pass, Pass],
        ),
        (
            "failure of an account no longer configured",
            Some(&json!({"lane_users": ["foreman-lane", "foreman-lane"]})),
            record("9.9.9", &["foreman-lane"], &["plugin-codex@foreman-old"]),
            true,
            [Pass, Pass],
        ),
        (
            "unreadable",
            Some(&both),
            Err("invalid lane-pair.json".to_owned()),
            true,
            [Fail, Fail],
        ),
        (
            "no lane accounts",
            Some(&json!({"lane_users": []})),
            Ok(None),
            true,
            [Skip, Skip],
        ),
        ("foremand down", None, Ok(None), true, [Skip, Skip]),
    ] {
        let got = probe_lane_record(status, record, "9.9.9", &|user| {
            Ok((user == "foreman-lane" || routed_exists).then(|| PathBuf::from("/home")))
        });
        for ((check, expected), id) in got
            .into_iter()
            .zip(expected)
            .zip(["lane_pair", "lane_gh_wrapper"])
        {
            assert_eq!(check.name, id);
            assert_eq!(check.status, expected, "{name}: {}", check.detail);
            assert_eq!(
                check
                    .remediation
                    .is_some_and(|fix| fix.contains("`foreman upgrade`")),
                expected == Fail,
                "{name}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_run_directory_accepts_the_resolved_system_group_ancestor() {
    let run_dir = Path::new("/var/run/foreman");
    assert_eq!(
        fs::canonicalize(run_dir.parent().unwrap()).unwrap(),
        Path::new("/private/var/run"),
    );
    validate_logical_ancestors(run_dir, current_euid()).unwrap();
}

#[test]
fn validate_logical_ancestors_rejects_intermediate_symlinks_and_traversal() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let real = tmp.path().join("real");
    let leaf = real.join("run");
    fs::DirBuilder::new()
        .mode(0o755)
        .recursive(true)
        .create(&leaf)
        .unwrap();
    let euid = current_euid();

    assert!(validate_logical_ancestors(&leaf, euid).is_ok());

    let sym_mid = tmp.path().join("sym-mid");
    symlink(&real, &sym_mid).unwrap();
    assert!(
        validate_logical_ancestors(&sym_mid.join("run"), euid).is_err(),
        "intermediate non-system symlink must fail closed"
    );
    assert!(validate_logical_ancestors(Path::new("relative/dir"), euid).is_err());
    assert!(validate_logical_ancestors(&real.join("../real/run"), euid).is_err());
}

#[test]
fn run_command_bounded_enforces_timeout_and_drains_large_stdout_without_sigpipe() {
    // Timeout kills and reaps a slow child promptly.
    let err = run_command_bounded(
        "/bin/sh",
        &["-c", "exec sleep 30"],
        Duration::from_millis(80),
    )
    .err()
    .expect("slow command must time out");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // Large output (> 256 * 1024) must drain cleanly without SIGPIPE and cap memory.
    let out = run_command_bounded(
        "/bin/sh",
        &[
            "-c",
            "dd if=/dev/zero bs=1024 count=512 2>/dev/null | tr '\\0' 'A'",
        ],
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(out.status_ok, "large stdout must not die with SIGPIPE");
    assert_eq!(out.stdout.len(), 256 * 1024);
}

#[test]
fn funnel_parsers_require_allow_funnel_and_reject_serve_only() {
    let bind = "127.0.0.1:7432";
    let mount = "/foreman/webhooks";
    let target = "http://127.0.0.1:7432/foreman/webhooks";
    let bare = "http://127.0.0.1:7432";
    let other_path = "http://127.0.0.1:7432/other";
    let other_host = "http://localhost:7432/foreman/webhooks";
    let extra_slashes = "http://127.0.0.1:7432/foreman/webhooks//";
    let config = |path: &str, proxy: &str| {
        json!({
            "Web": { "box.ts.net:443": { "Handlers": { (path): { "Proxy": proxy } } } },
            "AllowFunnel": { "box.ts.net:443": true }
        })
    };
    let text = |handler: &str| format!("https://box.ts.net (Funnel on)\n|-- {handler}\n");
    let wrong = |proxy: &str| FunnelRoute::WrongTarget(Some(proxy.to_owned()));
    for (path, proxy, expected) in [
        (mount, target, FunnelRoute::Active),
        (
            "/foreman/webhooks/",
            "http://127.0.0.1:7432/foreman/webhooks/",
            FunnelRoute::Active,
        ),
        (mount, bare, wrong(bare)),
        (mount, other_path, wrong(other_path)),
        (mount, other_host, wrong(other_host)),
        (mount, extra_slashes, wrong(extra_slashes)),
        ("/other", target, FunnelRoute::Missing),
    ] {
        assert_eq!(
            funnel_webhook_route_json(&config(path, proxy), bind),
            expected,
            "{path} {proxy}"
        );
        assert_eq!(
            funnel_webhook_route_text(&text(&format!("{path} proxy {proxy}")), bind),
            expected,
            "{path} {proxy}"
        );
    }

    let mut serve = config(mount, target);
    serve["AllowFunnel"]["box.ts.net:443"] = json!(false);
    assert_eq!(
        funnel_webhook_route_json(&serve, bind),
        FunnelRoute::Missing
    );
    serve.as_object_mut().unwrap().remove("AllowFunnel");
    assert_eq!(
        funnel_webhook_route_json(&serve, bind),
        FunnelRoute::Missing
    );

    let mut hosts = config(mount, bare);
    hosts["Web"]["other.ts.net:443"] = serve["Web"]["box.ts.net:443"].clone();
    assert_eq!(funnel_webhook_route_json(&hosts, bind), wrong(bare));
    hosts["AllowFunnel"]["other.ts.net:443"] = json!(true);
    hosts["Web"]["other.ts.net:443"]["Handlers"][mount]["Proxy"] = json!(other_path);
    assert_eq!(funnel_webhook_route_json(&hosts, bind), wrong(bare));
    hosts["Web"]["other.ts.net:443"]["Handlers"][mount]["Proxy"] = json!(target);
    assert_eq!(funnel_webhook_route_json(&hosts, bind), FunnelRoute::Active);

    let serve_only = format!("https://box.ts.net (tailnet only)\n|-- {mount} proxy {target}\n");
    assert_eq!(
        funnel_webhook_route_text(&serve_only, bind),
        FunnelRoute::Missing
    );
    let extra = "http://127.0.0.1:7432/foreman/webhooks extra";
    for (line, expected) in [
        (format!("# {mount} proxy {target}"), FunnelRoute::Missing),
        (format!("|-- {mount} proxy {extra}"), wrong(extra)),
        (format!("|--{mount} proxy {target}"), FunnelRoute::Missing),
        (format!("{mount}// proxy {target}"), FunnelRoute::Missing),
        (mount.to_owned(), FunnelRoute::WrongTarget(None)),
        (format!("|-- {mount} proxy"), FunnelRoute::WrongTarget(None)),
        (
            format!("|-- {mount} text hello"),
            FunnelRoute::WrongTarget(None),
        ),
        (format!("  {mount} proxy {target}"), FunnelRoute::Active),
        (format!("|── {mount} proxy {target}"), FunnelRoute::Active),
        (format!("└── {mount} proxy {target}"), FunnelRoute::Active),
        (
            format!("├── {mount}\tproxy  {target}  "),
            FunnelRoute::Active,
        ),
    ] {
        let output = format!("https://box.ts.net (Funnel on)\n{line}\n{serve_only}");
        assert_eq!(funnel_webhook_route_text(&output, bind), expected, "{line}");
    }
}

#[test]
fn funnel_probe_warns_and_suggests_the_reported_bind_target() {
    let probe = |bind: &str, proxy: &str| {
        let status = json!({
            "webhook_bind_addr": bind,
            "webhook_configured": true,
            "webhook_stats": {"deliveries_total": 7}
        });
        probe_tailscale_funnel(&DoctorOptions::default(), Some(&status), |args| {
            let output = match args {
                ["status", ..] => json!({"BackendState": "Running"}),
                ["funnel", "status", "--json"] => json!({
                    "Web": { "box.ts.net:443": { "Handlers": { "/foreman/webhooks": { "Proxy": proxy } } } },
                    "AllowFunnel": { "box.ts.net:443": true }
                }),
                _ => unreachable!(),
            };
            Ok(BoundedCmdOutput {
                status_ok: true,
                code: 0,
                stdout: output.to_string(),
                stderr: String::new(),
            })
        })
    };
    let found = "http://127.0.0.1:7432/foreman/webhooks";
    for (bind, expected, argument) in [
        (
            "127.0.0.1:8080",
            "http://127.0.0.1:8080/foreman/webhooks",
            "http://127.0.0.1:8080/foreman/webhooks",
        ),
        (
            "[::1]:7432",
            "http://[::1]:7432/foreman/webhooks",
            "'http://[::1]:7432/foreman/webhooks'",
        ),
    ] {
        assert_eq!(probe(bind, expected).status, CheckStatus::Pass);
        let result = probe(bind, found);
        assert_eq!(result.status, CheckStatus::Warn);
        assert!(result.detail.contains(found) && result.detail.contains(expected));
        assert_eq!(
            result.remediation,
            Some(format!(
                "tailscale funnel --bg --set-path /foreman/webhooks {argument}"
            ))
        );
        assert_eq!(DoctorReport::from_checks(true, vec![result]).exit_code(), 1);
    }
}

#[test]
fn sidecar_probe_enforces_service_peer_uid_and_warns_on_root_owned_socket() {
    use std::os::unix::net::UnixListener;

    let sys = Path::new("/var/run/foreman/broker.sock");
    let spec = Sidecar {
        name: "sidecar_broker",
        endpoint: SocketEndpoint::Broker,
        ping_op: "broker.ping",
        daemon_name: "foreman-brokerd",
    };
    let creds = PeerCredentials {
        uid: 604,
        gid: 604,
        pid: Some(99),
    };
    for (socket_uid, expected) in [(0, CheckStatus::Warn), (604, CheckStatus::Pass)] {
        assert_eq!(
            sidecar_ping_check(spec, sys, (0o666, socket_uid), creds).status,
            expected
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("broker.sock");
    let _listener = UnixListener::bind(&sock).unwrap();
    let (res, ping) = probe_sidecar_socket(
        spec,
        &sock,
        current_euid().wrapping_add(1),
        Duration::from_secs(2),
    );
    assert_eq!(res.status, CheckStatus::Fail, "{}", res.detail);
    assert!(res.detail.contains("peer UID mismatch"), "{}", res.detail);
    assert!(ping.is_none());
}

#[test]
fn diagnostic_probe_requires_the_advertised_mirror_root() {
    let spec = Sidecar {
        name: "sidecar_diag",
        endpoint: SocketEndpoint::Diag,
        ping_op: "diag.ping",
        daemon_name: "foreman-diagd",
    };
    for (root, expected) in [
        (None, CheckStatus::Fail),
        (Some("relative"), CheckStatus::Fail),
        (Some("/diagnostic/mirrors"), CheckStatus::Pass),
    ] {
        let peer = foreman_test_support::MockUnixRpcServer::start("diag.sock", move |op, _| {
            assert_eq!(op, "diag.ping");
            Ok(json!({"status": "ok", "mirror_root": root}))
        });
        let (result, ping) = probe_sidecar_socket(
            spec,
            &peer.socket_path,
            current_euid(),
            Duration::from_secs(2),
        );
        assert_eq!(result.status, expected);
        if expected == CheckStatus::Pass {
            assert!(result.detail.contains(root.unwrap()));
            assert_eq!(ping.unwrap()["mirror_root"], root.unwrap());
        } else {
            assert!(ping.is_none());
        }
    }
}
