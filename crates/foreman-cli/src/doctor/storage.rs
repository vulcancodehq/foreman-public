use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use foreman_ipc::default_foreman_state_dir;
use foreman_protocol::{GovernorStatusView, LaneAccount, PressureLevel};
use foreman_runtime::seatbelt::{verify_cache_account, verify_cache_root};
use foreman_runtime::{
    HostPressureProbe, NativePressureProbe, probe_fs_cow, validate_posix_username,
};
use serde_json::Value;

use super::{CheckStatus, DoctorCheck, DoctorOptions, check};
use crate::posix::quote_posix_arg;

fn format_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

pub(super) fn probe_pressure_and_governor(status_json: Option<&Value>) -> DoctorCheck {
    let local = match NativePressureProbe.sample() {
        Ok(s) => s,
        Err(err) => {
            return check(
                "pressure",
                "host_pressure_and_governor",
                CheckStatus::Fail,
                format!("failed to sample host VM pressure: {err}"),
                Some("verify OS memory/sysctl availability".to_owned()),
            );
        }
    };

    let gov: Option<GovernorStatusView> = status_json
        .and_then(|s| s.get("governor"))
        .and_then(|g| serde_json::from_value(g.clone()).ok());

    let mut worst = local.level;
    let mut detail = format!(
        "host pressure={} (avail={:.1}/{:.1} GiB, swap={:.1} GiB)",
        local.level,
        format_gib(local.available_bytes),
        format_gib(local.total_bytes),
        format_gib(local.swap_used_bytes),
    );
    if let (Some(load), Some(cores)) = (local.cpu_load_1m, local.cpu_cores) {
        detail.push_str(&format!(" cpu_load_1m={load:.2} cpu_cores={cores}"));
    }
    let mut exhausted_count = 0usize;

    if let Some(ref g) = gov {
        if g.pressure.level > worst {
            worst = g.pressure.level;
        }
        exhausted_count = g.active_route_exhaustions.len();
        detail.push_str(&format!(
            "; governor lanes={}/{} coding={}/{} builds={}/{} exhausted_routes={}",
            g.active_lanes,
            g.max_lanes,
            g.active_coding_lanes,
            g.max_active_coding,
            g.build_slots.active_count,
            g.build_slots.max_slots,
            exhausted_count,
        ));
    }

    let (status, remediation) = match worst {
        PressureLevel::Critical => (
            CheckStatus::Fail,
            Some(
                "host pressure is critical. Stop heavy builds or lower governor.max_active_coding / max_builds"
                    .to_owned(),
            ),
        ),
        PressureLevel::Warn => (
            CheckStatus::Warn,
            Some(
                "host pressure is elevated. Monitor CPU load, swap and active build slots".to_owned(),
            ),
        ),
        PressureLevel::Normal if exhausted_count > 0 => (
            CheckStatus::Warn,
            Some(
                "one or more model routes are currently exhausted; check route failover order"
                    .to_owned(),
            ),
        ),
        PressureLevel::Normal => (CheckStatus::Pass, None),
    };

    check(
        "pressure",
        "host_pressure_and_governor",
        status,
        detail,
        remediation,
    )
}

pub(super) fn probe_cow_storage(status_json: Option<&Value>) -> DoctorCheck {
    let mut dirs = BTreeSet::new();
    let from_daemon = status_json.is_some();
    if let Some(st) = status_json {
        for key in ["mirrors_dir", "bases_dir"] {
            if let Some(p) = st.get(key).and_then(Value::as_str)
                && !p.trim().is_empty()
            {
                dirs.insert(PathBuf::from(p));
            }
        }
    }
    if dirs.is_empty() {
        dirs.insert(default_foreman_state_dir().join("git"));
    }

    let mut notes = Vec::new();
    let mut worst = CheckStatus::Pass;
    let mut remediation = None;
    for dir in dirs {
        let (status, detail, fix) = inspect_cow_dir(&dir, from_daemon);
        notes.push(detail);
        worst = worse_status(worst, status);
        remediation = remediation.or(fix);
    }

    check(
        "filesystem",
        "cow_storage",
        worst,
        notes.join("; "),
        remediation,
    )
}

fn inspect_cow_dir(dir: &Path, from_daemon: bool) -> (CheckStatus, String, Option<String>) {
    let display = dir.display();
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let status = if from_daemon {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            };
            return (
                status,
                format!("{display} missing"),
                Some(format!("create {display} or start foremand")),
            );
        }
        Err(err) => {
            return (
                CheckStatus::Fail,
                format!("{display} stat error: {err}"),
                Some(format!("verify permissions on {display}")),
            );
        }
    };
    if !meta.is_dir() {
        return (
            CheckStatus::Fail,
            format!("{display} is not a real directory"),
            Some(format!("replace {display} with a real directory")),
        );
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o002 != 0 {
        return (
            CheckStatus::Fail,
            format!("{display} is world-writable (mode {mode:04o})"),
            Some(format!(
                "chmod -- 0755 {}",
                quote_posix_arg(&dir.to_string_lossy())
            )),
        );
    }
    let info = match probe_fs_cow(dir) {
        Ok(info) => info,
        Err(err) => {
            return (
                CheckStatus::Warn,
                format!("{display} statfs error: {err}"),
                None,
            );
        }
    };
    let detail = format!(
        "{display} (fs={} cow={} mode={mode:04o})",
        info.fs_type, info.cow_supported
    );
    if cfg!(target_os = "macos") && !info.cow_supported {
        (CheckStatus::Warn, detail, Some("store mirrors_root and bases_root on an APFS volume for O(1) clonefile(2) CoW workspaces".to_owned()))
    } else {
        (CheckStatus::Pass, detail, None)
    }
}

fn worse_status(a: CheckStatus, b: CheckStatus) -> CheckStatus {
    match (a, b) {
        (CheckStatus::Fail, _) | (_, CheckStatus::Fail) => CheckStatus::Fail,
        (CheckStatus::Warn, _) | (_, CheckStatus::Warn) => CheckStatus::Warn,
        _ => CheckStatus::Pass,
    }
}

pub(super) fn probe_lane_caches(
    status: Option<&Value>,
    euid: u32,
    lookup_uid: impl Fn(&str) -> io::Result<Option<u32>>,
) -> DoctorCheck {
    let finding = |severity, detail, fix| check("filesystem", "lane_caches", severity, detail, fix);
    let Some(status) = status else {
        return finding(
            CheckStatus::Skip,
            "foremand status unavailable".to_owned(),
            None,
        );
    };
    let Some(dir) = status.get("caches_dir") else {
        return finding(
            CheckStatus::Skip,
            "caches_root is unconfigured".to_owned(),
            None,
        );
    };
    let result = (|| {
        let dir = dir.as_str().ok_or("caches_dir must be a path")?;
        let root = verify_cache_root(Path::new(dir), euid).map_err(|err| err.to_string())?;
        let accounts = match status.get("lane_users") {
            None => &[][..],
            Some(Value::Array(users)) if users.len() <= 2 => users.as_slice(),
            _ => return Err("invalid lane_users in foremand status".to_owned()),
        };
        let primary_user = accounts.first().and_then(Value::as_str);
        let mut primary_uid = None;
        for (account, user) in [LaneAccount::Primary, LaneAccount::Routed]
            .into_iter()
            .zip(accounts)
        {
            let user = user
                .as_str()
                .filter(|name| validate_posix_username(name).is_ok())
                .ok_or("invalid lane user in foremand status")?;
            if account == LaneAccount::Routed
                && primary_user.is_some_and(|primary| user.eq_ignore_ascii_case(primary))
            {
                continue;
            }
            let uid =
                match lookup_uid(user).map_err(|err| format!("lookup lane user {user}: {err}"))? {
                    Some(uid) => uid,
                    None if account == LaneAccount::Routed => continue,
                    None => return Err(format!("primary lane user {user} is missing")),
                };
            if uid == 0 {
                return Err(format!("lane cache account {user} resolves to root"));
            }
            if primary_uid == Some(uid) {
                return Err("primary and routed cache accounts resolve to the same UID".to_owned());
            }
            primary_uid = Some(uid);
            verify_cache_account(&root.join(account.as_str()), uid)
                .map_err(|err| err.to_string())?;
        }
        Ok(format!(
            "{} has safe ownership and permissions",
            root.display()
        ))
    })();
    match result {
        Ok(detail) => finding(CheckStatus::Pass, detail, None),
        Err(detail) => finding(
            CheckStatus::Fail,
            detail,
            Some(
                "check the caches_root and account directory setup in docs/isolation.md".to_owned(),
            ),
        ),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn probe_spotlight(status_json: Option<&Value>) -> DoctorCheck {
    spotlight::probe(status_json, spotlight::inspect_bounded)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn probe_spotlight(_: Option<&Value>) -> DoctorCheck {
    check(
        "filesystem",
        "spotlight_indexing",
        CheckStatus::Skip,
        "Spotlight is macOS-only",
        None,
    )
}

#[cfg(target_os = "macos")]
mod spotlight {
    use std::collections::BTreeMap;
    use std::ffi::{CStr, CString, OsStr, OsString, c_void};
    use std::mem::{self, MaybeUninit};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::ptr::{self, NonNull};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;

    use super::*;

    const ROOT_FIELDS: [&str; 4] = ["workspaces_dir", "mirrors_dir", "bases_dir", "trash_dir"];
    const TIMEOUT: Duration = Duration::from_millis(250);
    const MAX_EXCLUSIONS: isize = 4096;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Indexing {
        Active,
        Excluded,
        Disabled,
    }

    pub(super) struct RootFinding {
        path: PathBuf,
        indexing: Result<Indexing, String>,
    }

    pub(super) fn probe(
        status_json: Option<&Value>,
        inspect: impl FnOnce(BTreeSet<PathBuf>) -> Result<Vec<RootFinding>, String>,
    ) -> DoctorCheck {
        let Some(status_json) = status_json else {
            return finding(CheckStatus::Skip, "foremand status unavailable", None);
        };
        let (roots, missing) = collect_roots(status_json);
        let results = if roots.is_empty() {
            Vec::new()
        } else {
            match inspect(roots) {
                Ok(results) => results,
                Err(err) => return finding(CheckStatus::Skip, err, None),
            }
        };
        summarize(results, &missing)
    }

    fn collect_roots(status_json: &Value) -> (BTreeSet<PathBuf>, Vec<&'static str>) {
        let mut missing = Vec::new();
        let mut roots: BTreeSet<_> = ROOT_FIELDS
            .into_iter()
            .filter_map(
                |field| match status_json.get(field).and_then(Value::as_str) {
                    Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
                    _ => {
                        missing.push(field);
                        None
                    }
                },
            )
            .collect();
        if let Some(path) = status_json
            .get("caches_dir")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        {
            roots.insert(PathBuf::from(path));
        }
        for worktrees in existing_repo_worktrees(status_json) {
            roots.insert(worktrees);
        }
        (roots, missing)
    }

    fn existing_repo_worktrees(status_json: &Value) -> Vec<PathBuf> {
        let Some(repos) = status_json.get("repos").and_then(Value::as_array) else {
            return Vec::new();
        };
        repos
            .iter()
            .filter_map(|repo| {
                repo.get("checkout_path")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
            })
            .map(|checkout| PathBuf::from(checkout).join(".worktrees"))
            .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
            .collect()
    }

    fn summarize(results: Vec<RootFinding>, missing: &[&str]) -> DoctorCheck {
        let mut detail = Vec::new();
        let mut active = Vec::new();
        let mut unknown = !missing.is_empty();
        for RootFinding { path, indexing } in results {
            let path_display = path.display();
            let note = match indexing {
                Ok(Indexing::Active) => {
                    active.push(format!("{path:?}"));
                    format!("{path_display}: indexing enabled")
                }
                Ok(Indexing::Excluded) => format!("{path_display}: excluded in Search Privacy"),
                Ok(Indexing::Disabled) => format!("{path_display}: volume indexing disabled"),
                Err(reason) => {
                    unknown = true;
                    format!("{path_display}: Spotlight status unknown ({reason})")
                }
            };
            detail.push(note);
        }
        if !missing.is_empty() {
            detail.push(format!(
                "foremand status did not report {}",
                missing.join(", ")
            ));
        }
        let detail = detail.join("; ");
        if !active.is_empty() {
            finding(
                CheckStatus::Warn,
                detail,
                Some(format!(
                    "Open System Settings → Spotlight → Search Privacy, click +, add {}, then click Done",
                    active.join(", ")
                )),
            )
        } else {
            finding(
                if unknown {
                    CheckStatus::Skip
                } else {
                    CheckStatus::Pass
                },
                detail,
                None,
            )
        }
    }

    fn finding(
        status: CheckStatus,
        detail: impl Into<String>,
        remediation: Option<String>,
    ) -> DoctorCheck {
        check(
            "filesystem",
            "spotlight_indexing",
            status,
            detail,
            remediation,
        )
    }

    pub(super) fn inspect_bounded(roots: BTreeSet<PathBuf>) -> Result<Vec<RootFinding>, String> {
        let (send, receive) = mpsc::channel();
        thread::Builder::new()
            .spawn(move || {
                let result = Metadata::load()
                    .ok_or("Spotlight settings API unavailable")
                    .map(|metadata| {
                        inspect_roots(roots, metadata.exclusions(), |mount| {
                            metadata.volume_indexing(mount)
                        })
                    });
                let _ = send.send(result);
            })
            .map_err(|err| format!("could not start Spotlight probe: {err}"))?;
        receive
            .recv_timeout(TIMEOUT)
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => "Spotlight probe timed out",
                mpsc::RecvTimeoutError::Disconnected => "Spotlight probe ended without a result",
            })?
            .map_err(str::to_owned)
    }

    struct Directory {
        canonical: PathBuf,
        mount: PathBuf,
    }

    impl Directory {
        fn resolve(path: &Path) -> io::Result<Self> {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected an absolute path",
                ));
            }
            let fd = open(path, OFlag::O_SEARCH | OFlag::O_CLOEXEC, Mode::empty())?;
            let mut pathname = [0u8; libc::PATH_MAX as usize];
            // SAFETY: F_GETPATH_NOFIRMLINK writes into a PATH_MAX-byte buffer for this open fd.
            let result = unsafe {
                libc::fcntl(
                    fd.as_raw_fd(),
                    libc::F_GETPATH_NOFIRMLINK,
                    pathname.as_mut_ptr(),
                )
            };
            nix::errno::Errno::result(result)?;
            let mut stats = MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: The fd is open and fstatfs initializes stats on success.
            let result = unsafe { libc::fstatfs(fd.as_raw_fd(), stats.as_mut_ptr()) };
            nix::errno::Errno::result(result)?;
            // SAFETY: fstatfs succeeded.
            let stats = unsafe { stats.assume_init() };
            let mount = stats.f_mntonname.map(|byte| byte as u8);
            Ok(Self {
                canonical: c_path(&pathname)?,
                mount: c_path(&mount)?,
            })
        }

        fn contains(&self, other: &Self) -> bool {
            self.mount == other.mount && other.canonical.starts_with(&self.canonical)
        }
    }

    fn c_path(bytes: &[u8]) -> io::Result<PathBuf> {
        let path = CStr::from_bytes_until_nul(bytes).map_err(io::Error::other)?;
        Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    #[derive(Default)]
    struct SearchPrivacy {
        exclusions: Vec<Directory>,
        error: Option<&'static str>,
    }

    impl SearchPrivacy {
        fn resolve(exclusions: Result<Vec<PathBuf>, &'static str>) -> Self {
            let mut privacy = Self::default();
            match exclusions {
                Ok(paths) => {
                    for path in paths {
                        match Directory::resolve(&path) {
                            Ok(dir) => privacy.exclusions.push(dir),
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                                ) => {}
                            Err(_) => {
                                privacy.error = Some("could not resolve a Search Privacy path")
                            }
                        }
                    }
                }
                Err(reason) => privacy.error = Some(reason),
            }
            privacy
        }

        fn excludes(&self, dir: &Directory) -> Result<bool, &'static str> {
            if self.exclusions.iter().any(|entry| entry.contains(dir)) {
                Ok(true)
            } else {
                self.error.map_or(Ok(false), Err)
            }
        }
    }

    fn inspect_roots(
        roots: BTreeSet<PathBuf>,
        exclusions: Result<Vec<PathBuf>, &'static str>,
        mut volume_indexing: impl FnMut(&Path) -> Result<Indexing, &'static str>,
    ) -> Vec<RootFinding> {
        let privacy = SearchPrivacy::resolve(exclusions);
        let mut seen = BTreeSet::new();
        let mut volumes = BTreeMap::new();
        let mut findings = Vec::new();
        for path in roots {
            let dir = match Directory::resolve(&path) {
                Ok(dir) => dir,
                Err(err) => {
                    findings.push(RootFinding {
                        path,
                        indexing: Err(format!("could not inspect directory: {err}")),
                    });
                    continue;
                }
            };
            if !seen.insert(dir.canonical.clone()) {
                continue;
            }
            let excluded = privacy.excludes(&dir);
            let indexing = if excluded == Ok(true) {
                Ok(Indexing::Excluded)
            } else {
                let volume = *volumes
                    .entry(dir.mount.clone())
                    .or_insert_with(|| volume_indexing(&dir.mount));
                volume.and_then(|state| match state {
                    Indexing::Active => excluded.map(|_| state),
                    _ => Ok(state),
                })
            };
            findings.push(RootFinding {
                path,
                indexing: indexing.map_err(str::to_owned),
            });
        }
        findings
    }

    type CfRef = *const c_void;
    type CfTypeId = unsafe extern "C" fn() -> usize;
    type CfRelease = unsafe extern "C" fn(CfRef);

    struct Framework(NonNull<c_void>);

    impl Drop for Framework {
        fn drop(&mut self) {
            // SAFETY: This handle came from a successful dlopen and is owned by Framework.
            unsafe { libc::dlclose(self.0.as_ptr()) };
        }
    }

    struct OwnedCf {
        value: CfRef,
        release: CfRelease,
    }

    impl Drop for OwnedCf {
        fn drop(&mut self) {
            // SAFETY: value is a nonnull CoreFoundation object owned via Create or Copy.
            unsafe { (self.release)(self.value) };
        }
    }

    macro_rules! metadata_functions {
        ($($field:ident: $signature:ty = $symbol:literal),+ $(,)?) => {
            struct Metadata {
                $($field: $signature,)+
                _framework: Framework,
            }

            impl Metadata {
                fn load() -> Option<Self> {
                    let path = c"/System/Library/Frameworks/CoreServices.framework/Frameworks/Metadata.framework/Metadata";
                    // SAFETY: path is a NUL-terminated absolute path to the system Metadata framework.
                    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_LAZY) };
                    let framework = Framework(NonNull::new(handle)?);
                    Some(Self {
                        $($field: {
                            // SAFETY: framework is open and each symbol name is a NUL-terminated C string.
                            let address = unsafe { libc::dlsym(framework.0.as_ptr(), $symbol.as_ptr()) };
                            let address = NonNull::new(address)?;
                            // SAFETY: Each declaration gives the C signature of its named system function.
                            unsafe { mem::transmute::<*mut c_void, $signature>(address.as_ptr()) }
                        },)+
                        _framework: framework,
                    })
                }
            }
        };
    }

    metadata_functions! {
        // Spotlight Settings and mdutil use these private, read-only Metadata functions.
        copy_exclusion_list: unsafe extern "C" fn() -> CfRef = c"_MDCopyExclusionList",
        copy_store_attributes: unsafe extern "C" fn(CfRef) -> CfRef = c"_MDConfigCopyStoreAttributes",
        release: CfRelease = c"CFRelease",
        get_type: unsafe extern "C" fn(CfRef) -> usize = c"CFGetTypeID",
        array_type: CfTypeId = c"CFArrayGetTypeID",
        dictionary_type: CfTypeId = c"CFDictionaryGetTypeID",
        string_type: CfTypeId = c"CFStringGetTypeID",
        array_count: unsafe extern "C" fn(CfRef) -> isize = c"CFArrayGetCount",
        array_value: unsafe extern "C" fn(CfRef, isize) -> CfRef = c"CFArrayGetValueAtIndex",
        dictionary_value: unsafe extern "C" fn(CfRef, CfRef) -> CfRef = c"CFDictionaryGetValue",
        string_from_path: unsafe extern "C" fn(CfRef, *const libc::c_char) -> CfRef = c"CFStringCreateWithFileSystemRepresentation",
        string_to_path: unsafe extern "C" fn(CfRef, *mut libc::c_char, isize) -> u8 = c"CFStringGetFileSystemRepresentation",
    }

    impl Metadata {
        fn exclusions(&self) -> Result<Vec<PathBuf>, &'static str> {
            // SAFETY: This zero-argument API returns an owned CFArray or null.
            let value = unsafe { (self.copy_exclusion_list)() };
            let array = self
                .owned(value)
                .ok_or("could not read Search Privacy exclusions")?;
            // SAFETY: array is a live CoreFoundation object returned by Copy.
            let count = unsafe {
                if (self.get_type)(array.value) != (self.array_type)() {
                    return Err("unrecognized Search Privacy response");
                }
                (self.array_count)(array.value)
            };
            if !(0..=MAX_EXCLUSIONS).contains(&count) {
                return Err("too many Search Privacy exclusions to inspect");
            }
            (0..count)
                .map(|index| {
                    // SAFETY: array is a CFArray and index is within its count.
                    let item = unsafe { (self.array_value)(array.value, index) };
                    self.path_string(item)
                        .map(PathBuf::from)
                        .ok_or("unrecognized Search Privacy path")
                })
                .collect()
        }

        fn volume_indexing(&self, mount: &Path) -> Result<Indexing, &'static str> {
            let mount =
                CString::new(mount.as_os_str().as_bytes()).map_err(|_| "invalid mount path")?;
            let mount = self.string(&mount).ok_or("could not encode mount path")?;
            let key = self
                .string(c"kMDConfigCurrentSearchLevel")
                .ok_or("could not encode Spotlight status key")?;
            // SAFETY: mount is a live CFString and Copy returns an owned CFDictionary or null.
            let value = unsafe { (self.copy_store_attributes)(mount.value) };
            let attributes = self
                .owned(value)
                .ok_or("could not read volume indexing status")?;
            // SAFETY: attributes is a live CoreFoundation object and key is a live CFString.
            let level = unsafe {
                if (self.get_type)(attributes.value) != (self.dictionary_type)() {
                    return Err("unrecognized Spotlight volume response");
                }
                (self.dictionary_value)(attributes.value, key.value)
            };
            let level = self
                .path_string(level)
                .ok_or("volume indexing status unavailable")?;
            match level.as_bytes() {
                b"kMDConfigSearchLevelReadWrite" => Ok(Indexing::Active),
                b"kMDConfigSearchLevelOff"
                | b"kMDConfigSearchLevelForbidden"
                | b"kMDConfigSearchLevelFSSearchOnly"
                | b"kMDConfigSearchLevelReadOnly" => Ok(Indexing::Disabled),
                _ => Err("unrecognized volume indexing status"),
            }
        }

        fn string(&self, string: &CStr) -> Option<OwnedCf> {
            // SAFETY: string is NUL-terminated and a null allocator requests the default allocator.
            self.owned(unsafe { (self.string_from_path)(ptr::null(), string.as_ptr()) })
        }

        fn path_string(&self, value: CfRef) -> Option<OsString> {
            let mut bytes = [0u8; libc::PATH_MAX as usize];
            let len = isize::try_from(bytes.len()).ok()?;
            // SAFETY: value is a borrowed CF object or null. A valid CFString can write at most len bytes.
            let ok = unsafe {
                !value.is_null()
                    && (self.get_type)(value) == (self.string_type)()
                    && (self.string_to_path)(value, bytes.as_mut_ptr().cast(), len) != 0
            };
            ok.then(|| CStr::from_bytes_until_nul(&bytes).ok())
                .flatten()
                .map(|string| OsString::from_vec(string.to_bytes().to_vec()))
        }

        fn owned(&self, value: CfRef) -> Option<OwnedCf> {
            (!value.is_null()).then(|| OwnedCf {
                value,
                release: self.release,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        include!("../../tests/integration/doctor_spotlight.rs");
    }
}

pub(super) fn probe_seatbelt(opts: &DoctorOptions, status_json: Option<&Value>) -> DoctorCheck {
    if opts.skip_seatbelt {
        return check(
            "sandbox",
            "macos_seatbelt",
            CheckStatus::Skip,
            "skipped via --skip-seatbelt",
            None,
        );
    }

    #[cfg(target_os = "macos")]
    {
        let daemon_enabled = status_json
            .and_then(|s| s.get("seatbelt_write_fence"))
            .and_then(Value::as_bool);
        let cfg_note = match daemon_enabled {
            Some(true) => " (foremand seatbelt_write_fence=true)",
            Some(false) => " (foremand seatbelt_write_fence=false; opt-in via config)",
            None => "",
        };
        let policy = foreman_runtime::SandboxPolicy::new("/private/tmp", "/private/var/tmp");
        match foreman_runtime::check_seatbelt(&policy) {
            Ok(()) => check(
                "sandbox",
                "macos_seatbelt",
                CheckStatus::Pass,
                format!("sandbox-exec is executable and the write-fence profile renders{cfg_note}"),
                None,
            ),
            Err(err) => check(
                "sandbox",
                "macos_seatbelt",
                CheckStatus::Fail,
                format!("Seatbelt launcher or profile check failed: {err}{cfg_note}"),
                Some("verify /usr/bin/sandbox-exec is available and runnable".to_owned()),
            ),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = status_json;
        check(
            "sandbox",
            "macos_seatbelt",
            CheckStatus::Skip,
            "Seatbelt is macOS-only",
            None,
        )
    }
}
