use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use foreman_ipc::privilege::rundir::DirOwner;
use foreman_protocol::is_sha256_hex;

use super::install::{
    SharedAssets, SystemAsset, check_system_file, open_trusted_asset, read_asset, stage_asset,
};
use super::ops::first_non_empty;
use super::{Preview, UpgradeEnv, UpgradeOps, UpgradeRun, UpgradeStep};

pub(super) const HELPER_MODE: u32 = 0o755;
const LIBEXEC: &str = "libexec";

#[derive(Clone, Copy, PartialEq, Eq)]
enum WhenAbsent {
    Skip,
    Install,
}

pub(super) struct SystemHelper<'a> {
    step: &'static str,
    bundled: &'static str,
    installed: &'a Path,
    when_absent: WhenAbsent,
}

enum HelperStatus {
    Absent,
    NoSource,
    Current,
    Missing(ReleaseHelper),
    Differs(ReleaseHelper, String),
}

/// The helper in a verified release, which reports no digest in releases up to 0.319.0.
struct ReleaseHelper {
    bytes: Vec<u8>,
    digest: Result<String, String>,
}

fn source_digest(ops: &dyn UpgradeOps, helper: &Path) -> Result<String, String> {
    let out = ops.helper_source_digest(helper)?;
    out.stdout
        .strip_suffix('\n')
        .filter(|digest| out.exit_code == 0 && is_sha256_hex(digest))
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "{} reports no covered-source digest (exit {}: {})",
                helper.display(),
                out.exit_code,
                first_non_empty(&out.stderr, &out.stdout)
            )
        })
}

impl<'a> SystemHelper<'a> {
    pub(super) fn roles(env: &'a UpgradeEnv) -> Self {
        Self {
            step: "roles-helper",
            bundled: "foreman-roles-helper",
            installed: &env.roles_helper,
            when_absent: WhenAbsent::Skip,
        }
    }

    pub(super) fn rundir(env: &'a UpgradeEnv) -> Self {
        Self {
            step: "rundir-helper",
            bundled: "foreman-rundir-helper",
            installed: &env.rundir_helper,
            when_absent: WhenAbsent::Install,
        }
    }

    fn is_absent(&self) -> bool {
        fs::symlink_metadata(self.installed).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    }

    fn check_trusted(&self, file: &File, owner: DirOwner) -> Result<(), String> {
        check_system_file(self.installed, file, owner, HELPER_MODE)?;
        let path = self.installed.display();
        match file.metadata() {
            Ok(meta) if meta.nlink() == 1 => Ok(()),
            Ok(_) => Err(format!("{path} must not have other hard links")),
            Err(err) => Err(format!("{path}: {err}")),
        }
    }

    fn release_helper(
        &self,
        ops: &dyn UpgradeOps,
        assets: &SharedAssets,
    ) -> Result<Option<ReleaseHelper>, String> {
        let (Some(bytes), Some(share)) = (assets.read(LIBEXEC, self.bundled)?, assets.path())
        else {
            return Ok(None);
        };
        let digest = source_digest(ops, &share.join(LIBEXEC).join(self.bundled));
        Ok(Some(ReleaseHelper { bytes, digest }))
    }

    /// Why the installed helper needs replacing, if it does. Never runs one that `check_trusted`
    /// refuses.
    fn mismatch(
        &self,
        ops: &dyn UpgradeOps,
        file: File,
        release: &ReleaseHelper,
    ) -> Result<Option<String>, String> {
        if let Err(reason) = self.check_trusted(&file, ops.system_asset_owner()) {
            return Ok(Some(reason));
        }
        let Ok(digest) = &release.digest else {
            let same = read_asset(self.installed, file)? == release.bytes;
            return Ok((!same).then(|| "its bytes differ from the release helper".to_owned()));
        };
        Ok(match source_digest(ops, self.installed) {
            Ok(installed) if installed == *digest => None,
            Ok(_) => Some("its covered-source digest differs from the release".to_owned()),
            Err(reason) => Some(reason),
        })
    }

    fn compare(&self, ops: &dyn UpgradeOps, assets: &SharedAssets) -> Result<HelperStatus, String> {
        if self.when_absent == WhenAbsent::Skip && self.is_absent() {
            return Ok(HelperStatus::Absent);
        }
        let installed = open_trusted_asset(self.installed, ops.system_asset_owner().uid)?;
        let Some(release) = self.release_helper(ops, assets)? else {
            return Ok(HelperStatus::NoSource);
        };
        let Some(file) = installed else {
            return Ok(HelperStatus::Missing(release));
        };
        Ok(match self.mismatch(ops, file, &release)? {
            None => HelperStatus::Current,
            Some(reason) => HelperStatus::Differs(release, reason),
        })
    }

    pub(super) fn apply(
        &self,
        run: &UpgradeRun<'_>,
        assets: &SharedAssets,
        stage: &Path,
    ) -> UpgradeStep {
        let path = self.installed.display();
        let replace = |release: ReleaseHelper, asset| {
            let staged = stage_asset(stage, &release.bytes)?;
            run.ops
                .replace_system_asset(staged.path(), self.installed, asset, run.rpc.json)?;
            let installed = open_trusted_asset(self.installed, run.ops.system_asset_owner().uid)?;
            match installed.map(|file| self.mismatch(run.ops, file, &release)) {
                Some(Ok(None)) => Ok(()),
                Some(Err(err)) => Err(err),
                _ => Err(format!(
                    "{path} does not match the release after installation"
                )),
            }
        };
        let refresh = || {
            let (status, detail) = match self.compare(run.ops, assets)? {
                HelperStatus::Absent => ("skipped", format!("not installed: {path}")),
                HelperStatus::NoSource => ("skipped", format!("the release has no {}", self.step)),
                HelperStatus::Current => ("ok", format!("already current: {path}")),
                HelperStatus::Missing(release) => {
                    replace(release, SystemAsset::CreateOrReplace(HELPER_MODE))?;
                    ("ok", format!("installed {path}"))
                }
                HelperStatus::Differs(release, _) => {
                    replace(release, SystemAsset::Existing(HELPER_MODE))?;
                    ("ok", format!("refreshed {path}"))
                }
            };
            Ok(UpgradeStep::new(self.step, status, detail))
        };
        refresh().unwrap_or_else(|err: String| UpgradeStep::new(self.step, "failed", err))
    }

    pub(super) fn inspect(&self, run: &UpgradeRun<'_>) -> UpgradeStep {
        let installed = self.installed.display();
        let source = run
            .prefix
            .join("share/foreman")
            .join(LIBEXEC)
            .join(self.bundled);
        let compared =
            SharedAssets::open(&run.prefix).and_then(|assets| self.compare(run.ops, &assets));
        let (status, detail) = match compared {
            Ok(HelperStatus::Absent) => ("absent", installed.to_string()),
            Ok(HelperStatus::NoSource) => (
                "unknown",
                format!("no installed release helper at {}", source.display()),
            ),
            Ok(HelperStatus::Current) => ("current", installed.to_string()),
            Ok(HelperStatus::Missing(_)) => (
                "absent",
                format!("{installed}. Run `foreman upgrade` to install it."),
            ),
            Ok(HelperStatus::Differs(..)) => (
                "differs",
                format!(
                    "{installed} was not built from the covered sources of {}, or is not a root-owned mode-{HELPER_MODE:04o} file without an ACL or other hard links. Run `foreman upgrade` to refresh it.",
                    source.display()
                ),
            ),
            Err(err) => ("unknown", err),
        };
        UpgradeStep::new(self.step, status, detail)
    }

    /// Reason the installed helper needs replacing, as far as the local files can tell.
    fn sudo_reason(
        &self,
        run: &UpgradeRun<'_>,
        inspect_target: bool,
    ) -> Result<Option<String>, String> {
        let missing = || format!("{} is not installed", self.installed.display());
        if inspect_target {
            let status = self.compare(run.ops, &SharedAssets::open(&run.prefix)?)?;
            return Ok(match status {
                HelperStatus::Missing(_) => Some(missing()),
                HelperStatus::Differs(_, reason) => Some(reason),
                HelperStatus::Absent | HelperStatus::NoSource | HelperStatus::Current => None,
            });
        }
        let owner = run.ops.system_asset_owner();
        let Some(file) = open_trusted_asset(self.installed, owner.uid)? else {
            return Ok(Some(missing()));
        };
        Ok(self
            .check_trusted(&file, owner)
            .and_then(|()| source_digest(run.ops, self.installed).map(drop))
            .err())
    }

    pub(super) fn preview(&self, run: &UpgradeRun<'_>, inspect_target: bool, out: &mut Preview) {
        let installed = self.installed.display();
        let absent = self.is_absent();
        if absent && self.when_absent == WhenAbsent::Skip {
            return out.step(self.step, "skipped", format!("not installed: {installed}"));
        }
        match self.sudo_reason(run, inspect_target) {
            Ok(reason) => {
                let detail = if absent {
                    format!("install the verified release helper at {installed}")
                } else {
                    format!("compare {installed} with the verified release helper")
                };
                out.step(self.step, "planned", detail);
                if let Some(reason) = reason {
                    out.sudo(self.step, reason);
                }
            }
            Err(err) => out.step(self.step, "failed", err),
        }
    }
}
