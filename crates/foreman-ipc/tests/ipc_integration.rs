use std::fs::{self, Permissions};
use std::io::{self, Cursor};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use foreman_ipc::cmd::run_command_bounded;
use foreman_ipc::{
    IpcError, MAX_SUN_PATH_BYTES, PrivilegeDropOutcome, SyncRpcConfig, SyncUnixRpcClient,
    TargetUser, TrustedFileError, bind_unix_socket, bind_unix_socket_unlistening, current_egid,
    current_euid, current_gid, current_uid, drop_privileges_permanently, ensure_private_dir,
    ensure_private_dir_tree, ensure_private_leaf_dir_tree, ensure_traversable_dir_tree,
    ensure_trusted_runtime_dir, is_trusted_macos_system_group_dir, map_trusted_file_error,
    open_subdir_nofollow, open_trusted_dir_chain, peer_credentials_std, read_dir_names_at,
    read_frame_sync, read_json_frame_sync, validate_sun_path, write_frame_sync,
    write_json_frame_sync,
};
use foreman_protocol::{ProtocolError, RpcRequest, RpcResponse};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, mkfifo};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

#[test]
fn flock_guard_blocks_live_socket_hijack_and_allows_rebind_after_drop() {
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("svc.sock");

    let bound = bind_unix_socket(&sock, 0o600, None, None).unwrap();
    let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let err = bind_unix_socket(&sock, 0o600, None, None).unwrap_err();
    assert!(matches!(err, IpcError::SocketInUse { .. }), "got {err:?}");

    let _client = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let (_accepted, _) = bound.listener().accept().unwrap();

    drop(bound);
    assert!(!sock.exists());

    let rebound = bind_unix_socket(&sock, 0o600, None, None).unwrap();
    assert!(sock.exists());
    drop(rebound);
}

#[test]
fn prebound_unix_socket_defers_listen_and_preserves_peer_credentials() {
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("prebound.sock");

    let prebound = bind_unix_socket_unlistening(&sock, 0o600, None, None).unwrap();
    assert_eq!(prebound.path(), sock.as_path());

    let meta = fs::symlink_metadata(&sock).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    let connect_err = StdUnixStream::connect(&sock).unwrap_err();
    assert_eq!(connect_err.kind(), std::io::ErrorKind::ConnectionRefused);

    let hijack = bind_unix_socket_unlistening(&sock, 0o600, None, None).unwrap_err();
    assert!(
        matches!(hijack, IpcError::SocketInUse { .. }),
        "got {hijack:?}"
    );

    let bound = prebound.listen(128).unwrap();
    let client = StdUnixStream::connect(&sock).unwrap();
    let (_accepted, _) = bound.listener().accept().unwrap();

    let creds = peer_credentials_std(&client).unwrap();
    assert_eq!(creds.uid, current_euid());
    assert_eq!(creds.gid, current_egid());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_eq!(creds.pid, Some(std::process::id() as i32));

    drop(client);
    drop(bound);
    assert!(!sock.exists());
}

#[test]
fn dropping_prebound_unix_socket_before_listen_unlinks_and_releases_lock() {
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("aborted.sock");

    let prebound = bind_unix_socket_unlistening(&sock, 0o600, None, None).unwrap();
    assert!(sock.exists());
    drop(prebound);
    assert!(!sock.exists());

    let bound = bind_unix_socket(&sock, 0o600, None, None).unwrap();
    let _client = StdUnixStream::connect(&sock).unwrap();
    let (_accepted, _) = bound.listener().accept().unwrap();
    drop(bound);
    assert!(!sock.exists());
}

#[test]
fn multi_socket_prebound_then_listen_flow_accepts_on_both_sockets() {
    let dir = TempDir::new().unwrap();
    let lane_sock = dir.path().join("qa-lane.sock");
    let founder_sock = dir.path().join("qa-founder.sock");

    let prebound: Vec<_> = [&lane_sock, &founder_sock]
        .into_iter()
        .map(|p| bind_unix_socket_unlistening(p, 0o600, None, None).unwrap())
        .collect();

    for path in [&lane_sock, &founder_sock] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            StdUnixStream::connect(path).unwrap_err().kind(),
            std::io::ErrorKind::ConnectionRefused
        );
    }

    let bound: Vec<_> = prebound
        .into_iter()
        .map(|sock| sock.listen(128).unwrap())
        .collect();

    for (path, listener) in [&lane_sock, &founder_sock].into_iter().zip(&bound) {
        let client = StdUnixStream::connect(path).unwrap();
        let (_accepted, _) = listener.listener().accept().unwrap();
        let creds = peer_credentials_std(&client).unwrap();
        assert_eq!(creds.uid, current_euid());
        assert_eq!(creds.gid, current_egid());
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert_eq!(creds.pid, Some(std::process::id() as i32));
    }

    drop(bound);
    assert!(!lane_sock.exists());
    assert!(!founder_sock.exists());

    let first_sock = dir.path().join("rollback-first.sock");
    let blocked_second = dir.path().join("rollback-second.sock");
    fs::write(&blocked_second, b"not-a-socket").unwrap();

    let partial_bind = || -> Result<Vec<_>, IpcError> {
        let mut sockets = Vec::new();
        for p in [&first_sock, &blocked_second] {
            sockets.push(bind_unix_socket_unlistening(p, 0o600, None, None)?);
        }
        Ok(sockets)
    };
    let err = partial_bind().unwrap_err();
    assert!(matches!(err, IpcError::UnsafePath { .. }), "got {err:?}");
    assert!(!first_sock.exists());
    assert_eq!(fs::read(&blocked_second).unwrap(), b"not-a-socket");

    let rebound = bind_unix_socket(&first_sock, 0o600, None, None).unwrap();
    let _client = StdUnixStream::connect(&first_sock).unwrap();
    let (_accepted, _) = rebound.listener().accept().unwrap();
    drop(rebound);
    assert!(!first_sock.exists());

    let root_target = TargetUser {
        name: "root".to_owned(),
        uid: 0,
        gid: 0,
        home: PathBuf::from("/"),
    };
    assert!(matches!(
        bind_unix_socket_unlistening(&first_sock, 0o600, Some(&root_target), None),
        Err(IpcError::RootTargetForbidden)
    ));
    assert!(!first_sock.exists());
}

#[test]
fn bind_refuses_non_socket_symlink_trailing_slash_and_invalid_mode() {
    let dir = TempDir::new().unwrap();
    let file_path = dir.path().join("plain.sock");
    fs::write(&file_path, b"keep-me").unwrap();

    let err = bind_unix_socket(&file_path, 0o600, None, None).unwrap_err();
    assert!(matches!(err, IpcError::UnsafePath { .. }), "got {err:?}");
    assert_eq!(fs::read(&file_path).unwrap(), b"keep-me");

    let target = dir.path().join("victim");
    fs::write(&target, b"untouched").unwrap();
    let sym = dir.path().join("sym.sock");
    symlink(&target, &sym).unwrap();
    let err = bind_unix_socket(&sym, 0o600, None, None).unwrap_err();
    assert!(matches!(err, IpcError::UnsafePath { .. }), "got {err:?}");
    assert_eq!(fs::read(&target).unwrap(), b"untouched");

    let trailing = PathBuf::from(format!("{}/", dir.path().display()));
    assert!(matches!(
        bind_unix_socket(&trailing, 0o600, None, None),
        Err(IpcError::UnsafePath { .. })
    ));

    let sock = dir.path().join("badmode.sock");
    assert!(matches!(
        bind_unix_socket(&sock, 0o4600, None, None),
        Err(IpcError::UnsafePath { .. })
    ));
}

#[test]
fn validate_sun_path_trusted_dir_chain_and_ensure_runtime_dir_enforce_boundaries() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    assert!(matches!(
        validate_sun_path(&PathBuf::new()),
        Err(IpcError::UnsafePath { .. })
    ));
    let dir = TempDir::new().unwrap();
    let path_len = dir.path().as_os_str().as_bytes().len();
    let name_len = MAX_SUN_PATH_BYTES
        .checked_sub(path_len + 1)
        .filter(|&len| len > 0)
        .unwrap_or_else(|| {
            panic!(
                "fixture directory is {path_len} bytes, leaving no room for a socket name within {MAX_SUN_PATH_BYTES} bytes"
            )
        });
    let exact = dir.path().join("a".repeat(name_len));
    let bound = bind_unix_socket_unlistening(&exact, 0o600, None, None)
        .unwrap()
        .listen(i32::MAX)
        .unwrap();
    SyncUnixRpcClient::connect(&exact, SyncRpcConfig::default()).unwrap();
    assert!(matches!(
        validate_sun_path(Path::new(std::ffi::OsStr::from_bytes(b"bad\0.sock"))),
        Err(IpcError::UnsafePath { .. })
    ));
    drop(bound);
    let too_long = PathBuf::from("/".to_owned() + &"a".repeat(MAX_SUN_PATH_BYTES));
    assert!(matches!(
        validate_sun_path(&too_long),
        Err(IpcError::SunPathTooLong {
            len,
            max: MAX_SUN_PATH_BYTES,
            ..
        }) if len == MAX_SUN_PATH_BYTES + 1
    ));

    let dir = TempDir::new().unwrap();
    let uid = current_euid();

    let safe = dir.path().join("safe");
    fs::create_dir(&safe).unwrap();
    fs::set_permissions(&safe, Permissions::from_mode(0o700)).unwrap();
    assert!(open_trusted_dir_chain(&safe, Some(uid)).is_ok());

    let sticky = dir.path().join("sticky");
    fs::create_dir(&sticky).unwrap();
    fs::set_permissions(&sticky, Permissions::from_mode(0o1777)).unwrap();
    assert!(matches!(
        open_trusted_dir_chain(&sticky, Some(uid)),
        Err(IpcError::UnsafePath { .. })
    ));
    let sticky_child = sticky.join("child");
    fs::create_dir(&sticky_child).unwrap();
    fs::set_permissions(&sticky_child, Permissions::from_mode(0o700)).unwrap();
    assert!(open_trusted_dir_chain(&sticky_child, Some(uid)).is_ok());

    let world_w = dir.path().join("world");
    fs::create_dir(&world_w).unwrap();
    fs::set_permissions(&world_w, Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        open_trusted_dir_chain(&world_w, Some(uid)),
        Err(IpcError::UnsafePath { .. })
    ));
    let child_under_world = world_w.join("child");
    fs::create_dir(&child_under_world).unwrap();
    fs::set_permissions(&child_under_world, Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(
        open_trusted_dir_chain(&child_under_world, Some(uid)),
        Err(IpcError::UnsafePath { .. })
    ));

    let sym_dir = dir.path().join("symdir");
    symlink(&safe, &sym_dir).unwrap();
    assert!(matches!(
        open_trusted_dir_chain(&sym_dir, Some(uid)),
        Err(IpcError::UnsafePath { .. })
    ));

    assert!(matches!(
        ensure_trusted_runtime_dir(&PathBuf::from("/"), 0o755, None),
        Err(IpcError::UnsafePath { .. })
    ));
    let created = dir.path().join("nested/run");
    assert!(matches!(
        ensure_trusted_runtime_dir(&created, 0o775, None),
        Err(IpcError::UnsafePath { .. })
    ));
    assert!(matches!(
        ensure_trusted_runtime_dir(&created, 0o4755, None),
        Err(IpcError::UnsafePath { .. })
    ));
    assert!(ensure_trusted_runtime_dir(&created, 0o700, None).is_ok());
    assert_eq!(
        fs::symlink_metadata(&created).unwrap().permissions().mode() & 0o7777,
        0o700
    );
}

#[test]
fn provision_directory_trees_preserves_creation_and_existing_leaf_modes() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let dir = TempDir::new().unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

    let private = dir.path().join("private/state");
    assert_eq!(
        ensure_private_dir_tree(&private).unwrap(),
        private.canonicalize().unwrap()
    );
    assert_eq!(mode(private.parent().unwrap()), 0o700);
    assert_eq!(mode(&private), 0o700);
    fs::set_permissions(&private, Permissions::from_mode(0o550)).unwrap();
    ensure_private_dir(&private).unwrap();
    assert_eq!(mode(&private), 0o500);
    let adjacent = private.join("../adjacent");
    assert_eq!(
        ensure_private_dir_tree(&adjacent).unwrap(),
        private
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join("adjacent")
    );

    let restricted = dir.path().join("restricted/data");
    ensure_private_leaf_dir_tree(&restricted).unwrap();
    assert_eq!(mode(restricted.parent().unwrap()), 0o755);
    assert_eq!(mode(&restricted), 0o700);
    fs::set_permissions(&restricted, Permissions::from_mode(0o770)).unwrap();
    ensure_private_leaf_dir_tree(&restricted).unwrap();
    assert_eq!(mode(&restricted), 0o700);

    let shared = dir.path().join("shared/workspaces");
    ensure_traversable_dir_tree(&shared).unwrap();
    assert_eq!(mode(shared.parent().unwrap()), 0o755);
    assert_eq!(mode(&shared), 0o755);
    fs::set_permissions(&shared, Permissions::from_mode(0o700)).unwrap();
    if current_euid() == 0 {
        assert!(matches!(
            ensure_traversable_dir_tree(&shared),
            Err(IpcError::UnsafePath { .. })
        ));
        assert_eq!(mode(&shared), 0o700);
    } else {
        ensure_traversable_dir_tree(&shared).unwrap();
        assert_eq!(mode(&shared), 0o755);
    }

    assert_eq!(
        is_trusted_macos_system_group_dir(0, 0, 0o775),
        cfg!(target_os = "macos")
    );
    assert_eq!(
        is_trusted_macos_system_group_dir(0, 1, 0o775),
        cfg!(target_os = "macos")
    );
    assert!(!is_trusted_macos_system_group_dir(0, 1, 0o777));
    assert!(!is_trusted_macos_system_group_dir(501, 1, 0o775));
    assert!(!is_trusted_macos_system_group_dir(0, 20, 0o775));
}

#[test]
fn directory_provisioning_preserves_existing_ancestor_layouts() {
    let temp = TempDir::new().unwrap();
    let group_parent = temp.path().join("group-writable");
    fs::create_dir(&group_parent).unwrap();
    fs::set_permissions(&group_parent, Permissions::from_mode(0o775)).unwrap();
    let canonical = temp.path().join("canonical");
    fs::create_dir(&canonical).unwrap();
    let alias = temp.path().join("alias");
    symlink(&canonical, &alias).unwrap();

    let outcomes = [
        ensure_traversable_dir_tree(&group_parent.join("workspaces")),
        ensure_private_leaf_dir_tree(&group_parent.join("mirrors")),
        ensure_private_dir_tree(&alias.join("state")).map(|actual| {
            assert_eq!(actual, canonical.canonicalize().unwrap().join("state"));
        }),
    ];
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    for (path, expected) in [
        (group_parent.join("workspaces"), 0o755),
        (group_parent.join("mirrors"), 0o700),
        (canonical.join("state"), 0o700),
        (group_parent, 0o775),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            expected
        );
    }

    let via_alias = ensure_traversable_dir_tree(&alias.join("shared"));
    if current_euid() == 0 {
        via_alias.unwrap();
        assert!(canonical.join("shared").is_dir());
    } else {
        assert!(matches!(via_alias, Err(IpcError::UnsafePath { .. })));
        assert!(!canonical.join("shared").exists());
    }

    fs::set_permissions(&canonical, Permissions::from_mode(0o300)).unwrap();
    let shared = ensure_traversable_dir_tree(&canonical.join("workspace"));
    let private = ensure_private_dir_tree(&canonical.join("config"));
    fs::set_permissions(&canonical, Permissions::from_mode(0o700)).unwrap();
    shared.unwrap();
    private.unwrap();
}

#[test]
fn directory_provisioning_requires_every_component_before_parent_traversal_to_exist() {
    type Provision = fn(&Path) -> Result<(), IpcError>;
    let operations: [(&str, Provision); 3] = [
        ("private", |path| ensure_private_dir_tree(path).map(drop)),
        ("traversable", ensure_traversable_dir_tree),
        ("private leaf", ensure_private_leaf_dir_tree),
    ];
    for (operation, provision) in operations {
        for path in [
            "missing/../adjacent",
            "missing/..",
            "missing/deeper/../adjacent",
        ] {
            let temp = TempDir::new().unwrap();
            let result = provision(&temp.path().join(path));
            let left_stray = temp.path().join("missing").exists();
            assert!(
                matches!(&result, Err(IpcError::IoPath { source, .. })
                    if source.raw_os_error() == Some(Errno::ENOENT as i32))
                    && !left_stray,
                "{operation} {path}: {result:?}, created missing component: {left_stray}"
            );
        }
    }
}

#[test]
fn read_dir_names_uses_the_pinned_directory_and_can_be_repeated() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("original");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("z"), []).unwrap();
    fs::write(path.join("a"), []).unwrap();
    let fd = open_subdir_nofollow(tmp.path(), &["original"]).unwrap();

    fs::rename(&path, tmp.path().join("renamed")).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("different"), []).unwrap();
    for _ in 0..2 {
        assert_eq!(read_dir_names_at(&fd, &path).unwrap(), ["a", "z"]);
    }
}

#[test]
fn trusted_file_error_mapping_preserves_path_and_error_categories() {
    #[derive(Debug, PartialEq, Eq)]
    enum DomainError {
        Read(PathBuf, io::ErrorKind),
        Parse(PathBuf, serde_json::error::Category),
        Policy(PathBuf, &'static str),
    }

    let path = PathBuf::from("test.json");
    let errors = [
        (
            TrustedFileError::Io {
                path: path.clone(),
                source: io::ErrorKind::NotFound.into(),
            },
            DomainError::Read(path.clone(), io::ErrorKind::NotFound),
        ),
        (
            TrustedFileError::Json {
                path: path.clone(),
                source: serde_json::from_str::<Value>("{").unwrap_err(),
            },
            DomainError::Parse(path.clone(), serde_json::error::Category::Eof),
        ),
        (
            TrustedFileError::UnsafeMode {
                path: path.clone(),
                actual_mode: 0o666,
                reason: "unsafe mode",
            },
            DomainError::Policy(path.clone(), "unsafe mode"),
        ),
    ];
    for (error, expected) in errors {
        assert_eq!(
            map_trusted_file_error(
                error,
                |path, source| DomainError::Read(path, source.kind()),
                |path, source| DomainError::Parse(path, source.classify()),
                DomainError::Policy,
            ),
            expected,
        );
    }
}

#[test]
fn bounded_command_drains_both_streams_and_returns_exit_status() {
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        r#"
        i=0
        while [ "$i" -lt 256 ]; do
            printf '%01024d' 0
            printf '%01024d' 0 >&2
            i=$((i + 1))
        done
        exit 23
    "#,
    ]);
    let output = run_command_bounded(&mut command, Duration::MAX, 7).unwrap();
    assert_eq!(output.status.code(), Some(23));
    assert_eq!(output.stdout, b"0000000");
    assert_eq!(output.stderr, b"0000000");

    let error = run_command_bounded(&mut command, Duration::ZERO, 7).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn bounded_command_returns_exit_status_and_output_while_an_inherited_pipe_is_open() {
    let temp = TempDir::new().unwrap();
    let gate = temp.path().join("gate");
    let started = temp.path().join("started");
    mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            r#"
        (IFS= read -r line < "$1") &
        printf '%s\n' "$!" > "$2"
        printf '%s' stdout
        printf '%s' stderr >&2
        exit 0
        "#,
            "command",
        ])
        .arg(&gate)
        .arg(&started);

    let result = run_command_bounded(&mut command, Duration::from_secs(2), 32);
    if started.is_file() {
        drop(fs::OpenOptions::new().write(true).open(&gate).unwrap());
    }
    let output = result.unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"stdout");
    assert_eq!(output.stderr, b"stderr");
}

#[test]
fn bounded_command_times_out_and_reaps_a_running_child() {
    let temp = TempDir::new().unwrap();
    let gate = temp.path().join("gate");
    let child_pid = temp.path().join("pid");
    mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            r#"
        trap '' TERM
        printf '%s\n' "$$" > "$1"
        IFS= read -r line < "$2"
        "#,
            "command",
        ])
        .arg(&child_pid)
        .arg(&gate);

    let error = run_command_bounded(&mut command, Duration::from_millis(250), 32).unwrap_err();
    let pid = Pid::from_raw(
        fs::read_to_string(child_pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    );
    let waited = waitpid(pid, Some(WaitPidFlag::WNOHANG));
    if waited == Ok(WaitStatus::StillAlive) {
        kill(pid, Signal::SIGKILL).unwrap();
        waitpid(pid, None).unwrap();
    }
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(waited, Err(Errno::ECHILD));
}

#[test]
fn drop_privileges_validates_root_and_already_target() {
    let root_target = TargetUser {
        name: "root".to_owned(),
        uid: 0,
        gid: 0,
        home: PathBuf::from("/"),
    };
    assert!(matches!(
        drop_privileges_permanently(&root_target),
        Err(IpcError::RootTargetForbidden)
    ));

    let (euid, uid, egid, gid) = (current_euid(), current_uid(), current_egid(), current_gid());
    if euid != 0 && euid == uid && egid == gid {
        let self_target = TargetUser {
            name: "self".to_owned(),
            uid,
            gid,
            home: PathBuf::from("/tmp"),
        };
        assert_eq!(
            drop_privileges_permanently(&self_target).unwrap(),
            PrivilegeDropOutcome::AlreadyTarget
        );

        let other_target = TargetUser {
            name: "other".to_owned(),
            uid: uid.saturating_add(1),
            gid,
            home: PathBuf::from("/tmp"),
        };
        assert!(matches!(
            drop_privileges_permanently(&other_target),
            Err(IpcError::NotRoot { .. })
        ));
    }
}

#[test]
fn sync_framing_and_client_timeout_eof_id_mismatch_and_poisoning() {
    let val = json!({"ok": true});
    let mut wire = Vec::new();
    write_json_frame_sync(&mut wire, &val, 1024).unwrap();
    let mut cur = Cursor::new(wire);
    assert_eq!(
        read_json_frame_sync::<Value, _>(&mut cur, 1024).unwrap(),
        Some(val)
    );
    assert_eq!(read_frame_sync(&mut cur, 1024).unwrap(), None);

    assert!(matches!(
        write_frame_sync(&mut Vec::new(), b"", 32),
        Err(IpcError::Protocol(ProtocolError::EmptyFrame))
    ));
    assert!(matches!(
        read_frame_sync(&mut Cursor::new(64u32.to_be_bytes()), 32),
        Err(IpcError::Protocol(ProtocolError::FrameTooLarge {
            len: 64,
            max: 32
        }))
    ));
    assert!(matches!(
        read_frame_sync(&mut Cursor::new([0, 0, 0, 10, b'a']), 32),
        Err(IpcError::Protocol(ProtocolError::TruncatedFrame {
            expected: 10,
            actual: 1
        }))
    ));
    assert!(matches!(
        read_frame_sync(&mut Cursor::new([0, 0, 0, 2, 0xff, 0xfe]), 32),
        Err(IpcError::Protocol(ProtocolError::InvalidUtf8(_)))
    ));

    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("raw.sock");
    let listener = StdUnixListener::bind(&sock).unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let _req: RpcRequest = read_json_frame_sync(&mut s1, 4096).unwrap().unwrap();
        let _ = release_rx.recv();
        drop(s1);

        let (mut s2, _) = listener.accept().unwrap();
        let _req: RpcRequest = read_json_frame_sync(&mut s2, 4096).unwrap().unwrap();
        let wrong = RpcResponse::ok(Uuid::new_v4(), json!({}));
        let _ = write_json_frame_sync(&mut s2, &wrong, 4096);

        let (mut s3, _) = listener.accept().unwrap();
        let _req: RpcRequest = read_json_frame_sync(&mut s3, 4096).unwrap().unwrap();
        drop(s3);
    });

    let mut c1 = SyncUnixRpcClient::connect(
        &sock,
        SyncRpcConfig {
            read_timeout: Some(Duration::from_millis(30)),
            write_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .unwrap();
    let err = c1.call("hang", Value::Null).unwrap_err();
    assert!(
        matches!(err, IpcError::Timeout(_)) && err.is_timeout(),
        "got {err:?}"
    );
    assert!(matches!(
        c1.call("again", Value::Null),
        Err(IpcError::Poisoned)
    ));
    let _ = release_tx.send(());

    let mut c2 = SyncUnixRpcClient::connect(&sock, SyncRpcConfig::default()).unwrap();
    assert!(matches!(
        c2.call("mismatch", Value::Null),
        Err(IpcError::MismatchedId { .. })
    ));
    assert!(matches!(
        c2.call("again", Value::Null),
        Err(IpcError::Poisoned)
    ));

    let mut c3 = SyncUnixRpcClient::connect(&sock, SyncRpcConfig::default()).unwrap();
    assert!(matches!(
        c3.call("eof", Value::Null),
        Err(IpcError::UnexpectedEof)
    ));
    assert!(matches!(
        c3.call("again", Value::Null),
        Err(IpcError::Poisoned)
    ));

    server.join().unwrap();
}

#[cfg(feature = "async-server")]
mod async_tests {
    use std::ops::ControlFlow;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use foreman_ipc::{
        BoxFuture, BrokerRpcClient, ERR_PAYLOAD_TOO_LARGE, IpcError, PeerAuthenticator,
        PeerCredentials, RpcAction, RpcConnection, RpcHandler, SocketCleanupGuard, SyncRpcConfig,
        SyncUnixRpcClient, UnixRpcDaemonServer, UnixRpcPool, UnixRpcPoolConfig,
        UnixRpcServerConfig, bind_unix_socket, bind_unix_socket_unlistening, current_euid,
        serve_unix_rpc,
    };
    use foreman_protocol::{
        ERR_INVALID_REQUEST, ERR_UNSUPPORTED_VERSION, MAX_ARTIFACT_FRAME_BYTES, ProtocolError,
        RpcError, RpcRequest, RpcResponse,
    };
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixStream;
    use tokio::sync::{Barrier, Notify, oneshot, watch};
    use uuid::Uuid;

    struct TestHandler {
        allow_uid: Option<u32>,
        per_peer_cap: Option<usize>,
        barrier: Option<Arc<Barrier>>,
        hold_entered: Option<Arc<Notify>>,
        hold_release: Option<Arc<Notify>>,
        on_shutdown_called: Arc<AtomicBool>,
        call_count: Arc<AtomicUsize>,
        rejected_count: AtomicUsize,
        chunk_oversize_poisoned: Arc<AtomicBool>,
        server_tag: &'static str,
    }

    impl Default for TestHandler {
        fn default() -> Self {
            Self {
                allow_uid: None,
                per_peer_cap: None,
                barrier: None,
                hold_entered: None,
                hold_release: None,
                on_shutdown_called: Arc::new(AtomicBool::new(false)),
                call_count: Arc::new(AtomicUsize::new(0)),
                rejected_count: AtomicUsize::new(0),
                chunk_oversize_poisoned: Arc::new(AtomicBool::new(false)),
                server_tag: "s1",
            }
        }
    }

    impl RpcHandler for TestHandler {
        fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
            if let Some(expected) = self.allow_uid
                && peer.uid != expected
            {
                self.rejected_count.fetch_add(1, Ordering::SeqCst);
                return Err(RpcError::new("forbidden", "unauthorized peer uid"));
            }
            Ok(())
        }

        fn max_connections_for_peer(&self, _peer: PeerCredentials, default_max: usize) -> usize {
            self.per_peer_cap.unwrap_or(default_max)
        }

        fn on_shutdown(&self) {
            self.on_shutdown_called.store(true, Ordering::SeqCst);
        }

        fn handle_request<'a>(
            &'a self,
            peer: PeerCredentials,
            req: RpcRequest,
            conn: &'a mut RpcConnection,
        ) -> BoxFuture<'a, RpcAction> {
            Box::pin(async move {
                self.call_count.fetch_add(1, Ordering::SeqCst);
                let op = req.op().unwrap_or("");
                match op {
                    "echo" => RpcAction::Respond(RpcResponse::ok(
                        req.id,
                        json!({
                            "tag": self.server_tag,
                            "uid": peer.uid,
                            "params": req.params,
                        }),
                    )),
                    "broker.ping" => RpcAction::Respond(RpcResponse::ok(
                        req.id,
                        json!({
                            "status": self.server_tag,
                            "generation": Uuid::from_u128(42),
                            "role": "qa",
                        }),
                    )),
                    "wait_for_close" => {
                        let release = self.hold_release.as_ref().unwrap();
                        tokio::select! {
                            biased;
                            () = conn.wait_closed() => RpcAction::Close,
                            () = release.notified() => RpcAction::Respond(RpcResponse::ok(req.id, Value::Null)),
                        }
                    }
                    "null_ok" => RpcAction::Respond(RpcResponse::ok(req.id, Value::Null)),
                    "err" => RpcAction::Respond(RpcResponse::err(
                        req.id,
                        RpcError::with_retry_at("rate_limited", "slow down", 1_700_000_000),
                    )),
                    "oversized" => {
                        let n = req.params.as_u64().unwrap_or(2048) as usize;
                        RpcAction::Respond(RpcResponse::ok(
                            req.id,
                            json!({ "blob": "x".repeat(n) }),
                        ))
                    }
                    "stream" => {
                        let count = req.params.as_u64().unwrap_or(3);
                        for i in 0..count {
                            if conn.send_chunk(req.id, json!({ "seq": i })).await.is_err() {
                                return RpcAction::Close;
                            }
                        }
                        if conn
                            .send_done(req.id, json!({ "total": count }))
                            .await
                            .is_err()
                        {
                            return RpcAction::Close;
                        }
                        RpcAction::Streamed
                    }
                    "stream_oversize" => {
                        let err = conn
                            .send_chunk(req.id, json!({ "blob": "y".repeat(4096) }))
                            .await
                            .unwrap_err();
                        let second_poisoned =
                            matches!(err, IpcError::Protocol(ProtocolError::FrameTooLarge { .. }))
                                && matches!(
                                    conn.send_done(req.id, json!({})).await,
                                    Err(IpcError::Poisoned)
                                );
                        self.chunk_oversize_poisoned
                            .store(second_poisoned, Ordering::SeqCst);
                        RpcAction::Streamed
                    }
                    "stream_until_shutdown" => {
                        let mut rx = conn.shutdown_rx();
                        let _ = conn.send_chunk(req.id, json!({ "ready": true })).await;
                        if let Some(ref entered) = self.hold_entered {
                            entered.notify_one();
                        }
                        while !*rx.borrow() {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                        let _ = conn.send_done(req.id, json!({ "shutdown": true })).await;
                        RpcAction::Streamed
                    }
                    "drop_once" => {
                        let n = self.call_count.load(Ordering::SeqCst);
                        if n == 2 {
                            RpcAction::Close
                        } else {
                            RpcAction::Respond(RpcResponse::ok(req.id, json!({ "attempt": n })))
                        }
                    }
                    "always_drop" => RpcAction::Close,
                    "respond_and_close" => {
                        let _ = conn
                            .send_response(&RpcResponse::ok(req.id, json!({ "closed": true })))
                            .await;
                        RpcAction::Close
                    }
                    "barrier" => {
                        if let Some(ref b) = self.barrier {
                            b.wait().await;
                        }
                        RpcAction::Respond(RpcResponse::ok(req.id, json!({ "passed": true })))
                    }
                    "hold" => {
                        if let Some(ref entered) = self.hold_entered {
                            entered.notify_one();
                        }
                        if let Some(ref release) = self.hold_release {
                            release.notified().await;
                        }
                        RpcAction::Respond(RpcResponse::ok(req.id, json!({ "released": true })))
                    }
                    _ => RpcAction::Respond(RpcResponse::err(
                        req.id,
                        RpcError::new("unknown_op", "unknown op"),
                    )),
                }
            })
        }
    }

    fn spawn_server(
        sock: &Path,
        config: UnixRpcServerConfig,
        handler: Arc<dyn RpcHandler>,
    ) -> (
        oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<(), IpcError>>,
        SocketCleanupGuard,
    ) {
        let bound = bind_unix_socket(sock, 0o600, None, None).unwrap();
        let (listener, guard) = bound.into_tokio_listener().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            serve_unix_rpc(listener, config, handler, async {
                let _ = rx.await;
            })
            .await
        });
        (tx, handle, guard)
    }

    #[tokio::test]
    async fn sync_client_unary_streaming_validation_chunk_oversize_artifact_and_auth() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("sync.sock");

        let handler = Arc::new(TestHandler::default());
        let chunk_flag = Arc::clone(&handler.chunk_oversize_poisoned);
        let cfg = UnixRpcServerConfig::default().with_max_frame_bytes(1024);
        let (stop, handle, guard) = spawn_server(&sock, cfg, handler);
        let sock_clone = sock.clone();
        let my_uid = current_euid();

        tokio::task::spawn_blocking(move || {
            let client_cfg = SyncRpcConfig {
                read_timeout: Some(Duration::from_secs(5)),
                write_timeout: Some(Duration::from_secs(5)),
                max_frame_bytes: 1024,
                expected_peer_uid: Some(my_uid),
            };
            let mut client = SyncUnixRpcClient::connect(&sock_clone, client_cfg).unwrap();

            let res = client.call("echo", json!({"k": 1})).unwrap();
            assert_eq!(res["uid"], my_uid);
            let err = client.call("err", Value::Null).unwrap_err();
            assert!(matches!(
                err,
                IpcError::Remote { ref code, retry_at: Some(1_700_000_000), .. } if code == "rate_limited"
            ));

            let err = client.call("oversized", json!(4096)).unwrap_err();
            assert!(matches!(err, IpcError::Remote { ref code, .. } if code == ERR_PAYLOAD_TOO_LARGE));
            assert_eq!(client.call("echo", json!("alive")).unwrap()["params"], "alive");

            let mut seen = Vec::new();
            client
                .subscribe("stream", json!(4), |chunk| {
                    seen.push(chunk["seq"].as_u64().unwrap());
                    ControlFlow::Continue(())
                })
                .unwrap();
            assert_eq!(seen, vec![0, 1, 2, 3]);

            let brk = client
                .subscribe_until(
                    "stream",
                    json!(5),
                    Some(Instant::now() + Duration::from_secs(5)),
                    |chunk| {
                        let seq = chunk["seq"].as_u64().unwrap();
                        if seq == 1 {
                            ControlFlow::Break(seq)
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                )
                .unwrap();
            assert_eq!(brk, ControlFlow::Break(1));
            assert!(matches!(client.call("echo", Value::Null), Err(IpcError::Poisoned)));

            let mut c_chunk = SyncUnixRpcClient::connect(&sock_clone, client_cfg).unwrap();
            let err = c_chunk
                .subscribe("stream_oversize", Value::Null, |_| ControlFlow::Continue(()))
                .unwrap_err();
            assert!(matches!(err, IpcError::Remote { ref code, .. } if code == ERR_PAYLOAD_TOO_LARGE));
            assert!(c_chunk.call("echo", Value::Null).is_err());

            let mut raw = std::os::unix::net::UnixStream::connect(&sock_clone).unwrap();
            let id1 = Uuid::new_v4();
            foreman_ipc::write_json_frame_sync(
                &mut raw,
                &json!({"v": 99, "id": id1, "op": "echo", "params": {}}),
                1024,
            )
            .unwrap();
            let r1: RpcResponse = foreman_ipc::read_json_frame_sync(&mut raw, 1024).unwrap().unwrap();
            assert_eq!(r1.id, id1);
            assert_eq!(r1.error().unwrap().code, ERR_UNSUPPORTED_VERSION);

            let id2 = Uuid::new_v4();
            foreman_ipc::write_json_frame_sync(
                &mut raw,
                &json!({"v": 1, "id": id2, "op": "echo", "extra": true}),
                1024,
            )
            .unwrap();
            let r2: RpcResponse = foreman_ipc::read_json_frame_sync(&mut raw, 1024).unwrap().unwrap();
            assert_eq!(r2.id, id2);
            assert_eq!(r2.error().unwrap().code, ERR_INVALID_REQUEST);

            let id3 = Uuid::new_v4();
            foreman_ipc::write_json_frame_sync(
                &mut raw,
                &RpcRequest::with_id(id3, "echo", json!("after-invalid")),
                1024,
            )
            .unwrap();
            let r3: RpcResponse = foreman_ipc::read_json_frame_sync(&mut raw, 1024).unwrap().unwrap();
            assert_eq!(r3.id, id3);
            assert_eq!(r3.result().unwrap()["params"], "after-invalid");

            let bad_uid = my_uid.wrapping_add(1);
            assert!(matches!(
                SyncUnixRpcClient::connect(
                    &sock_clone,
                    SyncRpcConfig { expected_peer_uid: Some(bad_uid), ..client_cfg }
                ),
                Err(IpcError::PeerUidMismatch { expected, actual }) if expected == bad_uid && actual == my_uid
            ));
        })
        .await
        .unwrap();

        assert!(chunk_flag.load(Ordering::SeqCst));
        let _ = stop.send(());
        handle.await.unwrap().unwrap();
        drop(guard);

        let art_sock = dir.path().join("art.sock");
        let (stop, handle, guard) = spawn_server(
            &art_sock,
            UnixRpcServerConfig::default().with_max_frame_bytes(MAX_ARTIFACT_FRAME_BYTES),
            Arc::new(TestHandler::default()),
        );
        let art_clone = art_sock.clone();
        tokio::task::spawn_blocking(move || {
            let mut client = SyncUnixRpcClient::connect(
                &art_clone,
                SyncRpcConfig {
                    read_timeout: Some(Duration::from_secs(10)),
                    write_timeout: Some(Duration::from_secs(10)),
                    max_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
                    expected_peer_uid: Some(my_uid),
                },
            )
            .unwrap();
            let big = "a".repeat(17 * 1024 * 1024);
            assert_eq!(
                client.call("echo", Value::String(big)).unwrap()["params"]
                    .as_str()
                    .unwrap()
                    .len(),
                17 * 1024 * 1024
            );
        })
        .await
        .unwrap();
        let _ = stop.send(());
        handle.await.unwrap().unwrap();
        drop(guard);

        let denied_sock = dir.path().join("deny.sock");
        let daemon =
            UnixRpcDaemonServer::bind(&denied_sock, 0o600, None, UnixRpcServerConfig::default())
                .unwrap();
        let (stop, shutdown) = watch::channel(false);
        let handle = tokio::spawn(daemon.serve(
            Arc::new(TestHandler {
                allow_uid: Some(my_uid.wrapping_add(1)),
                ..Default::default()
            }),
            shutdown,
        ));
        let denied_clone = denied_sock.clone();
        tokio::task::spawn_blocking(move || {
            let mut c =
                SyncUnixRpcClient::connect(&denied_clone, SyncRpcConfig::default()).unwrap();
            assert!(c.call("echo", Value::Null).is_err());
        })
        .await
        .unwrap();
        drop(stop);
        handle.await.unwrap().unwrap();
        assert!(!denied_sock.exists());
    }

    #[tokio::test]
    async fn unauthorized_peer_is_rejected_even_with_the_only_permit_in_use() {
        use foreman_protocol::{FrameReader, MAX_CONTROL_FRAME_BYTES as LIM, write_json_frame};

        const ALLOWED_UID: u32 = 1001;

        struct FirstPeerAllowed(AtomicBool);
        impl PeerAuthenticator for FirstPeerAllowed {
            fn authenticate(&self, _stream: &UnixStream) -> Result<PeerCredentials, IpcError> {
                let accepted = self.0.swap(true, Ordering::SeqCst);
                Ok(PeerCredentials {
                    uid: if accepted { 1002 } else { ALLOWED_UID },
                    gid: 100,
                    pid: None,
                })
            }
        }

        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("caps.sock");
        let config = UnixRpcServerConfig {
            max_connections: 1,
            read_timeout: Duration::MAX,
            ..Default::default()
        };
        let daemon = UnixRpcDaemonServer::bind(&sock, 0o666, None, config).unwrap();
        let handler = Arc::new(TestHandler {
            allow_uid: Some(ALLOWED_UID),
            ..Default::default()
        });
        let (stop, shutdown) = watch::channel(false);
        let server = tokio::spawn(daemon.serve_with_authenticator(
            handler.clone(),
            Arc::new(FirstPeerAllowed(AtomicBool::new(false))),
            shutdown,
        ));

        let mut allowed = UnixStream::connect(&sock).await.unwrap();
        let request = RpcRequest::new("echo", Value::Null);
        write_json_frame(&mut allowed, &request, LIM).await.unwrap();
        let response: RpcResponse = FrameReader::new()
            .read_json_frame(&mut allowed, LIM)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.result().unwrap()["uid"], ALLOWED_UID);

        let mut denied = UnixStream::connect(&sock).await.unwrap();
        assert_eq!(denied.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(handler.rejected_count.load(Ordering::SeqCst), 1);

        stop.send(true).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn server_enforces_global_per_uid_and_per_peer_caps_and_shutdown_hooks() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("caps.sock");
        let hold_entered = Arc::new(Notify::new());
        let hold_release = Arc::new(Notify::new());
        let handler = Arc::new(TestHandler {
            per_peer_cap: Some(1),
            hold_entered: Some(Arc::clone(&hold_entered)),
            hold_release: Some(Arc::clone(&hold_release)),
            ..Default::default()
        });
        let shutdown_hook = Arc::clone(&handler.on_shutdown_called);

        struct SeqAuth(AtomicUsize);
        impl PeerAuthenticator for SeqAuth {
            fn authenticate(&self, _stream: &UnixStream) -> Result<PeerCredentials, IpcError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                let uid = if n < 2 { 1001 } else { 1002 + (n as u32) };
                Ok(PeerCredentials {
                    uid,
                    gid: 100,
                    pid: None,
                })
            }
        }

        let prebound = bind_unix_socket_unlistening(&sock, 0o600, None, None).unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let cfg = UnixRpcServerConfig {
            max_connections: 2,
            max_connections_per_uid: 4,
            ..Default::default()
        };
        let daemon = UnixRpcDaemonServer::from_prebound(prebound, 128, cfg).unwrap();
        let srv = tokio::spawn(daemon.serve_with_authenticator(
            handler,
            Arc::new(SeqAuth(AtomicUsize::new(0))),
            stop_rx,
        ));

        let pool = UnixRpcPool::new(sock.clone(), UnixRpcPoolConfig::default());

        let p1 = pool.clone();
        let t1 = tokio::spawn(async move { p1.call("hold", Value::Null).await });
        hold_entered.notified().await;

        assert!(pool.call("echo", Value::Null).await.is_err());

        let sock_s = sock.clone();
        let stream_task = tokio::task::spawn_blocking(move || {
            let mut c = SyncUnixRpcClient::connect(&sock_s, SyncRpcConfig::default()).unwrap();
            let mut chunks = Vec::new();
            let done = c
                .subscribe_until("stream_until_shutdown", Value::Null, None, |v| {
                    chunks.push(v);
                    ControlFlow::<()>::Continue(())
                })
                .unwrap();
            (chunks, done)
        });
        hold_entered.notified().await;

        assert!(pool.call("echo", Value::Null).await.is_err());

        stop.send(true).unwrap();
        let (chunks, done) = stream_task.await.unwrap();
        assert_eq!(chunks, vec![json!({"ready": true})]);
        assert_eq!(done, ControlFlow::Continue(json!({"shutdown": true})));
        assert!(sock.exists());
        assert!(matches!(
            bind_unix_socket(&sock, 0o600, None, None),
            Err(IpcError::SocketInUse { .. })
        ));

        hold_release.notify_one();
        assert_eq!(t1.await.unwrap().unwrap()["released"], true);
        srv.await.unwrap().unwrap();
        assert!(shutdown_hook.load(Ordering::SeqCst));
        assert!(!sock.exists());
    }

    #[tokio::test]
    async fn pool_concurrency_null_result_retry_semantics_liveness_probe_and_cancel() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("conc.sock");
        let barrier = Arc::new(Barrier::new(16));
        let (stop, handle, guard) = spawn_server(
            &sock,
            UnixRpcServerConfig::default(),
            Arc::new(TestHandler {
                barrier: Some(Arc::clone(&barrier)),
                ..Default::default()
            }),
        );
        let pool = UnixRpcPool::new(
            sock,
            UnixRpcPoolConfig {
                max_idle: 8,
                timeout: Duration::from_secs(5),
                expected_peer_uid: Some(current_euid()),
                ..Default::default()
            },
        );

        #[derive(Deserialize)]
        struct Passed {
            passed: bool,
        }

        let futs: Vec<_> = (0..16)
            .map(|_| {
                let p = pool.clone();
                tokio::spawn(async move { p.call_typed::<Passed>("barrier", Value::Null).await })
            })
            .collect();
        for f in futs {
            assert!(f.await.unwrap().unwrap().passed);
        }
        assert_eq!(
            pool.call("null_ok", Value::Null).await.unwrap(),
            Value::Null
        );

        let _ = stop.send(());
        handle.await.unwrap().unwrap();
        drop(guard);

        let sock2 = dir.path().join("stale.sock");
        let (stop1, h1, g1) = spawn_server(
            &sock2,
            UnixRpcServerConfig::default(),
            Arc::new(TestHandler {
                server_tag: "s1",
                ..Default::default()
            }),
        );
        let pool2 = UnixRpcPool::new(
            sock2.clone(),
            UnixRpcPoolConfig {
                max_idle: 4,
                timeout: Duration::from_secs(5),
                expected_peer_uid: Some(current_euid()),
                ..Default::default()
            },
        );
        assert_eq!(pool2.call("echo", Value::Null).await.unwrap()["tag"], "s1");
        let _ = stop1.send(());
        h1.await.unwrap().unwrap();
        drop(g1);

        let hold_entered = Arc::new(Notify::new());
        let hold_release = Arc::new(Notify::new());
        let (stop2, h2, g2) = spawn_server(
            &sock2,
            UnixRpcServerConfig::default(),
            Arc::new(TestHandler {
                server_tag: "s2",
                hold_entered: Some(Arc::clone(&hold_entered)),
                hold_release: Some(Arc::clone(&hold_release)),
                ..Default::default()
            }),
        );
        assert_eq!(pool2.call("echo", Value::Null).await.unwrap()["tag"], "s2");

        {
            let in_flight = pool2.call("hold", Value::Null);
            tokio::pin!(in_flight);
            tokio::select! {
                res = &mut in_flight => panic!("expected cancel, got {res:?}"),
                () = hold_entered.notified() => {}
            }
        }
        hold_release.notify_one();
        assert_eq!(
            pool2.call("echo", json!("ok")).await.unwrap()["params"],
            "ok"
        );

        let to_err = pool2
            .call_with_timeout("hold", Value::Null, Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(matches!(to_err, IpcError::Timeout(_)));
        hold_release.notify_one();

        let bad_uid = current_euid().wrapping_add(1);
        let bad_pool = UnixRpcPool::new(
            sock2.clone(),
            UnixRpcPoolConfig {
                expected_peer_uid: Some(bad_uid),
                ..Default::default()
            },
        );
        assert!(matches!(
            bad_pool.call("echo", Value::Null).await,
            Err(IpcError::PeerUidMismatch { expected, actual }) if expected == bad_uid && actual == current_euid()
        ));

        let _ = stop2.send(());
        h2.await.unwrap().unwrap();
        drop(g2);

        let sock_ni = dir.path().join("ni.sock");
        let h_ni = Arc::new(TestHandler::default());
        let ni_count = Arc::clone(&h_ni.call_count);
        let (stop_ni, j_ni, g_ni) = spawn_server(&sock_ni, UnixRpcServerConfig::default(), h_ni);
        let p_ni = UnixRpcPool::new(sock_ni, UnixRpcPoolConfig::default());
        assert_eq!(
            p_ni.call("drop_once", Value::Null).await.unwrap()["attempt"],
            1
        );
        assert!(matches!(
            p_ni.call("drop_once", Value::Null).await,
            Err(IpcError::UnexpectedEof)
        ));
        assert_eq!(ni_count.load(Ordering::SeqCst), 2);
        let _ = stop_ni.send(());
        j_ni.await.unwrap().unwrap();
        drop(g_ni);

        let sock_id = dir.path().join("id.sock");
        let h_id = Arc::new(TestHandler::default());
        let id_count = Arc::clone(&h_id.call_count);
        let (stop_id, j_id, g_id) = spawn_server(&sock_id, UnixRpcServerConfig::default(), h_id);
        let p_id = UnixRpcPool::new(sock_id, UnixRpcPoolConfig::default());
        assert_eq!(
            p_id.call_idempotent("drop_once", Value::Null)
                .await
                .unwrap()["attempt"],
            1
        );
        assert_eq!(
            p_id.call_idempotent("drop_once", Value::Null)
                .await
                .unwrap()["attempt"],
            3
        );
        assert_eq!(id_count.load(Ordering::SeqCst), 3);
        let _ = stop_id.send(());
        j_id.await.unwrap().unwrap();
        drop(g_id);

        let sock_fr = dir.path().join("fr.sock");
        let h_fr = Arc::new(TestHandler::default());
        let fr_count = Arc::clone(&h_fr.call_count);
        let (stop_fr, j_fr, g_fr) = spawn_server(&sock_fr, UnixRpcServerConfig::default(), h_fr);
        let p_fr = UnixRpcPool::new(sock_fr, UnixRpcPoolConfig::default());
        assert!(matches!(
            p_fr.call_idempotent("always_drop", Value::Null).await,
            Err(IpcError::UnexpectedEof)
        ));
        assert_eq!(fr_count.load(Ordering::SeqCst), 1);
        let _ = stop_fr.send(());
        j_fr.await.unwrap().unwrap();
        drop(g_fr);
    }

    #[tokio::test(start_paused = true)]
    async fn pool_reuses_a_connection_only_within_its_idle_ttl() {
        struct CountingAuth(AtomicUsize);
        impl PeerAuthenticator for CountingAuth {
            fn authenticate(&self, _stream: &UnixStream) -> Result<PeerCredentials, IpcError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(PeerCredentials {
                    uid: current_euid(),
                    gid: 100,
                    pid: None,
                })
            }
        }

        // A paused Tokio clock jumps to the next timer while socket I/O is still in flight, unless
        // a blocking task is running.
        let (_hold_clock, released) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || released.recv());

        let dir = TempDir::new().unwrap();
        for (idle_ms, connections) in [(2_999, 1), (3_000, 2)] {
            let sock = dir.path().join(format!("idle{idle_ms}.sock"));
            let daemon =
                UnixRpcDaemonServer::bind(&sock, 0o600, None, UnixRpcServerConfig::default())
                    .unwrap();
            let auth = Arc::new(CountingAuth(AtomicUsize::new(0)));
            let (stop, shutdown) = watch::channel(false);
            let server = tokio::spawn(daemon.serve_with_authenticator(
                Arc::new(TestHandler::default()),
                Arc::clone(&auth) as Arc<dyn PeerAuthenticator>,
                shutdown,
            ));
            let pool = UnixRpcPool::new(sock, UnixRpcPoolConfig::default());
            pool.call("null_ok", Value::Null).await.unwrap();
            tokio::time::advance(Duration::from_millis(idle_ms)).await;
            pool.call("null_ok", Value::Null).await.unwrap();
            assert_eq!(
                auth.0.load(Ordering::SeqCst),
                connections,
                "idle for {idle_ms} ms"
            );
            stop.send(true).unwrap();
            server.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn read_timeout_warns_only_when_the_peer_stalls_mid_frame() {
        use foreman_protocol::{MAX_CONTROL_FRAME_BYTES as LIM, write_json_frame};
        use std::io::Write;

        let mut request = Vec::new();
        write_json_frame(&mut request, &RpcRequest::new("echo", Value::Null), LIM)
            .await
            .unwrap();
        let dir = TempDir::new().unwrap();
        let config = UnixRpcServerConfig::default();
        for (case, sent, warns) in [
            ("silent", &[][..], false),
            ("served", &request[..], false),
            ("header", &request[..2], true),
            ("header_only", &request[..4], true),
            ("payload", &request[..9], true),
        ] {
            let log = dir.path().join(format!("{case}.log"));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(std::fs::File::create(&log).unwrap())
                .finish();
            let _logging = tracing::subscriber::set_default(subscriber);

            let sock = dir.path().join(format!("{case}.sock"));
            let (stop, server, _guard) =
                spawn_server(&sock, config, Arc::new(TestHandler::default()));
            let mut peer = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            peer.write_all(sent).unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut peer = UnixStream::from_std(peer).unwrap();
            let mut received = Vec::new();
            peer.read_to_end(&mut received).await.unwrap();
            assert_eq!(received.is_empty(), case != "served", "{case}");

            let logged = std::fs::read_to_string(&log).unwrap();
            assert_eq!(!logged.is_empty(), warns, "{case}: {logged}");
            let _ = stop.send(());
            server.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn waiting_for_peer_close_preserves_the_next_pipelined_request() {
        use foreman_protocol::{FrameReader, MAX_CONTROL_FRAME_BYTES as LIM, write_json_frame};
        use tokio::io::AsyncWriteExt;

        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("pending.sock");
        let daemon =
            UnixRpcDaemonServer::bind(&sock, 0o600, None, UnixRpcServerConfig::default()).unwrap();
        let mut client = UnixStream::connect(&sock).await.unwrap();
        let first = RpcRequest::new("wait_for_close", Value::Null);
        let second = RpcRequest::new("echo", json!("queued"));
        write_json_frame(&mut client, &first, LIM).await.unwrap();
        write_json_frame(&mut client, &second, LIM).await.unwrap();

        let release = Arc::new(Notify::new());
        release.notify_one();
        let handler = Arc::new(TestHandler {
            hold_release: Some(release),
            ..Default::default()
        });
        let (stop, shutdown) = watch::channel(false);
        let server = tokio::spawn(daemon.serve(handler, shutdown));
        let mut frames = FrameReader::new();
        let reply: RpcResponse = frames
            .read_json_frame(&mut client, LIM)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.id, first.id);

        client.shutdown().await.unwrap();
        let reply: RpcResponse = frames
            .read_json_frame(&mut client, LIM)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.id, second.id);
        assert_eq!(reply.result().unwrap()["params"], "queued");
        stop.send(true).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn broker_client_pings_with_peer_auth_and_retries_a_typed_idempotent_call() {
        #[derive(Deserialize)]
        struct Attempt {
            attempt: usize,
        }

        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("broker.sock");
        let handler = Arc::new(TestHandler {
            server_tag: "ok",
            ..Default::default()
        });
        let daemon =
            UnixRpcDaemonServer::bind(&sock, 0o600, None, UnixRpcServerConfig::default()).unwrap();
        let (stop, shutdown) = watch::channel(false);
        let server = tokio::spawn(daemon.serve(handler, shutdown));
        let uid = current_euid();
        let client = BrokerRpcClient::new(&sock, Duration::MAX, Some(uid));
        let ping = client.ping().await.unwrap();
        assert_eq!(ping.generation, Uuid::from_u128(42));
        assert_eq!(ping.role, "qa");

        let retried: Attempt = client
            .call_typed_idempotent("drop_once", Value::Null)
            .await
            .unwrap();
        assert_eq!(retried.attempt, 3);

        let other_uid = uid.wrapping_add(1);
        let denied = BrokerRpcClient::new(&sock, Duration::MAX, Some(other_uid));
        assert!(
            matches!(denied.ping().await, Err(IpcError::PeerUidMismatch { expected, actual })
            if expected == other_uid && actual == uid)
        );
        stop.send(true).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn permit_released_before_server_close_allows_immediate_reconnect() {
        use foreman_protocol::{FrameReader, MAX_CONTROL_FRAME_BYTES as LIM, write_json_frame};

        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("permit.sock");
        let cfg = UnixRpcServerConfig {
            max_connections: 1,
            max_connections_per_uid: 1,
            ..Default::default()
        };
        let (stop, srv, guard) = spawn_server(&sock, cfg, Arc::new(TestHandler::default()));
        for i in 0..48 {
            let mut s = tokio::net::UnixStream::connect(&sock).await.unwrap();
            let req = RpcRequest::new("respond_and_close", json!(i));
            write_json_frame(&mut s, &req, LIM).await.unwrap();
            let mut r = FrameReader::new();
            let resp: RpcResponse = r.read_json_frame(&mut s, LIM).await.unwrap().expect("resp");
            assert_eq!(resp.result().unwrap()["closed"], json!(true), "iter {i}");
            let eof: Option<RpcResponse> = r.read_json_frame(&mut s, LIM).await.unwrap();
            assert!(eof.is_none());
        }
        let _ = stop.send(());
        srv.await.unwrap().unwrap();
        drop(guard);
    }
}
