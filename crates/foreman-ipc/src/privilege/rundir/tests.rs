use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};

use tempfile::TempDir;

use super::*;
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
            RundirRequest::from_args(request.to_args().map(OsString::from)),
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
    let status = std::process::Command::new("/bin/chmod")
        .args(args)
        .arg(path)
        .status();
    assert!(status.unwrap().success(), "{args:?}");
}

#[cfg(target_os = "macos")]
fn entries(path: &Path) -> Vec<String> {
    let listing = std::process::Command::new("/bin/ls")
        .arg("-lde")
        .arg(path)
        .output();
    String::from_utf8(listing.unwrap().stdout)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}
