use std::any::Any;
use std::cell::{Cell, OnceCell};
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
use std::os::unix::net::{UnixListener, UnixStream};

use tempfile::TempDir;

use super::*;
use crate::bind_unix_socket;
use crate::peer::{current_egid, current_euid};

const LANE: &str = "/var/run/foreman/lane";
const ABSENT: &str = "vulcan-qa";

struct FakeAccounts<F> {
    founder_exists: bool,
    service: F,
}

impl<F: Fn(&str) -> Result<Option<DirOwner>, IpcError>> Accounts for FakeAccounts<F> {
    fn user_exists(&self, _uid: u32) -> Result<bool, IpcError> {
        Ok(self.founder_exists)
    }

    fn service(&self, name: &str) -> Result<Option<DirOwner>, IpcError> {
        (self.service)(name)
    }
}

fn lookup_error(user: &str) -> IpcError {
    IpcError::UserLookup {
        user: user.to_owned(),
        source: Errno::EIO,
    }
}

struct Fixture {
    tmp: TempDir,
    roots: RundirRoots,
    founder: DirOwner,
}

impl Fixture {
    fn new() -> Self {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let tmp = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o755))
            .tempdir()
            .unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let gid = current_egid();
        chown(&base, None, Some(gid)).unwrap();
        Self {
            roots: RundirRoots {
                run_dir: base.join("run"),
                log_dir: base.join("log"),
                owner: DirOwner {
                    uid: current_euid(),
                    gid,
                },
            },
            founder: DirOwner {
                uid: current_euid().max(1),
                gid,
            },
            tmp,
        }
    }

    fn resolve(
        &self,
        founder_exists: bool,
        service: impl Fn(&str) -> Result<Option<DirOwner>, IpcError>,
    ) -> Result<RundirLayout, IpcError> {
        let request = RundirRequest::new(RUN_DIR, LANE, self.founder).unwrap();
        let accounts = FakeAccounts {
            founder_exists,
            service,
        };
        RundirLayout::resolve(&self.roots, &request, &accounts)
    }

    fn layout(&self) -> RundirLayout {
        self.resolve(true, |user| Ok((user != ABSENT).then_some(self.founder)))
            .unwrap()
    }

    fn directories(&self) -> Vec<(PathBuf, DirOwner, u32)> {
        let RundirRoots {
            run_dir,
            log_dir,
            owner,
        } = &self.roots;
        let mut directories = vec![
            (run_dir.clone(), *owner, 0o755),
            (log_dir.clone(), *owner, 0o755),
            (run_dir.join("lane"), self.founder, 0o755),
        ];
        for name in ["broker", "relay", "reviewer", "diag"] {
            directories.push((run_dir.join(name), self.founder, 0o755));
        }
        for name in ["brokerd", "relayd", "reviewerd", "diagd"] {
            directories.push((log_dir.join(name), self.founder, 0o700));
        }
        directories
    }

    fn snapshot(&self) -> Vec<(PathBuf, u64, u32, i64, i64)> {
        let mut pending = vec![self.tmp.path().canonicalize().unwrap()];
        let mut entries = Vec::new();
        while let Some(path) = pending.pop() {
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            }
            let change = (meta.ctime(), meta.ctime_nsec());
            entries.push((path, meta.ino(), meta.mode(), change.0, change.1));
        }
        entries.sort();
        entries
    }
}

#[test]
fn provision_creates_repairs_and_then_leaves_directories_alone() {
    let fixture = Fixture::new();
    let layout = fixture.layout();
    assert_eq!(layout.differences().len(), 2);

    layout.provision().unwrap();
    let check = || {
        for (path, owner, mode) in fixture.directories() {
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir(), "{path:?}");
            assert_eq!(
                (meta.uid(), meta.gid(), meta.mode() & 0o7777),
                (owner.uid, owner.gid, mode),
                "{path:?}"
            );
        }
        assert_eq!(layout.differences(), [""; 0]);
    };
    check();
    assert!(!fixture.roots.run_dir.join("qa").exists());
    assert!(!fixture.roots.log_dir.join("qad").exists());

    let lane_only = Fixture::new();
    let request = RundirRequest::new(RUN_DIR, LANE, lane_only.founder).unwrap();
    let layout_only = RundirLayout::lane_only(&lane_only.roots, &request).unwrap();
    layout_only.provision().unwrap();
    assert_eq!(layout_only.differences(), [""; 0]);
    assert!(!lane_only.roots.log_dir.exists());

    let no_lane = Fixture::new();
    let request = RundirRequest::without_lane(no_lane.founder).unwrap();
    let accounts = FakeAccounts {
        founder_exists: true,
        service: |_: &str| Ok(Some(no_lane.founder)),
    };
    let sidecars = RundirLayout::resolve(&no_lane.roots, &request, &accounts).unwrap();
    sidecars.provision().unwrap();
    assert_eq!(sidecars.differences(), [""; 0]);
    assert!(!no_lane.roots.run_dir.join("lane").exists());
    for dirs in SIDECAR_DIRS {
        assert!(no_lane.roots.run_dir.join(dirs.socket_dir).is_dir());
        assert!(no_lane.roots.log_dir.join(dirs.log_dir).is_dir());
    }

    let provisioned = fixture.snapshot();
    layout.provision().unwrap();
    assert_eq!(fixture.snapshot(), provisioned);

    for (path, _, mode) in fixture.directories() {
        let drifted = if mode == 0o700 { 0o755 } else { 0o700 };
        fs::set_permissions(&path, Permissions::from_mode(drifted)).unwrap();
        assert!(
            layout
                .differences()
                .iter()
                .any(|difference| difference.contains(path.to_str().unwrap())),
            "{path:?}"
        );
        layout.provision().unwrap();
        check();
    }
    fs::remove_dir(fixture.roots.log_dir.join("diagd")).unwrap();
    assert_eq!(layout.differences().len(), 1);
    layout.provision().unwrap();
    check();
}

#[test]
fn provision_refuses_unsafe_directories_before_changing_anything() {
    let fixture = Fixture::new();
    let layout = fixture.layout();
    let outside = fixture.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o700)).unwrap();
    layout.provision().unwrap();
    let repairable = fixture.roots.run_dir.join("lane");
    fs::set_permissions(&repairable, Permissions::from_mode(0o700)).unwrap();

    let refuse = |path: &Path| {
        let before = fixture.snapshot();
        assert!(layout.provision().is_err(), "{path:?}");
        assert_eq!(fixture.snapshot(), before, "{path:?}");
        assert!(!layout.differences().is_empty());
    };
    for (path, _, mode) in fixture.directories() {
        for writable in [0o775, 0o757] {
            fs::set_permissions(&path, Permissions::from_mode(writable)).unwrap();
            refuse(&path);
        }
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        fs::set_permissions(&repairable, Permissions::from_mode(0o700)).unwrap();

        let saved = fixture.tmp.path().join("saved");
        fs::rename(&path, &saved).unwrap();
        symlink(&outside, &path).unwrap();
        refuse(&path);
        fs::remove_file(&path).unwrap();
        fs::write(&path, "file").unwrap();
        refuse(&path);
        fs::remove_file(&path).unwrap();
        fs::rename(&saved, &path).unwrap();
    }
    layout.provision().unwrap();
    assert_eq!(layout.differences(), [""; 0]);
}

#[test]
fn provision_refuses_untrusted_ancestors_and_owners() {
    let mut fixture = Fixture::new();
    let base = fixture.tmp.path().canonicalize().unwrap();
    let real = base.join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, base.join("link")).unwrap();
    fixture.roots.log_dir = base.join("link/log");
    assert!(fixture.layout().provision().is_err());
    assert!(!fixture.roots.run_dir.exists());
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

    fs::set_permissions(&real, Permissions::from_mode(0o777)).unwrap();
    fixture.roots.log_dir = real.join("log");
    assert!(fixture.layout().provision().is_err());
    assert!(!fixture.roots.run_dir.exists());
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

    fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
    fixture.layout().provision().unwrap();
    let before = fixture.snapshot();
    let stranger = current_euid() + 1;
    fixture.roots.owner.uid = stranger;
    fixture.founder.uid = stranger;
    let request = RundirRequest::new(RUN_DIR, LANE, fixture.founder).unwrap();
    let layout = RundirLayout::lane_only(&fixture.roots, &request).unwrap();
    assert!(layout.provision().is_err());
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn account_lookups_skip_only_missing_services_and_require_the_founder() {
    let account = |uid, gid| TargetUser {
        name: "service".into(),
        uid,
        gid,
        home: "/".into(),
    };
    assert_eq!(
        optional_account(Ok(account(600, 20))).unwrap(),
        Some(DirOwner { uid: 600, gid: 20 })
    );
    let missing = IpcError::UserNotFound("service".into());
    assert_eq!(optional_account(Err(missing)).unwrap(), None);
    assert!(optional_account(Err(lookup_error("service"))).is_err());
    assert!(SystemAccounts.service("root").is_err());

    let fixture = Fixture::new();
    let failed = fixture.resolve(true, |user| {
        if user == ABSENT {
            Err(lookup_error(user))
        } else {
            Ok(None)
        }
    });
    assert!(failed.is_err());
    assert!(matches!(
        fixture.resolve(false, |_| Ok(None)),
        Err(IpcError::UserNotFound(_))
    ));

    fixture
        .resolve(true, |_| Ok(None))
        .unwrap()
        .provision()
        .unwrap();
    for (dir, names) in [
        (&fixture.roots.run_dir, &["lane"][..]),
        (&fixture.roots.log_dir, &[]),
    ] {
        let entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries, names);
    }
}

#[test]
fn requests_accept_only_system_paths_safe_names_and_non_root_founders() {
    let founder = DirOwner { uid: 501, gid: 20 };
    for (run, log) in [
        ("/var/run/foreman", "/var/log/foreman"),
        ("/private/var/run/foreman", "/private/var/log/foreman"),
    ] {
        let lane = format!("{run}/lane_1-test");
        let args = [
            "--run-dir",
            run,
            "--log-dir",
            log,
            "--lane-dir",
            &lane,
            "--uid",
            "501",
            "--gid",
            "20",
        ];
        let parse = |args: &[&str]| RundirRequest::from_args(args.iter().map(OsString::from));
        let request = parse(&args).unwrap();
        assert_eq!(request, RundirRequest::new(run, &lane, founder).unwrap());
        assert_eq!(
            RundirRequest::from_args(request.to_args().into_iter().map(OsString::from)),
            Ok(request)
        );

        for (index, value) in [
            (1, "/tmp/foreman"),
            (1, "/var/run/./foreman"),
            (3, "/tmp/log"),
            (3, "/var/log"),
            (3, "/var/log/foreman/../foreman"),
            (5, "/var/run/foreman"),
            (5, "/tmp/lane"),
            (7, "0"),
            (7, "-1"),
            (7, "4294967295"),
            (7, "founder"),
            (9, "4294967295"),
            (9, ""),
            (0, "--log-dir"),
        ] {
            let mut invalid = args;
            invalid[index] = value;
            assert!(parse(&invalid).is_err(), "{index} {value}");
        }
        let without_lane = [&args[..4], &args[6..]].concat();
        let request = parse(&without_lane).unwrap();
        assert_eq!(request, RundirRequest::without_lane(founder).unwrap());
        assert_eq!(
            request.to_args(),
            [
                "--run-dir",
                RUN_DIR,
                "--log-dir",
                DEFAULT_LOG_DIR,
                "--uid",
                "501",
                "--gid",
                "20"
            ]
        );
        for (index, value) in [
            (1, "/tmp/foreman"),
            (3, "/tmp/log"),
            (5, "0"),
            (7, "4294967295"),
        ] {
            let mut invalid = without_lane.clone();
            invalid[index] = value;
            assert!(parse(&invalid).is_err(), "{index} {value}");
        }
        assert!(parse(&args[..8]).is_err());
        assert!(parse(&[&args[..], &["--extra"]].concat()).is_err());

        let too_long = "l".repeat(256);
        assert!(RundirRequest::new(run, &format!("{run}/{}", &too_long[1..]), founder).is_ok());
        for child in [
            "",
            ".",
            "..",
            "-lane",
            "a/lane",
            "a/../lane",
            "lane/",
            "lane\0",
            "la ne",
            "broker",
            "relay",
            "reviewer",
            "qa",
            "diag",
            "Broker",
            "QA",
            &too_long,
        ] {
            let lane = format!("{run}/{child}");
            assert!(RundirRequest::new(run, &lane, founder).is_err(), "{lane:?}");
        }
    }
    assert!(RundirRequest::new(RUN_DIR, "/private/var/run/foreman/lane", founder).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn log_directories_grant_the_founder_read_only_access_and_drop_other_entries() {
    use std::io::ErrorKind;

    let fixture = Fixture::new();
    let layout = fixture.layout();
    layout.provision().unwrap();
    let logs = fixture.roots.log_dir.join("brokerd");
    let founder_only = entries(&logs);
    assert_eq!(founder_only.len(), 2, "{founder_only:?}");

    for drift in [&["+a", "everyone allow list,search"][..], &["-N"]] {
        chmod(drift, &logs);
        assert_eq!(layout.differences().len(), 1, "{drift:?}");
        layout.provision().unwrap();
        layout.provision().unwrap();
        assert_eq!(entries(&logs), founder_only);
        assert_eq!(layout.differences(), [""; 0]);
    }

    let log = logs.join("brokerd.log");
    fs::write(&log, "line").unwrap();
    let [file_entry] = &entries(&log)[..] else {
        panic!("expected one inherited entry: {:?}", entries(&log));
    };
    let rights = file_entry.rsplit(' ').next().unwrap();
    assert_eq!(rights, "read,readattr,readextattr,readsecurity");

    if current_euid() != 0 {
        fs::set_permissions(&log, Permissions::from_mode(0o000)).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "line");
        assert_eq!(
            fs::write(&log, "changed").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        fs::set_permissions(&logs, Permissions::from_mode(0o000)).unwrap();
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 1);
        assert_eq!(
            fs::write(logs.join("new.log"), "").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn provision_strips_readable_acls_and_refuses_writable_ones() {
    let fixture = Fixture::new();
    let layout = fixture.layout();
    layout.provision().unwrap();
    for (path, _, mode) in fixture.directories() {
        let expected = entries(&path);
        assert_eq!(expected.is_empty(), mode == 0o755, "{path:?}");

        chmod(&["+a", "everyone allow add_file,delete_child"], &path);
        let before = (fixture.snapshot(), entries(&path));
        assert!(layout.provision().is_err(), "{path:?}");
        assert_eq!((fixture.snapshot(), entries(&path)), before);
        let differences = layout.differences();
        assert_eq!(differences.len(), 1, "{differences:?}");
        assert!(differences[0].contains(path.to_str().unwrap()));

        chmod(&["-N"], &path);
        chmod(&["+a", "everyone allow readattr"], &path);
        assert_eq!(layout.differences().len(), 1, "{path:?}");
        layout.provision().unwrap();
        assert_eq!(entries(&path), expected, "{path:?}");
        assert_eq!(layout.differences(), [""; 0]);
    }
}

#[cfg(target_os = "macos")]
fn chmod(args: &[&str], path: &Path) {
    let mut cmd = std::process::Command::new("/bin/chmod");
    cmd.args(args).arg(path);
    let status = crate::test_spawn_guard::command_status(&mut cmd);
    assert!(status.unwrap().success(), "{args:?}");
}

#[cfg(target_os = "macos")]
fn entries(path: &Path) -> Vec<String> {
    let mut cmd = std::process::Command::new("/bin/ls");
    cmd.arg("-lde").arg(path);
    let listing = crate::test_spawn_guard::command_output(&mut cmd);
    String::from_utf8(listing.unwrap().stdout)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

#[test]
fn flat_socket_requests_name_only_known_sidecars_in_the_system_directory() {
    let parse = |args: &[&str]| HelperRequest::from_args(args.iter().map(OsString::from));
    let request = FlatSocketRequest::new(SIDECAR_DIRS.to_vec());
    assert_eq!(
        HelperRequest::from_args(request.to_args().into_iter().map(OsString::from)),
        Ok(HelperRequest::RemoveFlatSockets(request))
    );
    let flag = "--remove-flat-sockets";
    assert!(parse(&[flag, "--run-dir", PRIVATE_RUN_DIR, "brokerd"]).is_ok());
    for args in [
        &[flag][..],
        &[flag, "--run-dir", RUN_DIR],
        &[flag, "--run-dir", "/tmp/foreman", "brokerd"],
        &[flag, "--run-dir", RUN_DIR, "foremand"],
        &[flag, "--run-dir", RUN_DIR, "../broker"],
        &[flag, "--run-dir", RUN_DIR, "/etc/passwd"],
        &[flag, "brokerd"],
        &["--run-dir", RUN_DIR, flag, "brokerd"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

#[test]
fn flat_socket_removal_respects_locks_live_listeners_and_file_types() {
    use nix::fcntl::{Flock, FlockArg};

    let _listeners = crate::test_spawn_guard::listener_lifetime();
    let fixture = Fixture::new();
    let roots = &fixture.roots;
    fixture.layout().provision().unwrap();
    let path = |name: &str| roots.run_dir.join(name);
    let bind = |name: &str| UnixListener::bind(path(name)).unwrap();
    let remove = |service: &str| {
        let dirs = SIDECAR_DIRS
            .into_iter()
            .find(|dirs| dirs.log_dir == service);
        FlatSocketRequest::new(vec![dirs.unwrap()])
            .remove(roots)
            .unwrap();
    };
    let (socket, lock) = (path("broker.sock"), path("broker.sock.lock"));

    for with_socket in [false, true] {
        let held = fs::File::create(&lock).unwrap();
        let held = Flock::lock(held, FlockArg::LockExclusiveNonblock).unwrap();
        if with_socket {
            drop(bind("broker.sock"));
        }
        remove("brokerd");
        assert!(lock.exists());
        assert_eq!(socket.exists(), with_socket);
        drop(held);
        remove("relayd");
        assert!(lock.exists());
        remove("brokerd");
        assert!(!lock.exists() && !socket.exists());
    }

    let live = bind("broker.sock");
    fs::write(&lock, "").unwrap();
    remove("brokerd");
    assert!(socket.exists() && lock.exists());
    drop(live);
    let outside = fixture.tmp.path().join("outside");
    fs::hard_link(&lock, &outside).unwrap();
    remove("brokerd");
    assert!(socket.exists() && lock.exists());
    fs::remove_file(&lock).unwrap();
    symlink(&outside, &lock).unwrap();
    remove("brokerd");
    assert!(socket.exists() && outside.exists());
    fs::remove_file(&lock).unwrap();
    remove("brokerd");
    assert!(!socket.exists() && !lock.exists());

    let live = bind("broker.sock");
    remove("brokerd");
    assert!(socket.exists() && !lock.exists());
    UnixStream::connect(&socket).unwrap();
    drop(live);
    remove("brokerd");
    assert!(!socket.exists() && !lock.exists());

    fs::write(&socket, "keep").unwrap();
    remove("brokerd");
    assert!(socket.exists() && !lock.exists());
    fs::write(&lock, "").unwrap();
    remove("brokerd");
    assert!(socket.exists() && lock.exists());
    fs::remove_file(&socket).unwrap();
    drop(UnixListener::bind(fixture.tmp.path().join("victim.sock")).unwrap());
    symlink(fixture.tmp.path().join("victim.sock"), &socket).unwrap();
    remove("brokerd");
    assert!(fs::symlink_metadata(&socket).is_ok() && lock.exists());

    fs::set_permissions(&roots.run_dir, Permissions::from_mode(0o777)).unwrap();
    let request = FlatSocketRequest::new(SIDECAR_DIRS.to_vec());
    assert!(request.remove(roots).is_err());
}

#[test]
fn flat_socket_removal_holds_the_lock_during_its_final_check() {
    let _listeners = crate::test_spawn_guard::listener_lifetime();
    let fixture = Fixture::new();
    fixture.layout().provision().unwrap();
    let (dir, socket, lock) = flat_broker_socket(&fixture);
    drop(UnixListener::bind(&socket).unwrap());
    let excludes_a_binder = Cell::new(false);

    flat_sockets::remove_unused(&dir, &socket, |path| {
        excludes_a_binder.set(
            lock.exists()
                && matches!(
                    bind_unix_socket(path, 0o600, None, None),
                    Err(IpcError::SocketInUse { .. })
                ),
        );
        flat_sockets::refuses_connections(path)
    })
    .unwrap();

    assert!(excludes_a_binder.get());
    assert!(!socket.exists() && !lock.exists());
}

#[test]
fn flat_socket_removal_keeps_a_socket_bound_after_its_first_check() {
    type Bind = fn(&Path) -> Box<dyn Any>;
    let _listeners = crate::test_spawn_guard::listener_lifetime();
    let binders: [(Bind, bool); 2] = [
        (
            |path| Box::new(bind_unix_socket(path, 0o600, None, None).unwrap()),
            true,
        ),
        (
            |path| {
                fs::remove_file(path).unwrap();
                Box::new(UnixListener::bind(path).unwrap())
            },
            false,
        ),
    ];
    for (bind, locks) in binders {
        let fixture = Fixture::new();
        fixture.layout().provision().unwrap();
        let (dir, socket, lock) = flat_broker_socket(&fixture);
        drop(UnixListener::bind(&socket).unwrap());
        let replacement = OnceCell::new();

        flat_sockets::remove_unused(&dir, &socket, |path| {
            let refused = flat_sockets::refuses_connections(path);
            replacement.get_or_init(|| bind(path));
            refused
        })
        .unwrap();

        assert!(replacement.get().is_some());
        UnixStream::connect(&socket).unwrap();
        assert_eq!(lock.exists(), locks);
    }
}

fn flat_broker_socket(fixture: &Fixture) -> (OwnedFd, PathBuf, PathBuf) {
    let run_dir = &fixture.roots.run_dir;
    let dir = fs::File::open(run_dir).unwrap().into();
    let socket = run_dir.join("broker.sock");
    let lock = run_dir.join("broker.sock.lock");
    (dir, socket, lock)
}
