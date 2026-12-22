use std::fs::{self, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::process::Command;

use super::*;

const FOREMAN: &str = "/opt/Foreman's Tools/bin/foreman";
const SCRIPT: &[u8] = b"#!/bin/sh\nexec '/opt/Foreman'\\''s Tools/bin/foreman' relay-gh \"$@\"\n";

fn write(path: &Path, contents: &[u8], mode: u32) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn create_private_dirs(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn assert_finding(result: Result<&str, CliError>, path_or_reason: &str) {
    match result.unwrap_err() {
        CliError::Runtime {
            message, exit_code, ..
        } => {
            assert_eq!(exit_code, EXIT_FINDINGS, "{message}");
            assert!(message.contains(path_or_reason), "{message}");
            assert_eq!(message.lines().count(), 1, "{message}");
        }
        other => panic!("expected a finding, got {other:?}"),
    }
}

#[test]
fn installs_a_private_executable_wrapper_and_keeps_its_inode_when_current() {
    let home = tempfile::tempdir().unwrap();
    let foreman = Path::new(FOREMAN);
    let bin = home.path().join(".local/bin");
    let gh = bin.join(GH);

    assert_finding(manage(home.path(), foreman, true), ".local");
    assert!(!home.path().join(".local").exists());
    assert_eq!(manage(home.path(), foreman, false).unwrap(), "installed");
    assert_eq!(fs::read(&gh).unwrap(), SCRIPT);
    for path in [&gh, &bin, &home.path().join(".local")] {
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o700);
    }
    let syntax = Command::new("/bin/sh")
        .env_clear()
        .arg("-n")
        .arg(&gh)
        .output()
        .unwrap();
    assert!(syntax.status.success(), "{syntax:?}");

    let inode = fs::metadata(&gh).unwrap().ino();
    assert_eq!(manage(home.path(), foreman, true).unwrap(), "current");
    assert_eq!(
        manage(home.path(), foreman, false).unwrap(),
        "already current"
    );
    assert_eq!(fs::metadata(&gh).unwrap().ino(), inode);
    assert_eq!(fs::read_dir(bin).unwrap().count(), 1);
}

#[test]
fn reports_drift_without_writes_and_repairs_only_managed_artifacts() {
    let retired = b"#!/bin/sh\nexec /old/credential-relay/git-remote.js \"$@\"\n";
    let mut marker_after_limit = vec![b'x'; 64 * 1024];
    marker_after_limit.extend_from_slice(LEGACY_MARKER);
    for (gh_before, relay_before, finding) in [
        (None, None, Some("gh is missing")),
        (
            Some((&retired[..], 0o700)),
            Some(&retired[..]),
            Some("unexpected content"),
        ),
        (Some((SCRIPT, 0o000)), None, Some("0700")),
        (Some((SCRIPT, 0o4700)), None, Some("0700")),
        (
            Some((SCRIPT, 0o700)),
            Some(&retired[..]),
            Some(LEGACY_RELAY),
        ),
        (
            Some((SCRIPT, 0o700)),
            Some(&b"#!/bin/sh\nexit 0\n"[..]),
            None,
        ),
        (
            Some((SCRIPT, 0o700)),
            Some(marker_after_limit.as_slice()),
            None,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        create_private_dirs(&bin);
        let gh = bin.join(GH);
        let relay = bin.join(LEGACY_RELAY);
        if let Some((bytes, mode)) = gh_before {
            write(&gh, bytes, mode);
            let actual = fs::metadata(&gh).unwrap().mode() & 0o7777;
            #[cfg(target_os = "macos")]
            if (mode, actual) == (0o4700, 0o700) {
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
                    eprintln!("Seatbelt stripped setuid from the 04700 wrapper fixture");
                    continue;
                }
            }
            assert_eq!(actual, mode);
        }
        if let Some(bytes) = relay_before {
            write(&relay, bytes, 0o700);
        }
        let state = |path| {
            fs::metadata(path)
                .ok()
                .map(|m| (m.ino(), m.mode(), m.len(), m.mtime_nsec()))
        };
        let before = (state(&gh), state(&relay));
        let foreman = Path::new(FOREMAN);
        let report = manage(home.path(), foreman, true);
        if let Some(reason) = finding {
            assert_finding(report, reason);
        } else {
            assert_eq!(report.unwrap(), "current");
        }
        assert_eq!((state(&gh), state(&relay)), before);

        manage(home.path(), foreman, false).unwrap();
        assert_eq!(fs::metadata(&gh).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::read(&gh).unwrap(), SCRIPT);
        if gh_before == Some((SCRIPT, 0o700)) {
            assert_eq!(state(&gh), before.0);
        }
        if let Some(custom) = relay_before.filter(|bytes| *bytes != retired) {
            assert_eq!(fs::read(&relay).unwrap(), custom);
            assert_eq!(state(&relay), before.1);
        } else {
            assert!(!relay.exists());
        }
        assert_eq!(
            fs::read_dir(bin).unwrap().count(),
            1 + usize::from(relay.exists())
        );
    }
}

#[test]
fn refuses_unsafe_wrapper_paths() {
    for relative in [".local", ".local/bin", ".local/bin/gh"] {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = home.path().join(relative);
        create_private_dirs(link.parent().unwrap());
        let target = if relative.ends_with("/gh") {
            let target = outside.path().join("gh");
            write(&target, b"unrelated", 0o600);
            target
        } else {
            outside.path().to_owned()
        };
        symlink(&target, &link).unwrap();
        assert_finding(manage(home.path(), Path::new(FOREMAN), true), "symlinks");
        assert!(manage(home.path(), Path::new(FOREMAN), false).is_err());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        if relative.ends_with("/gh") {
            assert_eq!(fs::read(target).unwrap(), b"unrelated");
        } else {
            assert_eq!(fs::read_dir(target).unwrap().count(), 0);
        }
    }

    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".local/bin");
    create_private_dirs(&bin);
    nix::unistd::mkfifo(&bin.join(GH), Mode::S_IRWXU).unwrap();
    assert_finding(
        manage(home.path(), Path::new(FOREMAN), true),
        "regular file",
    );
    assert!(manage(home.path(), Path::new(FOREMAN), false).is_err());

    for (relative, mode) in [
        (".local", 0o777),
        (".local/bin", 0o775),
        (".local/bin", 0o757),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        create_private_dirs(&bin);
        let untrusted = home.path().join(relative);
        fs::set_permissions(&untrusted, Permissions::from_mode(mode)).unwrap();
        let gh = bin.join(GH);
        write(&gh, SCRIPT, 0o700);

        assert_finding(manage(home.path(), Path::new(FOREMAN), true), relative);
        assert!(manage(home.path(), Path::new(FOREMAN), false).is_err());
        assert_eq!(fs::metadata(&untrusted).unwrap().mode() & 0o7777, mode);
        assert_eq!(fs::read(&gh).unwrap(), SCRIPT);
    }
}

#[test]
fn rejects_unsafe_arguments_before_creating_directories() {
    let home = tempfile::tempdir().unwrap();
    for (home_arg, bin) in [
        (home.path().to_owned(), Path::new("bin/foreman")),
        (home.path().to_owned(), Path::new("/bin/for\0eman")),
        (PathBuf::from("relative-home"), Path::new(FOREMAN)),
        (PathBuf::from("/"), Path::new(FOREMAN)),
        (home.path().join("../"), Path::new(FOREMAN)),
    ] {
        assert!(matches!(
            manage(&home_arg, bin, false),
            Err(CliError::Usage(_))
        ));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn revalidates_the_legacy_entry_before_unlinking_it() {
    let bin = tempfile::tempdir().unwrap();
    let dir = open_trusted_dir_chain(bin.path(), Some(current_euid())).unwrap();
    let relay = bin.path().join(LEGACY_RELAY);
    write(&relay, b"custom", 0o700);
    let inode = fs::metadata(&relay).unwrap().ino();
    assert!(remove_retired_relay(&dir).is_err());
    assert_eq!(fs::read(&relay).unwrap(), b"custom");
    assert_eq!(fs::metadata(&relay).unwrap().ino(), inode);
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 1);
}
