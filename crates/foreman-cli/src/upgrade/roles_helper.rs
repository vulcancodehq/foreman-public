use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::install::{SharedAssets, SystemAsset, open_asset, read_asset, stage_asset};
use super::{UpgradeRun, UpgradeStep};

const LIBEXEC: &str = "libexec";
const BUNDLED_HELPER: &str = "foreman-roles-helper";
const STEP: &str = "roles-helper";
const MODE: u32 = 0o755;

enum HelperStatus {
    Absent,
    NoSource,
    Current,
    Differs(Vec<u8>),
}

fn compare(
    installed: &Path,
    read_source: impl FnOnce() -> Result<Option<Vec<u8>>, String>,
) -> Result<HelperStatus, String> {
    let Some(file) = open_asset(installed)? else {
        return Ok(HelperStatus::Absent);
    };
    let Some(release_bytes) = read_source()? else {
        return Ok(HelperStatus::NoSource);
    };
    let mode = file
        .metadata()
        .map_err(|err| format!("{}: {err}", installed.display()))?
        .mode();
    let installed_bytes = read_asset(installed, file)?;
    Ok(
        if mode & 0o7777 == MODE && installed_bytes == release_bytes {
            HelperStatus::Current
        } else {
            HelperStatus::Differs(release_bytes)
        },
    )
}

pub(super) fn apply(run: &UpgradeRun<'_>, assets: &SharedAssets, stage: &Path) -> UpgradeStep {
    let installed = &run.env.roles_helper;
    let refresh = || {
        Ok(
            match compare(installed, || assets.read(LIBEXEC, BUNDLED_HELPER))? {
                HelperStatus::Absent => UpgradeStep::new(
                    STEP,
                    "skipped",
                    format!("not installed: {}", installed.display()),
                ),
                HelperStatus::NoSource => {
                    UpgradeStep::new(STEP, "skipped", "the release has no roles helper")
                }
                HelperStatus::Current => UpgradeStep::new(
                    STEP,
                    "ok",
                    format!("already current: {}", installed.display()),
                ),
                HelperStatus::Differs(bytes) => {
                    let staged = stage_asset(stage, &bytes)?;
                    run.ops.replace_system_asset(
                        staged.path(),
                        installed,
                        SystemAsset::Existing(MODE),
                        run.rpc.json,
                    )?;
                    UpgradeStep::new(STEP, "ok", format!("refreshed {}", installed.display()))
                }
            },
        )
    };
    refresh().unwrap_or_else(|err: String| UpgradeStep::new(STEP, "failed", err))
}

pub(super) fn inspect(run: &UpgradeRun<'_>) -> UpgradeStep {
    let installed = &run.env.roles_helper;
    let source = run
        .prefix
        .join("share/foreman")
        .join(LIBEXEC)
        .join(BUNDLED_HELPER);
    match compare(installed, || {
        SharedAssets::open(&run.prefix)?.read(LIBEXEC, BUNDLED_HELPER)
    }) {
        Ok(HelperStatus::Absent) => {
            UpgradeStep::new(STEP, "absent", installed.display().to_string())
        }
        Ok(HelperStatus::NoSource) => UpgradeStep::new(
            STEP,
            "unknown",
            format!("no installed release helper at {}", source.display()),
        ),
        Ok(HelperStatus::Current) => {
            UpgradeStep::new(STEP, "current", installed.display().to_string())
        }
        Ok(HelperStatus::Differs(_)) => UpgradeStep::new(
            STEP,
            "differs",
            format!(
                "{} differs from {}. Run `foreman upgrade` to refresh it.",
                installed.display(),
                source.display()
            ),
        ),
        Err(err) => UpgradeStep::new(STEP, "unknown", err),
    }
}

pub(super) fn preview(run: &UpgradeRun<'_>) -> UpgradeStep {
    let installed = &run.env.roles_helper;
    match fs::symlink_metadata(installed) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => UpgradeStep::new(
            STEP,
            "skipped",
            format!("not installed: {}", installed.display()),
        ),
        _ => UpgradeStep::new(
            STEP,
            "planned",
            format!(
                "compare {} with the verified release helper",
                installed.display()
            ),
        ),
    }
}
