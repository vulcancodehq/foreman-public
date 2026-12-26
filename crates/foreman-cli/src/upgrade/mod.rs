mod apply;
mod archive;
mod distribution;
pub(crate) mod install;
mod lane_accounts;
pub(crate) mod lane_pair;
mod legacy_sockets;
mod manifests;
mod ops;
mod paths;
mod plan;
mod plugins;
mod preview;
pub(crate) mod rundir;
mod services;
mod sidecars;
mod system_helper;

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Args};
use foreman_contract::vocab::CONTRACT_VERSION;
use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::privilege::rundir::{DirOwner, RundirRoots};
use foreman_ipc::{current_egid, current_euid, resolve_foreman_state_dir_from};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK};
use serde::Serialize;
use serde_json::Value;

use crate::RpcOptions;
use archive::{ReleaseAssets, parse_release_tag};
use distribution::find_previous_distribution;
use lane_accounts::LaneAccounts;
pub(crate) use ops::CmdOutput;
use ops::{RealUpgradeOps, UpgradeOps};
use paths::{
    detect_target_from, normalize_release_flag, prepend_bin_to_path, resolve_releases_dir,
    validate_repo,
};
pub(crate) use paths::{infer_default_prefix, validate_absolute_path};
use preview::{Preview, SudoPrompt, format_sudo_prompts};
use rundir::Rundir;
pub(crate) use services::SYSTEM_LAUNCHDAEMONS_DIR;
use services::{ServiceTarget, discover_services, user_service_manifest_path};
#[cfg(target_os = "macos")]
pub(crate) use services::{foremand_launchagent, sidecar_launchd_manifests};

pub(crate) const DEFAULT_RELEASE_REPO: &str = "vulcancodehq/foreman";
pub(crate) const NATIVE_BINARIES: [&str; 10] = [
    "foreman",
    "pair",
    "foremand",
    "foreman-brokerd",
    "foreman-relayd",
    "foreman-reviewerd",
    "foreman-qad",
    COORDINATORD_BINARY,
    PANE_BRIDGE_BINARY,
    "foreman-diagd",
];
const COORDINATORD_BINARY: &str = "foreman-coordinatord";
const PANE_BRIDGE_BINARY: &str = "foreman-pane-bridge";
/// Absent from releases that predate them, which `foreman upgrade --release` still installs.
const LATER_BINARIES: [&str; 2] = [COORDINATORD_BINARY, PANE_BRIDGE_BINARY];

#[derive(Debug, Args)]
pub(crate) struct UpgradeArgs {
    #[command(flatten)]
    pub(crate) mode: UpgradeModeFlags,
    /// Target semver release (e.g. `0.266.6` or `v0.266.6`; default: latest published release).
    #[arg(long, value_name = "VERSION")]
    pub(crate) release: Option<String>,
    /// GitHub repository hosting releases (default: `vulcancodehq/foreman`).
    #[arg(long, default_value = DEFAULT_RELEASE_REPO, value_name = "OWNER/NAME")]
    pub(crate) repo: String,
    /// Install prefix containing `bin/` and `share/foreman/` (default: inferred from binary or `/usr/local`).
    #[arg(long, value_name = "PATH")]
    pub(crate) prefix: Option<PathBuf>,
    /// Directory where `foreman-distribution-<ver>.tar.gz` archives are extracted.
    #[arg(long, value_name = "PATH")]
    pub(crate) releases_dir: Option<PathBuf>,
    /// Skip launchd manifest refresh, boot rundir provisioning, and service starts or restarts.
    #[arg(long)]
    pub(crate) skip_services: bool,
    /// Skip post-upgrade `foreman doctor` verification.
    #[arg(long)]
    pub(crate) skip_doctor: bool,
    /// Reinstall the current version and bypass the active-lane check.
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Debug, Args, Default)]
#[command(group(ArgGroup::new("upgrade_mode").args(["check", "dry_run"])))]
pub(crate) struct UpgradeModeFlags {
    /// Inspect installed binary, version, state dir, target release, and service manifests without mutating.
    #[arg(long)]
    pub(crate) check: bool,
    /// Resolve target release and preview planned upgrade steps without mutating.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    fn from_os(os: &str) -> Self {
        if os == "macos" {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct UpgradeStep {
    step: String,
    status: &'static str,
    detail: String,
}

#[derive(Debug, Serialize)]
struct UpgradeOutput {
    version: String,
    contract: u64,
    mode: &'static str,
    status: &'static str,
    dry_run: bool,
    current_version: String,
    target_version: Option<String>,
    repo: String,
    target: String,
    prefix: String,
    releases_dir: Option<String>,
    binary_path: Option<String>,
    state_dir: Option<String>,
    service_manifest: Option<String>,
    service_manifest_exists: bool,
    installed_services: Vec<String>,
    steps: Vec<UpgradeStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sudo_prompts: Option<Vec<SudoPrompt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_assets_inspected: Option<bool>,
}

#[derive(Debug, Clone)]
struct UpgradeEnv {
    current_version: String,
    platform: Platform,
    host_os: String,
    host_arch: String,
    uid: u32,
    gid: u32,
    current_exe: Option<PathBuf>,
    home: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    xdg_state_home: Option<PathBuf>,
    path_env: String,
    temp_dir: PathBuf,
    roles_helper: PathBuf,
    rundir_helper: PathBuf,
    rundir_roots: RundirRoots,
    system_launchd_dir: PathBuf,
    system_systemd_dir: PathBuf,
    lane_releases_dir: PathBuf,
}

impl UpgradeEnv {
    fn from_host() -> Result<Self, CliError> {
        let platform = Platform::from_os(std::env::consts::OS);
        let lane_releases = std::env::var_os(lane_pair::LANE_RELEASES_ENV);
        Ok(Self {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            platform,
            host_os: std::env::consts::OS.to_owned(),
            host_arch: std::env::consts::ARCH.to_owned(),
            uid: current_euid(),
            gid: current_egid(),
            current_exe: std::env::current_exe().ok(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            path_env: std::env::var("PATH").unwrap_or_default(),
            temp_dir: std::env::temp_dir(),
            roles_helper: PathBuf::from(crate::roles::HELPER_PATH),
            rundir_helper: PathBuf::from(rundir::HELPER_PATH),
            rundir_roots: RundirRoots::system(),
            system_launchd_dir: PathBuf::from(SYSTEM_LAUNCHDAEMONS_DIR),
            system_systemd_dir: PathBuf::from("/etc/systemd/system"),
            lane_releases_dir: lane_pair::lane_releases_dir(platform, lane_releases)?,
        })
    }
}

fn progress(json_mode: bool, msg: &str) {
    if !json_mode {
        let _ = writeln!(io::stderr(), "==> {msg}");
        let _ = io::stderr().flush();
    }
}

fn emit_upgrade_output(
    json_mode: bool,
    output: &UpgradeOutput,
    exit_code: i32,
) -> Result<i32, CliError> {
    emit_json_or(json_mode, output, || format_human_summary(output))?;
    Ok(exit_code)
}

fn format_human_summary(output: &UpgradeOutput) -> String {
    let target_str = output
        .target_version
        .as_deref()
        .map(|v| format!(" -> {v}"))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "foreman upgrade ({}, {}): version {}{} (contract {}, target {})",
        output.mode,
        output.status,
        output.current_version,
        target_str,
        output.contract,
        output.target
    )];
    lines.push(format!("  prefix: {}", output.prefix));
    if let Some(ref rel) = output.releases_dir {
        lines.push(format!("  releases-dir: {rel}"));
    }
    for step in &output.steps {
        lines.push(format!(
            "  {}: [{}] {}",
            step.step, step.status, step.detail
        ));
    }
    if let Some(prompts) = &output.sudo_prompts {
        lines.extend(format_sudo_prompts(prompts, output.target_assets_inspected));
    }
    lines.join("\n")
}

pub(crate) fn run_upgrade(rpc: RpcOptions<'_>, args: UpgradeArgs) -> Result<i32, CliError> {
    let env = UpgradeEnv::from_host()?;
    let ops = RealUpgradeOps;
    let (output, exit_code) = execute_upgrade(rpc, args, &env, &ops)?;
    emit_upgrade_output(rpc.json, &output, exit_code)
}

impl UpgradeStep {
    fn new(step: impl Into<String>, status: &'static str, detail: impl Into<String>) -> Self {
        Self {
            step: step.into(),
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpgradeMode {
    Inspect,
    Preview,
    Apply,
}

impl UpgradeMode {
    fn name(self) -> &'static str {
        match self {
            Self::Inspect => "check",
            Self::Preview => "dry-run",
            Self::Apply => "apply",
        }
    }
}

struct UpgradeRun<'a> {
    rpc: RpcOptions<'a>,
    args: UpgradeArgs,
    env: &'a UpgradeEnv,
    ops: &'a dyn UpgradeOps,
    repo: foreman_protocol::RepoSlug,
    target: &'static str,
    requested_version: Option<String>,
    prefix: PathBuf,
    releases: Option<PathBuf>,
    state: Option<PathBuf>,
    services: Vec<ServiceTarget>,
    rundir: Option<Rundir>,
    upgraded_path: String,
    mode: UpgradeMode,
}

impl<'a> UpgradeRun<'a> {
    fn prepare(
        rpc: RpcOptions<'a>,
        args: UpgradeArgs,
        env: &'a UpgradeEnv,
        ops: &'a dyn UpgradeOps,
    ) -> Result<Self, CliError> {
        let repo = validate_repo(&args.repo)?;
        let requested_version = args
            .release
            .as_deref()
            .map(normalize_release_flag)
            .transpose()?;
        let target = detect_target_from(&env.host_os, &env.host_arch)?;
        let prefix = match args.prefix.as_deref() {
            Some(path) => validate_absolute_path("--prefix", path)?,
            None => infer_default_prefix(env.current_exe.as_deref()),
        };
        let releases = resolve_releases_dir(
            args.releases_dir.as_deref(),
            env.xdg_data_home.as_deref(),
            env.home.as_deref(),
        )?;
        let state = resolve_foreman_state_dir_from(
            env.xdg_state_home.as_deref().map(Path::as_os_str),
            env.home.as_deref().map(Path::as_os_str),
        );
        let mode = if args.mode.check {
            UpgradeMode::Inspect
        } else if args.mode.dry_run {
            UpgradeMode::Preview
        } else {
            UpgradeMode::Apply
        };
        let upgraded_path = prepend_bin_to_path(&prefix.join("bin"), &env.path_env);
        Ok(Self {
            rpc,
            args,
            env,
            ops,
            repo,
            target,
            requested_version,
            prefix,
            releases,
            state,
            services: discover_services(env),
            rundir: None,
            upgraded_path,
            mode,
        })
    }

    fn output(
        &self,
        status: &'static str,
        target_version: Option<String>,
        steps: Vec<UpgradeStep>,
    ) -> UpgradeOutput {
        let manifest = user_service_manifest_path(self.env.platform, self.env.home.as_deref());
        UpgradeOutput {
            version: self.env.current_version.clone(),
            contract: CONTRACT_VERSION,
            mode: self.mode.name(),
            status,
            dry_run: self.mode == UpgradeMode::Preview,
            current_version: self.env.current_version.clone(),
            target_version,
            repo: self.repo.to_string(),
            target: self.target.to_owned(),
            prefix: self.prefix.display().to_string(),
            releases_dir: self.releases.as_deref().map(display_path),
            binary_path: self.env.current_exe.as_deref().map(display_path),
            state_dir: self.state.as_deref().map(display_path),
            service_manifest_exists: manifest.as_ref().is_some_and(|p| p.is_file()),
            service_manifest: manifest.as_deref().map(display_path),
            installed_services: self
                .services
                .iter()
                .filter(|s| s.installed)
                .map(|s| display_path(&s.manifest_path))
                .collect(),
            steps,
            sudo_prompts: None,
            target_assets_inspected: None,
        }
    }

    fn needs_native_install(&self, version: &str) -> bool {
        version != self.env.current_version || self.args.force
    }

    fn lane_accounts(&self, status: &Result<Option<Value>, String>) -> LaneAccounts<'_> {
        LaneAccounts {
            ops: self.ops,
            json: self.rpc.json,
            env: lane_pair::LaneEnv::from_status(
                status
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .unwrap_or(&Value::Null),
            ),
            users: match status {
                Ok(Some(status)) => Ok(lane_pair::lane_users(status)),
                Ok(None) => Err("foremand is not running".to_owned()),
                Err(err) => Err(format!("foremand status unavailable ({err})")),
            },
            founder_path: &self.upgraded_path,
            state_dir: self.state.as_deref(),
            lane_releases: &self.env.lane_releases_dir,
            foreman_bin: self.prefix.join("bin/foreman"),
        }
    }

    fn discover_rundir(&self, status: Option<&Value>) -> Option<Rundir> {
        if self.env.platform != Platform::MacOs
            || (self.mode != UpgradeMode::Inspect && self.args.skip_services)
        {
            return None;
        }
        let socket = rundir::discover_lane_socket(
            status,
            self.env.home.as_deref(),
            self.env.xdg_config_home.as_deref(),
            self.env.uid,
        );
        Some(Rundir::new(
            socket,
            DirOwner {
                uid: self.env.uid,
                gid: self.env.gid,
            },
            self.env.rundir_roots.clone(),
            &self.env.rundir_helper,
            &self.env.system_launchd_dir,
        ))
    }
}

fn display_path(path: &Path) -> String {
    path.display().to_string()
}

fn execute_upgrade(
    rpc: RpcOptions<'_>,
    args: UpgradeArgs,
    env: &UpgradeEnv,
    ops: &dyn UpgradeOps,
) -> Result<(UpgradeOutput, i32), CliError> {
    let mut run = UpgradeRun::prepare(rpc, args, env, ops)?;
    progress(rpc.json, "Reading foremand status...");
    let status = ops.query_status(&rpc);
    run.rundir = run.discover_rundir(status.as_ref().ok().and_then(Option::as_ref));
    if run.mode == UpgradeMode::Inspect {
        return Ok((run.inspect(&run.lane_accounts(&status)), EXIT_OK));
    }
    let releases = run.releases.as_deref().ok_or_else(|| {
        CliError::runtime("unable to resolve releases directory: pass --releases-dir <PATH> or set absolute XDG_DATA_HOME or HOME")
    })?;
    let mut steps = Vec::new();
    if run.mode == UpgradeMode::Apply
        && apply::report_active_lanes(run.args.force, &status, &mut steps)?
    {
        return Ok((run.output("blocked", None, steps), EXIT_FINDINGS));
    }
    progress(rpc.json, &format!("Resolving release from {}...", run.repo));
    let release = ops
        .resolve_release(run.repo.as_str(), run.requested_version.as_deref())
        .map_err(|e| {
            CliError::runtime(format!("failed to resolve release from {}: {e}", run.repo))
        })?;
    let version =
        parse_release_tag(&release, run.requested_version.as_deref()).map_err(CliError::runtime)?;
    steps.push(UpgradeStep::new(
        "release",
        "ok",
        format!("resolved v{version} from {}", run.repo),
    ));
    let previous = find_previous_distribution(releases, &version);
    let target = TargetRelease {
        releases,
        version: &version,
        previous: previous.as_deref(),
        assets: ReleaseAssets::new(&release, &version, run.target),
    };
    if run.mode == UpgradeMode::Preview {
        let mut preview = Preview {
            steps,
            ..Preview::default()
        };
        run.preview(&target, &run.lane_accounts(&status), &mut preview);
        let output = UpgradeOutput {
            sudo_prompts: Some(preview.sudo_prompts),
            target_assets_inspected: Some(!run.needs_native_install(&version)),
            ..run.output("planned", Some(version), preview.steps)
        };
        return Ok((output, EXIT_OK));
    }
    let (outcome, code) = if run.needs_native_install(&version) {
        run.apply(&target, &status, &mut steps)?
    } else {
        run.converge(&target, &status, &mut steps)?
    };
    Ok((run.output(outcome, Some(version), steps), code))
}

struct TargetRelease<'a> {
    releases: &'a Path,
    version: &'a str,
    previous: Option<&'a Path>,
    assets: ReleaseAssets<'a>,
}

pub(crate) use install::{ELEVATED_COMMAND, run_elevated};

#[cfg(test)]
#[path = "../../tests/integration/upgrade/mod.rs"]
mod tests;
