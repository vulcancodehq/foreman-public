use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::config::{
    TrustedFileError, TrustedFilePolicy, open_subdir_nofollow, read_regular_file_at_nofollow,
    read_trusted_bytes, read_user_config_bytes, replace_user_config_0600,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{
    LeftoverRoleKey, MAX_PAIR_CONFIG_BYTES, PairConfigError, REPO_CONFIG_REL, RepoConfig,
    parse_config,
};

/// Reads a typed sidecar config and reports retired keys present in it, including null values.
pub fn read_config_with_leftover_keys<T: DeserializeOwned>(
    path: &Path,
    policy: &TrustedFilePolicy<'_>,
    keys: &[&str],
) -> Result<Option<(T, Vec<LeftoverRoleKey>)>, TrustedFileError> {
    let Some(bytes) = read_trusted_bytes(path, policy)? else {
        return Ok(None);
    };
    let invalid = |source| TrustedFileError::Json {
        path: path.to_owned(),
        source,
    };
    let layer = serde_json::from_slice(&bytes).map_err(invalid)?;
    let present: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    let leftovers = keys
        .iter()
        .filter(|&&key| present.get(key).is_some())
        .map(|&key| LeftoverRoleKey {
            path: path.display().to_string(),
            key: key.to_owned(),
        })
        .collect();
    Ok(Some((layer, leftovers)))
}

pub fn read_system_config_readonly(
    path: &Path,
    owner_uid: u32,
) -> Result<Option<Map<String, Value>>, PairConfigError> {
    let policy = TrustedFilePolicy::system(owner_uid)
        .allow_root_owner(true)
        .optional(true)
        .max_bytes(MAX_PAIR_CONFIG_BYTES);
    read_trusted_bytes(path, &policy)
        .map_err(|source| PairConfigError::UntrustedSystem {
            path: path.to_owned(),
            source,
        })?
        .map(|bytes| parse_config(&path.to_string_lossy(), &bytes))
        .transpose()
}

pub fn user_config_path(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<Option<PathBuf>, PairConfigError> {
    let (base, rel, var) = match xdg.filter(|value| !value.is_empty()) {
        Some(base) => (base, "pair/config.json", "XDG_CONFIG_HOME"),
        None => match home.filter(|value| !value.is_empty()) {
            Some(base) => (base, ".config/pair/config.json", "HOME"),
            None => return Ok(None),
        },
    };
    let base = Path::new(base);
    if !base.is_absolute() {
        return Err(PairConfigError::invalid(var, "must be an absolute path"));
    }
    let path = base.join(rel);
    user_target(&path)?;
    Ok(Some(path))
}

/// Reads a config owned by the effective user with write access reserved to its owner.
pub fn read_user_config(path: &Path) -> Result<Option<Map<String, Value>>, PairConfigError> {
    let target = user_target(path)?;
    parse_read(
        &target,
        read_user_config_bytes(&target, MAX_PAIR_CONFIG_BYTES),
    )
}

/// Opens `.pair.json` relative to the repository directory, refusing symlinks at the file itself.
pub fn read_repo_config(repo: &Path) -> Result<Option<RepoConfig>, PairConfigError> {
    let path = repo.join(REPO_CONFIG_REL);
    let target = absolute_target(&path)?;
    let parent = target.parent().ok_or_else(|| {
        PairConfigError::invalid(
            target.display().to_string(),
            "config path requires a parent",
        )
    })?;
    let bytes = open_subdir_nofollow(parent, &[]).and_then(|dir| {
        read_regular_file_at_nofollow(&dir, REPO_CONFIG_REL, &target, MAX_PAIR_CONFIG_BYTES)
    });
    let values = parse_read(&target, bytes.map(Some))?;
    Ok(values.map(|values| RepoConfig { path, values }))
}

fn absolute_target(path: &Path) -> Result<PathBuf, PairConfigError> {
    let bytes = path.as_os_str().as_bytes();
    if matches!(
        bytes.rsplit(|&b| b == b'/').next(),
        None | Some(b"" | b"." | b"..")
    ) || bytes.contains(&0)
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err(PairConfigError::invalid(
            path.display().to_string(),
            "config path requires a filename and forbids NUL and '..'",
        ));
    }
    let absolute = std::path::absolute(path).map_err(|source| PairConfigError::Io {
        path: path.to_owned(),
        source,
    })?;
    if cfg!(target_os = "macos")
        && ["/etc", "/tmp", "/var"]
            .iter()
            .any(|dir| absolute.starts_with(dir))
        && let Ok(relative) = absolute.strip_prefix("/")
    {
        return Ok(Path::new("/private").join(relative));
    }
    Ok(absolute)
}

fn user_target(path: &Path) -> Result<PathBuf, PairConfigError> {
    let absolute = absolute_target(path)?;
    let system = if cfg!(target_os = "macos") {
        let lower = absolute.as_os_str().as_bytes().to_ascii_lowercase();
        let normalized = Path::new(OsStr::from_bytes(&lower));
        normalized.starts_with("/etc/pair") || normalized.starts_with("/private/etc/pair")
    } else {
        absolute.starts_with("/etc/pair")
    };
    if system {
        return Err(PairConfigError::invalid(
            path.display().to_string(),
            "user config must stay outside the read-only system config directory",
        ));
    }
    Ok(absolute)
}

fn parse_read(
    path: &Path,
    bytes: Result<Option<Vec<u8>>, TrustedFileError>,
) -> Result<Option<Map<String, Value>>, PairConfigError> {
    let invalid = |reason| PairConfigError::invalid(path.display().to_string(), reason);
    let source = match bytes {
        Ok(Some(bytes)) => return parse_config(&path.display().to_string(), &bytes).map(Some),
        Ok(None) => return Ok(None),
        Err(TrustedFileError::NotRegularFile { .. }) => {
            return Err(invalid("config must be a regular file"));
        }
        Err(TrustedFileError::WrongOwner { .. } | TrustedFileError::UnsafeMode { .. }) => {
            return Err(invalid("untrusted user config owner or permissions"));
        }
        Err(TrustedFileError::InvalidSize { .. }) => {
            return Err(invalid("Pair config exceeds maximum size"));
        }
        Err(TrustedFileError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(TrustedFileError::Io { source, .. }) => source,
        Err(error) => io::Error::other(error),
    };
    Err(PairConfigError::Io {
        path: path.to_owned(),
        source,
    })
}

/// Publishes a fresh `0600` config inode within the pinned parent directory.
pub fn write_user_config_atomic_0600(
    path: &Path,
    config: &Map<String, Value>,
) -> Result<(), PairConfigError> {
    let target = user_target(path)?;
    let origin = path.display().to_string();
    let mut bytes = serde_json::to_vec_pretty(config)
        .map_err(|err| PairConfigError::invalid(&origin, err.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_PAIR_CONFIG_BYTES {
        return Err(PairConfigError::invalid(
            origin,
            "Pair config exceeds maximum size",
        ));
    }
    replace_user_config_0600(&target, &bytes).map_err(|source| PairConfigError::Io {
        path: path.to_owned(),
        source,
    })
}
