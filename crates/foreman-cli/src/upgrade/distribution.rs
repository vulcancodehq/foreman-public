use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use foreman_ipc::{IpcError, current_euid};

use super::archive::validate_trusted_tree;
use super::install::{copy_dir_recursive, publish_staged};
use super::paths::parse_semver_triple;
use super::{UpgradeOps, lane_pair};

pub(super) fn find_previous_distribution(
    releases_dir: &Path,
    target_version: &str,
) -> Option<PathBuf> {
    let entries = fs::read_dir(releases_dir).ok()?;
    let mut best: Option<((u64, u64, u64), PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(ver) = name.to_str() else {
            continue;
        };
        if ver == target_version {
            continue;
        }
        let Some(parsed) = parse_semver_triple(ver) else {
            continue;
        };
        let dist_dir = entry.path().join(format!("foreman-distribution-{ver}"));
        if is_valid_existing_distribution(&dist_dir) {
            match &best {
                Some((best_ver, _)) if parsed <= *best_ver => {}
                _ => best = Some((parsed, dist_dir)),
            }
        }
    }
    best.map(|(_, path)| path)
}

pub(super) fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

fn is_valid_existing_distribution(dist_dir: &Path) -> bool {
    fs::symlink_metadata(dist_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        && is_regular_non_symlink_file(&dist_dir.join("install.mjs"))
        && is_regular_non_symlink_file(&dist_dir.join("release.json"))
}

pub(super) fn extract_distribution_to_releases(
    ops: &dyn UpgradeOps,
    dist_archive: &Path,
    releases_dir: &Path,
    version: &str,
    force: bool,
) -> Result<(PathBuf, &'static str), String> {
    let version_dir = releases_dir.join(version);
    let dist_name = format!("foreman-distribution-{version}");
    let dist_root = version_dir.join(&dist_name);

    match fs::symlink_metadata(&dist_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink at distribution path {}",
                    dist_root.display()
                ));
            }
            if !force && is_valid_existing_distribution(&dist_root) {
                return Ok((dist_root, "reused"));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "unable to stat distribution path {}: {err}",
                dist_root.display()
            ));
        }
    }

    fs::create_dir_all(&version_dir)
        .map_err(|e| format!("failed to create {}: {e}", version_dir.display()))?;
    let stage = super::install::stage_in(&version_dir)?;
    ops.extract_tar(dist_archive, stage.path())?;

    let staged_dist = stage.path().join(&dist_name);
    if !fs::symlink_metadata(&staged_dist)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return Err(format!(
            "extracted distribution missing expected directory {}",
            staged_dist.display()
        ));
    }
    validate_trusted_tree(&staged_dist)?;
    publish_staged(&staged_dist, &dist_root)?;
    Ok((dist_root, "ok"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseDirMode {
    Inspect,
    Prepare,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleasePresence {
    Missing,
    Present,
}

/// Validates the version path and existing distribution before anything from it may run.
pub(super) fn trusted_release(
    releases: &Path,
    version: &str,
    mode: ReleaseDirMode,
) -> Result<ReleasePresence, String> {
    let version_dir = releases.join(version);
    let dist = lane_pair::release_root(releases, version);
    let fix = |e: String| {
        format!(
            "{e}; fix: make every directory down to {} and everything in it owned by you or root and writable only by its owner",
            version_dir.display()
        )
    };
    match foreman_ipc::open_trusted_dir_chain(&version_dir, Some(current_euid())) {
        Err(IpcError::IoPath { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            if mode == ReleaseDirMode::Inspect {
                return Ok(ReleasePresence::Missing);
            }
            foreman_ipc::ensure_trusted_runtime_dir(&version_dir, 0o700, None).map(drop)
        }
        res => res.map(drop),
    }
    .map_err(|e| fix(e.to_string()))?;
    match fs::symlink_metadata(&dist) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReleasePresence::Missing),
        _ => validate_trusted_tree(&dist)
            .map(|()| ReleasePresence::Present)
            .map_err(fix),
    }
}

/// Copies the verified distribution at `src` to `<lane_releases>/<version>/`, which lane accounts
/// can read. Every directory from `/` down must be owned by you or root and writable only by its
/// owner, so no other account can change what the lanes run.
pub(super) fn share_distribution(
    src: &Path,
    lane_releases: &Path,
    version: &str,
) -> Result<PathBuf, String> {
    let version_dir = lane_releases.join(version);
    foreman_ipc::ensure_traversable_dir_tree(&version_dir)
        .and_then(|()| foreman_ipc::open_trusted_dir_chain(&version_dir, Some(current_euid())))
        .map_err(|e| format!("{e}; fix: make every directory down to {} owned by you or root and writable only by its owner", version_dir.display()))?;
    let dest = lane_pair::release_root(lane_releases, version);
    let stage = super::install::stage_in(&version_dir)?;
    let staged = stage.path().join("release");
    copy_dir_recursive(src, &staged)?;
    publish_staged(&staged, &dest)?;
    Ok(dest)
}
