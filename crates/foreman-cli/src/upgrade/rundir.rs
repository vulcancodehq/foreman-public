use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use foreman_ipc::privilege::rundir::{
    Accounts, DirOwner, FlatSocketRequest, PRIVATE_RUN_DIR, RundirLayout, RundirRequest,
    RundirRoots, direct_child, is_reserved_child,
};
use foreman_ipc::{IpcError, TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::{RUN_DIR, SidecarDirs};
use plist::{Dictionary, Value as Plist};
use serde::Deserialize;
use serde_json::Value;

use super::install::{
    ELEVATED_COMMAND, SharedAssets, SystemAsset, check_system_file, open_system_file,
    open_trusted_asset, stage_asset,
};
use super::paths::is_safe_env_base_dir;
use super::services::{ServiceTarget, foremand_launchagent, sidecar_launchd_manifests};
use super::system_helper::{HELPER_MODE, SystemHelper};
use super::{Preview, UpgradeRun, UpgradeStep};

pub(crate) const HELPER_PATH: &str = "/usr/local/libexec/foreman/rundir-helper";
pub(crate) const REPAIR: &str = "run `foreman upgrade`";
const LABEL: &str = "com.vulcancodehq.foreman.rundir";
const STEP: &str = "rundir";
const PLIST_MODE: u32 = 0o644;

pub(crate) fn plist_path(system_launchd_dir: &Path) -> PathBuf {
    system_launchd_dir.join(format!("{LABEL}.plist"))
}

pub(crate) fn read_system_plist(path: &Path, owner: DirOwner) -> Result<Option<Plist>, String> {
    let Some(file) = open_trusted_asset(path, owner.uid)? else {
        return Ok(None);
    };
    check_system_file(path, &file, owner, PLIST_MODE)?;
    Plist::from_reader(file)
        .map(Some)
        .map_err(|err| format!("{}: {err}", path.display()))
}

#[derive(Deserialize)]
struct LaneConfig {
    lane_socket_path: Option<PathBuf>,
}

pub(crate) fn discover_lane_socket(
    status: Option<&Value>,
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
    uid: u32,
) -> Result<Option<PathBuf>, String> {
    if let Some(path) = status.and_then(|status| status.get("lane_socket_path")) {
        return match path {
            Value::Null => Ok(None),
            Value::String(path) if !path.is_empty() => Ok(Some(PathBuf::from(path))),
            _ => Err("foremand reported an unusable lane_socket_path".to_owned()),
        };
    }
    let policy = TrustedFilePolicy::system(uid)
        .allow_root_owner(true)
        .require_parent_owner(false)
        .max_bytes(1024 * 1024);
    let read = |path: &Path, optional| {
        read_trusted_bytes(path, &policy.clone().optional(optional)).map_err(|err| err.to_string())
    };
    let agent = match foremand_launchagent(home) {
        Some(path) => read(&path, true)?.map(|bytes| (path, bytes)),
        None => None,
    };
    let (explicit, runs_foremand) = match &agent {
        Some((path, bytes)) => {
            let error = |err: &dyn std::fmt::Display| format!("{}: {err}", path.display());
            let plist =
                Plist::from_reader(std::io::Cursor::new(bytes)).map_err(|err| error(&err))?;
            let args = program_arguments(&plist).map_err(|err| error(&err))?;
            let overridden = plist
                .as_dictionary()
                .is_some_and(|plist| plist.contains_key("Program"));
            (
                config_argument(&args).map_err(|err| error(&err))?,
                !overridden && Path::new(args[0]).ends_with("foremand"),
            )
        }
        None => (None, false),
    };
    let default = || {
        xdg_config_home
            .filter(|path| is_safe_env_base_dir(path))
            .map(Path::to_owned)
            .or_else(|| {
                home.filter(|path| is_safe_env_base_dir(path))
                    .map(|path| path.join(".config"))
            })
            .map(|base| base.join("foreman/foremand.yaml"))
    };
    let optional = explicit.is_none();
    let config = explicit.or_else(default);
    let yaml = match &config {
        Some(path) => read(path, optional)?.map(|yaml| (path, yaml)),
        None => None,
    };
    match yaml {
        Some((path, yaml)) => match serde_yaml_ng::from_slice::<LaneConfig>(&yaml) {
            Ok(LaneConfig {
                lane_socket_path: Some(socket),
            }) if socket.as_os_str().is_empty() => {
                Err(format!("{}: lane_socket_path is empty", path.display()))
            }
            Ok(config) => Ok(config.lane_socket_path),
            Err(err) => Err(format!("{}: {err}", path.display())),
        },
        None if runs_foremand => Ok(None),
        None => Err(
            "foremand did not report it, and no LaunchAgent or configuration names it".to_owned(),
        ),
    }
}

fn config_argument(args: &[&str]) -> Result<Option<PathBuf>, &'static str> {
    let mut config = None;
    let mut args = args.iter().skip(1);
    while let Some(&arg) = args.next() {
        let path = if arg == "--config" {
            args.next().copied().unwrap_or_default()
        } else if let Some(path) = arg.strip_prefix("--config=") {
            path
        } else {
            continue;
        };
        if !Path::new(path).is_absolute() {
            return Err("--config does not name an absolute path");
        }
        if config.replace(PathBuf::from(path)).is_some() {
            return Err("--config appears more than once");
        }
    }
    Ok(config)
}

fn program_arguments(plist: &Plist) -> Result<Vec<&str>, &'static str> {
    plist
        .as_dictionary()
        .and_then(|plist| plist.get("ProgramArguments")?.as_array())
        .and_then(|args| {
            args.iter()
                .map(Plist::as_string)
                .collect::<Option<Vec<_>>>()
        })
        .filter(|args| {
            args.first()
                .is_some_and(|program| !program.trim().is_empty() && !program.contains('\0'))
        })
        .ok_or("ProgramArguments is not a usable command")
}

enum Lane {
    Child(String),
    Reserved(String),
    Unmanaged,
    Unknown(String),
}

impl Lane {
    fn from_socket(socket: Result<Option<PathBuf>, String>) -> Self {
        let socket = match socket {
            Ok(Some(socket)) => socket,
            Ok(None) => return Self::Unmanaged,
            Err(err) => return Self::Unknown(err),
        };
        let Some((dir, _)) = plain_path(&socket)
            .and_then(|socket| socket.rsplit_once('/'))
            .filter(|(_, name)| !name.is_empty())
        else {
            return Self::Unknown(format!(
                "{} is not a plain absolute path to a socket",
                socket.display()
            ));
        };
        let child = [RUN_DIR, PRIVATE_RUN_DIR]
            .into_iter()
            .find_map(|run_dir| direct_child(run_dir, dir));
        match child {
            Some(child) if is_reserved_child(child) => Self::Reserved(child.to_owned()),
            Some(child) => Self::Child(child.to_owned()),
            None => Self::Unmanaged,
        }
    }
}

fn plain_path(path: &Path) -> Option<&str> {
    let normalized: PathBuf = path
        .components()
        .filter(|part| !matches!(part, Component::ParentDir))
        .collect();
    let plain = path.is_absolute() && normalized.as_os_str() == path.as_os_str();
    path.to_str().filter(|path| plain && !path.contains('\0'))
}

fn boot_plist(command: &[&str]) -> Plist {
    let command = command
        .iter()
        .map(|arg| Plist::String((*arg).to_owned()))
        .collect();
    let mut plist = Dictionary::new();
    plist.insert("Label".into(), Plist::String(LABEL.into()));
    plist.insert("ProgramArguments".into(), Plist::Array(command));
    plist.insert("RunAtLoad".into(), Plist::Boolean(true));
    plist.insert("ProcessType".into(), Plist::String("Standard".into()));
    Plist::Dictionary(plist)
}

fn is_legacy_command(command: &[&str]) -> bool {
    let &[
        foreman,
        ELEVATED_COMMAND,
        "ensure-rundir",
        "--run-dir",
        run_dir @ (RUN_DIR | PRIVATE_RUN_DIR),
        "--lane-dir",
        lane_dir,
        "--uid",
        uid,
        "--gid",
        gid,
    ] = command
    else {
        return false;
    };
    let valid_id = |text: &str, reserved: &[u32]| {
        text.parse::<u32>()
            .is_ok_and(|id| id.to_string() == text && !reserved.contains(&id))
    };
    plain_path(Path::new(foreman)).is_some()
        && Path::new(foreman).ends_with("bin/foreman")
        && direct_child(run_dir, lane_dir).is_some()
        && valid_id(uid, &[0, u32::MAX])
        && valid_id(gid, &[u32::MAX])
}

enum BootJob {
    Absent,
    Helper,
    Legacy,
    Untrusted(String),
}

pub(crate) struct Rundir {
    lane: Lane,
    has_sidecars: bool,
    founder: DirOwner,
    roots: RundirRoots,
    helper: PathBuf,
    manifest: PathBuf,
}

impl Rundir {
    pub(crate) fn new(
        socket: Result<Option<PathBuf>, String>,
        founder: DirOwner,
        roots: RundirRoots,
        helper: &Path,
        system_launchd_dir: &Path,
    ) -> Self {
        Self {
            lane: Lane::from_socket(socket),
            has_sidecars: sidecar_launchd_manifests(system_launchd_dir)
                .any(|(_, _, manifest)| manifest.is_file()),
            founder,
            roots,
            helper: helper.to_owned(),
            manifest: plist_path(system_launchd_dir),
        }
    }

    pub(crate) fn manages_lane(&self) -> bool {
        matches!(self.lane, Lane::Child(_))
    }

    pub(crate) fn is_managed(&self) -> bool {
        self.manages_lane() || (self.has_sidecars && matches!(self.lane, Lane::Unmanaged))
    }

    fn request(&self) -> Result<RundirRequest, String> {
        match &self.lane {
            Lane::Child(child) => {
                RundirRequest::new(RUN_DIR, &format!("{RUN_DIR}/{child}"), self.founder)
            }
            Lane::Reserved(child) => Err(format!(
                "lane_socket_path uses {RUN_DIR}/{child}, a name reserved for a sidecar. First move it to another child such as {RUN_DIR}/lane"
            )),
            Lane::Unmanaged if self.has_sidecars => RundirRequest::without_lane(self.founder),
            Lane::Unmanaged => Err(format!(
                "lane_socket_path is not in a provisioned child of {RUN_DIR}"
            )),
            Lane::Unknown(err) => Err(format!("cannot determine lane_socket_path ({err})")),
        }
    }

    pub(crate) fn lane_differences(&self) -> Vec<String> {
        self.layout_differences(|request| RundirLayout::lane_only(&self.roots, request))
    }

    fn directory_differences(&self, accounts: &dyn Accounts) -> Vec<String> {
        self.layout_differences(|request| RundirLayout::resolve(&self.roots, request, accounts))
    }

    pub(crate) fn findings(&self, owner: DirOwner, accounts: &dyn Accounts) -> Vec<String> {
        if self.is_managed() {
            let mut findings = Vec::from_iter(self.check_helper(owner).err());
            findings.extend(self.check_boot_plist(owner).err());
            findings.extend(self.directory_differences(accounts));
            return findings;
        }
        let job = match self.boot_job(owner) {
            BootJob::Absent | BootJob::Helper => None,
            BootJob::Legacy => Some(format!(
                "{} runs the founder-writable foreman as root at boot",
                self.manifest.display()
            )),
            BootJob::Untrusted(err) => Some(err),
        };
        let lane = match &self.lane {
            Lane::Unknown(_) if !self.has_sidecars && job.is_none() => None,
            Lane::Child(_) | Lane::Unmanaged => None,
            Lane::Reserved(_) | Lane::Unknown(_) => self.request().err(),
        };
        lane.into_iter().chain(job).collect()
    }

    pub(crate) fn unmanaged_reason(&self) -> Option<String> {
        self.request().err().filter(|_| !self.is_managed())
    }

    fn boot_job(&self, owner: DirOwner) -> BootJob {
        let inspect = || -> Result<BootJob, String> {
            let Some(plist) = read_system_plist(&self.manifest, owner)? else {
                return Ok(BootJob::Absent);
            };
            let path = self.manifest.display();
            let args = program_arguments(&plist).map_err(|err| format!("{path}: {err}"))?;
            if plist == boot_plist(&args) {
                let helper_args = args[1..].iter().map(OsString::from);
                if self.helper.to_str() == Some(args[0])
                    && RundirRequest::from_args(helper_args).is_ok()
                {
                    self.check_helper(owner)?;
                    return Ok(BootJob::Helper);
                }
                if is_legacy_command(&args) {
                    return Ok(BootJob::Legacy);
                }
            }
            Err(format!("{path} is not a boot job that Foreman installs"))
        };
        inspect().unwrap_or_else(BootJob::Untrusted)
    }

    fn layout_differences(
        &self,
        layout: impl FnOnce(&RundirRequest) -> Result<RundirLayout, IpcError>,
    ) -> Vec<String> {
        self.request()
            .and_then(|request| layout(&request).map_err(|err| err.to_string()))
            .map_or_else(|err| vec![err], |layout| layout.differences())
    }

    fn launchdaemon(&self, args: &[String]) -> Result<Plist, String> {
        let helper = self
            .helper
            .to_str()
            .ok_or("the boot rundir LaunchDaemon requires a UTF-8 executable path")?;
        let command: Vec<_> = std::iter::once(helper)
            .chain(args.iter().map(String::as_str))
            .collect();
        Ok(boot_plist(&command))
    }

    pub(crate) fn check_helper(&self, owner: DirOwner) -> Result<(), String> {
        open_system_file(&self.helper, owner, HELPER_MODE).map(drop)
    }

    pub(crate) fn check_boot_plist(&self, owner: DirOwner) -> Result<(), String> {
        self.compare_plist(&self.launchdaemon(&self.request()?.to_args())?, owner)
    }

    fn compare_plist(&self, expected: &Plist, owner: DirOwner) -> Result<(), String> {
        let path = self.manifest.display();
        let actual = read_system_plist(&self.manifest, owner)?
            .ok_or_else(|| format!("{path} is missing"))?;
        if &actual != expected {
            return Err(format!("{path} differs from the expected boot plist"));
        }
        Ok(())
    }

    pub(super) fn inspect(&self, run: &UpgradeRun<'_>, steps: &mut Vec<UpgradeStep>) {
        if self.is_managed() {
            steps.push(SystemHelper::rundir(run.env).inspect(run));
        }
        let findings = self.findings(run.ops.system_asset_owner(), run.ops.accounts());
        if !findings.is_empty() {
            let detail = format!("{}. To repair, {REPAIR}.", findings.join(". "));
            steps.push(UpgradeStep::new(STEP, "differs", detail));
        } else if self.is_managed() {
            steps.push(UpgradeStep::new(STEP, "current", self.location()));
        }
    }

    pub(super) fn preview(&self, run: &UpgradeRun<'_>, inspect_target: bool, out: &mut Preview) {
        let owner = run.ops.system_asset_owner();
        if self.is_managed() {
            SystemHelper::rundir(run.env).preview(run, inspect_target, out);
            out.step(STEP, "planned", self.location());
            let mut drift = Vec::from_iter(self.check_boot_plist(owner).err());
            drift.extend(self.directory_differences(run.ops.accounts()));
            if self.request().is_ok() && !drift.is_empty() {
                out.sudo(STEP, drift.join(". "));
            }
            return;
        }
        let findings = self.findings(owner, run.ops.accounts());
        if !findings.is_empty() {
            let detail = if self.can_retire(run) {
                out.sudo(STEP, findings.join(". "));
                format!(
                    "remove {}. {}",
                    self.manifest.display(),
                    findings.join(". ")
                )
            } else {
                findings.join(". ")
            };
            out.step(STEP, "planned", detail);
        }
    }

    pub(super) fn apply(
        &self,
        run: &UpgradeRun<'_>,
        assets: &SharedAssets,
        stage: &Path,
        steps: &mut Vec<UpgradeStep>,
    ) -> Result<(), String> {
        let result = if self.is_managed() {
            let helper = SystemHelper::rundir(run.env).apply(run, assets, stage);
            let current = helper.status == "ok";
            steps.push(helper);
            if current {
                self.repair(run, stage)
                    .map(|action| Some(format!("{action}: {}", self.location())))
            } else {
                Err(format!(
                    "{} does not match the release, so the boot plist and directories were not changed",
                    self.helper.display()
                ))
            }
        } else {
            self.retire(run)
        };
        match result {
            Ok(Some(detail)) => steps.push(UpgradeStep::new(STEP, "ok", detail)),
            Ok(None) => {}
            Err(err) => {
                steps.push(UpgradeStep::new(STEP, "failed", err.clone()));
                return Err(err);
            }
        }
        self.request().map(drop)
    }

    fn can_retire(&self, run: &UpgradeRun<'_>) -> bool {
        !matches!(self.lane, Lane::Unknown(_))
            && matches!(self.boot_job(run.ops.system_asset_owner()), BootJob::Legacy)
    }

    fn retire(&self, run: &UpgradeRun<'_>) -> Result<Option<String>, String> {
        let removed = if self.can_retire(run) {
            self.remove_boot_job(run)?;
            Some(format!(
                "removed {}, which ran the founder-writable foreman as root",
                self.manifest.display()
            ))
        } else {
            None
        };
        let findings = self.findings(run.ops.system_asset_owner(), run.ops.accounts());
        if findings.is_empty() {
            return Ok(removed);
        }
        Err(findings
            .into_iter()
            .chain(removed)
            .collect::<Vec<_>>()
            .join(". "))
    }

    fn remove_boot_job(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        let args = [
            OsStr::new("-f"),
            OsStr::new("--"),
            self.manifest.as_os_str(),
        ];
        run.ops
            .run_service_command(true, "/bin/rm", &args, run.rpc.json)?;
        let owner = run.ops.system_asset_owner();
        if open_trusted_asset(&self.manifest, owner.uid)?.is_some() {
            return Err(format!("{} was not removed", self.manifest.display()));
        }
        let job =
            ServiceTarget::system_launchd(STEP.to_owned(), LABEL.to_owned(), self.manifest.clone());
        let unload = || match run.ops.is_service_loaded(&job)? {
            true => job.unload_launchd(run),
            false => Ok(()),
        };
        unload().map_err(|err| format!("removed {}, but {err}", self.manifest.display()))
    }

    fn repair(&self, run: &UpgradeRun<'_>, stage: &Path) -> Result<&'static str, String> {
        let owner = run.ops.system_asset_owner();
        let args = self.request()?.to_args();
        let expected = self.launchdaemon(&args)?;
        self.check_helper(owner)?;
        let accounts = run.ops.accounts();
        let repair_dirs = !self.directory_differences(accounts).is_empty();
        let repair_plist = self.compare_plist(&expected, owner).is_err();
        if !repair_dirs && !repair_plist {
            return Ok("already current");
        }
        if repair_plist {
            let mut xml = Vec::new();
            expected
                .to_writer_xml(&mut xml)
                .map_err(|err| err.to_string())?;
            let file = stage_asset(stage, &xml)?;
            run.ops.replace_system_asset(
                file.path(),
                &self.manifest,
                SystemAsset::CreateOrReplace(PLIST_MODE),
                run.rpc.json,
            )?;
            self.compare_plist(&expected, owner)?;
        }
        if repair_dirs {
            self.run_helper(run, &args)?;
            let differences = self.directory_differences(accounts);
            if !differences.is_empty() {
                return Err(differences.join(". "));
            }
        }
        Ok("provisioned")
    }

    fn run_helper(&self, run: &UpgradeRun<'_>, args: &[String]) -> Result<(), String> {
        self.check_helper(run.ops.system_asset_owner())?;
        let helper = self
            .helper
            .to_str()
            .ok_or("the rundir helper requires a UTF-8 path")?;
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        run.ops
            .run_service_command(true, helper, &args, run.rpc.json)
    }

    pub(super) fn remove_flat_sockets(
        &self,
        run: &UpgradeRun<'_>,
        sidecars: Vec<SidecarDirs>,
    ) -> Result<(), String> {
        self.run_helper(run, &FlatSocketRequest::new(sidecars).to_args())
    }

    fn location(&self) -> String {
        format!(
            "{}, {} and {}",
            self.roots.run_dir.display(),
            self.roots.log_dir.display(),
            self.manifest.display()
        )
    }
}
