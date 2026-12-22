mod xml;

use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};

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

#[cfg(test)]
#[path = "../../tests/integration/doctor_launchd.rs"]
mod tests;
