//! Cross-platform macOS Seatbelt (SBPL) write-fence policy definition and pure profile renderer.
//!
//! Profile generation and fail-closed path validation compile on all platforms so SBPL
//! rendering and injection-rejection tests run identically on macOS and Linux.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use foreman_protocol::fs::is_trusted_test_dir;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fchmod, mkdirat};
use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};

/// Absolute path to the macOS Seatbelt launcher binary.
pub const SANDBOX_EXEC_BIN_PATH: &str = "/usr/bin/sandbox-exec";

const ZDOTDIR_ENV: &str = "ZDOTDIR";

/// Set to `1` in a lane that the write-fence wraps, and absent otherwise.
pub const SEATBELT_ACTIVE_ENV: &str = "FOREMAN_SEATBELT_ACTIVE";

/// Root-owned directory without startup files, so a lane's zsh never reads `~/.zshenv`.
pub const LANE_ZDOTDIR: &str = "/var/empty";

/// UTF-8 locale for a lane whose environment sets no `LC_ALL`.
pub const LANE_DEFAULT_LC_ALL: &str = if cfg!(target_os = "macos") {
    "en_US.UTF-8"
} else {
    "C.UTF-8"
};

/// Replaces every shell startup variable and write-fence marker, in any ASCII case, with the
/// lane's own values. Apply it after the last untrusted value has been merged into `env`.
pub fn apply_lane_shell_env<T>(env: &mut BTreeMap<T, T>, write_fenced: bool)
where
    T: Ord + AsRef<OsStr> + From<&'static str>,
{
    let startup = ["BASH_ENV", "ENV", "PROMPT_COMMAND", ZDOTDIR_ENV];
    let owned = startup.iter().chain(&[SEATBELT_ACTIVE_ENV]);
    env.retain(|key, _| {
        !owned
            .clone()
            .any(|name| key.as_ref().eq_ignore_ascii_case(name))
    });
    env.insert(ZDOTDIR_ENV.into(), LANE_ZDOTDIR.into());
    let locale = env.entry("LC_ALL".into()).or_insert_with(|| "".into());
    if (*locale)
        .as_ref()
        .as_encoded_bytes()
        .trim_ascii()
        .is_empty()
    {
        *locale = LANE_DEFAULT_LC_ALL.into();
    }
    if write_fenced {
        env.insert(SEATBELT_ACTIVE_ENV.into(), "1".into());
    }
}

pub const LANE_TOOLCHAIN_CACHES: [(&str, &[&str]); 10] = [
    ("rustup", &["RUSTUP_HOME"]),
    ("cargo", &["CARGO_HOME"]),
    ("gocache", &["GOCACHE"]),
    ("gomodcache", &["GOMODCACHE"]),
    ("pnpm-store", &["PNPM_HOME", "npm_config_store_dir"]),
    ("gopath", &["GOPATH"]),
    ("golangci-lint", &["GOLANGCI_LINT_CACHE"]),
    ("xdg-cache", &["XDG_CACHE_HOME"]),
    ("npm-cache", &["npm_config_cache"]),
    ("playwright", &["PLAYWRIGHT_BROWSERS_PATH"]),
];

const CACHE_DIRECTORY_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

/// Checks the configured path before the shared cache root has been provisioned.
pub fn validate_cache_root_path(path: &Path) -> RuntimeResult<()> {
    let raw = path
        .to_str()
        .ok_or_else(|| cache_error(path, "must be valid UTF-8"))?;
    check_sbpl_raw_str("caches_root", raw)?;
    if !path.is_absolute()
        || path == Path::new("/")
        || raw.split('/').any(|part| matches!(part, "." | ".."))
        || raw.contains(':')
    {
        return Err(cache_error(
            path,
            "must be a clean absolute path usable in PATH",
        ));
    }
    Ok(())
}

/// Verifies a searchable, founder- or root-owned shared cache root and its ancestors.
pub fn verify_cache_root(path: &Path, founder_uid: u32) -> RuntimeResult<PathBuf> {
    validate_cache_root_path(path)?;
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        let meta =
            cache_directory_metadata(&prefix)?.ok_or_else(|| cache_error(&prefix, "is missing"))?;
        if prefix != path && is_trusted_test_dir(meta.dev(), meta.ino()) {
            continue;
        }
        let mode = meta.mode();
        if (meta.uid() != 0 && meta.uid() != founder_uid)
            || mode & 0o111 != 0o111
            || (mode & 0o022 != 0 && (prefix == path || mode & 0o1000 == 0))
        {
            return Err(cache_error(
                &prefix,
                "requires trusted ownership and searchable permissions with no unprotected group or other writes",
            ));
        }
    }
    canonical_cache_directory(path)
}

/// Verifies the lane-owned account directory and refuses toolchain directories writable by
/// another user. Owner-controlled toolchain directories can be tightened by the launcher.
pub fn verify_cache_account(path: &Path, uid: u32) -> RuntimeResult<()> {
    validate_cache_root_path(path)?;
    let meta = cache_directory_metadata(path)?.ok_or_else(|| cache_error(path, "is missing"))?;
    verify_cache_account_root(path, &meta, uid)?;
    for (name, _) in LANE_TOOLCHAIN_CACHES {
        let subdir = path.join(name);
        if let Some(meta) = cache_directory_metadata(&subdir)? {
            verify_toolchain_cache(&subdir, &meta, uid)?;
            canonical_cache_directory(&subdir)?;
        }
    }
    Ok(())
}

/// As the lane owner, creates missing cache directories and restores private permissions on
/// owner-controlled directories. Changes permissions through a descriptor opened without symlinks.
pub fn provision_cache_account(path: &Path, uid: u32) -> RuntimeResult<()> {
    validate_cache_root_path(path)?;
    let account = File::from(
        open(path, CACHE_DIRECTORY_FLAGS, Mode::empty()).map_err(|err| cache_error(path, err))?,
    );
    let meta = account.metadata().map_err(|err| cache_error(path, err))?;
    verify_cache_account_root(path, &meta, uid)?;
    for (name, _) in LANE_TOOLCHAIN_CACHES {
        let subdir = path.join(name);
        let dir = open_toolchain_cache(&account, name, &subdir)?;
        let meta = dir.metadata().map_err(|err| cache_error(&subdir, err))?;
        verify_toolchain_cache(&subdir, &meta, uid)?;
        if meta.mode() & 0o7777 != 0o700 {
            fchmod(&dir, Mode::S_IRWXU).map_err(|err| cache_error(&subdir, err))?;
        }
    }
    Ok(())
}

fn open_toolchain_cache(account: &File, name: &str, path: &Path) -> RuntimeResult<File> {
    let open_dir = || openat(account, name, CACHE_DIRECTORY_FLAGS, Mode::empty());
    let result = match open_dir() {
        Err(Errno::ENOENT) => {
            match mkdirat(account, name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(err) => return Err(cache_error(path, err)),
            }
            open_dir()
        }
        result => result,
    };
    result.map(File::from).map_err(|err| cache_error(path, err))
}

fn cache_directory_metadata(path: &Path) -> RuntimeResult<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some(meta)),
        Ok(_) => Err(cache_error(path, "must be a directory without symlinks")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(cache_error(path, err)),
    }
}

fn verify_cache_account_root(path: &Path, meta: &Metadata, uid: u32) -> RuntimeResult<()> {
    if meta.uid() != uid || meta.mode() & 0o7777 != 0o711 {
        return Err(cache_error(
            path,
            format!("must be owned by uid {uid} with mode 0711"),
        ));
    }
    canonical_cache_directory(path).map(drop)
}

fn verify_toolchain_cache(path: &Path, meta: &Metadata, uid: u32) -> RuntimeResult<()> {
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(cache_error(
            path,
            format!("must be owned by uid {uid} and have no group or other write bits"),
        ));
    }
    Ok(())
}

fn canonical_cache_directory(path: &Path) -> RuntimeResult<PathBuf> {
    let canonical = fs::canonicalize(path).map_err(|err| cache_error(path, err))?;
    if canonical != path {
        return Err(cache_error(path, "must resolve to itself without symlinks"));
    }
    Ok(canonical)
}

fn cache_error(path: &Path, reason: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::InvalidConfig {
        reason: format!("lane cache path {} {reason}", path.display()),
    }
}

/// Per-lane filesystem write-fence and TCC read-boundary policy rendered into a macOS Seatbelt
/// `(version 1)` profile.
///
/// Denies all filesystem writes under `"/"` except minimal POSIX pseudo-devices, the lane's
/// own `workspace_path`, its private `tmpdir`, an optional `session_dir`, and any explicit
/// `extra_write_paths`. Also blocks direct `tccd` lookups, network-volume directory scans,
/// and reads under any configured `deny_read_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    /// Lane workspace directory (writable).
    pub workspace_path: PathBuf,
    /// Writable per-lane directory exported as `TMPDIR` and `CLAUDE_CODE_TMPDIR`.
    pub tmpdir: PathBuf,
    /// Optional per-lane session/state directory (writable).
    #[serde(default)]
    pub session_dir: Option<PathBuf>,
    /// Optional additional explicitly allowlisted writable directories.
    #[serde(default)]
    pub extra_write_paths: Vec<PathBuf>,
    /// Optional directories explicitly denied for `file-read*` (e.g. founder home and
    /// TCC-protected user folders) so `Sandbox.kext` returns `EPERM` before invoking `tccd`.
    #[serde(default)]
    pub deny_read_paths: Vec<PathBuf>,
    /// Denies all network operations in the profile, including Unix-domain sockets.
    #[serde(default)]
    pub deny_network: bool,
    /// Optional Unix domain socket paths or directories expected for lane IPC (e.g. `/var/run/foreman`).
    ///
    /// Validated fail-closed during profile rendering for forward-compatibility; `(allow default)`
    /// already permits `network-outbound` connections to Unix domain sockets.
    #[serde(default)]
    pub allowed_unix_sockets: Vec<PathBuf>,
}

impl SandboxPolicy {
    /// Creates a minimal write-fence policy allowing writes only to `workspace_path` and `tmpdir`.
    pub fn new(workspace_path: impl Into<PathBuf>, tmpdir: impl Into<PathBuf>) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            tmpdir: tmpdir.into(),
            session_dir: None,
            extra_write_paths: Vec::new(),
            deny_read_paths: Vec::new(),
            deny_network: false,
            allowed_unix_sockets: Vec::new(),
        }
    }

    /// Sets an optional per-lane writable session directory.
    pub fn with_session_dir(mut self, session_dir: impl Into<PathBuf>) -> Self {
        self.session_dir = Some(session_dir.into());
        self
    }

    /// Appends an explicitly allowlisted writable path.
    pub fn with_extra_write_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.extra_write_paths.push(path.into());
        self
    }

    /// Appends a path denied for `file-read*` without generating TCC prompts.
    pub fn with_deny_read_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.deny_read_paths.push(path.into());
        self
    }

    /// Appends an allowed Unix domain socket path or directory.
    pub fn with_allowed_unix_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.allowed_unix_sockets.push(path.into());
        self
    }

    /// Denies all network operations, including network-outbound and Unix-domain sockets.
    pub fn with_deny_network(mut self, deny: bool) -> Self {
        self.deny_network = deny;
        self
    }

    /// Validates all paths in this policy without executing `sandbox-exec`.
    pub fn validate(&self) -> RuntimeResult<()> {
        render_seatbelt_profile(self).map(|_| ())
    }

    /// Returns the validated and canonicalized path to the lane's temporary directory.
    pub fn resolved_tmpdir(&self) -> RuntimeResult<PathBuf> {
        validate_and_resolve_sbpl_path("sandbox.tmpdir", &self.tmpdir).map(PathBuf::from)
    }
}

fn check_sbpl_raw_str(label: &str, raw: &str) -> RuntimeResult<()> {
    if raw.is_empty() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must not be empty"),
        });
    }
    if let Some(bad) = raw
        .chars()
        .find(|&c| c.is_control() || c == '"' || c == '\\')
    {
        return Err(RuntimeError::InvalidConfig {
            reason: format!(
                "{label} contains forbidden character {:?} that cannot be safely represented in SBPL",
                bad
            ),
        });
    }
    Ok(())
}

fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // Walk up until we find the deepest existing ancestor (so macOS `/var` -> `/private/var`
    // and `/tmp` -> `/private/tmp` symlinks are resolved even for paths not created yet).
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = Some(path);
    while let Some(cur) = cursor {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut resolved = canon;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                cursor = cur.parent();
            }
            None => break,
        }
    }
    // Fallback lexical normalization (no `..` allowed here because caller rejected `ParentDir`).
    let mut out = PathBuf::new();
    for comp in path.components() {
        if !matches!(comp, Component::CurDir) {
            out.push(comp.as_os_str());
        }
    }
    out
}

/// Validates that `path` is a safe, absolute, non-root, SBPL-representable path and resolves
/// symlinks on its existing prefix (e.g., `/tmp` -> `/private/tmp` on macOS).
pub(crate) fn validate_and_resolve_sbpl_path(label: &str, path: &Path) -> RuntimeResult<String> {
    if path.as_os_str().is_empty() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must not be empty"),
        });
    }
    if !path.is_absolute() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must be an absolute path"),
        });
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must not contain '..' traversal segments"),
        });
    }
    let raw = path.to_str().ok_or_else(|| RuntimeError::InvalidConfig {
        reason: format!("{label} must be valid UTF-8"),
    })?;
    check_sbpl_raw_str(label, raw)?;

    let resolved = canonicalize_existing_prefix(path);
    let resolved_str = resolved
        .to_str()
        .ok_or_else(|| RuntimeError::InvalidConfig {
            reason: format!("{label} resolved path is not valid UTF-8"),
        })?;
    check_sbpl_raw_str(label, resolved_str)?;

    let trimmed = resolved_str.trim_end_matches('/');
    if trimmed.is_empty() || resolved == Path::new("/") {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must not resolve to filesystem root '/'"),
        });
    }
    Ok(trimmed.to_owned())
}

/// Renders a tight macOS Seatbelt `(version 1)` SBPL write-fence and TCC boundary profile.
///
/// Denies `file-write*`, `file-link`, and `file-clone` across `"/"` (preventing cross-workspace
/// hardlink and APFS clonefile escapes) while permitting minimal POSIX pseudo-devices and the
/// canonicalized writable paths in `policy`. Also blocks `file-read-data` on macOS volume/automount
/// roots, direct `mach-lookup` to `com.apple.tccd*`, and `file-read*` on `deny_read_paths` so
/// `Sandbox.kext` returns `EPERM` without invoking `tccd`. A `workspace_path` nested inside a
/// denied read path stays readable, with metadata access allowed on its intervening ancestors.
/// Because `(allow default)` is active, `network-outbound` Unix-socket IPC remains permitted while
/// `allowed_unix_sockets` paths are still validated fail-closed.
///
/// Fails closed with [`RuntimeError::InvalidConfig`] if any configured path is relative,
/// contains traversal (`..`), resolves to `"/"`, is non-UTF-8, or contains control characters,
/// double quotes, or backslashes.
pub fn render_seatbelt_profile(policy: &SandboxPolicy) -> RuntimeResult<String> {
    const VOLUME_DENY_PREFIXES: [&str; 3] = ["/Volumes", "/Network", "/System/Volumes/Data/home"];

    let workspace =
        validate_and_resolve_sbpl_path("sandbox.workspace_path", &policy.workspace_path)?;
    let mut writable = BTreeSet::new();
    writable.insert(workspace.clone());
    writable.insert(validate_and_resolve_sbpl_path(
        "sandbox.tmpdir",
        &policy.tmpdir,
    )?);
    if let Some(ref session_dir) = policy.session_dir {
        writable.insert(validate_and_resolve_sbpl_path(
            "sandbox.session_dir",
            session_dir,
        )?);
    }
    for (idx, extra) in policy.extra_write_paths.iter().enumerate() {
        let label = format!("sandbox.extra_write_paths[{idx}]");
        writable.insert(validate_and_resolve_sbpl_path(&label, extra)?);
    }

    let mut denied_reads = BTreeSet::new();
    for (idx, denied) in policy.deny_read_paths.iter().enumerate() {
        let label = format!("sandbox.deny_read_paths[{idx}]");
        denied_reads.insert(validate_and_resolve_sbpl_path(&label, denied)?);
    }

    for (idx, sock) in policy.allowed_unix_sockets.iter().enumerate() {
        let label = format!("sandbox.allowed_unix_sockets[{idx}]");
        let _ = validate_and_resolve_sbpl_path(&label, sock)?;
    }

    let mut sbpl = String::with_capacity(768);
    // Blocking `com.apple.tccd*` stops direct TCC prompts (Camera/Microphone) while leaving
    // `com.apple.windowserver.active` open because Chromium `--headless=new` segfaults without it.
    // `file-read-data` on `/Volumes` blocks directory/network-share scans while preserving
    // `file-read-metadata` so boot-volume symlinks like `/Volumes/Macintosh HD -> /` still resolve.
    sbpl.push_str(
        "(version 1)\n\
         (allow default)\n\
         (deny file-write* (subpath \"/\"))\n\
         (deny file-link (subpath \"/\"))\n\
         (deny file-clone (subpath \"/\"))\n",
    );
    if policy.deny_network {
        sbpl.push_str("(deny network*)\n");
    }
    sbpl.push_str(
        "(deny file-read-data (with no-report)\n\
           (subpath \"/Volumes\")\n\
           (subpath \"/Network\")\n\
           (subpath \"/System/Volumes/Data/home\")\n\
         )\n\
         (deny mach-lookup (with no-report)\n\
           (global-name \"com.apple.tccd\")\n\
           (global-name \"com.apple.tccd.system\")\n\
         )\n\
         (allow file-write*\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/zero\")\n\
           (literal \"/dev/tty\")\n\
           (literal \"/dev/dtracehelper\")\n\
           (subpath \"/dev/fd\")\n\
         )\n",
    );
    append_subpath_block(
        &mut sbpl,
        "(allow file-write* file-link file-clone",
        writable.iter().map(String::as_str),
    );
    let volume_writable: Vec<&str> = writable
        .iter()
        .map(String::as_str)
        .filter(|path| {
            VOLUME_DENY_PREFIXES
                .iter()
                .any(|prefix| *path == *prefix || path.starts_with(&format!("{prefix}/")))
        })
        .collect();
    append_subpath_block(&mut sbpl, "(allow file-read-data", volume_writable);
    append_subpath_block(
        &mut sbpl,
        "(deny file-read* (with no-report)",
        denied_reads.iter().map(String::as_str),
    );
    append_read_override_rules(&mut sbpl, &workspace, &denied_reads);

    Ok(sbpl)
}

fn append_read_override_rules(sbpl: &mut String, workspace: &str, denied_reads: &BTreeSet<String>) {
    let Some(ancestors) = workspace_read_overrides(workspace, denied_reads) else {
        return;
    };
    append_subpath_block(sbpl, "(allow file-read*", [workspace]);
    if ancestors.is_empty() {
        return;
    }
    sbpl.push_str("(allow file-read-metadata\n");
    for path in &ancestors {
        let _ = writeln!(sbpl, "  (literal \"{path}\")");
    }
    sbpl.push_str(")\n");
}

fn workspace_read_overrides(
    workspace: &str,
    denied_reads: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let denied = denied_reads
        .iter()
        .filter(|denied| {
            workspace != denied.as_str() && Path::new(workspace).starts_with(denied.as_str())
        })
        .max_by_key(|denied| Path::new(denied.as_str()).components().count())?;
    let denied_path = Path::new(denied.as_str());
    let mut ancestors = Vec::new();
    let mut ancestor = Path::new(workspace).parent();
    while let Some(path) = ancestor {
        if !path.starts_with(denied_path) {
            break;
        }
        if let Some(text) = path.to_str() {
            ancestors.push(text.to_owned());
        }
        if path == denied_path {
            break;
        }
        ancestor = path.parent();
    }
    ancestors.sort();
    ancestors.dedup();
    Some(ancestors)
}

fn append_subpath_block<'a>(
    sbpl: &mut String,
    header: &str,
    paths: impl IntoIterator<Item = &'a str>,
) {
    let mut iter = paths.into_iter().peekable();
    if iter.peek().is_none() {
        return;
    }
    let _ = writeln!(sbpl, "{header}");
    for path in iter {
        let _ = writeln!(sbpl, "  (subpath \"{path}\")");
    }
    sbpl.push_str(")\n");
}

/// Validates the launcher and renders the policy without starting a sandboxed process.
#[cfg(target_os = "macos")]
pub fn check_seatbelt(policy: &SandboxPolicy) -> RuntimeResult<()> {
    check_launcher(Path::new(SANDBOX_EXEC_BIN_PATH), policy)
}

#[cfg(target_os = "macos")]
fn check_launcher(launcher: &Path, policy: &SandboxPolicy) -> RuntimeResult<()> {
    use nix::unistd::{AccessFlags, access};

    if !fs::metadata(launcher)?.is_file() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{} is not a regular file", launcher.display()),
        });
    }
    access(launcher, AccessFlags::X_OK).map_err(std::io::Error::from)?;
    policy.validate()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_check_requires_an_executable_file_and_a_valid_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = tmp.path().join("sandbox-exec");
        let policy = SandboxPolicy::new(tmp.path().join("workspace"), tmp.path().join("lane-tmp"));
        assert!(check_launcher(&launcher, &policy).is_err());
        assert!(check_launcher(tmp.path(), &policy).is_err());
        fs::write(&launcher, []).unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_launcher(&launcher, &policy).is_err());
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_launcher(&launcher, &policy).is_ok());
        assert!(check_launcher(&launcher, &SandboxPolicy::new("/", tmp.path())).is_err());
    }

    #[test]
    fn renders_tight_deterministic_sbpl_profile_and_deduplicates_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("issue-1");
        let td = tmp.path().join(".tmp-1");
        let sess = tmp.path().join("session");
        let caches = tmp.path().join("caches");
        let extra = caches.join("primary");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&td).unwrap();

        let denied = tmp.path().join("Desktop");
        let policy = SandboxPolicy::new(&ws, &td)
            .with_session_dir(&sess)
            .with_extra_write_path(&extra)
            .with_extra_write_path(&ws)
            .with_deny_read_path(&denied)
            .with_deny_read_path(&denied)
            .with_allowed_unix_socket("/var/run/foreman");

        let profile = render_seatbelt_profile(&policy).unwrap();
        assert!(profile.starts_with(
            "(version 1)\n(allow default)\n(deny file-write* (subpath \"/\"))\n(deny file-link (subpath \"/\"))\n(deny file-clone (subpath \"/\"))\n"
        ));
        assert!(profile.contains("(deny file-read-data (with no-report)\n"));
        assert!(profile.contains("(subpath \"/Volumes\")"));
        assert!(profile.contains("(subpath \"/Network\")"));
        assert!(profile.contains("(subpath \"/System/Volumes/Data/home\")"));
        assert!(profile.contains("(deny mach-lookup (with no-report)\n"));
        assert!(profile.contains("(global-name \"com.apple.tccd\")"));
        assert!(profile.contains("(global-name \"com.apple.tccd.system\")"));
        assert!(!profile.contains("com.apple.windowserver.active"));
        assert!(profile.contains("(literal \"/dev/null\")"));
        assert!(profile.contains("(literal \"/dev/zero\")"));
        assert!(profile.contains("(literal \"/dev/tty\")"));
        assert!(profile.contains("(literal \"/dev/dtracehelper\")"));
        assert!(profile.contains("(subpath \"/dev/fd\")"));
        assert!(profile.contains("(allow file-write* file-link file-clone\n"));

        let canon_ws = fs::canonicalize(&ws).unwrap();
        let canon_td = fs::canonicalize(&td).unwrap();
        let ws_rule = format!("(subpath \"{}\")", canon_ws.display());
        assert_eq!(profile.matches(&ws_rule).count(), 1);
        assert!(profile.contains(&format!("(subpath \"{}\")", canon_td.display())));
        let canon_caches = fs::canonicalize(tmp.path()).unwrap().join("caches");
        assert!(profile.contains(&format!(
            "(subpath \"{}\")",
            canon_caches.join("primary").display()
        )));
        assert!(!profile.contains(&format!("(subpath \"{}\")", canon_caches.display())));
        assert!(!profile.contains(&format!(
            "(subpath \"{}\")",
            canon_caches.join("routed").display()
        )));
        let canon_denied = fs::canonicalize(tmp.path()).unwrap().join("Desktop");
        let denied_rule = format!("(subpath \"{}\")", canon_denied.display());
        assert!(profile.contains("(deny file-read* (with no-report)\n"));
        assert_eq!(profile.matches(&denied_rule).count(), 1);
        assert!(!profile.contains("(allow file-read-data\n"));
        assert!(!profile.contains("network-outbound"));
        assert!(!profile.contains("(deny network*)"));

        let network_denied =
            render_seatbelt_profile(&policy.clone().with_deny_network(true)).unwrap();
        assert!(network_denied.contains("(allow default)\n(deny file-write* (subpath \"/\"))\n(deny file-link (subpath \"/\"))\n(deny file-clone (subpath \"/\"))\n(deny network*)\n"));
        let round_trip: SandboxPolicy =
            serde_json::from_str(&serde_json::to_string(&SandboxPolicy::new(&ws, &td)).unwrap())
                .unwrap();
        assert!(!round_trip.deny_network);

        let ext_policy = SandboxPolicy::new("/Volumes/WorkSSD/ws", "/Volumes/WorkSSD/tmp");
        let ext_profile = render_seatbelt_profile(&ext_policy).unwrap();
        assert!(ext_profile.contains(
            "(allow file-read-data\n  (subpath \"/Volumes/WorkSSD/tmp\")\n  (subpath \"/Volumes/WorkSSD/ws\")\n)\n"
        ));
    }

    #[test]
    fn workspace_inside_denied_read_path_keeps_narrow_read_access() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("reviewer-home");
        let workspace = home.join(".local/state/workspaces/job");
        let tmpdir = tmp.path().join("tmp");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&tmpdir).unwrap();
        let policy = SandboxPolicy::new(&workspace, &tmpdir).with_deny_read_path(&home);
        let profile = render_seatbelt_profile(&policy).unwrap();
        let canon_home = fs::canonicalize(&home).unwrap();
        let canon_workspace = fs::canonicalize(&workspace).unwrap();
        let deny_at = profile.find("(deny file-read* (with no-report)\n").unwrap();
        let deny_end = profile[deny_at..].find("\n)\n").unwrap() + deny_at + 3;
        assert!(
            profile[deny_at..deny_end]
                .contains(&format!("  (subpath \"{}\")\n", canon_home.display()))
        );
        let allow_rule = format!(
            "(allow file-read*\n  (subpath \"{}\")\n)\n",
            canon_workspace.display()
        );
        let allow_at = profile.find(&allow_rule).unwrap();
        assert!(allow_at >= deny_end);
        assert_eq!(profile.matches("(allow file-read*\n").count(), 1);
        assert_eq!(
            profile
                .matches(&format!("(subpath \"{}\")", canon_home.display()))
                .count(),
            1
        );
        for ancestor in [
            &home,
            &home.join(".local"),
            &home.join(".local/state"),
            &home.join(".local/state/workspaces"),
        ] {
            let canon = fs::canonicalize(ancestor).unwrap();
            assert!(
                profile.contains(&format!("  (literal \"{}\")\n", canon.display())),
                "missing metadata literal for {}",
                canon.display()
            );
        }
    }

    #[test]
    fn account_caches_are_private_reusable_and_reject_unsafe_paths() {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let primary = root.join("primary");
        let routed = root.join("routed");
        for account in [&primary, &routed] {
            fs::create_dir(account).unwrap();
            fs::set_permissions(account, fs::Permissions::from_mode(0o711)).unwrap();
        }
        assert_eq!(verify_cache_root(&root, uid).unwrap(), root);
        verify_cache_account(&primary, uid).unwrap();
        provision_cache_account(&primary, uid).unwrap();
        fs::write(primary.join("cargo/reused"), "cache").unwrap();
        provision_cache_account(&primary, uid).unwrap();
        assert_eq!(
            fs::read_to_string(primary.join("cargo/reused")).unwrap(),
            "cache"
        );
        assert!(!routed.join("cargo").exists());
        assert!(verify_cache_account(&primary, uid ^ 1).is_err());

        let gomodcache = primary.join("gomodcache");
        for mode in [0o755, 0o750, 0o711] {
            fs::set_permissions(&gomodcache, fs::Permissions::from_mode(mode)).unwrap();
            verify_cache_account(&primary, uid).unwrap();
            assert_eq!(fs::metadata(&gomodcache).unwrap().mode() & 0o7777, mode);
            provision_cache_account(&primary, uid).unwrap();
            assert_eq!(fs::metadata(&gomodcache).unwrap().mode() & 0o7777, 0o700);
        }
        for mode in [0o775, 0o777] {
            fs::set_permissions(&gomodcache, fs::Permissions::from_mode(mode)).unwrap();
            assert!(verify_cache_account(&primary, uid).is_err());
            assert!(provision_cache_account(&primary, uid).is_err());
            assert_eq!(fs::metadata(&gomodcache).unwrap().mode() & 0o7777, mode);
        }
        fs::set_permissions(&gomodcache, fs::Permissions::from_mode(0o700)).unwrap();
        let meta = fs::symlink_metadata(&gomodcache).unwrap();
        assert!(verify_toolchain_cache(&gomodcache, &meta, uid ^ 1).is_err());

        fs::set_permissions(&primary, fs::Permissions::from_mode(0o731)).unwrap();
        assert!(verify_cache_account(&primary, uid).is_err());
        fs::set_permissions(&primary, fs::Permissions::from_mode(0o711)).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(verify_cache_root(&root, uid).is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        let alias = root.join("alias");
        symlink(&routed, &alias).unwrap();
        assert!(verify_cache_root(&alias, uid).is_err());
        assert!(verify_cache_root(&alias.join("nested"), uid).is_err());
        assert!(verify_cache_account(&alias, uid).is_err());
        fs::rename(primary.join("cargo"), primary.join("saved")).unwrap();
        symlink(&routed, primary.join("cargo")).unwrap();
        assert!(verify_cache_account(&primary, uid).is_err());
        assert!(provision_cache_account(&primary, uid).is_err());
        assert_eq!(fs::metadata(&routed).unwrap().mode() & 0o7777, 0o711);
    }

    #[test]
    fn rejects_injection_relative_traversal_and_root_paths_table() {
        let bad_paths = [
            ("empty", ""),
            ("relative", "relative/workspace"),
            ("dot_relative", "./workspace"),
            ("root", "/"),
            ("root_slashes", "///"),
            ("parent_traversal", "/tmp/a/../b"),
            ("double_quote_injection", "/tmp/ws\" (allow default) \""),
            ("backslash_injection", "/tmp/ws\\evil"),
            (
                "newline_injection",
                "/tmp/ws\n(allow file-write* (subpath \"/\"))",
            ),
            ("carriage_return", "/tmp/ws\rx"),
            ("nul_byte", "/tmp/ws\0x"),
            ("tab_control", "/tmp/ws\tx"),
        ];

        for (label, bad) in bad_paths {
            let p = PathBuf::from(bad);
            let cases = [
                ("workspace_path", SandboxPolicy::new(&p, "/tmp/valid-tmp")),
                ("tmpdir", SandboxPolicy::new("/tmp/valid-ws", &p)),
                (
                    "session_dir",
                    SandboxPolicy::new("/tmp/valid-ws", "/tmp/valid-tmp").with_session_dir(&p),
                ),
                (
                    "extra_write_paths",
                    SandboxPolicy::new("/tmp/valid-ws", "/tmp/valid-tmp").with_extra_write_path(&p),
                ),
                (
                    "deny_read_paths",
                    SandboxPolicy::new("/tmp/valid-ws", "/tmp/valid-tmp").with_deny_read_path(&p),
                ),
                (
                    "allowed_unix_sockets",
                    SandboxPolicy::new("/tmp/valid-ws", "/tmp/valid-tmp")
                        .with_allowed_unix_socket(&p),
                ),
            ];
            for (field, policy) in cases {
                assert!(
                    matches!(
                        render_seatbelt_profile(&policy),
                        Err(RuntimeError::InvalidConfig { .. })
                    ),
                    "expected InvalidConfig for case {label} in {field}"
                );
            }
        }
    }
}
