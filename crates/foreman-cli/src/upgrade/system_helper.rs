use std::fs;
use std::io;
use std::path::Path;

use foreman_ipc::privilege::rundir::DirOwner;

use super::install::{
    SharedAssets, SystemAsset, check_system_file, open_trusted_asset, read_asset, stage_asset,
};
use super::{UpgradeEnv, UpgradeRun, UpgradeStep};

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
    Missing(Vec<u8>),
    Differs(Vec<u8>),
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

    fn compare(
        &self,
        owner: DirOwner,
        read_source: impl FnOnce() -> Result<Option<Vec<u8>>, String>,
    ) -> Result<HelperStatus, String> {
        if self.when_absent == WhenAbsent::Skip && self.is_absent() {
            return Ok(HelperStatus::Absent);
        }
        let installed = open_trusted_asset(self.installed, owner.uid)?;
        let Some(release_bytes) = read_source()? else {
            return Ok(HelperStatus::NoSource);
        };
        let Some(file) = installed else {
            return Ok(HelperStatus::Missing(release_bytes));
        };
        let trusted = check_system_file(self.installed, &file, owner, HELPER_MODE).is_ok();
        let installed_bytes = read_asset(self.installed, file)?;
        Ok(if trusted && installed_bytes == release_bytes {
            HelperStatus::Current
        } else {
            HelperStatus::Differs(release_bytes)
        })
    }

    pub(super) fn apply(
        &self,
        run: &UpgradeRun<'_>,
        assets: &SharedAssets,
        stage: &Path,
    ) -> UpgradeStep {
        let path = self.installed.display();
        let owner = run.ops.system_asset_owner();
        let replace = |bytes: Vec<u8>, asset| {
            let staged = stage_asset(stage, &bytes)?;
            run.ops
                .replace_system_asset(staged.path(), self.installed, asset, run.rpc.json)?;
            match self.compare(owner, || Ok(Some(bytes)))? {
                HelperStatus::Current => Ok(()),
                _ => Err(format!(
                    "{path} does not match the release after installation"
                )),
            }
        };
        let refresh = || {
            let (status, detail) = match self
                .compare(owner, || assets.read(LIBEXEC, self.bundled))?
            {
                HelperStatus::Absent => ("skipped", format!("not installed: {path}")),
                HelperStatus::NoSource => ("skipped", format!("the release has no {}", self.step)),
                HelperStatus::Current => ("ok", format!("already current: {path}")),
                HelperStatus::Missing(bytes) => {
                    replace(bytes, SystemAsset::CreateOrReplace(HELPER_MODE))?;
                    ("ok", format!("installed {path}"))
                }
                HelperStatus::Differs(bytes) => {
                    replace(bytes, SystemAsset::Existing(HELPER_MODE))?;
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
        let compared = self.compare(run.ops.system_asset_owner(), || {
            SharedAssets::open(&run.prefix)?.read(LIBEXEC, self.bundled)
        });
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
            Ok(HelperStatus::Differs(_)) => (
                "differs",
                format!(
                    "{installed} differs from {}, or is not a root-owned mode-{HELPER_MODE:04o} file without an ACL. Run `foreman upgrade` to refresh it.",
                    source.display()
                ),
            ),
            Err(err) => ("unknown", err),
        };
        UpgradeStep::new(self.step, status, detail)
    }

    pub(super) fn preview(&self) -> UpgradeStep {
        let installed = self.installed.display();
        let (status, detail) = match (self.is_absent(), self.when_absent) {
            (true, WhenAbsent::Skip) => ("skipped", format!("not installed: {installed}")),
            (true, WhenAbsent::Install) => (
                "planned",
                format!("install the verified release helper at {installed}"),
            ),
            (false, _) => (
                "planned",
                format!("compare {installed} with the verified release helper"),
            ),
        };
        UpgradeStep::new(self.step, status, detail)
    }
}
