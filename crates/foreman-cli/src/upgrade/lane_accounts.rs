use std::fs;
use std::path::{Path, PathBuf};

use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, HarnessKind};

use super::distribution::{ReleaseDirMode, ReleasePresence, share_distribution, trusted_release};
use super::lane_pair::{self, LaneHost, LanePair, LaneRun};
use super::ops::first_non_empty;
use super::plugins::{parse_install_plan, run_install_plan};
use super::{UpgradeOps, UpgradeStep, progress};
use crate::lane_gh_wrapper;
use crate::posix::quote_posix_argv;

/// What to do with a lane account host whose Pair is not from the release.
enum LaneMode<'a> {
    /// Show it with this step status.
    Report(&'static str),
    /// Install Pair from the release's lane-readable copy at this root.
    Install(&'a Path),
}

struct LaneTarget<'a> {
    reference: Option<&'a Path>,
    version: &'a str,
    mode: LaneMode<'a>,
}

/// The lane accounts `foremand` reports, or why they are unknown.
pub(super) struct LaneAccounts<'a> {
    pub(super) ops: &'a dyn UpgradeOps,
    pub(super) json: bool,
    pub(super) users: Result<Vec<lane_pair::LaneUser>, String>,
    pub(super) env: lane_pair::LaneEnv,
    pub(super) founder_path: &'a str,
    pub(super) state_dir: Option<&'a Path>,
    pub(super) lane_releases: &'a Path,
    pub(super) foreman_bin: PathBuf,
}

impl LaneAccounts<'_> {
    /// The accounts to update; reports why there are none when `foremand` cannot say.
    fn users(&self, steps: &mut Vec<UpgradeStep>) -> Option<&[lane_pair::LaneUser]> {
        match &self.users {
            Ok(users) => Some(users).filter(|u| !u.is_empty()).map(Vec::as_slice),
            Err(reason) => {
                steps.push(UpgradeStep {
                    step: "lane-plugins".to_owned(),
                    status: "skipped",
                    detail: format!(
                        "{reason}, so lane accounts are unknown; rerun foreman upgrade once foremand runs"
                    ),
                });
                None
            }
        }
    }

    /// Inspects each lane account's wrapper and compares host plugins with release `version`.
    pub(super) fn report(
        &self,
        releases: Option<&Path>,
        version: &str,
        stale: &'static str,
        steps: &mut Vec<UpgradeStep>,
    ) {
        if let Some(users) = self.users(steps) {
            let accounts = self.existing_accounts(users, steps);
            let reference = releases.map(|r| lane_pair::release_root(r, version));
            self.host_steps(
                &accounts,
                &LaneTarget {
                    reference: reference.as_deref(),
                    version,
                    mode: LaneMode::Report(stale),
                },
                steps,
            );
            steps.extend(
                accounts
                    .iter()
                    .map(|(user, _)| self.wrapper_step(user, Some(stale))),
            );
        }
    }

    /// Installs the verified Pair plugins and GitHub wrapper for lane accounts and records the
    /// result for `foreman doctor`.
    pub(super) fn install(&self, releases: &Path, version: &str, steps: &mut Vec<UpgradeStep>) {
        let Some(users) = self.users(steps) else {
            return;
        };
        let start = steps.len();
        let accounts = self.existing_accounts(users, steps);
        let src = &lane_pair::release_root(releases, version);
        let verified = trusted_release(releases, version, ReleaseDirMode::Prepare).and_then(|_| {
            self.ops
                .run_node_installer(&src.join("install.mjs"), &["verify"], self.founder_path)
                .and_then(|out| match out.exit_code {
                    0 => Ok(()),
                    code => Err(format!(
                        "install.mjs verify exited {code}: {}",
                        first_non_empty(&out.stderr, &out.stdout)
                    )),
                })
                .map_err(|e| format!("{e}; fix: rerun foreman upgrade to repair the release"))
        });
        match verified.and_then(|()| share_distribution(src, self.lane_releases, version)) {
            Ok(root) => {
                self.host_steps(
                    &accounts,
                    &LaneTarget {
                        reference: Some(src),
                        version,
                        mode: LaneMode::Install(&root),
                    },
                    steps,
                );
            }
            Err(err) => steps.push(UpgradeStep {
                step: "lane-plugins".to_owned(),
                status: "failed",
                detail: format!("cannot share release {version} with lane accounts: {err}"),
            }),
        }
        steps.extend(
            accounts
                .iter()
                .map(|(user, _)| self.wrapper_step(user, None)),
        );
        let lane_steps = &steps[start..];
        let record = lane_pair::LaneRecord {
            release: version.to_owned(),
            accounts: accounts
                .iter()
                .map(|(user, _)| (*user).to_owned())
                .collect(),
            failed: lane_steps
                .iter()
                .filter(|s| s.status == "failed")
                .map(|s| s.step.clone())
                .collect(),
            gh_wrapper_checked: true,
        };
        if let Some(state) = self.state_dir
            && let Err(err) = write_lane_record(state, &record)
        {
            steps.push(UpgradeStep {
                step: "lane-plugins".to_owned(),
                status: "failed",
                detail: format!("cannot record the lane check for foreman doctor: {err}"),
            });
        }
    }

    fn existing_accounts<'a>(
        &self,
        users: &'a [lane_pair::LaneUser],
        steps: &mut Vec<UpgradeStep>,
    ) -> Vec<(&'a str, PathBuf)> {
        let mut accounts = Vec::new();
        for user in users {
            let name = &user.name;
            let (status, detail) = match self.ops.lane_home(name) {
                Ok(Some(home)) => {
                    accounts.push((name.as_str(), home));
                    continue;
                }
                Ok(None) if !user.required => (
                    "skipped",
                    format!("optional routed lane account {name} does not exist"),
                ),
                Ok(None) => (
                    "failed",
                    format!(
                        "primary lane account {name} does not exist; fix: create it (setup step 12) or set lane_identity.primary_user in foremand's config to an existing account, then rerun foreman upgrade"
                    ),
                ),
                Err(err) => (
                    "failed",
                    format!("{err}; fix: make the OS resolve {name}, then rerun foreman upgrade"),
                ),
            };
            steps.push(UpgradeStep::new(
                format!("lane-plugins@{name}"),
                status,
                detail.clone(),
            ));
            steps.push(UpgradeStep::new(
                format!("{}{name}", lane_pair::GH_WRAPPER_STEP_PREFIX),
                status,
                detail,
            ));
        }
        accounts
    }

    fn wrapper_step(&self, user: &str, stale: Option<&'static str>) -> UpgradeStep {
        let (status, detail) = self
            .run_wrapper(user, stale)
            .unwrap_or_else(|err| ("failed", err));
        UpgradeStep::new(
            format!("{}{user}", lane_pair::GH_WRAPPER_STEP_PREFIX),
            status,
            detail,
        )
    }

    fn run_wrapper(
        &self,
        user: &str,
        stale: Option<&'static str>,
    ) -> Result<(&'static str, String), String> {
        let bin = self.foreman_bin.to_str().ok_or_else(|| {
            format!("{} is not valid UTF-8; fix: install Foreman at a UTF-8 path and rerun foreman upgrade", self.foreman_bin.display())
        })?;
        let mut args = Vec::new();
        // env parses a utility path containing '=' as an environment assignment.
        let program = if let Some((dir, "foreman")) = bin.rsplit_once('/')
            && dir.contains('=')
        {
            args.extend(["-C".to_owned(), dir.to_owned()]);
            "./foreman"
        } else {
            bin
        };
        args.extend([program.to_owned(), lane_gh_wrapper::COMMAND.to_owned()]);
        if stale.is_some() {
            args.push("--check".to_owned());
        }
        args.extend(["--foreman-bin".to_owned(), bin.to_owned()]);
        let out = lane_pair::run_checked(&|args| self.ops.run_as_lane(user, args), user, &args)?;
        let detail = first_non_empty(&out.stderr, &out.stdout);
        match (out.exit_code, stale) {
            (EXIT_OK, _) => Ok(("ok", out.stdout.trim().to_owned())),
            (EXIT_FINDINGS, Some(stale)) => Ok((stale, detail.to_owned())),
            (EXIT_USAGE_OR_ERROR, Some(stale))
                if out.stderr.contains("unrecognized subcommand")
                    && out.stderr.contains(lane_gh_wrapper::COMMAND) =>
            {
                Ok((
                    stale,
                    format!(
                        "{bin} predates {}. Run foreman upgrade to install and check the lane gh wrapper",
                        lane_gh_wrapper::COMMAND
                    ),
                ))
            }
            (127, Some(_)) if lane_pair::command_not_found(&out.stderr, program) => {
                Ok(("skipped", format!("{bin} is unavailable to {user}")))
            }
            (code, _) => Err(format!(
                "`{}` exited {code}: {detail}; fix: make {bin} executable by {user}, resolve any reported home path problem, and rerun foreman upgrade",
                lane_pair::lane_command(user, &args)
            )),
        }
    }

    /// Adds a step per lane account and host. `reference` is your copy of release `version`.
    fn host_steps(
        &self,
        accounts: &[(&str, PathBuf)],
        target: &LaneTarget<'_>,
        steps: &mut Vec<UpgradeStep>,
    ) {
        for (name, home) in accounts {
            for &host in HarnessKind::ALL {
                let (status, detail) = self
                    .host_step(
                        &LaneHost {
                            user: name,
                            home,
                            host,
                            env: &self.env,
                        },
                        target,
                    )
                    .unwrap_or_else(|err| ("failed", err));
                steps.push(UpgradeStep {
                    step: format!("plugin-{}@{name}", host.as_str()),
                    status,
                    detail,
                });
            }
        }
    }

    fn host_step(
        &self,
        lane: &LaneHost<'_>,
        target: &LaneTarget<'_>,
    ) -> Result<(&'static str, String), String> {
        let LaneHost { user, host, .. } = *lane;
        let version = target.version;
        let name = host.as_str();
        let run = |args: &[String]| self.ops.run_as_lane(user, args);
        let digests = target
            .reference
            .map(|r| lane_pair::release_digests(r, host));
        let pair =
            lane_pair::lane_pair(&run, lane, digests.as_ref().and_then(|d| d.as_ref().ok()))?;
        let root = match (pair, &target.mode) {
            (LanePair::NoHost, _) => {
                return Ok(("skipped", format!("{name} is not on {user}'s lane PATH")));
            }
            (LanePair::Current, _) => {
                return Ok(("ok", format!("loads Pair from release {version}")));
            }
            (_, LaneMode::Report(stale)) => {
                return Ok((
                    *stale,
                    match digests {
                        Some(Err(err)) => format!("cannot compare with release {version}: {err}"),
                        _ => format!("Pair is not from release {version}"),
                    },
                ));
            }
            (_, LaneMode::Install(root)) => *root,
        };
        let reference = digests
            .ok_or("no release to compare with")?
            .map_err(|e| format!("{e}; fix: rerun foreman upgrade to repair the release"))?;
        self.install_host(lane, &run, root, &reference)?;
        Ok(("ok", format!("installed Pair from release {version}")))
    }

    fn install_host(
        &self,
        lane: &LaneHost<'_>,
        run: LaneRun<'_>,
        root: &Path,
        reference: &lane_pair::Digests,
    ) -> Result<(), String> {
        let LaneHost { user, host, .. } = *lane;
        let name = host.as_str();
        let previous =
            lane_pair::registered_release(run, user, host, &self.env, self.lane_releases)?;
        let mut plan = vec![
            "node".to_owned(),
            root.join("install.mjs").display().to_string(),
            "plan".to_owned(),
            name.to_owned(),
        ];
        if let Some(previous) = &previous {
            let there = trusted_release(self.lane_releases, previous, ReleaseDirMode::Inspect)
                .map_err(|e| format!("cannot switch {name} from release {previous}: {e}"))?;
            if there == ReleasePresence::Missing {
                return Err(format!(
                    "{name} is registered from release {previous}, which is gone from {}; fix: {}, then rerun foreman upgrade",
                    self.lane_releases.display(),
                    lane_pair::stale_registration_fix(user, host)
                ));
            }
            plan.push("--previous".to_owned());
            let root = lane_pair::release_root(self.lane_releases, previous);
            plan.push(root.display().to_string());
        }
        progress(
            self.json,
            &format!("Refreshing {name} Pair plugin for {user}..."),
        );
        let install_fix = |err: String| {
            let program = self.env.program(name);
            let replaced = if program == name {
                String::new()
            } else {
                format!(
                    ", with {name} replaced by {}",
                    quote_posix_argv(&[program.to_owned()])
                )
            };
            format!(
                "{err}; fix: rerun foreman upgrade, or from / run `{}` and each command it prints the same way{replaced}",
                lane_pair::lane_command(user, &self.env.argv(&plan))
            )
        };
        let install = [&plan[..], &["--json".to_owned()]].concat();
        let install =
            parse_install_plan(name, run(&self.env.argv(&install))).map_err(install_fix)?;
        run_install_plan(&install, |argv| run(&self.env.argv(argv))).map_err(install_fix)?;
        match lane_pair::lane_pair(run, lane, Some(reference))? {
            LanePair::Current => Ok(()),
            _ => Err(install_fix(format!(
                "{name} does not load Pair from {} after the install",
                root.display()
            ))),
        }
    }
}

fn write_lane_record(state: &Path, record: &lane_pair::LaneRecord) -> Result<(), String> {
    fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(state).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file, record).map_err(|e| e.to_string())?;
    file.persist(state.join(lane_pair::RECORD_FILE))
        .map_err(|e| e.error.to_string())?;
    Ok(())
}
