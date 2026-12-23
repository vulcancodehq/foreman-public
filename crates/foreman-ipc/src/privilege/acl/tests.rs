use std::fs::{self, File};
use std::process::Command;

use nix::unistd::{User, geteuid};

use super::*;
use crate::error::IpcError;
use crate::peer::current_euid;
use crate::privilege::open_trusted_dir_chain;

#[test]
fn trusted_directory_chains_refuse_acls_that_let_others_write() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap().join("parent");
    let child = parent.join("child");
    let chmod = |args: &[&str]| {
        let mut cmd = Command::new("/bin/chmod");
        cmd.args(args).arg(&parent);
        let status = crate::test_spawn_guard::command_status(&mut cmd);
        assert!(status.unwrap().success(), "{args:?}");
    };
    let owner = User::from_uid(geteuid()).unwrap().unwrap().name;
    let mine = format!("user:{owner} allow add_file,delete_child,writesecurity");
    for (entry, trusted) in [
        ("everyone deny delete", true),
        ("everyone deny add_file,delete_child", true),
        (
            "everyone allow list,search,readattr,readextattr,readsecurity",
            true,
        ),
        (mine.as_str(), true),
        ("everyone allow add_file", false),
        ("everyone allow add_subdirectory", false),
        ("everyone allow delete", false),
        ("everyone allow delete_child", false),
        ("everyone allow writeattr", false),
        ("everyone allow writeextattr", false),
        ("everyone allow writesecurity", false),
        ("everyone allow chown", false),
        ("group:staff allow list,add_file", false),
        ("everyone allow add_file,file_inherit,only_inherit", false),
    ] {
        fs::create_dir_all(&child).unwrap();
        chmod(&["+a", entry]);
        assert!(has_extended_acl(&File::open(&parent).unwrap()).unwrap());
        for path in [&parent, &child] {
            let opened = open_trusted_dir_chain(path, Some(current_euid()));
            if trusted {
                opened.unwrap();
            } else {
                assert!(
                    matches!(&opened, Err(IpcError::UnsafePath { path, .. }) if *path == parent),
                    "{entry}: {opened:?}"
                );
            }
        }
        chmod(&["-N"]);
        fs::remove_dir_all(&parent).unwrap();
    }
}
