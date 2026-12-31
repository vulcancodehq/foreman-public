use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown, symlink};

use std::fs;
use std::io;
use std::path::Path;

use foreman_ipc::privilege::rundir::{
    Accounts, DirOwner, RundirLayout, RundirRequest, RundirRoots,
};
use foreman_ipc::{IpcError, PeerCredentials, current_egid};
use foreman_protocol::relay::RelayPolicy;
use foreman_protocol::{ERR_UNKNOWN_OP, RpcError};
use serde_json::{Value, json};

use super::control::{report_rundir_findings, validate_logical_ancestors};
use super::sidecars::{Sidecar, probe_sidecar_socket, sidecar_ping_check};
use super::webhooks::{FunnelRoute, funnel_webhook_route_json, funnel_webhook_route_text};
use super::workflow::{probe_workflow_publication, read_relay_policy};
use super::*;
use crate::lane_pair::LaneRecord;
use crate::upgrade::rundir::{Rundir, plist_path};

struct FakeAccounts(fn(&str) -> Result<Option<DirOwner>, IpcError>);

impl Accounts for FakeAccounts {
    fn user_exists(&self, _uid: u32) -> Result<bool, IpcError> {
        Ok(true)
    }

    fn service(&self, name: &str) -> Result<Option<DirOwner>, IpcError> {
        (self.0)(name)
    }
}

fn current_owner() -> DirOwner {
    DirOwner {
        uid: current_euid(),
        gid: current_egid(),
    }
}

fn rundir_tmp() -> tempfile::TempDir {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    chown(tmp.path(), None, Some(current_egid())).unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
    tmp
}

const LEGACY_PLIST: &str = r#"<plist version="1.0"><dict>
    <key>Label</key><string>com.vulcancodehq.foreman.rundir</string>
    <key>ProgramArguments</key><array><string>/opt/homebrew/bin/foreman</string>
    <string>__foreman-install-release</string><string>ensure-rundir</string>
    <string>--run-dir</string><string>/var/run/foreman</string>
    <string>--lane-dir</string><string>/var/run/foreman/lane</string>
    <string>--uid</string><string>501</string><string>--gid</string><string>20</string></array>
    <key>RunAtLoad</key><true/><key>ProcessType</key><string>Standard</string>
    </dict></plist>"#;

#[test]
fn macos_foremand_checks_report_missing_and_drifted_boot_provisioning() {
    let tmp = rundir_tmp();
    let helper = tmp.path().join("rundir-helper");
    let run_dir = tmp.path().join("run");
    let boot_plist = plist_path(tmp.path());
    let owner = current_owner();
    let gid = owner.gid;
    let uid = owner.uid.max(1);
    let rundir = Rundir::new(
        Ok(Some("/var/run/foreman/lane/foremand-lane.sock".into())),
        DirOwner { uid, gid },
        RundirRoots {
            run_dir: run_dir.clone(),
            log_dir: tmp.path().join("log"),
            owner,
        },
        &helper,
        tmp.path(),
    );
    let opts = DoctorOptions {
        socket: Some(tmp.path().join("foremand.sock")),
        run_dir: run_dir.clone(),
        ..DoctorOptions::default()
    };
    let (mut foremand, _) = probe_foremand_socket(&opts, uid);
    let mut lane = probe_foremand_lane_socket(&opts, None, uid);
    report_rundir_findings(&mut foremand, &mut lane, &rundir, owner);
    assert_eq!(foremand.status, CheckStatus::Fail);
    assert!(
        foremand
            .detail
            .contains(&format!("{} is missing", run_dir.display()))
    );
    let repair = foremand.remediation.unwrap();
    assert!(repair.contains("`foreman upgrade`") && !repair.contains("--force"));

    let expected = format!(
        r#"<plist version="1.0"><dict>
        <key>Label</key><string>com.vulcancodehq.foreman.rundir</string>
        <key>ProgramArguments</key><array>
        <string>{}</string>
        <string>--run-dir</string><string>/var/run/foreman</string>
        <string>--log-dir</string><string>/var/log/foreman</string>
        <string>--lane-dir</string><string>/var/run/foreman/lane</string>
        <string>--uid</string><string>{uid}</string><string>--gid</string><string>{gid}</string>
        </array>
        <key>RunAtLoad</key><true/>
        <key>ProcessType</key><string>Standard</string>
        </dict></plist>"#,
        helper.display(),
    );
    let drifted = expected.replace("<string>Standard</string>", "<string>Background</string>");
    let legacy = expected.replace(
        &format!("<string>{}</string>", helper.display()),
        "<string>/opt/homebrew/bin/foreman</string><string>__foreman-install-release</string>",
    );
    let mismatched_owner = DirOwner {
        uid: owner.uid + 1,
        ..owner
    };
    let mismatched_group = DirOwner {
        gid: gid + 1,
        ..owner
    };
    for (contents, plist_owner, expected_status) in [
        (None, owner, CheckStatus::Warn),
        (Some(drifted.as_str()), owner, CheckStatus::Warn),
        (Some(legacy.as_str()), owner, CheckStatus::Warn),
        (Some(expected.as_str()), mismatched_owner, CheckStatus::Warn),
        (Some(expected.as_str()), mismatched_group, CheckStatus::Warn),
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
        report_rundir_findings(&mut foremand, &mut lane, &rundir, plist_owner);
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
fn rundir_check_verifies_the_helper_and_directories_of_installed_accounts() {
    let tmp = rundir_tmp();
    let base = tmp.path().canonicalize().unwrap();
    let owner = current_owner();
    let founder = DirOwner {
        uid: owner.uid.max(1),
        ..owner
    };
    let roots = RundirRoots {
        run_dir: base.join("run"),
        log_dir: base.join("log"),
        owner,
    };
    let libexec = base.join("libexec");
    let helper = libexec.join("rundir-helper");
    let launchd_dir = base.join("LaunchDaemons");
    let boot_plist = plist_path(&launchd_dir);
    let lane_dir = "/var/run/foreman/lane";
    let rundir = Rundir::new(
        Ok(Some(Path::new(lane_dir).join("foremand-lane.sock"))),
        founder,
        roots.clone(),
        &helper,
        &launchd_dir,
    );
    let accounts = FakeAccounts(|user| Ok((user != "vulcan-qa").then(current_owner)));
    let request = RundirRequest::new(RUN_DIR, lane_dir, founder).unwrap();
    let expect = |finding: Option<&Path>| {
        let report = probe_rundir(&rundir, owner, &accounts);
        match finding {
            None => assert_eq!(report.status, CheckStatus::Pass, "{}", report.detail),
            Some(path) => {
                assert_eq!(report.status, CheckStatus::Warn, "{path:?}");
                assert!(report.detail.contains(path.to_str().unwrap()));
                assert!(
                    report
                        .remediation
                        .as_ref()
                        .unwrap()
                        .contains("foreman upgrade")
                );
            }
        }
        let healthy = finding.is_none();
        let exit = DoctorReport::from_checks(true, vec![report]).exit_code();
        assert_eq!(exit == EXIT_OK, healthy);
    };

    expect(Some(&helper));
    expect(Some(&boot_plist));
    fs::create_dir(&libexec).unwrap();
    fs::create_dir(&launchd_dir).unwrap();
    fs::write(&helper, "helper").unwrap();
    let args: String = std::iter::once(helper.display().to_string())
        .chain(request.to_args())
        .map(|arg| format!("<string>{arg}</string>"))
        .collect();
    fs::write(
        &boot_plist,
        format!(
            r#"<plist version="1.0"><dict>
            <key>Label</key><string>com.vulcancodehq.foreman.rundir</string>
            <key>ProgramArguments</key><array>{args}</array>
            <key>RunAtLoad</key><true/><key>ProcessType</key><string>Standard</string>
            </dict></plist>"#
        ),
    )
    .unwrap();
    for (path, mode) in [
        (&libexec, 0o755),
        (&launchd_dir, 0o755),
        (&helper, 0o755),
        (&boot_plist, 0o644),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    RundirLayout::resolve(&roots, &request, &accounts)
        .unwrap()
        .provision()
        .unwrap();
    expect(None);

    for (path, mode) in [
        (helper.clone(), 0o775),
        (libexec.clone(), 0o775),
        (launchd_dir.clone(), 0o777),
        (boot_plist.clone(), 0o664),
        (roots.run_dir.join("lane"), 0o700),
        (roots.run_dir.join("broker"), 0o775),
        (roots.log_dir.join("brokerd"), 0o750),
        (roots.log_dir.clone(), 0o700),
    ] {
        let healthy = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        expect(Some(&path));
        fs::set_permissions(&path, healthy).unwrap();
        expect(None);
    }
    #[cfg(target_os = "macos")]
    for (path, entry) in [
        (&helper, "everyone allow write"),
        (&boot_plist, "everyone allow write"),
        (&libexec, "everyone allow add_file,delete_child"),
        (&launchd_dir, "everyone allow add_file,delete_child"),
        (&roots.run_dir, "everyone allow add_file,delete_child"),
        (&roots.run_dir.join("broker"), "everyone allow list"),
    ] {
        let chmod = |args: &[&str]| {
            let status = std::process::Command::new("/bin/chmod")
                .args(args)
                .arg(path)
                .status();
            assert!(status.unwrap().success(), "{args:?}");
        };
        chmod(&["+a", entry]);
        expect(Some(path));
        chmod(&["-N"]);
        expect(None);
    }
    for path in [
        &helper,
        &libexec,
        &launchd_dir,
        &roots.log_dir.join("diagd"),
    ] {
        let saved = base.join("saved");
        fs::rename(path, &saved).unwrap();
        expect(Some(path));
        symlink(&saved, path).unwrap();
        expect(Some(path));
        fs::remove_file(path).unwrap();
        fs::rename(&saved, path).unwrap();
        expect(None);
    }

    let other_user = DirOwner {
        uid: owner.uid + 1,
        ..owner
    };
    let other_group = DirOwner {
        gid: owner.gid + 1,
        ..owner
    };
    for (stranger, untrusted) in [(other_user, &base), (other_group, &helper)] {
        let report = probe_rundir(&rundir, stranger, &accounts);
        assert_eq!(report.status, CheckStatus::Warn);
        assert!(report.detail.contains(untrusted.to_str().unwrap()));
    }
    let failing = FakeAccounts(|user| {
        Err(IpcError::UserLookup {
            user: user.to_owned(),
            source: nix::errno::Errno::EIO,
        })
    });
    assert_eq!(
        probe_rundir(&rundir, owner, &failing).status,
        CheckStatus::Warn
    );
    let all = probe_rundir(&rundir, owner, &FakeAccounts(|_| Ok(Some(current_owner()))));
    assert!(
        all.detail
            .contains(roots.log_dir.join("qad").to_str().unwrap())
    );
}

#[test]
fn rundir_check_flags_unneeded_legacy_boot_jobs_and_reserved_lane_directories() {
    let tmp = rundir_tmp();
    let owner = current_owner();
    let boot_plist = plist_path(tmp.path());
    let reserved = "/var/run/foreman/Broker/foremand-lane.sock";
    for (socket, legacy, expected) in [
        (Ok(Some("/elsewhere/lane.sock")), false, CheckStatus::Skip),
        (Ok(Some("/elsewhere/lane.sock")), true, CheckStatus::Warn),
        (Ok(None), true, CheckStatus::Warn),
        (Err("unreadable".to_owned()), false, CheckStatus::Skip),
        (Err("unreadable".to_owned()), true, CheckStatus::Warn),
        (Ok(Some(reserved)), false, CheckStatus::Warn),
        (Ok(Some(reserved)), true, CheckStatus::Warn),
    ] {
        if legacy {
            fs::write(&boot_plist, LEGACY_PLIST).unwrap();
            fs::set_permissions(&boot_plist, fs::Permissions::from_mode(0o644)).unwrap();
        } else {
            let _ = fs::remove_file(&boot_plist);
        }
        let is_reserved = socket == Ok(Some(reserved));
        let rundir = Rundir::new(
            socket.map(|path| path.map(Into::into)),
            owner,
            RundirRoots {
                run_dir: tmp.path().join("run"),
                log_dir: tmp.path().join("log"),
                owner,
            },
            &tmp.path().join("rundir-helper"),
            tmp.path(),
        );
        let report = probe_rundir(&rundir, owner, &FakeAccounts(|_| Ok(None)));
        assert_eq!(report.status, expected, "{}", report.detail);
        assert_eq!(report.detail.contains("reserved"), is_reserved);
        assert_eq!(report.detail.contains(boot_plist.to_str().unwrap()), legacy);
        let exit = DoctorReport::from_checks(true, vec![report]).exit_code();
        assert_eq!(exit == EXIT_OK, expected == CheckStatus::Skip);
    }
}

#[test]
fn rundir_check_covers_installed_sidecars_without_a_managed_lane_directory() {
    let tmp = rundir_tmp();
    let base = tmp.path().canonicalize().unwrap();
    let owner = current_owner();
    let sidecar = base.join("com.vulcancodehq.foreman.brokerd.plist");
    fs::write(&sidecar, "<plist/>").unwrap();
    let discovered = |socket| {
        Rundir::new(
            socket,
            DirOwner {
                uid: owner.uid.max(1),
                ..owner
            },
            RundirRoots {
                run_dir: base.join("run"),
                log_dir: base.join("log"),
                owner,
            },
            &base.join("rundir-helper"),
            &base,
        )
    };
    let accounts = FakeAccounts(|_| Ok(Some(current_owner())));
    let unknown = discovered(Err("unreadable configuration".to_owned()));
    let report = probe_rundir(&unknown, owner, &accounts);
    assert_eq!(report.status, CheckStatus::Warn);
    assert!(report.detail.contains("unreadable configuration"));

    let rundir = discovered(Ok(Some("/var/run/foreman/foremand-lane.sock".into())));
    let report = probe_rundir(&rundir, owner, &accounts);
    assert_eq!(report.status, CheckStatus::Warn);
    for missing in ["rundir-helper", "run", "log"] {
        assert!(report.detail.contains(base.join(missing).to_str().unwrap()));
    }

    let passing = |name| check("control_plane", name, CheckStatus::Pass, "", None);
    let mut foremand = passing("foremand_socket");
    let mut lane = passing("foremand_lane_socket");
    report_rundir_findings(&mut foremand, &mut lane, &rundir, owner);
    assert_eq!(lane.status, CheckStatus::Pass);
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
fn lane_environment_flags_pollution_and_uncached_write_fences() {
    use CheckStatus::{Fail, Pass, Skip, Warn};
    let fenced = json!({"seatbelt_write_fence": true});
    let cached = json!({"seatbelt_write_fence": true, "caches_dir": "/srv/caches"});
    let plain = json!({"seatbelt_write_fence": false});
    let lane = |words: &[&str]| {
        let mut findings = lane_access::LANE_FINDINGS.to_vec();
        findings.retain(|(word, ..)| words.contains(word));
        vec![("lane".to_owned(), findings)]
    };
    let (clean, dirty) = (lane(&[]), lane(&["zshenv"]));
    let broken = lane(&["zshenv", "sandbox"]);
    let (note, gap) = (Some(Ok("PF note")), Some(Err("PF gap")));
    let uncached = "caches_root is not set";
    for (status, observed, pf, expected, detail) in [
        (None, &vec![], None, Skip, "unavailable"),
        (Some(&plain), &vec![], None, Skip, "no restricted lane"),
        (Some(&fenced), &vec![], None, Warn, uncached),
        (Some(&fenced), &clean, None, Warn, uncached),
        (Some(&plain), &clean, None, Pass, "no managed caches"),
        (Some(&cached), &clean, note, Pass, "PF note"),
        (Some(&cached), &clean, gap, Warn, "PF gap"),
        (Some(&cached), &dirty, None, Warn, ".zshenv"),
        (Some(&cached), &broken, None, Fail, "sandbox-exec"),
    ] {
        let result = lane_access::probe_lane_environment(status, observed, |users| {
            assert_eq!(users, ["lane"]);
            pf.map(|audit: Result<&str, &str>| audit.map(str::to_owned).map_err(str::to_owned))
        });
        assert_eq!(result.status, expected, "{}", result.detail);
        assert!(result.detail.contains(detail), "{}", result.detail);
        assert_eq!(
            result.remediation.is_some(),
            matches!(expected, Warn | Fail)
        );
        let strict = DoctorReport::from_checks(true, vec![result]);
        assert_eq!(strict.ok, matches!(expected, Pass | Skip));
    }
}

#[test]
fn pf_anchor_audit_covers_installed_accounts_only() {
    let tmp = tempfile::tempdir().unwrap();
    let anchor = tmp.path().join("foreman-lane");
    let uid = current_euid();
    let audit = |users: &[&str]| lane_access::audit_pf_anchor(&anchor, uid, users).is_ok();
    assert!(audit(&["lane"]));
    let rule = "block return out quick on lo0 proto tcp from any to any port < 49152 user";
    fs::write(&anchor, format!("{rule} lane\n# {rule} routed\n")).unwrap();
    fs::set_permissions(&anchor, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(audit(&["lane"]));
    assert!(!audit(&["lane", "routed"]));
    for (rules, covered) in [
        ("block out proto tcp user nobody # user lane", false),
        ("block out proto tcp user { lane2 }", false),
        ("block out proto tcp user != lane", false),
        ("block out proto tcp user { nobody, != lane }", false),
        ("pass out proto tcp user { lane }", false),
        ("block out label \"a user lane b\" user nobody", false),
        ("block out label 'a\nblock user lane b' user nobody", false),
        ("pass out label \"{x\"\nblock out user lane", true),
        ("block out proto tcp user \"lane\"", true),
        ("block out proto tcp user {routed lane} # both", true),
        ("block out user { routed, \\\n lane }", true),
        ("block out proto tcp user = lane", true),
        ("block out proto tcp user { lane, routed }", true),
    ] {
        fs::write(&anchor, rules).unwrap();
        assert_eq!(audit(&["lane"]), covered, "{rules}");
    }
    assert!(lane_access::audit_pf_anchor(&anchor, uid + 1, &["lane"]).is_err());
    fs::set_permissions(&anchor, fs::Permissions::from_mode(0o622)).unwrap();
    assert!(!audit(&["lane"]));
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
fn run_command_bounded_retains_output_while_a_descendant_holds_the_pipes() {
    let tmp = tempfile::tempdir().unwrap();
    let gate = tmp.path().join("gate");
    let started = tmp.path().join("started");
    nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU).unwrap();

    let result = run_command_bounded(
        "/bin/sh",
        &[
            "-c",
            r#"
            (IFS= read -r line < "$1") &
            printf '%s\n' "$!" > "$2"
            printf '%s' stdout
            printf '%s' stderr >&2
            exit 0
            "#,
            "command",
            gate.to_str().unwrap(),
            started.to_str().unwrap(),
        ],
        Duration::from_secs(5),
    );
    if started.is_file() {
        drop(fs::OpenOptions::new().write(true).open(&gate).unwrap());
    }

    let out = result.unwrap();
    assert!(out.status_ok);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "stdout");
    assert_eq!(out.stderr, "stderr");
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

    let sys = Path::new("/var/run/foreman/broker/broker.sock");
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

const WORKFLOW_SIDECARS: [&str; 5] = [
    "sidecar_broker",
    "sidecar_relay",
    "sidecar_reviewer",
    "sidecar_qa_lane",
    "sidecar_qa_founder",
];

fn workflow_sidecars() -> Vec<(DoctorCheck, Option<Value>)> {
    WORKFLOW_SIDECARS
        .map(|name| {
            let mut ping = json!({"workflow_claims_supported": true});
            if name == "sidecar_broker" {
                ping["workflow_app_repos"] = json!(["acme/app"]);
                ping["permissions"] = json!({"lane": {"contents": "write"}});
            }
            (
                check("sidecars", name, CheckStatus::Pass, "", None),
                Some(ping),
            )
        })
        .into()
}

fn set_sidecar(
    sidecars: &mut [(DoctorCheck, Option<Value>)],
    name: &str,
    status: CheckStatus,
    ping: Option<Value>,
) {
    let entry = sidecars
        .iter_mut()
        .find(|(check, _)| check.name == name)
        .unwrap();
    entry.0.status = status;
    entry.1 = ping;
}

fn workflow_policy(workflows: Value) -> Result<RelayPolicy, String> {
    let policy = json!({"policy_version": 1, "pr_only": false, "workflows": workflows});
    Ok(serde_json::from_value(policy).unwrap())
}

fn enabled_policy() -> Result<RelayPolicy, String> {
    workflow_policy(json!({"Acme/App": {"allow_tier1": [".github/workflows/ci.yml"]}}))
}

#[track_caller]
fn expect_workflow_check(result: &DoctorCheck, status: CheckStatus, details: &[&str]) {
    assert_eq!(result.status, status, "{}", result.detail);
    for detail in details {
        assert!(
            result.detail.contains(detail),
            "{detail}: {}",
            result.detail
        );
    }
    assert_eq!(result.remediation.is_some(), status == CheckStatus::Fail);
    assert_eq!(
        DoctorReport::from_checks(true, vec![result.clone()]).ok,
        status != CheckStatus::Fail
    );
}

#[test]
fn workflow_publication_requires_every_configured_sidecar_when_enabled() {
    use CheckStatus::{Fail, Pass, Skip};

    let ready = ["locally_ready", "Acme/App", "externally_unverified"];
    let outcome = |sidecars: &[_], policy| probe_workflow_publication(sidecars, || policy);
    expect_workflow_check(
        &outcome(&workflow_sidecars(), enabled_policy()),
        Pass,
        &ready,
    );

    for name in WORKFLOW_SIDECARS {
        for ping in [json!({}), json!({"workflow_claims_supported": false})] {
            let mut sidecars = workflow_sidecars();
            set_sidecar(&mut sidecars, name, Pass, Some(ping));
            let result = outcome(&sidecars, enabled_policy());
            expect_workflow_check(&result, Fail, &["incompatible", "Acme/App", name]);
            expect_workflow_check(
                &outcome(&sidecars, workflow_policy(json!({}))),
                if name == "sidecar_broker" { Skip } else { Pass },
                &["disabled"],
            );
        }
        let mut sidecars = workflow_sidecars();
        set_sidecar(&mut sidecars, name, Fail, None);
        let (status, details) = if name == "sidecar_relay" {
            (Skip, &[name][..])
        } else {
            (Fail, &["incompatible", "Acme/App", name][..])
        };
        expect_workflow_check(&outcome(&sidecars, enabled_policy()), status, details);
    }

    let mut without_qa = workflow_sidecars();
    for name in ["sidecar_qa_lane", "sidecar_qa_founder"] {
        set_sidecar(&mut without_qa, name, Skip, None);
    }
    expect_workflow_check(&outcome(&without_qa, enabled_policy()), Pass, &ready);
    let disabled = outcome(&without_qa, workflow_policy(json!({})));
    expect_workflow_check(&disabled, Pass, &["disabled"]);

    let mut unreachable = workflow_sidecars();
    for name in ["sidecar_broker", "sidecar_relay"] {
        set_sidecar(&mut unreachable, name, Fail, None);
    }
    let result = probe_workflow_publication(&unreachable, || panic!("the relay is unreachable"));
    expect_workflow_check(&result, Skip, &[]);
}

#[test]
fn workflow_publication_checks_lane_permissions_and_enrolled_repositories() {
    use CheckStatus::{Fail, Pass, Skip};

    let disabled = || workflow_policy(json!({}));
    let unreadable = || Err("closed".to_owned());
    let newer = || {
        enabled_policy().map(|policy| RelayPolicy {
            policy_version: 2,
            ..policy
        })
    };
    let tier2 = |pr_only| {
        let paths = json!({"acme/app": {"allow_tier2": [".github/workflows/ci.yml"]}});
        workflow_policy(paths).map(|policy| RelayPolicy { pr_only, ..policy })
    };
    let safe = json!({"contents": "write"});
    let writes_workflows = json!({"workflows": "write"});
    let enrolled = json!(["acme/app"]);
    for (lane, repos, policy, status, details) in [
        (
            &writes_workflows,
            &enrolled,
            disabled(),
            Fail,
            &["incompatible"][..],
        ),
        (
            &writes_workflows,
            &enrolled,
            enabled_policy(),
            Fail,
            &["incompatible"],
        ),
        (
            &json!({"actions": "write"}),
            &enrolled,
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (
            &json!({"actions": 7}),
            &enrolled,
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (
            &json!({"actions": "write"}),
            &enrolled,
            disabled(),
            Pass,
            &["disabled"],
        ),
        (
            &json!({"actions": "read"}),
            &enrolled,
            enabled_policy(),
            Pass,
            &["locally_ready"],
        ),
        (
            &json!("write"),
            &enrolled,
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (&json!("write"), &enrolled, disabled(), Skip, &["disabled"]),
        (
            &safe,
            &json!(["ACME/app"]),
            enabled_policy(),
            Pass,
            &["locally_ready"],
        ),
        (
            &safe,
            &json!(["acme/other"]),
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (
            &safe,
            &Value::Null,
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (
            &safe,
            &json!("acme/app"),
            enabled_policy(),
            Fail,
            &["incompatible", "Acme/App"],
        ),
        (
            &safe,
            &enrolled,
            tier2(false),
            Fail,
            &["incompatible", "acme/app"],
        ),
        (&safe, &enrolled, tier2(true), Pass, &["locally_ready"]),
        (&safe, &enrolled, newer(), Fail, &["incompatible"]),
        (&safe, &enrolled, unreadable(), Fail, &["incompatible"]),
    ] {
        let mut sidecars = workflow_sidecars();
        let ping = json!({
            "workflow_claims_supported": true,
            "workflow_app_repos": repos,
            "permissions": {"lane": lane},
        });
        set_sidecar(&mut sidecars, "sidecar_broker", Pass, Some(ping));
        expect_workflow_check(
            &probe_workflow_publication(&sidecars, || policy),
            status,
            details,
        );
    }

    let mut sidecars = workflow_sidecars();
    let ping = json!({"permissions": {"lane": writes_workflows}});
    set_sidecar(&mut sidecars, "sidecar_broker", Pass, Some(ping));
    set_sidecar(&mut sidecars, "sidecar_relay", Fail, None);
    let result = probe_workflow_publication(&sidecars, disabled);
    expect_workflow_check(&result, Fail, &["incompatible"]);
}

#[test]
fn workflow_publication_separates_ready_and_incompatible_repositories() {
    let paths = json!({"allow_tier1": [".github/workflows/ci.yml"]});
    let policy = workflow_policy(json!({"acme/app": paths, "acme/web": paths}));
    let result = probe_workflow_publication(&workflow_sidecars(), || policy);
    expect_workflow_check(&result, CheckStatus::Fail, &["externally_unverified"]);
    let (incompatible, ready) = result.detail.split_once("locally_ready").unwrap();
    assert!(incompatible.contains("incompatible"), "{}", result.detail);
    for (state, listed, other) in [
        (incompatible, "acme/web", "acme/app"),
        (ready, "acme/app", "acme/web"),
    ] {
        assert!(state.contains(listed), "{}", result.detail);
        assert!(!state.contains(other), "{}", result.detail);
    }
}

#[test]
fn relay_policy_read_accepts_older_relays_and_reports_other_failures() {
    let enabled = serde_json::to_value(enabled_policy().unwrap()).unwrap();
    for (reply, expected) in [
        (Ok(enabled), Some(1)),
        (Err(RpcError::new(ERR_UNKNOWN_OP, "relay.policy")), Some(0)),
        (Err(RpcError::new("forbidden", "founder only")), None),
        (Ok(json!({"policy_version": 1})), None),
    ] {
        let relay = foreman_test_support::MockUnixRpcServer::start("relay.sock", move |op, _| {
            assert_eq!(op, "relay.policy");
            reply.clone()
        });
        let read = |euid| read_relay_policy(&relay.socket_path, euid, Duration::from_secs(2));
        let enabled_repos = read(current_euid())
            .ok()
            .map(|policy| policy.workflows.len());
        assert_eq!(enabled_repos, expected);
        assert!(read(current_euid().wrapping_add(1)).is_err());
    }
}
