mod xml;

use std::path::{Component, Path, PathBuf};

use foreman_ipc::privilege::rundir::{Accounts, DirOwner, PRIVATE_LOG_DIR};
use foreman_ipc::{DEFAULT_LOG_DIR, TrustedFilePolicy, open_trusted_dir_chain, read_trusted_bytes};
use foreman_protocol::{SIDECAR_DIRS, SidecarDirs};
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::fstatat;
use plist::Value as Plist;

use super::{CheckStatus, DoctorCheck, DoctorHostPaths, check};
use crate::posix::quote_posix_arg;
use crate::upgrade::rundir;
use crate::upgrade::{foremand_launchagent, sidecar_launchd_manifests};

#[derive(Clone, Copy)]
enum Job {
    Agent(u32),
    Daemon,
    #[cfg(feature = "test-support")]
    DaemonFixture(u32),
}

impl Job {
    fn owner(self) -> u32 {
        match self {
            Self::Agent(uid) => uid,
            Self::Daemon => 0,
            #[cfg(feature = "test-support")]
            Self::DaemonFixture(uid) => uid,
        }
    }

    fn sudo(self) -> &'static str {
        match self {
            Self::Agent(_) => "",
            _ => "sudo ",
        }
    }

    fn background_fix(self, path: &str) -> String {
        let sudo = self.sudo();
        let (process_type, domain) = match self {
            Self::Agent(uid) => ("Interactive", format!("gui/{uid}")),
            _ => ("Standard", "system".to_owned()),
        };
        format!(
            "Run `{sudo}plutil -replace ProcessType -string {process_type} {path}`. If loaded, run `{sudo}launchctl bootout {domain} {path}`, then load it with `{sudo}launchctl bootstrap {domain} {path}`."
        )
    }
}

pub(super) fn probe_launchd_process_type(euid: u32, host_paths: &DoctorHostPaths) -> DoctorCheck {
    let agent =
        foremand_launchagent(std::env::home_dir().as_deref()).map(|path| (path, Job::Agent(euid)));
    #[cfg(feature = "test-support")]
    let daemon = host_paths
        .launchd_fixture_owner_uid
        .map_or(Job::Daemon, Job::DaemonFixture);
    #[cfg(not(feature = "test-support"))]
    let daemon = Job::Daemon;
    let system_launchd_dir = &host_paths.launchd_system_dir;
    let daemons = sidecar_launchd_manifests(system_launchd_dir)
        .map(|(_, _, path)| (path, daemon))
        .chain(std::iter::once((
            rundir::plist_path(system_launchd_dir),
            daemon,
        )));
    check_launchd_plists(agent.into_iter().chain(daemons))
}

fn check_launchd_plists(plists: impl IntoIterator<Item = (PathBuf, Job)>) -> DoctorCheck {
    let (details, fixes): (Vec<_>, Vec<_>) = plists
        .into_iter()
        .filter_map(|(path, job)| launchd_plist_finding(&path, job))
        .unzip();
    let (status, detail, remediation) = if details.is_empty() {
        (
            CheckStatus::Pass,
            "no installed Foreman plist specifies ProcessType Background".to_owned(),
            None,
        )
    } else {
        (CheckStatus::Warn, details.join(", "), Some(fixes.join(" ")))
    };
    check(
        "control_plane",
        "launchd_process_type",
        status,
        detail,
        remediation,
    )
}

fn launchd_plist_finding(path: &Path, job: Job) -> Option<(String, String)> {
    let policy = TrustedFilePolicy::system(job.owner())
        .allow_root_owner(true)
        .optional(true);
    match read_trusted_bytes(path, &policy) {
        Ok(Some(bytes)) => match xml::is_background(&bytes) {
            Some(false) => None,
            Some(true) => Some((
                format!("{} specifies ProcessType Background", path.display()),
                job.background_fix(&quote_posix_arg(&path.to_string_lossy())),
            )),
            None => Some((
                format!("unable to parse {} as a launchd plist", path.display()),
                format!(
                    "Convert a binary plist with `{}plutil -convert xml1 {}` or restore a valid XML plist.",
                    job.sudo(),
                    quote_posix_arg(&path.to_string_lossy()),
                ),
            )),
        },
        Ok(None) => None,
        Err(err) => Some((
            err.to_string(),
            format!("Verify ownership and permissions on {}.", path.display()),
        )),
    }
}

pub(super) fn probe_sidecar_launchd(
    system_launchd_dir: &Path,
    owner: DirOwner,
    log_root: &Path,
    accounts: &dyn Accounts,
) -> DoctorCheck {
    let mut installed = 0;
    let mut findings = Vec::new();
    for (name, _, path) in sidecar_launchd_manifests(system_launchd_dir) {
        let dirs = SIDECAR_DIRS.iter().find(|dirs| dirs.log_dir == name);
        match (rundir::read_system_plist(&path, owner), dirs) {
            (Ok(None), _) => continue,
            (Ok(Some(plist)), Some(dirs)) => findings.extend(
                sidecar_job_findings(&plist, dirs, log_root, accounts)
                    .into_iter()
                    .map(|finding| format!("{} {finding}", path.display())),
            ),
            (Ok(Some(_)), None) => {
                findings.push(format!("{} has no known service account", path.display()));
            }
            (Err(err), _) => findings.push(err),
        }
        installed += 1;
    }
    findings.dedup();
    let (status, detail, remediation) = match installed {
        _ if !findings.is_empty() => (
            CheckStatus::Warn,
            findings.join(". "),
            Some(format!(
                "To move sidecars to their service accounts, {}. If a plist has local edits, run the commands that `foreman upgrade --check` prints in its `plist-<service>` step. Replace a log path that is a link or not a regular file.",
                rundir::REPAIR
            )),
        ),
        0 => (
            CheckStatus::Skip,
            "no sidecar LaunchDaemon is installed".to_owned(),
            None,
        ),
        1 => (
            CheckStatus::Pass,
            "1 installed sidecar LaunchDaemon runs as its service account with private logs"
                .to_owned(),
            None,
        ),
        _ => (
            CheckStatus::Pass,
            format!(
                "{installed} installed sidecar LaunchDaemons run as their service accounts with private logs"
            ),
            None,
        ),
    };
    check("sidecars", "sidecar_launchd", status, detail, remediation)
}

fn sidecar_job_findings(
    plist: &Plist,
    dirs: &SidecarDirs,
    log_root: &Path,
    accounts: &dyn Accounts,
) -> Vec<String> {
    let text = |key| plist.as_dictionary()?.get(key)?.as_string();
    let mut findings = Vec::new();
    match text("UserName") {
        Some(user) if user == dirs.user => {}
        Some(user) => findings.push(format!("sets UserName to {user}, expected {}", dirs.user)),
        None => findings.push(format!("has no UserName, expected {}", dirs.user)),
    }
    let account = match accounts.service(dirs.user) {
        Ok(Some(account)) => account,
        Ok(None) => {
            findings.push(format!("needs the missing account {}", dirs.user));
            return findings;
        }
        Err(err) => {
            findings.push(format!("cannot resolve its account: {err}"));
            return findings;
        }
    };
    let private = log_root.join(dirs.log_dir);
    for key in ["StandardOutPath", "StandardErrorPath"] {
        let result = match text(key).map(|log| (log, private_log_name(log, dirs))) {
            None => Err("is not set".to_owned()),
            Some((log, None)) => Err(format!(
                "is {log}, outside the private {DEFAULT_LOG_DIR}/{}",
                dirs.log_dir
            )),
            Some((_, Some(name))) => check_private_log(&private, name, account.uid),
        };
        findings.extend(result.err().map(|err| format!("{key} {err}")));
    }
    findings
}

fn private_log_name<'a>(log: &'a str, dirs: &SidecarDirs) -> Option<&'a Path> {
    [DEFAULT_LOG_DIR, PRIVATE_LOG_DIR]
        .into_iter()
        .find_map(|root| {
            Path::new(log)
                .strip_prefix(Path::new(root).join(dirs.log_dir))
                .ok()
        })
        .filter(|name| {
            name.file_name().is_some()
                && name
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
}

fn check_private_log(private: &Path, name: &Path, uid: u32) -> Result<(), String> {
    let open = |dir: &Path| open_trusted_dir_chain(dir, Some(uid)).map_err(|err| err.to_string());
    let mut path = private.to_owned();
    let mut dir = open(&path)?;
    let mut parts = name.iter().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if parts.peek().is_some() {
            dir = open(&path)?;
            continue;
        }
        match fstatat(&dir, part, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Err(Errno::ENOENT) => {}
            Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFREG && stat.st_nlink == 1 => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a regular file with a single link",
                    path.display()
                ));
            }
            Err(err) => return Err(format!("cannot inspect {}: {err}", path.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/integration/doctor_launchd.rs"]
mod tests;
