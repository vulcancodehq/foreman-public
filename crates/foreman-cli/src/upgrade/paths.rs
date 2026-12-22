use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::cli::CliError;
use foreman_protocol::RepoSlug;
use nix::unistd::{AccessFlags, access};

pub(super) fn detect_target_from(os: &str, arch: &str) -> Result<&'static str, CliError> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        _ => Err(CliError::runtime(format!(
            "unsupported platform {os}/{arch}; native bundles are published for aarch64-apple-darwin, x86_64-unknown-linux-gnu, and aarch64-unknown-linux-gnu"
        ))),
    }
}

pub(super) fn validate_repo(raw: &str) -> Result<RepoSlug, CliError> {
    RepoSlug::parse(raw)
        .ok()
        .filter(|repo| !repo.owner().starts_with('-') && !repo.name().starts_with('-'))
        .ok_or_else(|| CliError::usage(format!(
            "invalid --repo {raw:?}: expected OWNER/NAME with [A-Za-z0-9_.-]+ segments (not '.', '..', or leading '-')"
        )))
}

pub(super) fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid_part = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !valid_part(major) || !valid_part(minor) || !valid_part(patch) {
        return None;
    }
    Some((
        major.parse().ok()?,
        minor.parse().ok()?,
        patch.parse().ok()?,
    ))
}

pub(super) fn normalize_release_flag(raw: &str) -> Result<String, CliError> {
    let stripped = raw.strip_prefix('v').unwrap_or(raw);
    if parse_semver_triple(stripped).is_none() {
        return Err(CliError::usage(format!(
            "invalid --release {raw:?}: expected semver X.Y.Z or vX.Y.Z"
        )));
    }
    Ok(stripped.to_owned())
}

pub(crate) fn validate_absolute_path(flag: &str, path: &Path) -> Result<PathBuf, CliError> {
    if path.as_os_str().is_empty() {
        return Err(CliError::usage(format!("{flag} must not be empty")));
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(CliError::usage(format!(
            "{flag} must not contain NUL bytes"
        )));
    }
    if !path.is_absolute() {
        return Err(CliError::usage(format!(
            "{flag} must be an absolute path, got {}",
            path.display()
        )));
    }
    if path.parent().is_none() {
        return Err(CliError::usage(format!(
            "{flag} must not be the filesystem root '/'"
        )));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(CliError::usage(format!(
            "{flag} must not contain '..' path components: {}",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

pub(super) fn is_safe_env_base_dir(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && path.is_absolute()
        && !path.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn infer_default_prefix(current_exe: Option<&Path>) -> PathBuf {
    if let Some(exe) = current_exe
        && exe.file_name() == Some(OsStr::new("foreman"))
        && let Some(bin_dir) = exe.parent()
        && bin_dir.file_name() == Some(OsStr::new("bin"))
        && let Some(prefix) = bin_dir.parent()
        && prefix.is_absolute()
        && prefix.parent().is_some()
    {
        return prefix.to_path_buf();
    }
    PathBuf::from("/usr/local")
}

pub(super) fn resolve_releases_dir(
    explicit: Option<&Path>,
    xdg_data_home: Option<&Path>,
    home: Option<&Path>,
) -> Result<Option<PathBuf>, CliError> {
    if let Some(path) = explicit {
        return validate_absolute_path("--releases-dir", path).map(Some);
    }
    if let Some(xdg) = xdg_data_home
        && is_safe_env_base_dir(xdg)
    {
        return Ok(Some(xdg.join("vulcancode").join("releases")));
    }
    if let Some(h) = home
        && is_safe_env_base_dir(h)
    {
        return Ok(Some(
            h.join(".local")
                .join("share")
                .join("vulcancode")
                .join("releases"),
        ));
    }
    Ok(None)
}

pub(super) fn prepend_bin_to_path(bin_dir: &Path, existing_path: &str) -> String {
    let mut parts = vec![bin_dir.as_os_str().to_os_string()];
    for entry in std::env::split_paths(existing_path) {
        if !entry.as_os_str().is_empty() && entry != bin_dir {
            parts.push(entry.into_os_string());
        }
    }
    std::env::join_paths(parts)
        .unwrap_or_else(|_| OsString::from(bin_dir))
        .to_string_lossy()
        .into_owned()
}

pub(super) fn probe_dir_or_ancestor_writable(path: &Path) -> bool {
    for dir in path.ancestors() {
        match fs::metadata(dir) {
            Ok(meta) => {
                return meta.is_dir() && access(dir, AccessFlags::W_OK | AccessFlags::X_OK).is_ok();
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}
