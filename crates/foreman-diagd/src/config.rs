use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::{
    TrustedFilePolicy, build_uid_role_map, map_trusted_file_error, read_trusted_json,
};
use foreman_protocol::{DIAG_SOCKET, PeerRole};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::peer::{PeerMapError, UidRoleMap, resolve_username_uid};

pub const SYSTEM_CONFIG_PATH: &str = "/etc/foreman/diagd.json";
pub const DEFAULT_QA_USER: &str = "vulcan-qa";
pub const DEFAULT_DIAG_USER: &str = "foreman-diagnostic";
pub const DEFAULT_STATE_ROOT: &str = "/var/lib/foreman-diagnostic";
pub const HOMEBREW_SHIM_PATH: &str = "/opt/homebrew/share/foreman/scripts/qa/capture-shim.mjs";
pub const DEFAULT_SHIM_PATH: &str = "/usr/local/share/foreman/scripts/qa/capture-shim.mjs";
const CAPTURE_SHIM_SHARE_REL: &str = "share/foreman/scripts/qa/capture-shim.mjs";
pub const DEFAULT_NODE_BINARY: &str = "node";
pub(crate) const PLAYWRIGHT_INSTALL_ROOT: &str = "/Library/ForemanQA";

/// Resolves the default `capture-shim.mjs` path when `shim_path` is omitted from config.
///
/// Search order (never consults `std::env::current_dir()`):
/// 1. `/opt/homebrew/share/foreman/scripts/qa/capture-shim.mjs`
/// 2. `/usr/local/share/foreman/scripts/qa/capture-shim.mjs`
/// 3. `<exe_ancestor>/share/foreman/scripts/qa/capture-shim.mjs` (relative to `current_exe`)
/// 4. Deterministic fallback `/usr/local/share/foreman/scripts/qa/capture-shim.mjs`
pub fn resolve_default_shim_path() -> PathBuf {
    let exe = std::env::current_exe().ok();
    resolve_default_shim_path_with(
        &[Path::new(HOMEBREW_SHIM_PATH), Path::new(DEFAULT_SHIM_PATH)],
        exe.as_deref(),
        Path::new(DEFAULT_SHIM_PATH),
    )
}

fn resolve_default_shim_path_with(
    fixed_candidates: &[&Path],
    current_exe: Option<&Path>,
    fallback: &Path,
) -> PathBuf {
    for candidate in fixed_candidates {
        if candidate.is_file() {
            return (*candidate).to_path_buf();
        }
    }
    if let Some(exe) = current_exe {
        let mut cursor = exe
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| exe.to_path_buf());
        for _ in 0..8 {
            let candidate = cursor.join(CAPTURE_SHIM_SHARE_REL);
            if candidate.is_file() {
                return candidate;
            }
            if !cursor.pop() {
                break;
            }
        }
    }
    fallback.to_path_buf()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiagConfigLayer {
    pub socket_path: Option<PathBuf>,
    pub mirror_root: Option<PathBuf>,
    pub base_trees_root: Option<PathBuf>,
    pub workspaces_root: Option<PathBuf>,
    pub trash_root: Option<PathBuf>,
    pub seed_cache_root: Option<PathBuf>,
    pub diag_home: Option<PathBuf>,
    pub shim_path: Option<PathBuf>,
    pub node_binary: Option<PathBuf>,
    pub playwright_browsers_path: Option<PathBuf>,
    pub playwright_package_path: Option<PathBuf>,
    pub founder_user: Option<String>,
    pub qa_user: Option<String>,
    pub allowed_app_origins: Vec<String>,
    pub max_concurrent_jobs: Option<usize>,
    pub max_parallel_tabs: Option<usize>,
    pub default_timeout_secs: Option<u64>,
    pub cleanup_grace_secs: Option<u64>,
    pub node_version_salt: Option<String>,
}

#[derive(Debug, Error)]
pub enum DiagConfigError {
    #[error("failed to read diagd config {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    #[error("config path {0} failed security validation: {1}")]
    UnsafePath(PathBuf, &'static str),
    #[error("invalid JSON in diagd config {0}: {1}")]
    Json(PathBuf, #[source] serde_json::Error),
    #[error("invalid peer UID mapping: {0}")]
    PeerMap(#[from] PeerMapError),
    #[error("invalid diagd configuration: {0}")]
    Invalid(&'static str),
}

#[derive(Debug, Clone)]
pub struct DiagConfig {
    pub socket_path: PathBuf,
    pub mirror_root: PathBuf,
    pub base_trees_root: PathBuf,
    pub workspaces_root: PathBuf,
    pub trash_root: PathBuf,
    pub seed_cache_root: PathBuf,
    pub shim_path: PathBuf,
    pub node_binary: PathBuf,
    pub playwright_browsers_path: Option<PathBuf>,
    pub playwright_package_path: Option<PathBuf>,
    pub(crate) playwright_install_root: PathBuf,
    pub founder_user: Option<String>,
    pub qa_user: Option<String>,
    pub allowed_app_origins: Vec<String>,
    pub max_concurrent_jobs: usize,
    pub max_parallel_tabs: usize,
    pub default_timeout_secs: u64,
    pub cleanup_grace_secs: u64,
    pub diag_home: PathBuf,
    pub node_version_salt: String,
    pub uid_map: UidRoleMap,
    pub(crate) founder_uid: Option<u32>,
}

impl DiagConfig {
    /// Loads production configuration.
    ///
    /// Explicit `--config <path>` fails closed on `NotFound`; only the implicit default
    /// `SYSTEM_CONFIG_PATH` treats `NotFound` as defaults.
    pub fn load_production(
        override_path: Option<&Path>,
        fallback_home: &Path,
    ) -> Result<Self, DiagConfigError> {
        let explicit = override_path.is_some();
        let path = override_path.unwrap_or_else(|| Path::new(SYSTEM_CONFIG_PATH));
        let policy = TrustedFilePolicy::system(0).optional(!explicit);
        let layer: DiagConfigLayer = read_trusted_json(path, &policy)
            .map_err(|error| {
                map_trusted_file_error(
                    error,
                    DiagConfigError::Io,
                    DiagConfigError::Json,
                    DiagConfigError::UnsafePath,
                )
            })?
            .unwrap_or_default();
        Self::from_layer(layer, fallback_home)
    }

    pub fn from_layer(l: DiagConfigLayer, fallback_home: &Path) -> Result<Self, DiagConfigError> {
        let root = PathBuf::from(DEFAULT_STATE_ROOT);
        let qa_user = match l.qa_user {
            Some(ref s) if s.is_empty() => None,
            Some(s) => Some(s),
            None => match resolve_username_uid(DEFAULT_QA_USER) {
                Err(PeerMapError::UserNotFound { .. }) => None,
                _ => Some(DEFAULT_QA_USER.into()),
            },
        };
        let founder_user = l.founder_user.filter(|s| !s.is_empty());
        let founder_uid = founder_user
            .as_deref()
            .map(resolve_username_uid)
            .transpose()?;
        let mut uid_map = build_uid_role_map([(qa_user.as_deref(), PeerRole::Qa)])?;
        if let Some(uid) = founder_uid {
            uid_map.insert(uid, PeerRole::Founder)?;
        }
        let default_home = if fallback_home == Path::new("/var/empty")
            || fallback_home == Path::new("/nonexistent")
            || fallback_home.as_os_str().is_empty()
        {
            root.join("home")
        } else {
            fallback_home.to_path_buf()
        };
        Self {
            socket_path: l.socket_path.unwrap_or_else(|| DIAG_SOCKET.into()),
            mirror_root: l.mirror_root.unwrap_or_else(|| root.clone()),
            base_trees_root: l.base_trees_root.unwrap_or_else(|| root.clone()),
            workspaces_root: l.workspaces_root.unwrap_or_else(|| root.join("workspaces")),
            trash_root: l.trash_root.unwrap_or_else(|| root.join("trash")),
            seed_cache_root: l.seed_cache_root.unwrap_or_else(|| root.join("seeds")),
            shim_path: l.shim_path.unwrap_or_else(resolve_default_shim_path),
            node_binary: l.node_binary.unwrap_or_else(|| DEFAULT_NODE_BINARY.into()),
            playwright_browsers_path: l.playwright_browsers_path,
            playwright_package_path: l.playwright_package_path,
            playwright_install_root: PathBuf::from(PLAYWRIGHT_INSTALL_ROOT),
            founder_user,
            qa_user,
            allowed_app_origins: l.allowed_app_origins,
            max_concurrent_jobs: l.max_concurrent_jobs.unwrap_or(4),
            max_parallel_tabs: l.max_parallel_tabs.unwrap_or(4),
            default_timeout_secs: l.default_timeout_secs.unwrap_or(120),
            cleanup_grace_secs: l.cleanup_grace_secs.unwrap_or(5),
            diag_home: l.diag_home.unwrap_or(default_home),
            node_version_salt: l.node_version_salt.unwrap_or_else(|| "node-26".into()),
            uid_map,
            founder_uid,
        }
        .validate()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_testing(root: &Path, socket_path: PathBuf, uid_map: UidRoleMap) -> Self {
        let layer = DiagConfigLayer {
            socket_path: Some(socket_path),
            mirror_root: Some(root.to_path_buf()),
            base_trees_root: Some(root.to_path_buf()),
            workspaces_root: Some(root.join("workspaces")),
            trash_root: Some(root.join("trash")),
            seed_cache_root: Some(root.join("seeds")),
            diag_home: Some(root.join("home")),
            qa_user: Some(String::new()),
            default_timeout_secs: Some(60),
            cleanup_grace_secs: Some(2),
            ..Default::default()
        };
        let mut cfg = Self::from_layer(layer, &root.join("home")).expect("valid test config");
        cfg.uid_map = uid_map;
        cfg.playwright_install_root = root
            .canonicalize()
            .unwrap_or_else(|_| root.to_path_buf())
            .join("playwright");
        cfg
    }

    pub fn validate(self) -> Result<Self, DiagConfigError> {
        if let Some(path) = &self.playwright_package_path {
            require_playwright_package(path, self.founder_uid)?;
        }
        let ok = self.max_concurrent_jobs > 0
            && self.max_parallel_tabs > 0
            && self.default_timeout_secs > 0
            && self.cleanup_grace_secs > 0
            && !self.node_binary.as_os_str().is_empty()
            && !self.shim_path.as_os_str().is_empty()
            && !self.diag_home.as_os_str().is_empty()
            && self.workspaces_root != self.trash_root;
        ok.then_some(self)
            .ok_or(DiagConfigError::Invalid("invalid config"))
    }
}

pub(crate) fn resolve_playwright_package(
    configured: Option<&Path>,
    install_root: &Path,
    version: &str,
    founder_uid: Option<u32>,
) -> Result<Option<PathBuf>, DiagConfigError> {
    if let Some(path) = configured {
        require_playwright_package(path, founder_uid)?;
        return Ok(Some(path.to_owned()));
    }
    let path = install_root
        .join(format!("pw-{version}"))
        .join("node_modules/playwright");
    Ok(is_trusted_playwright_package(&path, founder_uid)?.then_some(path))
}

fn require_playwright_package(
    path: &Path,
    founder_uid: Option<u32>,
) -> Result<(), DiagConfigError> {
    if is_trusted_playwright_package(path, founder_uid)? {
        Ok(())
    } else {
        Err(DiagConfigError::UnsafePath(
            path.to_owned(),
            "Playwright package, manifest or entry point missing",
        ))
    }
}

fn is_trusted_playwright_package(
    path: &Path,
    founder_uid: Option<u32>,
) -> Result<bool, DiagConfigError> {
    Ok(is_trusted_playwright_path(path, true, founder_uid)?
        && is_trusted_playwright_path(&path.join("package.json"), false, founder_uid)?
        && is_trusted_playwright_path(&path.join("index.mjs"), false, founder_uid)?)
}

pub(crate) fn bundled_playwright_browsers(
    package: &Path,
    founder_uid: Option<u32>,
) -> Result<bool, DiagConfigError> {
    let Some(node_modules) = package.parent() else {
        return Ok(false);
    };
    is_trusted_playwright_path(
        &node_modules.join("playwright-core/.local-browsers"),
        true,
        founder_uid,
    )
}

fn is_trusted_playwright_path(
    path: &Path,
    directory: bool,
    founder_uid: Option<u32>,
) -> Result<bool, DiagConfigError> {
    let unsafe_path = |path: &Path| {
        DiagConfigError::UnsafePath(path.to_owned(), "untrusted Playwright package path")
    };
    if !path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(unsafe_path(path));
    }
    let euid = nix::unistd::geteuid().as_raw();
    for entry in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let is_dir = entry != path || directory;
        let metadata = match std::fs::symlink_metadata(entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(DiagConfigError::Io(entry.to_owned(), error)),
        };
        let owner = metadata.uid();
        let trusted_owner = owner == 0 || owner == euid || founder_uid == Some(owner);
        let sticky_system_ancestor = entry != path && owner == 0 && metadata.mode() & 0o1000 != 0;
        if !trusted_owner
            || (metadata.mode() & 0o022 != 0 && !sticky_system_ancestor)
            || if is_dir {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(unsafe_path(entry));
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use foreman_protocol::PeerRole;

    use crate::peer::{UidRoleMap, resolve_username_uid};

    use super::{
        CAPTURE_SHIM_SHARE_REL, DEFAULT_QA_USER, DEFAULT_SHIM_PATH, DiagConfig, DiagConfigLayer,
        PLAYWRIGHT_INSTALL_ROOT, resolve_default_shim_path_with, resolve_playwright_package,
    };

    fn write_file(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent dir")).expect("mkdir");
        fs::write(path, "// shim\n").expect("write shim");
    }

    #[test]
    fn default_shim_search_order_prefers_homebrew_then_usr_local_then_exe_prefix_then_fallback() {
        let tmp = TempDir::new().expect("tempdir");
        let brew = tmp
            .path()
            .join("homebrew/share/foreman/scripts/qa/capture-shim.mjs");
        let usr_local = tmp
            .path()
            .join("usr-local/share/foreman/scripts/qa/capture-shim.mjs");
        let prefix = tmp.path().join("custom-prefix");
        let exe = prefix.join("bin/foreman-diagd");
        let exe_shim = prefix.join(CAPTURE_SHIM_SHARE_REL);
        let fallback = Path::new(DEFAULT_SHIM_PATH);

        assert_eq!(
            resolve_default_shim_path_with(&[&brew, &usr_local], Some(&exe), fallback),
            PathBuf::from(DEFAULT_SHIM_PATH)
        );

        write_file(&exe_shim);
        assert_eq!(
            resolve_default_shim_path_with(&[&brew, &usr_local], Some(&exe), fallback),
            exe_shim
        );

        write_file(&usr_local);
        assert_eq!(
            resolve_default_shim_path_with(&[&brew, &usr_local], Some(&exe), fallback),
            usr_local
        );

        write_file(&brew);
        assert_eq!(
            resolve_default_shim_path_with(&[&brew, &usr_local], Some(&exe), fallback),
            brew
        );
    }

    #[test]
    fn default_shim_resolution_never_consults_untrusted_cwd() {
        let tmp = TempDir::new().expect("tempdir");
        let missing_brew = tmp.path().join("missing-brew/capture-shim.mjs");
        let missing_usr = tmp.path().join("missing-usr/capture-shim.mjs");
        let unrelated_exe = tmp.path().join("isolated/bin/foreman-diagd");
        let fallback = Path::new(DEFAULT_SHIM_PATH);

        if let Ok(cwd) = std::env::current_dir() {
            assert!(
                !cwd.join("scripts/qa/capture-shim.mjs")
                    .eq(&resolve_default_shim_path_with(
                        &[&missing_brew, &missing_usr],
                        Some(&unrelated_exe),
                        fallback,
                    )),
                "must never fall back to CWD scripts/qa/capture-shim.mjs"
            );
        }
        assert_eq!(
            resolve_default_shim_path_with(
                &[&missing_brew, &missing_usr],
                Some(&unrelated_exe),
                fallback,
            ),
            PathBuf::from(DEFAULT_SHIM_PATH)
        );
    }

    #[test]
    fn explicit_shim_path_override_is_preserved() {
        let tmp = TempDir::new().expect("tempdir");
        let explicit = PathBuf::from("/opt/custom/capture-shim.mjs");
        let layer = DiagConfigLayer {
            shim_path: Some(explicit.clone()),
            qa_user: Some(String::new()),
            ..Default::default()
        };
        let cfg = DiagConfig::from_layer(layer, tmp.path()).expect("valid config");
        assert_eq!(cfg.shim_path, explicit);
    }

    #[test]
    fn a_host_without_visual_qa_needs_no_qa_account() {
        let tmp = TempDir::new().unwrap();
        for json in [r#"{ "qa_user": "" }"#, "{}"] {
            let layer = serde_json::from_str(json).unwrap();
            let config = DiagConfig::from_layer(layer, tmp.path()).unwrap();
            let account = resolve_username_uid(DEFAULT_QA_USER).ok();
            let expected = account.filter(|_| json == "{}");
            assert_eq!(config.qa_user.is_some(), expected.is_some(), "{json}");
            if let Some(uid) = expected {
                assert_eq!(config.uid_map.resolve(uid), Some(PeerRole::Qa));
            }
        }
        let layer = serde_json::from_str(r#"{ "qa_user": "no-such-qa-account" }"#).unwrap();
        assert!(DiagConfig::from_layer(layer, tmp.path()).is_err());
    }

    #[test]
    fn playwright_install_root_defaults_to_host_or_canonical_test_root() {
        let tmp = TempDir::new().unwrap();
        let layer = DiagConfigLayer {
            qa_user: Some(String::new()),
            ..Default::default()
        };
        let production = DiagConfig::from_layer(layer, tmp.path()).unwrap();
        assert_eq!(
            production.playwright_install_root,
            Path::new(PLAYWRIGHT_INSTALL_ROOT)
        );

        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&root, &alias).unwrap();
        let test = DiagConfig::for_testing(&alias, alias.join("diag.sock"), UidRoleMap::new());
        assert_eq!(
            test.playwright_install_root,
            root.canonicalize().unwrap().join("playwright")
        );
    }

    #[test]
    fn playwright_discovery_accepts_only_trusted_packages() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let node_modules = root.join("pw-1.52.0/node_modules");
        let package = node_modules.join("playwright");
        let discover = || resolve_playwright_package(None, &root, "1.52.0", None);
        assert_eq!(discover().unwrap(), None);
        write_file(&package.join("package.json"));
        write_file(&package.join("index.mjs"));
        assert_eq!(discover().unwrap().as_deref(), Some(package.as_path()));
        for (path, mode) in [
            (&package, 0o775),
            (&package, 0o757),
            (&node_modules, 0o775),
            (&package.join("index.mjs"), 0o666),
        ] {
            let previous = fs::metadata(path).unwrap().permissions();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(discover().is_err(), "{} {mode:o}", path.display());
            fs::set_permissions(path, previous).unwrap();
        }
        fs::rename(&package, node_modules.join("other")).unwrap();
        symlink("other", &package).unwrap();
        assert!(discover().is_err());
        assert!(resolve_playwright_package(Some(&package), &root, "1.52.0", None).is_err());
    }
}
