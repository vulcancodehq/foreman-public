use foreman_protocol::HarnessKind;

use super::archive::parse_release_tag;
use super::services::{self, user_service_manifest_path};
use super::system_helper::SystemHelper;
use super::{
    LaneAccounts, Preview, TargetRelease, UpgradeOutput, UpgradeRun, UpgradeStep, display_path,
};
use super::{legacy_sockets, manifests};

impl UpgradeRun<'_> {
    pub(super) fn inspect(&self, lanes: &LaneAccounts<'_>) -> UpgradeOutput {
        let manifest = user_service_manifest_path(self.env.platform, self.env.home.as_deref());
        let binary = self.env.current_exe.as_deref();
        let state = self.state.as_deref();
        let mut steps = vec![
            UpgradeStep::new(
                "binary",
                if binary.is_some() {
                    "checked"
                } else {
                    "unknown"
                },
                binary
                    .map(display_path)
                    .unwrap_or_else(|| "unable to resolve current executable path".to_owned()),
            ),
            UpgradeStep::new(
                "state-dir",
                if state.is_some() {
                    "checked"
                } else {
                    "missing"
                },
                state
                    .map(display_path)
                    .unwrap_or_else(|| "set absolute HOME or XDG_STATE_HOME".to_owned()),
            ),
            UpgradeStep::new(
                "service-manifest",
                if manifest.as_ref().is_some_and(|path| path.is_file()) {
                    "present"
                } else {
                    "not-installed"
                },
                manifest
                    .as_deref()
                    .map(display_path)
                    .unwrap_or_else(|| "HOME unset".to_owned()),
            ),
        ];
        let version = self
            .ops
            .resolve_release(self.repo.as_str(), self.requested_version.as_deref())
            .and_then(|release| parse_release_tag(&release, self.requested_version.as_deref()));
        let (status, target) = match version {
            Ok(version) => {
                let (step, status) = if version == self.env.current_version {
                    ("up-to-date", "up-to-date")
                } else {
                    ("available", "upgrade-available")
                };
                steps.push(UpgradeStep::new(
                    "release",
                    step,
                    format!(
                        "v{version} from {} (current {})",
                        self.repo, self.env.current_version
                    ),
                ));
                (status, Some(version))
            }
            Err(reason) => {
                steps.push(UpgradeStep::new("release", "skipped", reason));
                ("skipped", None)
            }
        };
        steps.push(SystemHelper::roles(self.env).inspect(self));
        if let Some(rundir) = &self.rundir {
            rundir.inspect(self, &mut steps);
        }
        manifests::inspect(self, &mut steps);
        lanes.report(
            self.releases.as_deref(),
            &self.env.current_version,
            "behind",
            &mut steps,
        );
        self.output(status, target, steps)
    }

    pub(super) fn preview(
        &self,
        target: &TargetRelease<'_>,
        lanes: &LaneAccounts<'_>,
        out: &mut Preview,
    ) {
        let TargetRelease {
            version,
            releases,
            assets,
            previous,
        } = target;
        let needs_install = self.needs_native_install(version);
        let dist = &assets.distribution;
        let dist_root = releases.join(version).join(&dist.top);
        self.preview_binaries(target, needs_install, out);
        SystemHelper::roles(self.env).preview(self, !needs_install, out);
        if let Some(rundir) = &self.rundir {
            rundir.preview(self, !needs_install, out);
        }
        manifests::preview(self, out);
        let extract = if needs_install {
            format!("extract to {}", dist_root.display())
        } else {
            format!(
                "if the local distribution is missing or fails verification, download {} and {}, validate the checksum and tar entries, and extract to {}",
                dist.tarball,
                dist.checksum,
                dist_root.display()
            )
        };
        out.steps.extend([
            UpgradeStep::new(
                "foreman-skills",
                "planned",
                format!(
                    "foreman skills install --source {}",
                    self.prefix.join(crate::skills::SHARE).display()
                ),
            ),
            UpgradeStep::new("distribution-extract", "planned", extract),
            UpgradeStep::new(
                "distribution-verify",
                "planned",
                format!("node {}/install.mjs verify", dist_root.display()),
            ),
            UpgradeStep::new(
                "link-skills",
                "planned",
                format!(
                    "node {}/install.mjs link-skills --json",
                    dist_root.display()
                ),
            ),
        ]);
        self.preview_founder_plugins(&dist_root, *previous, needs_install, &mut out.steps);
        services::preview(self, needs_install, out);
        legacy_sockets::preview(self, out);
        lanes.report(Some(releases), version, "planned", &mut out.steps);
        if self.args.skip_doctor {
            out.step("doctor", "skipped", "--skip-doctor set");
        } else {
            out.step(
                "doctor",
                "planned",
                format!(
                    "{} doctor --json",
                    self.prefix.join("bin/foreman").display()
                ),
            );
        }
    }

    fn preview_binaries(&self, target: &TargetRelease<'_>, needs_install: bool, out: &mut Preview) {
        let version = target.version;
        if !needs_install {
            out.step(
                "version-check",
                "up-to-date",
                format!(
                    "already on version {version}; apply reconciles local setup, and --force reinstalls binaries"
                ),
            );
            return;
        }
        if !self.ops.is_prefix_writable(&self.prefix) {
            out.sudo(
                "install-binaries",
                format!("{} is not writable", self.prefix.display()),
            );
        }
        let native = &target.assets.native;
        let dist = &target.assets.distribution;
        out.steps.extend([
            UpgradeStep::new("download", "planned", format!("gh release download v{version} --repo {} ({}, {}, {}, {})",
                self.repo, native.tarball, native.checksum, dist.tarball, dist.checksum)),
            UpgradeStep::new("verify-checksums", "planned", format!("verify streaming SHA-256 of {} and {}", native.tarball, dist.tarball)),
            UpgradeStep::new("verify-archives", "planned", format!("inspect tar listings and modes for {}/ and {}/", native.top, dist.top)),
            UpgradeStep::new("install-binaries", "planned", format!("install 8 native binaries into {} and share/foreman into {} (sudo if needed for the prefix)",
                self.prefix.join("bin").display(), self.prefix.join("share/foreman").display())),
        ]);
    }

    fn preview_founder_plugins(
        &self,
        dist_root: &std::path::Path,
        previous: Option<&std::path::Path>,
        needs_install: bool,
        steps: &mut Vec<UpgradeStep>,
    ) {
        let previous_flag = previous
            .map(|path| format!(" --previous {}", path.display()))
            .unwrap_or_default();
        let condition = if needs_install {
            ""
        } else {
            " if the distribution needs repair"
        };
        for host in HarnessKind::ALL.iter().map(|h| h.as_str()) {
            let (status, detail) = if self.ops.command_on_path(host, &self.upgraded_path) {
                (
                    "planned",
                    format!(
                        "node {}/install.mjs plan {host}{previous_flag} --json && execute install commands{condition}",
                        dist_root.display()
                    ),
                )
            } else {
                ("skipped", format!("{host} not found on PATH"))
            };
            steps.push(UpgradeStep::new(format!("plugin-{host}"), status, detail));
        }
    }
}
