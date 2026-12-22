//! Fast deterministic SHA-256 dependency manifest hashing without walking `node_modules`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{GitError, GitResult};
use crate::path_guard::canonicalize_existing_root;

/// Default strict upper bound (32 MiB) per hashed manifest file to prevent OOM.
pub const DEFAULT_MAX_MANIFEST_FILE_BYTES: u64 = 32 * 1024 * 1024;

const MANIFEST_DOMAIN_TAG: &[u8] = b"foreman-dependency-manifest-v1\0";

const PACKAGE_JSON_DEPENDENCY_KEYS: &[&str] = &[
    "bundleDependencies",
    "bundledDependencies",
    "dependencies",
    "devDependencies",
    "engines",
    "optionalDependencies",
    "overrides",
    "packageManager",
    "patchedDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "pnpm",
    "resolutions",
    "workspaces",
];

/// Supported JavaScript lockfile format detected at the workspace root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockfileKind {
    Pnpm,
    Npm,
    Yarn,
}

impl LockfileKind {
    /// Returns the lockfile filename associated with this kind.
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm-lock.yaml",
            Self::Npm => "package-lock.json",
            Self::Yarn => "yarn.lock",
        }
    }
}

/// Environment salt included in the dependency manifest hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEnvSalt {
    pub os: String,
    pub arch: String,
    pub node_version: String,
}

impl ManifestEnvSalt {
    /// Creates an explicit environment salt.
    pub fn new(
        os: impl Into<String>,
        arch: impl Into<String>,
        node_version: impl Into<String>,
    ) -> Self {
        Self {
            os: os.into(),
            arch: arch.into(),
            node_version: node_version.into(),
        }
    }

    /// Builds a salt for the current OS and CPU architecture with `node_version`.
    pub fn current_platform(node_version: impl Into<String>) -> Self {
        Self::new(std::env::consts::OS, std::env::consts::ARCH, node_version)
    }
}

/// Deterministic dependency manifest digest computed from root manifest files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestHash {
    /// Lowercase 64-character SHA-256 hex digest.
    pub sha256: String,
    /// Detected lockfile format.
    pub lockfile_kind: LockfileKind,
    /// Relative paths of all files hashed, in deterministic order.
    pub included_files: Vec<String>,
}

/// Computes a deterministic SHA-256 hash over the workspace's dependency manifest
/// inputs using [`DEFAULT_MAX_MANIFEST_FILE_BYTES`] as the per-file size limit.
///
/// Inspects only root manifest files (`pnpm-lock.yaml` / `package-lock.json` /
/// `yarn.lock`, `package.json`, `pnpm-workspace.yaml`, `.node-version`, `.nvmrc`)
/// and never walks `node_modules` or package stores.
pub fn compute_dependency_manifest_hash(
    workspace_root: &Path,
    env_salt: &ManifestEnvSalt,
) -> GitResult<ManifestHash> {
    compute_dependency_manifest_hash_with_limit(
        workspace_root,
        env_salt,
        DEFAULT_MAX_MANIFEST_FILE_BYTES,
    )
}

/// Same as [`compute_dependency_manifest_hash`] with an explicit per-file byte limit.
pub fn compute_dependency_manifest_hash_with_limit(
    workspace_root: &Path,
    env_salt: &ManifestEnvSalt,
    max_file_bytes: u64,
) -> GitResult<ManifestHash> {
    let canon_root = canonicalize_existing_root(workspace_root)?;

    let mut hasher = Sha256::new();
    hasher.update(MANIFEST_DOMAIN_TAG);
    feed_length_prefixed(&mut hasher, env_salt.os.as_bytes());
    feed_length_prefixed(&mut hasher, env_salt.arch.as_bytes());
    feed_length_prefixed(&mut hasher, env_salt.node_version.as_bytes());

    let mut included_files = Vec::new();

    let lockfile_candidates = [LockfileKind::Pnpm, LockfileKind::Npm, LockfileKind::Yarn];
    let mut detected_lockfile = None;
    for kind in lockfile_candidates {
        let name = kind.file_name();
        if let Some(bytes) = read_bounded_workspace_file(&canon_root, name, max_file_bytes)? {
            feed_named_blob(&mut hasher, name, &bytes);
            included_files.push(name.to_string());
            detected_lockfile = Some(kind);
            break;
        }
    }

    let Some(lockfile_kind) = detected_lockfile else {
        return Err(GitError::LockfileNotFound {
            workspace_root: workspace_root.to_path_buf(),
        });
    };

    if let Some(pkg_bytes) =
        read_bounded_workspace_file(&canon_root, "package.json", max_file_bytes)?
    {
        let canonical_pkg =
            canonicalize_package_json(&canon_root.join("package.json"), &pkg_bytes)?;
        feed_named_blob(&mut hasher, "package.json", &canonical_pkg);
        included_files.push("package.json".to_string());
    }

    for optional_name in ["pnpm-workspace.yaml", ".node-version", ".nvmrc"] {
        if let Some(bytes) =
            read_bounded_workspace_file(&canon_root, optional_name, max_file_bytes)?
        {
            feed_named_blob(&mut hasher, optional_name, &bytes);
            included_files.push(optional_name.to_string());
        }
    }

    Ok(ManifestHash {
        sha256: format!("{:x}", hasher.finalize()),
        lockfile_kind,
        included_files,
    })
}

fn read_bounded_workspace_file(
    canon_root: &Path,
    file_name: &str,
    max_file_bytes: u64,
) -> GitResult<Option<Vec<u8>>> {
    let candidate = canon_root.join(file_name);
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(GitError::io_path(candidate, source)),
    };

    let open_path: PathBuf = if meta.file_type().is_symlink() {
        let resolved = fs::canonicalize(&candidate).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                GitError::SymlinkNotAllowed {
                    path: candidate.clone(),
                }
            } else {
                GitError::io_path(&candidate, err)
            }
        })?;
        if !resolved.starts_with(canon_root) {
            return Err(GitError::PathEscape {
                root: canon_root.to_path_buf(),
                path: candidate,
            });
        }
        resolved
    } else {
        candidate.clone()
    };

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&open_path)
        .map_err(|source| {
            if source.raw_os_error() == Some(libc::ELOOP) {
                GitError::SymlinkNotAllowed {
                    path: open_path.clone(),
                }
            } else {
                GitError::io_path(&open_path, source)
            }
        })?;

    let file_meta = file
        .metadata()
        .map_err(|source| GitError::io_path(&open_path, source))?;
    if !file_meta.is_file() {
        return Err(GitError::io_path(
            open_path,
            std::io::Error::new(
                ErrorKind::InvalidInput,
                "manifest input must be a regular file",
            ),
        ));
    }
    if file_meta.len() > max_file_bytes {
        return Err(GitError::ManifestFileTooLarge {
            path: candidate,
            max_bytes: max_file_bytes,
            actual_bytes: file_meta.len(),
        });
    }

    let limit = max_file_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(file_meta.len().min(64 * 1024) as usize);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|source| GitError::io_path(open_path, source))?;
    if buf.len() as u64 > max_file_bytes {
        return Err(GitError::ManifestFileTooLarge {
            path: candidate,
            max_bytes: max_file_bytes,
            actual_bytes: buf.len() as u64,
        });
    }

    Ok(Some(buf))
}

fn canonicalize_package_json(path: &Path, raw: &[u8]) -> GitResult<Vec<u8>> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|source| GitError::InvalidManifestJson {
            path: path.to_path_buf(),
            source,
        })?;

    // `serde_json` uses `BTreeMap` for `Value::Object` (`preserve_order` is disabled
    // workspace-wide), so parsed objects are already recursively key-sorted.
    let serialized = match value {
        Value::Object(mut map) => {
            let filtered: BTreeMap<&str, Value> = PACKAGE_JSON_DEPENDENCY_KEYS
                .iter()
                .filter_map(|&key| map.remove(key).map(|val| (key, val)))
                .collect();
            serde_json::to_vec(&filtered)
        }
        other => serde_json::to_vec(&other),
    };
    serialized.map_err(|source| GitError::InvalidManifestJson {
        path: path.to_path_buf(),
        source,
    })
}

fn feed_named_blob(hasher: &mut Sha256, name: &str, bytes: &[u8]) {
    feed_length_prefixed(hasher, name.as_bytes());
    feed_length_prefixed(hasher, bytes);
}

fn feed_length_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn unsorted_package_json_keys_produce_identical_manifest_hashes() {
        let salt = ManifestEnvSalt::new("macos", "aarch64", "26.0.0");
        let ws_a = TempDir::new().unwrap();
        let ws_b = TempDir::new().unwrap();
        for ws in [&ws_a, &ws_b] {
            fs::write(ws.path().join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        }
        fs::write(
            ws_a.path().join("package.json"),
            r#"{"name":"app","dependencies":{"z":"1.0","a":"2.0"},"pnpm":{"overrides":{"b":"2","a":"1"}}}"#,
        )
        .unwrap();
        fs::write(
            ws_b.path().join("package.json"),
            r#"{"pnpm":{"overrides":{"a":"1","b":"2"}},"dependencies":{"a":"2.0","z":"1.0"},"description":"ignored"}"#,
        )
        .unwrap();

        let ha = compute_dependency_manifest_hash(ws_a.path(), &salt).unwrap();
        let hb = compute_dependency_manifest_hash(ws_b.path(), &salt).unwrap();
        assert_eq!(ha.sha256, hb.sha256);
    }
}
