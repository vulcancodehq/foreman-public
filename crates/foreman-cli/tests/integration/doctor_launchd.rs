use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, chown, symlink};

use foreman_ipc::IpcError;

use super::super::{DoctorReport, EXIT_FINDINGS, EXIT_OK};
use super::*;

#[test]
fn launchd_process_type_checks_the_plist_root_dictionary() {
    for (text, expected) in [
        (
            include_str!("../../../../scripts/launchd/com.vulcancodehq.foreman.foremand.plist"),
            Some(false),
        ),
        (
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict>
            <!-- <key>ProcessType</key><string>Standard</string> -->
            <key>Other</key><dict />
            <key>ProcessType</key><!-- comment --><string>
                Background
            </string></dict></plist>"#,
            Some(true),
        ),
        (
            "<dict><key>ProcessType</key><string>&#66;ack<!-- comment -->ground</string></dict>",
            Some(true),
        ),
        (
            "<dict><key>ProcessType</key><string>Interactive</string></dict>",
            Some(false),
        ),
        (
            "<dict><key>ProcessType</key><string>Standard</string></dict>",
            Some(false),
        ),
        ("<dict><key>ProcessType</key><true/></dict>", Some(false)),
        (
            "<dict><key>Other</key><array><dict><key>ProcessType</key><string>Background</string></dict></array></dict>",
            Some(false),
        ),
        ("<plist><dict/></plist>", Some(false)),
        ("<plist><array><dict/></array></plist>", None),
        (
            "<dict><key>ProcessType</key><string>Background</string></array>",
            None,
        ),
        ("<plist><dict><key>ProcessType</key></dict></plist>", None),
        ("<dict/><dict/>", None),
        ("<!-- never closed <dict/>", None),
        ("<!DOCTYPE plist [<dict/>", None),
        ("bplist00", None),
    ] {
        assert_eq!(xml::is_background(text.as_bytes()), expected, "{text}");
    }
    assert_eq!(xml::is_background(b"<dict><key>\xff</key></dict>"), None);
}

#[test]
fn launchd_process_type_reports_repairs_for_installed_plists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("foreman agent.plist");
    let uid = foreman_ipc::current_euid();
    let quoted = format!("'{}'", path.display());
    fs::write(
        &path,
        "<dict><key>ProcessType</key><string>Background</string></dict>",
    )
    .unwrap();
    let finding = check_launchd_plists([(path.clone(), Job::Agent(uid))]);
    assert_eq!(finding.status, CheckStatus::Warn);
    let remediation = finding.remediation.unwrap();
    assert!(remediation.contains(&format!(
        "`plutil -replace ProcessType -string Interactive {quoted}`"
    )));
    assert!(remediation.contains(&format!("`launchctl bootout gui/{uid} {quoted}`")));
    assert!(remediation.contains(&format!("`launchctl bootstrap gui/{uid} {quoted}`")));

    let daemon_path = "/Library/LaunchDaemons/com.vulcancodehq.foreman.brokerd.plist";
    let daemon_fix = Job::Daemon.background_fix(daemon_path);
    assert!(daemon_fix.contains(&format!(
        "`sudo plutil -replace ProcessType -string Standard {daemon_path}`"
    )));
    assert!(daemon_fix.contains(&format!("`sudo launchctl bootout system {daemon_path}`")));
    assert!(daemon_fix.contains(&format!("`sudo launchctl bootstrap system {daemon_path}`")));

    fs::write(&path, "bplist00").unwrap();
    let finding = check_launchd_plists([(path.clone(), Job::Agent(uid))]);
    assert_eq!(finding.status, CheckStatus::Warn);
    assert!(
        finding
            .remediation
            .unwrap()
            .contains(&format!("`plutil -convert xml1 {quoted}`"))
    );

    fs::remove_file(&path).unwrap();
    assert_eq!(
        check_launchd_plists([(path, Job::Agent(uid))]).status,
        CheckStatus::Pass
    );
}

struct FakeAccounts(Option<DirOwner>);

impl Accounts for FakeAccounts {
    fn user_exists(&self, _uid: u32) -> Result<bool, IpcError> {
        Ok(true)
    }

    fn service(&self, _name: &str) -> Result<Option<DirOwner>, IpcError> {
        Ok(self.0)
    }
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn bundled_plist(name: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/launchd");
    fs::read_to_string(dir.join(format!("com.vulcancodehq.foreman.{name}.plist"))).unwrap()
}

#[test]
fn sidecar_launchd_requires_the_service_account_and_its_private_logs() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let owner = DirOwner {
        uid: foreman_ipc::current_euid(),
        gid: foreman_ipc::current_egid(),
    };
    chown(&dir, None, Some(owner.gid)).unwrap();
    let logs = dir.join("logs");
    private_dir(&logs);
    let accounts = FakeAccounts(Some(owner));
    let install = |name: &str, contents: &str| {
        let path = dir.join(format!("com.vulcancodehq.foreman.{name}.plist"));
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    };
    let expect = |owner: DirOwner, status: CheckStatus, details: &[&str], case: &str| {
        let report = probe_sidecar_launchd(&dir, owner, &logs, &accounts);
        assert_eq!(report.status, status, "{case}: {}", report.detail);
        for detail in details {
            assert!(report.detail.contains(detail), "{case}: {}", report.detail);
        }
        let exit = match status {
            CheckStatus::Warn => EXIT_FINDINGS,
            _ => EXIT_OK,
        };
        assert_eq!(
            DoctorReport::from_checks(true, vec![report]).exit_code(),
            exit
        );
    };

    expect(owner, CheckStatus::Skip, &[], "nothing installed");
    for dirs in SIDECAR_DIRS {
        let name = dirs.log_dir;
        let template = bundled_plist(name);
        private_dir(&logs.join(name));
        let path = install(name, &template);
        expect(owner, CheckStatus::Pass, &[], name);

        let user = format!(
            "    <key>UserName</key>\n    <string>{}</string>\n",
            dirs.user
        );
        let private = format!("/var/log/foreman/{name}/{name}");
        for (from, to, detail) in [
            (user.as_str(), "", "UserName"),
            (
                user.as_str(),
                "    <key>UserName</key>\n    <string>root</string>\n",
                "UserName",
            ),
            (
                &format!("{private}.log"),
                &format!("/var/log/foreman/{name}.log"),
                "StandardOutPath",
            ),
            (
                &format!("{private}.err.log"),
                &format!("/var/log/foreman/{name}/../{name}.err.log"),
                "StandardErrorPath",
            ),
            (
                &format!("{private}.err.log"),
                &format!("/var/log/foreman/{name}-old/{name}.err.log"),
                "StandardErrorPath",
            ),
            (
                "<key>StandardOutPath</key>",
                "<key>Other</key>",
                "StandardOutPath",
            ),
        ] {
            assert_eq!(template.matches(from).count(), 1, "{from}");
            install(name, &template.replace(from, to));
            let path = path.to_str().unwrap();
            expect(owner, CheckStatus::Warn, &[path, detail], to);
        }
        install(name, "{");
        expect(
            owner,
            CheckStatus::Warn,
            &[path.to_str().unwrap()],
            "malformed",
        );
        install(name, &template);
    }

    let broker = dir.join("com.vulcancodehq.foreman.brokerd.plist");
    let broker_path = broker.to_str().unwrap();
    fs::set_permissions(&broker, fs::Permissions::from_mode(0o664)).unwrap();
    expect(owner, CheckStatus::Warn, &[broker_path], "writable plist");
    fs::set_permissions(&broker, fs::Permissions::from_mode(0o644)).unwrap();
    let stranger = DirOwner {
        gid: owner.gid + 1,
        ..owner
    };
    expect(stranger, CheckStatus::Warn, &[broker_path], "other group");
    let report = probe_sidecar_launchd(&dir, owner, &logs, &FakeAccounts(None));
    assert_eq!(report.status, CheckStatus::Warn);
    assert!(report.detail.contains("foreman-broker"));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    expect(owner, CheckStatus::Warn, &[], "writable directory");
}

#[test]
fn sidecar_launchd_follows_no_links_out_of_the_private_log_directory() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let owner = DirOwner {
        uid: foreman_ipc::current_euid(),
        gid: foreman_ipc::current_egid(),
    };
    chown(&base, None, Some(owner.gid)).unwrap();
    let (logs, outside) = (base.join("logs"), base.join("outside"));
    let private = logs.join("brokerd");
    for dir in [&logs, &outside, &private, &private.join("archive")] {
        private_dir(dir);
    }
    symlink(&outside, private.join("linked")).unwrap();
    private_dir(&private.join("shared"));
    fs::set_permissions(private.join("shared"), fs::Permissions::from_mode(0o777)).unwrap();
    fs::write(private.join("regular.log"), "").unwrap();
    fs::write(outside.join("public.log"), "").unwrap();
    symlink(outside.join("public.log"), private.join("symlink.log")).unwrap();
    fs::hard_link(outside.join("public.log"), private.join("hardlink.log")).unwrap();
    nix::unistd::mkfifo(&private.join("fifo.log"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    let plist = base.join("com.vulcancodehq.foreman.brokerd.plist");
    let template = bundled_plist("brokerd");

    for default in ["brokerd.log", "brokerd.err.log"] {
        for (log, expected) in [
            ("missing.log", CheckStatus::Pass),
            ("regular.log", CheckStatus::Pass),
            ("archive/missing.log", CheckStatus::Pass),
            ("symlink.log", CheckStatus::Warn),
            ("hardlink.log", CheckStatus::Warn),
            ("fifo.log", CheckStatus::Warn),
            ("archive", CheckStatus::Warn),
            ("linked/out.log", CheckStatus::Warn),
            ("shared/out.log", CheckStatus::Warn),
            ("absent/out.log", CheckStatus::Warn),
        ] {
            for root in ["/var/log/foreman", "/private/var/log/foreman"] {
                let from = format!("<string>/var/log/foreman/brokerd/{default}</string>");
                assert_eq!(template.matches(&from).count(), 1);
                let to = format!("<string>{root}/brokerd/{log}</string>");
                fs::write(&plist, template.replace(&from, &to)).unwrap();
                fs::set_permissions(&plist, fs::Permissions::from_mode(0o644)).unwrap();
                let report = probe_sidecar_launchd(&base, owner, &logs, &FakeAccounts(Some(owner)));
                assert_eq!(report.status, expected, "{to}: {}", report.detail);
            }
        }
    }
}
