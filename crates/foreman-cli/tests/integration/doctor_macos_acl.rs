use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use nix::unistd::{User, geteuid};

use super::*;

#[test]
fn macos_directory_access_applies_acl_allow_and_deny_entries() {
    let uid = geteuid();
    let user = User::from_uid(uid).unwrap().unwrap();
    let identity = LaneIdentity {
        uid: uid.as_raw(),
        gid: user.gid,
        uuid: user_uuid(uid.as_raw()).unwrap(),
    };
    let tmp = tempfile::tempdir().unwrap();
    for (directory, mode, entries, expected) in [
        ("granted", 0o100, &[("+a", "allow list,search")][..], true),
        ("denied", 0o700, &[("+a", "deny search")][..], false),
        (
            "inherited-deny",
            0o700,
            &[
                ("+a", "allow search"),
                ("+ai", "deny search"),
                ("+ai", "allow list"),
            ][..],
            false,
        ),
    ] {
        let path = tmp.path().join(directory);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        for &(flag, permission) in entries {
            let entry = format!("user:{} {permission}", user.name);
            let output = Command::new("/bin/chmod")
                .args(["--", flag, &entry])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            permits(&path, &meta, &identity, 0o5).unwrap(),
            expected,
            "{directory}"
        );
    }
}
