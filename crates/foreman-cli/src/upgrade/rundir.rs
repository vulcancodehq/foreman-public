use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, open_dir_nofollow, read_trusted_bytes};
use foreman_protocol::RUN_DIR;
use nix::fcntl::AtFlags;
use nix::sys::stat::fstatat;
use plist::{Dictionary, Value as Plist};
use serde::Deserialize;
use serde_json::Value;

use super::install::{
    ELEVATED_COMMAND, ElevatedOperation, SystemAsset, open_asset, stage_asset, validate_rundir,
};
use super::paths::is_safe_env_base_dir;
use super::services::foremand_launchagent;
use super::{UpgradeRun, UpgradeStep};

pub(crate) const PRIVATE_RUN_DIR: &str = "/private/var/run/foreman";
pub(crate) const REPAIR: &str = "run `foreman upgrade`";
const LABEL: &str = "com.vulcancodehq.foreman.rundir";
const PLIST_MODE: u32 = 0o644;
const DIR_MODE: libc::mode_t = 0o755;

pub(crate) fn plist_path(system_launchd_dir: &Path) -> PathBuf {
    system_launchd_dir.join(format!("{LABEL}.plist"))
}

pub(super) fn child_name<'a>(run_dir: &str, lane_dir: &'a str) -> Option<&'a str> {
    let child = lane_dir.strip_prefix(run_dir)?.strip_prefix('/')?;
    (!child.is_empty()
        && !child.starts_with('-')
        && child
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(child)
}

fn lane_child(socket: &Path) -> Option<&str> {
    let (parent, name) = socket.to_str()?.rsplit_once('/')?;
    if matches!(name, "" | "." | "..") || name.contains('\0') {
        return None;
    }
    [RUN_DIR, PRIVATE_RUN_DIR]
        .into_iter()
        .find_map(|run_dir| child_name(run_dir, parent))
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
) -> Option<PathBuf> {
    if let Some(path) = status.and_then(|status| status.get("lane_socket_path")) {
        return path
            .as_str()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
    }
    let policy = TrustedFilePolicy::system(uid)
        .allow_root_owner(true)
        .require_parent_owner(false)
        .max_bytes(1024 * 1024);
    let config = foremand_launchagent(home)
        .and_then(|path| launchagent_config(&path, &policy))
        .or_else(|| {
            let base = xdg_config_home
                .filter(|path| is_safe_env_base_dir(path))
                .map(Path::to_owned)
                .or_else(|| {
                    home.filter(|path| is_safe_env_base_dir(path))
                        .map(|path| path.join(".config"))
                })?;
            Some(base.join("foreman/foremand.yaml"))
        })?;
    let yaml = read_trusted_bytes(&config, &policy).ok()??;
    serde_yaml_ng::from_slice::<LaneConfig>(&yaml)
        .ok()?
        .lane_socket_path
}

fn launchagent_config(plist: &Path, policy: &TrustedFilePolicy<'_>) -> Option<PathBuf> {
    let bytes = read_trusted_bytes(plist, policy).ok()??;
    let value = Plist::from_reader(std::io::Cursor::new(bytes)).ok()?;
    let mut args = value
        .as_dictionary()?
        .get("ProgramArguments")?
        .as_array()?
        .iter()
        .skip(1);
    while let Some(arg) = args.next().and_then(Plist::as_string) {
        if arg == "--config" {
            return args.next()?.as_string().map(PathBuf::from);
        }
        if let Some(path) = arg.strip_prefix("--config=") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

pub(crate) struct Rundir {
    child: String,
    executable: PathBuf,
    manifest: PathBuf,
    uid: u32,
    gid: u32,
}

impl Rundir {
    pub(crate) fn for_socket(
        socket: &Path,
        prefix: &Path,
        system_launchd_dir: &Path,
        uid: u32,
        gid: u32,
    ) -> Option<Self> {
        Some(Self {
            child: lane_child(socket)?.to_owned(),
            executable: prefix.join("bin/foreman"),
            manifest: plist_path(system_launchd_dir),
            uid,
            gid,
        })
    }

    fn lane_dir(&self) -> PathBuf {
        Path::new(RUN_DIR).join(&self.child)
    }

    pub(crate) fn check_directory(&self, system_run_dir: &Path) -> Result<(), String> {
        let lane = self.lane_dir();
        let unavailable = |err: &dyn std::fmt::Display| {
            format!("lane directory {} is unavailable ({err})", lane.display())
        };
        let run = open_dir_nofollow(system_run_dir).map_err(|err| unavailable(&err))?;
        let stat = fstatat(&run, self.child.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|err| unavailable(&err))?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(format!(
                "{} must be a non-symlink directory",
                lane.display()
            ));
        }
        let mode = stat.st_mode & 0o7777;
        if stat.st_uid != self.uid || stat.st_gid != self.gid || mode != DIR_MODE {
            return Err(format!(
                "{} has owner {}:{} and mode {mode:04o}, expected {}:{} and {DIR_MODE:04o}",
                lane.display(),
                stat.st_uid,
                stat.st_gid,
                self.uid,
                self.gid,
            ));
        }
        Ok(())
    }

    fn arguments(&self) -> Result<Vec<OsString>, String> {
        let run_dir = PathBuf::from(RUN_DIR);
        let lane_dir = self.lane_dir();
        validate_rundir(&run_dir, &lane_dir, self.uid, self.gid)?;
        let mut args = vec![ELEVATED_COMMAND.into()];
        args.extend(
            ElevatedOperation::EnsureRundir {
                run_dir,
                lane_dir,
                uid: self.uid,
                gid: self.gid,
            }
            .args(),
        );
        Ok(args)
    }

    fn launchdaemon(&self, args: &[OsString]) -> Result<Plist, String> {
        let command = std::iter::once(self.executable.as_os_str())
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| arg.to_str().map(|arg| Plist::String(arg.to_owned())))
            .collect::<Option<Vec<_>>>()
            .ok_or("the boot rundir LaunchDaemon requires a UTF-8 executable path")?;
        let mut plist = Dictionary::new();
        plist.insert("Label".into(), Plist::String(LABEL.into()));
        plist.insert("ProgramArguments".into(), Plist::Array(command));
        plist.insert("RunAtLoad".into(), Plist::Boolean(true));
        plist.insert("ProcessType".into(), Plist::String("Standard".into()));
        Ok(Plist::Dictionary(plist))
    }

    pub(crate) fn check_boot_plist(&self, owner: u32) -> Result<(), String> {
        self.compare_plist(&self.launchdaemon(&self.arguments()?)?, owner)
    }

    fn compare_plist(&self, expected: &Plist, owner: u32) -> Result<(), String> {
        let path = self.manifest.display();
        let file = open_asset(&self.manifest)?.ok_or_else(|| format!("{path} is missing"))?;
        let metadata = file.metadata().map_err(|err| format!("{path}: {err}"))?;
        if metadata.uid() != owner {
            return Err(format!(
                "{path} has owner uid {}, expected uid {owner}",
                metadata.uid()
            ));
        }
        let mode = metadata.mode() & 0o7777;
        if mode != PLIST_MODE {
            return Err(format!(
                "{path} has mode {mode:04o}, expected {PLIST_MODE:04o}"
            ));
        }
        let actual = Plist::from_reader(file).map_err(|err| format!("{path}: {err}"))?;
        if &actual != expected {
            return Err(format!("{path} differs from the expected boot plist"));
        }
        Ok(())
    }

    pub(super) fn inspect(&self, run: &UpgradeRun<'_>) -> UpgradeStep {
        let differences = self
            .check_directory(&run.env.system_run_dir)
            .err()
            .into_iter()
            .chain(self.check_boot_plist(run.ops.system_asset_owner()).err())
            .collect::<Vec<_>>();
        if differences.is_empty() {
            UpgradeStep::new("rundir", "current", self.location())
        } else {
            UpgradeStep::new(
                "rundir",
                "differs",
                format!("{}. To repair, {REPAIR}.", differences.join(". ")),
            )
        }
    }

    pub(super) fn preview(&self) -> UpgradeStep {
        UpgradeStep::new("rundir", "planned", self.location())
    }

    pub(super) fn apply(&self, run: &UpgradeRun<'_>, stage: &Path) -> UpgradeStep {
        match self.repair(run, stage) {
            Ok(action) => {
                UpgradeStep::new("rundir", "ok", format!("{action}: {}", self.location()))
            }
            Err(err) => UpgradeStep::new("rundir", "failed", err),
        }
    }

    fn repair(&self, run: &UpgradeRun<'_>, stage: &Path) -> Result<&'static str, String> {
        let args = self.arguments()?;
        let expected = self.launchdaemon(&args)?;
        let repair_dir = self.check_directory(&run.env.system_run_dir).is_err();
        let repair_plist = self
            .compare_plist(&expected, run.ops.system_asset_owner())
            .is_err();
        if !repair_dir && !repair_plist {
            return Ok("already current");
        }
        if repair_dir {
            let program = self
                .executable
                .to_str()
                .ok_or("foreman requires a UTF-8 executable path")?;
            let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
            run.ops
                .run_service_command(true, program, &args, run.rpc.json)?;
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
        }
        Ok("provisioned")
    }

    fn location(&self) -> String {
        format!(
            "{} and {}",
            self.lane_dir().display(),
            self.manifest.display()
        )
    }
}
