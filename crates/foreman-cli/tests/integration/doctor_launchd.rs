use std::fs;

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
