use std::io;
use std::path::{Path, PathBuf};

use foreman_ipc::TrustedFileError;
use serde_json::Value;

use super::{CheckStatus, DoctorCheck, check};
use crate::lane_pair::{self, LaneRecord};

pub(super) fn read_lane_record(path: &Path) -> Result<Option<LaneRecord>, String> {
    match foreman_ipc::read_regular_file_bounded_nofollow(path, 64 * 1024) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("invalid {}: {e}", path.display())),
        Err(TrustedFileError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(err) => Err(err.to_string()),
    }
}

pub(super) fn probe_lane_record(
    status_json: Option<&Value>,
    record: Result<Option<LaneRecord>, String>,
    version: &str,
    home_of: &dyn Fn(&str) -> Result<Option<PathBuf>, String>,
) -> [DoctorCheck; 2] {
    let Some(users) = status_json
        .map(lane_pair::lane_users)
        .filter(|users| !users.is_empty())
    else {
        let detail = status_json.map_or(
            "foremand status unavailable",
            |_| "lane identity is not restricted_users",
        );
        return [
            check("plugins", "lane_pair", CheckStatus::Skip, detail, None),
            check(
                "sidecars",
                "lane_gh_wrapper",
                CheckStatus::Skip,
                detail,
                None,
            ),
        ];
    };
    let current: Vec<&str> = users
        .iter()
        .filter(|u| !matches!(home_of(&u.name), Ok(None)))
        .map(|u| u.name.as_str())
        .collect();
    let mut common = Vec::new();
    let mut plugins = Vec::new();
    let mut wrappers = Vec::new();
    match record {
        Err(err) => common.push(err),
        Ok(None) => common.push("foreman upgrade has not recorded its lane checks".to_owned()),
        Ok(Some(record)) => {
            if record.release != version {
                common.push(format!(
                    "lane accounts were last checked for release {}, and {version} is installed",
                    record.release
                ));
            }
            common.extend(
                current
                    .iter()
                    .filter(|user| !record.accounts.iter().any(|a| a == *user))
                    .map(|user| format!("{user} was not checked")),
            );
            if !record.gh_wrapper_checked {
                wrappers.push("foreman upgrade has not checked the lane gh wrappers".to_owned());
            }
            for step in record.failed.iter().filter(|step| {
                step.rsplit_once('@')
                    .is_none_or(|(_, user)| current.contains(&user))
            }) {
                if step.starts_with(lane_pair::GH_WRAPPER_STEP_PREFIX) {
                    wrappers.push(format!("{step} failed"));
                } else if step.starts_with("plugin-")
                    || step.starts_with("lane-plugins@")
                    || step == "lane-plugins"
                {
                    plugins.push(format!("{step} failed"));
                }
            }
        }
    }
    let users = current.join(", ");
    [
        upgrade_check(
            "plugins",
            "lane_pair",
            [&common[..], &plugins].concat(),
            format!("foreman upgrade found Pair from release {version} for {users}"),
            "run `foreman upgrade`, which repairs lane Pair plugins on the installed release without --force; `foreman upgrade --check` checks them now",
        ),
        upgrade_check(
            "sidecars",
            "lane_gh_wrapper",
            [&common[..], &wrappers].concat(),
            format!(
                "foreman upgrade checked the lane gh wrappers for release {version} for {users}"
            ),
            "run `foreman upgrade` to repair the lane gh wrappers on the installed release; `foreman upgrade --check` inspects them now",
        ),
    ]
}

fn upgrade_check(
    category: &str,
    name: &str,
    findings: Vec<String>,
    success: String,
    fix: &str,
) -> DoctorCheck {
    if findings.is_empty() {
        check(category, name, CheckStatus::Pass, success, None)
    } else {
        check(
            category,
            name,
            CheckStatus::Fail,
            findings.join("; "),
            Some(fix.to_owned()),
        )
    }
}
