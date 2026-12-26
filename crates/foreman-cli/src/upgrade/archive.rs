use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use foreman_ipc::cli::CliError;
use foreman_ipc::current_euid;
use serde::Deserialize;

use super::paths::{is_safe_env_base_dir, parse_semver_triple};
use super::{LATER_BINARIES, NATIVE_BINARIES, UpgradeOps, UpgradeRun, UpgradeStep, progress};

mod checksum;

#[cfg(test)]
pub(super) use checksum::sha256_hex;
pub(super) use checksum::verify_file_sha256;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GhReleaseInfo {
    pub(super) tag_name: String,
    pub(super) is_draft: bool,
    #[serde(default)]
    pub(super) assets: Vec<GhReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct GhReleaseAsset {
    pub(super) name: String,
    #[serde(default)]
    pub(super) state: Option<String>,
    #[serde(default)]
    pub(super) size: Option<u64>,
}

impl GhReleaseAsset {
    fn is_ready(&self) -> bool {
        self.state
            .as_deref()
            .is_none_or(|state| state == "uploaded")
            && self.size != Some(0)
    }
}

pub(super) fn parse_release_tag(
    info: &GhReleaseInfo,
    requested: Option<&str>,
) -> Result<String, String> {
    if info.is_draft {
        return Err(format!("refusing draft release {}", info.tag_name));
    }
    let Some(ver) = info.tag_name.strip_prefix('v') else {
        return Err(format!(
            "invalid release tag {:?}: expected leading 'v' + X.Y.Z",
            info.tag_name
        ));
    };
    if parse_semver_triple(ver).is_none() {
        return Err(format!(
            "invalid release tag {:?}: expected vX.Y.Z semver",
            info.tag_name
        ));
    }
    if let Some(req) = requested
        && ver != req
    {
        return Err(format!(
            "resolved release tag {} does not match requested v{req}",
            info.tag_name
        ));
    }
    Ok(ver.to_owned())
}

pub(super) fn validate_tar_entries(
    entries: &[String],
    expected_top_dir: &str,
) -> Result<(), String> {
    if entries.is_empty() {
        return Err(format!("tar archive for {expected_top_dir} is empty"));
    }
    for entry in entries {
        if entry.is_empty() || entry.contains('\0') || entry.contains('\\') {
            return Err(format!("unsafe tar entry {entry:?}"));
        }
        if entry.starts_with('/') {
            return Err(format!("absolute tar entry refused: {entry:?}"));
        }
        let normalized = entry.strip_suffix('/').unwrap_or(entry);
        if normalized.is_empty() {
            return Err(format!("empty tar entry refused: {entry:?}"));
        }
        let mut segments = normalized.split('/');
        let first = segments.next().unwrap_or("");
        if first != expected_top_dir {
            return Err(format!(
                "tar entry {entry:?} escapes expected top-level directory {expected_top_dir:?}"
            ));
        }
        for seg in segments {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(format!(
                    "tar entry {entry:?} contains unsafe path component {seg:?}"
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_tar_verbose_entries(
    plain_entries: &[String],
    verbose_entries: &[String],
    expected_top_dir: &str,
) -> Result<(), String> {
    validate_tar_entries(plain_entries, expected_top_dir)?;
    if verbose_entries.len() != plain_entries.len() {
        return Err(format!(
            "tar -tzf ({}) and tar -tvzf ({}) entry counts disagree for {expected_top_dir}",
            plain_entries.len(),
            verbose_entries.len()
        ));
    }
    for (idx, line) in verbose_entries.iter().enumerate() {
        let Some(mode_token) = line.split_whitespace().next() else {
            return Err(format!(
                "empty tar -tvzf line at index {idx} for {expected_top_dir}"
            ));
        };
        let bytes = mode_token.as_bytes();
        if bytes.len() != 10
            || !matches!(bytes[0], b'-' | b'd')
            || !bytes[1..10]
                .iter()
                .all(|b| matches!(b, b'-' | b'r' | b'w' | b'x'))
        {
            return Err(format!(
                "unsafe tar entry type or mode {mode_token:?} for {:?}",
                plain_entries[idx]
            ));
        }
    }
    Ok(())
}

/// Checks `root` and everything under it without following links: no symlink, special file,
/// hard link or setuid/setgid mode, and nothing another account can change.
pub(super) fn validate_trusted_tree(root: &Path) -> Result<(), String> {
    validate_tree_owner(root, current_euid())
}

pub(super) fn validate_tree_owner(root: &Path, owner: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(root)
        .map_err(|e| format!("unable to stat {}: {e}", root.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink in bundle: {}", root.display()));
    }
    if (meta.uid() != owner && meta.uid() != 0) || (meta.mode() & 0o022) != 0 {
        return Err(format!(
            "refusing an entry another account can change (owner {}, mode {:04o}): {}",
            meta.uid(),
            meta.mode() & 0o7777,
            root.display()
        ));
    }
    if (meta.mode() & 0o6000) != 0 {
        return Err(format!(
            "refusing special setuid/setgid mode {:04o} in bundle: {}",
            meta.mode() & 0o7777,
            root.display()
        ));
    }
    if meta.file_type().is_file() {
        if meta.nlink() > 1 {
            return Err(format!(
                "refusing hardlinked file (nlink={}) in bundle: {}",
                meta.nlink(),
                root.display()
            ));
        }
        return Ok(());
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "refusing non-regular entry in bundle: {}",
            root.display()
        ));
    }
    for entry in fs::read_dir(root)
        .map_err(|e| format!("unable to read directory {}: {e}", root.display()))?
    {
        let entry = entry.map_err(|e| format!("unable to iterate {}: {e}", root.display()))?;
        validate_tree_owner(&entry.path(), owner)?;
    }
    Ok(())
}

pub(super) fn verify_extracted_native_bundle(bundle_root: &Path) -> Result<(), String> {
    verify_native_owner(bundle_root, current_euid())
}

/// Whether the bundle is from a release that predates `binary`.
fn is_absent_later_binary(bin_dir: &Path, binary: &str) -> bool {
    LATER_BINARIES.contains(&binary)
        && matches!(
            fs::symlink_metadata(bin_dir.join(binary)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
}

pub(super) fn verify_native_owner(bundle_root: &Path, owner: u32) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(bundle_root).map_err(|e| {
        format!(
            "missing extracted native bundle {}: {e}",
            bundle_root.display()
        )
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "extracted native bundle {} must be a real directory",
            bundle_root.display()
        ));
    }
    validate_tree_owner(bundle_root, owner)?;

    let bin_dir = bundle_root.join("bin");
    for bin in NATIVE_BINARIES {
        let p = bin_dir.join(bin);
        if is_absent_later_binary(&bin_dir, bin) {
            continue;
        }
        let meta = fs::symlink_metadata(&p)
            .map_err(|e| format!("missing required binary {bin} in native bundle: {e}"))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "bundle binary {} must be a regular non-symlink file",
                p.display()
            ));
        }
    }
    let share_dir = bundle_root.join("share").join("foreman");
    let share_meta = fs::symlink_metadata(&share_dir).map_err(|e| {
        format!(
            "missing share/foreman directory in native bundle ({}): {e}",
            share_dir.display()
        )
    })?;
    if share_meta.file_type().is_symlink() || !share_meta.file_type().is_dir() {
        return Err(format!(
            "bundle share/foreman {} must be a real directory",
            share_dir.display()
        ));
    }
    Ok(())
}

pub(super) struct ReleaseAssets<'a> {
    pub(super) native: ArchiveAsset,
    pub(super) distribution: ArchiveAsset,
    release: &'a GhReleaseInfo,
    version: &'a str,
}

pub(super) struct ArchiveAsset {
    pub(super) top: String,
    pub(super) tarball: String,
    pub(super) checksum: String,
}

impl ArchiveAsset {
    fn new(top: String) -> Self {
        Self {
            tarball: format!("{top}.tar.gz"),
            checksum: format!("{top}.tar.gz.sha256"),
            top,
        }
    }
}

impl<'a> ReleaseAssets<'a> {
    pub(super) fn new(release: &'a GhReleaseInfo, version: &'a str, target: &str) -> Self {
        Self {
            native: ArchiveAsset::new(format!("foreman-{version}-{target}")),
            distribution: ArchiveAsset::new(format!("foreman-distribution-{version}")),
            release,
            version,
        }
    }

    pub(super) fn fetch(
        &self,
        run: &UpgradeRun<'_>,
        stage: &Path,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<Archives, CliError> {
        self.fetch_archives(run, stage, &[&self.native, &self.distribution], steps)?;
        Ok(Archives {
            native: stage.join(&self.native.tarball),
            distribution: stage.join(&self.distribution.tarball),
        })
    }

    pub(super) fn fetch_distribution(
        &self,
        run: &UpgradeRun<'_>,
        stage: &Path,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<PathBuf, CliError> {
        self.fetch_archives(run, stage, &[&self.distribution], steps)?;
        Ok(stage.join(&self.distribution.tarball))
    }

    fn fetch_archives(
        &self,
        run: &UpgradeRun<'_>,
        stage: &Path,
        archives: &[&ArchiveAsset],
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(), CliError> {
        let version = self.version;
        let names = archives
            .iter()
            .flat_map(|archive| [archive.tarball.as_str(), archive.checksum.as_str()])
            .collect::<Vec<_>>();
        require_ready(self.release, version, &names)?;
        progress(
            run.rpc.json,
            &format!("Downloading v{version} release assets from {}...", run.repo),
        );
        run.ops
            .download_release_assets(run.repo.as_str(), version, &names, stage)
            .map_err(|e| CliError::runtime(format!("failed to download release assets: {e}")))?;
        for name in &names {
            if !super::distribution::is_regular_non_symlink_file(&stage.join(name)) {
                return Err(CliError::runtime(format!(
                    "downloaded release asset {name} is missing from staging directory"
                )));
            }
        }
        steps.push(UpgradeStep::new(
            "download",
            "ok",
            format!(
                "downloaded {} assets for v{version} ({})",
                names.len(),
                run.target
            ),
        ));
        progress(run.rpc.json, "Verifying SHA-256 checksums...");
        let mut digests = Vec::new();
        for archive in archives {
            let digest = verify_file_sha256(
                &stage.join(&archive.tarball),
                &stage.join(&archive.checksum),
                &archive.tarball,
            )
            .map_err(CliError::runtime)?;
            digests.push(format!("{}={}", archive.tarball, &digest[..12]));
        }
        steps.push(UpgradeStep::new(
            "verify-checksums",
            "ok",
            digests.join(" "),
        ));

        progress(run.rpc.json, "Inspecting archive layouts and modes...");
        let mut entries = 0;
        for archive in archives {
            entries += verify_archive(
                run.ops,
                &stage.join(&archive.tarball),
                &archive.top,
                &archive.tarball,
            )?;
        }
        steps.push(UpgradeStep::new(
            "verify-archives",
            "ok",
            format!(
                "verified {entries} tar entries across {} archives",
                archives.len()
            ),
        ));
        Ok(())
    }
}

fn require_ready(release: &GhReleaseInfo, version: &str, names: &[&str]) -> Result<(), CliError> {
    let unavailable = names
        .iter()
        .copied()
        .filter(|name| {
            !release
                .assets
                .iter()
                .any(|asset| asset.name == *name && asset.is_ready())
        })
        .collect::<Vec<_>>();
    if unavailable.is_empty() {
        Ok(())
    } else {
        Err(CliError::runtime(format!(
            "Release v{version} has missing or incomplete assets ({}). Release assets may still be building or unpublished. Retry foreman upgrade after publication.",
            unavailable.join(", ")
        )))
    }
}

pub(super) struct Archives {
    pub(super) native: PathBuf,
    pub(super) distribution: PathBuf,
}

fn verify_archive(
    ops: &dyn UpgradeOps,
    path: &Path,
    top: &str,
    label: &str,
) -> Result<usize, CliError> {
    let entries = ops
        .list_tar_entries(path)
        .map_err(|e| CliError::runtime(format!("failed to list {label}: {e}")))?;
    let verbose = ops
        .list_tar_verbose(path)
        .map_err(|e| CliError::runtime(format!("failed to inspect {label}: {e}")))?;
    validate_tar_verbose_entries(&entries, &verbose, top).map_err(CliError::runtime)?;
    Ok(entries.len())
}

pub(super) fn staging_dir(base: &Path) -> Result<tempfile::TempDir, CliError> {
    let dir = if is_safe_env_base_dir(base) {
        base
    } else {
        Path::new("/tmp")
    };
    super::install::stage_in(dir).map_err(CliError::runtime)
}

#[cfg(test)]
mod older_release_tests {
    use super::*;

    #[test]
    fn a_release_that_predates_a_later_binary_still_installs() {
        let tmp = tempfile::TempDir::new().unwrap();
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        for (missing, valid) in [
            ("foreman-coordinatord", true),
            ("foreman-pane-bridge", true),
            ("foreman-diagd", false),
        ] {
            let bundle = tmp.path().join(missing);
            fs::create_dir_all(bundle.join("bin")).unwrap();
            fs::create_dir_all(bundle.join("share/foreman")).unwrap();
            for bin in NATIVE_BINARIES.into_iter().filter(|bin| *bin != missing) {
                fs::write(bundle.join("bin").join(bin), bin).unwrap();
            }
            let owner = foreman_ipc::current_euid();
            assert_eq!(
                verify_native_owner(&bundle, owner).is_ok(),
                valid,
                "{missing}"
            );
            let prefix = tmp.path().join(format!("prefix-{missing}"));
            let installed = super::super::install::install_native_writable(&bundle, &prefix);
            assert_eq!(installed.is_ok(), valid, "{missing}: {installed:?}");
            assert!(!prefix.join("bin").join(missing).exists());
            if valid {
                for bin in NATIVE_BINARIES.into_iter().filter(|bin| *bin != missing) {
                    assert_eq!(
                        fs::read_to_string(prefix.join("bin").join(bin)).unwrap(),
                        bin
                    );
                }
            }
        }
    }

    #[test]
    fn a_bundle_with_the_pane_bridge_installs_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let bundle = tmp.path().join("bundle");
        fs::create_dir_all(bundle.join("bin")).unwrap();
        fs::create_dir_all(bundle.join("share/foreman")).unwrap();
        for bin in NATIVE_BINARIES {
            fs::write(bundle.join("bin").join(bin), bin).unwrap();
        }
        fs::write(bundle.join("bin/foreman-pane-bridge"), "pane bridge").unwrap();
        verify_extracted_native_bundle(&bundle).unwrap();
        let prefix = tmp.path().join("prefix");
        super::super::install::install_native_writable(&bundle, &prefix).unwrap();
        assert_eq!(
            fs::read_to_string(prefix.join("bin/foreman-pane-bridge")).unwrap(),
            "pane bridge"
        );
    }

    #[test]
    fn a_later_binary_that_is_present_must_be_a_regular_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, "outside").unwrap();
        for linked in ["foreman-coordinatord", "foreman-pane-bridge"] {
            for (case, target) in [
                ("live", outside.clone()),
                ("dangling", tmp.path().join("gone")),
            ] {
                let bundle = tmp.path().join(format!("{linked}-{case}"));
                fs::create_dir_all(bundle.join("bin")).unwrap();
                fs::create_dir_all(bundle.join("share/foreman")).unwrap();
                for bin in NATIVE_BINARIES.into_iter().filter(|bin| *bin != linked) {
                    fs::write(bundle.join("bin").join(bin), bin).unwrap();
                }
                std::os::unix::fs::symlink(&target, bundle.join("bin").join(linked)).unwrap();
                assert!(
                    verify_extracted_native_bundle(&bundle).is_err(),
                    "{linked} {case}"
                );
                let prefix = tmp.path().join(format!("prefix-{linked}-{case}"));
                let installed = super::super::install::install_native_writable(&bundle, &prefix);
                assert!(installed.is_err(), "{linked} {case}");
                for bin in NATIVE_BINARIES {
                    assert!(
                        fs::symlink_metadata(prefix.join("bin").join(bin)).is_err(),
                        "{linked} {case}: {bin}"
                    );
                }
            }
        }
    }
}
