use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use foreman_ipc::cli::CliError;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde_json::Value;

use super::archive::{ArchiveAsset, staging_dir, verify_extracted_native_bundle};
use super::distribution::{
    ReleaseDirMode, ReleasePresence, extract_distribution_to_releases, trusted_release,
};
use super::install::{ElevatedOperation, SharedAssets, install_native_writable};
use super::services::{FOREMAND_STEP, ManifestChanges, ServiceMode};
use super::system_helper::SystemHelper;
use super::{TargetRelease, UpgradeRun, UpgradeStep, progress};
use super::{lane_pair, legacy_sockets, manifests, plugins, services};

pub(super) fn report_active_lanes(
    force: bool,
    status: &Result<Option<Value>, String>,
    steps: &mut Vec<UpgradeStep>,
) -> Result<bool, CliError> {
    if force {
        steps.push(UpgradeStep::new(
            "active-lanes",
            "skipped",
            "--force set; bypassed active-lane check",
        ));
        return Ok(false);
    }
    let status = status.as_ref().map_err(|err| {
        CliError::runtime(format!(
            "unable to query foremand active lanes ({err}); pass --force to bypass"
        ))
    })?;
    let active = status
        .as_ref()
        .map(extract_active_lanes)
        .unwrap_or_default();
    if active.is_empty() {
        steps.push(UpgradeStep::new(
            "active-lanes",
            "ok",
            "no active running/starting/resuming lanes",
        ));
        Ok(false)
    } else {
        steps.push(UpgradeStep::new(
            "active-lanes",
            "blocked",
            format!(
                "active lanes running ({}); wait for completion or pass --force",
                active
                    .iter()
                    .map(|lane| format!("{}#{} [{}]", lane.repo, lane.issue, lane.state))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
        Ok(true)
    }
}

impl UpgradeRun<'_> {
    pub(super) fn apply(
        &self,
        target: &TargetRelease<'_>,
        status: &Result<Option<Value>, String>,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(&'static str, i32), CliError> {
        target.check_previous_distribution()?;
        trusted_release(target.releases, target.version, ReleaseDirMode::Prepare)
            .map_err(CliError::runtime)?;
        let stage = staging_dir(&self.env.temp_dir)?;
        let archives = target.assets.fetch(self, stage.path(), steps)?;

        let changed =
            self.install_bundle(&target.assets.native, &archives.native, stage.path(), steps)?;
        self.refresh_skills(&self.prefix.join(crate::skills::SHARE), steps)?;
        self.install_distribution(target, &archives.distribution, self.args.force, steps)?;
        self.finish_upgrade(target, status, changed, steps)
    }

    pub(super) fn converge(
        &self,
        target: &TargetRelease<'_>,
        status: &Result<Option<Value>, String>,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(&'static str, i32), CliError> {
        let assets = SharedAssets::open(&self.prefix).map_err(CliError::runtime)?;
        assets.validate().map_err(CliError::runtime)?;
        let presence = trusted_release(target.releases, target.version, ReleaseDirMode::Prepare)
            .map_err(CliError::runtime)?;
        steps.push(UpgradeStep::new(
            "apply",
            "skipped",
            format!("already on version {}; reconciling local setup (pass --force to reinstall binaries)", target.version),
        ));
        let stage = staging_dir(&self.env.temp_dir)?;
        let mut manifests =
            manifests::prepare(self, &assets, stage.path(), None).map_err(CliError::runtime)?;
        steps.push(SystemHelper::roles(self.env).apply(self, &assets, stage.path()));
        manifests.blocked_sidecars = self.prepare_sidecars(&assets, stage.path(), steps);
        let changed = manifests::apply(self, &assets, stage.path(), manifests, steps)
            .map_err(CliError::runtime)?;
        match assets.path().map(|path| path.join("skills")) {
            Some(skills) if skills.is_dir() => self.refresh_skills(&skills, steps)?,
            source => steps.push(UpgradeStep::new(
                "foreman-skills",
                "skipped",
                format!(
                    "not installed: {}",
                    source
                        .unwrap_or_else(|| self.prefix.join(crate::skills::SHARE))
                        .display()
                ),
            )),
        }

        let dist = lane_pair::release_root(target.releases, target.version);
        let installer = dist.join("install.mjs");
        if presence == ReleasePresence::Present
            && plugins::verify(self, &installer, &dist, steps).is_ok()
        {
            plugins::link_skills(self, &installer, steps)?;
        } else {
            target.check_previous_distribution()?;
            let archive = target
                .assets
                .fetch_distribution(self, stage.path(), steps)?;
            self.install_distribution(target, &archive, true, steps)?;
        }
        self.finish_upgrade(target, status, changed, steps)
    }

    fn prepare_sidecars(
        &self,
        assets: &SharedAssets,
        stage: &Path,
        steps: &mut Vec<UpgradeStep>,
    ) -> BTreeMap<String, String> {
        let Some(rundir) = &self.rundir else {
            return BTreeMap::new();
        };
        let directories = rundir.apply(self, assets, stage, steps);
        let blocked = |user: &str| match &directories {
            Err(err) => Some(format!("the sidecar directories are not ready ({err})")),
            Ok(()) => match self.ops.accounts().service(user) {
                Ok(Some(_)) => None,
                Ok(None) => Some(format!("its service account {user} does not exist")),
                Err(err) => Some(err.to_string()),
            },
        };
        self.services
            .iter()
            .filter(|service| service.installed)
            .filter_map(|service| {
                let reason = blocked(service.sidecar()?.user)?;
                Some((service.label.clone(), reason))
            })
            .collect()
    }

    fn install_distribution(
        &self,
        target: &TargetRelease<'_>,
        archive: &Path,
        force: bool,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(), CliError> {
        progress(
            self.rpc.json,
            &format!(
                "Extracting distribution into {}...",
                target.releases.display()
            ),
        );
        let (dist, extract_status) = extract_distribution_to_releases(
            self.ops,
            archive,
            target.releases,
            target.version,
            force,
        )
        .map_err(CliError::runtime)?;
        steps.push(UpgradeStep::new(
            "distribution-extract",
            extract_status,
            dist.display().to_string(),
        ));
        let installer = dist.join("install.mjs");
        plugins::verify(self, &installer, &dist, steps)?;
        plugins::link_skills(self, &installer, steps)?;
        plugins::refresh_founder_plugins(self, &installer, target.previous, steps);
        Ok(())
    }

    fn finish_upgrade(
        &self,
        target: &TargetRelease<'_>,
        initial_status: &Result<Option<Value>, String>,
        mut changed: ManifestChanges,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(&'static str, i32), CliError> {
        let mode = if self.needs_native_install(target.version) {
            ServiceMode::Upgrade
        } else {
            ServiceMode::Converge
        };
        let foremand_running = matches!(initial_status, Ok(Some(_)));
        changed.foremand |= mode == ServiceMode::Converge
            && foremand_running
            && !self.args.skip_services
            && !changed.kept_previous_broker()
            && self.ops.foremand_version(&self.rpc).as_ref() != Ok(&self.env.current_version);
        let restarted = services::restart(self, &changed, mode, foremand_running, steps)?;
        legacy_sockets::remove(self, &changed.current_sidecars, steps);
        let refreshed = restarted
            .contains(FOREMAND_STEP)
            .then(|| services::query_restarted_foremand(self));
        self.lane_accounts(refreshed.as_ref().unwrap_or(initial_status))
            .install(target.releases, target.version, steps);
        services::run_post_upgrade_doctor(self, &restarted, steps);
        Ok(if steps.iter().any(|step| step.status == "failed") {
            ("failed", EXIT_USAGE_OR_ERROR)
        } else if steps.iter().any(|step| step.status == "findings") {
            ("findings", EXIT_FINDINGS)
        } else {
            match mode {
                ServiceMode::Upgrade => ("upgraded", EXIT_OK),
                ServiceMode::Converge => ("up-to-date", EXIT_OK),
            }
        })
    }

    fn install_bundle(
        &self,
        asset: &ArchiveAsset,
        archive: &Path,
        stage: &Path,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<ManifestChanges, CliError> {
        let native_dir = stage.join("native");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&native_dir)
            .map_err(|e| {
                CliError::runtime(format!("failed to create {}: {e}", native_dir.display()))
            })?;
        self.ops
            .extract_tar(archive, &native_dir)
            .map_err(|e| CliError::runtime(format!("failed to extract {}: {e}", asset.tarball)))?;
        let bundle = native_dir.join(&asset.top);
        verify_extracted_native_bundle(&bundle).map_err(CliError::runtime)?;
        let assets = SharedAssets::open(&bundle).map_err(CliError::runtime)?;
        let mut manifests = manifests::prepare(self, &assets, stage, Some(&self.prefix))
            .map_err(CliError::runtime)?;
        self.install_native(&bundle, steps)?;
        steps.push(SystemHelper::roles(self.env).apply(self, &assets, stage));
        manifests.blocked_sidecars = self.prepare_sidecars(&assets, stage, steps);
        manifests::apply(self, &assets, stage, manifests, steps).map_err(CliError::runtime)
    }

    fn install_native(&self, bundle: &Path, steps: &mut Vec<UpgradeStep>) -> Result<(), CliError> {
        let writable = self.ops.is_prefix_writable(&self.prefix);
        let suffix = if writable { "" } else { " (sudo required)" };
        progress(
            self.rpc.json,
            &format!(
                "Installing 8 native binaries and share/foreman into {}{suffix}...",
                self.prefix.display()
            ),
        );
        if writable {
            install_native_writable(bundle, &self.prefix)
        } else {
            self.ops.install_elevated(
                ElevatedOperation::Native {
                    bundle: bundle.to_owned(),
                    prefix: self.prefix.clone(),
                },
                bundle,
                self.rpc.json,
            )
        }
        .map_err(CliError::runtime)?;
        let suffix = if writable { "" } else { " via sudo" };
        steps.push(UpgradeStep::new(
            "install-binaries",
            "ok",
            format!(
                "installed 8 binaries and share/foreman into {}{suffix}",
                self.prefix.display()
            ),
        ));
        Ok(())
    }

    fn refresh_skills(&self, source: &Path, steps: &mut Vec<UpgradeStep>) -> Result<(), CliError> {
        progress(self.rpc.json, "Refreshing Foreman skills...");
        let fixes = crate::skills::refresh_from(
            source,
            self.env.home.as_deref(),
            self.env.xdg_state_home.as_deref(),
        )?;
        steps.push(if !fixes.is_empty() {
            UpgradeStep::new("foreman-skills", "findings", fixes.join("\n"))
        } else {
            UpgradeStep::new("foreman-skills", "ok", source.display().to_string())
        });
        Ok(())
    }
}

impl TargetRelease<'_> {
    fn check_previous_distribution(&self) -> Result<(), CliError> {
        if let Some(previous) = self
            .previous
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
        {
            trusted_release(self.releases, previous, ReleaseDirMode::Inspect)
                .map_err(CliError::runtime)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveLaneInfo {
    pub(super) repo: String,
    pub(super) issue: u64,
    pub(super) state: String,
}
pub(super) fn extract_active_lanes(status_json: &Value) -> Vec<ActiveLaneInfo> {
    let Some(lanes) = status_json.get("lanes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for lane in lanes {
        let state = lane
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(state, "running" | "starting" | "resuming") {
            let repo = lane
                .get("repo")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_owned();
            let issue = lane.get("issue").and_then(Value::as_u64).unwrap_or(0);
            active.push(ActiveLaneInfo {
                repo,
                issue,
                state: state.to_owned(),
            });
        }
    }
    active
}
