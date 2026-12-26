//! Whether each host of a lane account loads Pair from a given release, and the record of the
//! last lane upgrade checks that `foreman doctor` reads.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use foreman_host_config::hosts::{
    PAIR_MARKETPLACE as MARKETPLACE, PluginInstallLocation, host_descriptor,
};
use foreman_ipc::cli::CliError;
use foreman_protocol::{HarnessKind, is_sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::posix::quote_posix_argv;
use crate::upgrade::{CmdOutput, Platform, validate_absolute_path};

const MACOS_LANE_RELEASES_DIR: &str = "/Users/Shared/vulcancode/releases";
const LINUX_LANE_RELEASES_DIR: &str = "/var/lib/foreman/releases";
/// Replaces the default shared Pair release directory on Linux.
pub(super) const LANE_RELEASES_ENV: &str = "FOREMAN_LANE_RELEASES_DIR";
/// Lane commands read no input, so only a hung host reaches this limit.
pub(crate) const LANE_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Written to the state directory by `foreman upgrade`.
pub(crate) const RECORD_FILE: &str = "lane-pair.json";
pub(crate) const GH_WRAPPER_STEP_PREFIX: &str = "gh-wrapper@";
const MAX_RECEIPT_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "macos")]
const SHA256: &[&str] = &["/usr/bin/shasum", "-a", "256"];
#[cfg(not(target_os = "macos"))]
const SHA256: &[&str] = &["/usr/bin/sha256sum"];

/// The Pair releases that lane accounts read. They cannot read the founder's home, where
/// `--releases-dir` points by default.
pub(super) fn lane_releases_dir(
    platform: Platform,
    configured: Option<OsString>,
) -> Result<PathBuf, CliError> {
    match (platform, configured.filter(|dir| !dir.is_empty())) {
        (Platform::MacOs, _) => Ok(MACOS_LANE_RELEASES_DIR.into()),
        (Platform::Linux, None) => Ok(LINUX_LANE_RELEASES_DIR.into()),
        (Platform::Linux, Some(dir)) => validate_absolute_path(LANE_RELEASES_ENV, Path::new(&dir)),
    }
}

/// Runs `/usr/bin/env <args>` as one lane account.
pub(crate) type LaneRun<'a> = &'a dyn Fn(&[String]) -> Result<CmdOutput, String>;

/// File digests of a release's Pair plugin for one host, keyed by their path inside the plugin.
pub(crate) type Digests = BTreeMap<String, String>;

/// How `foremand` starts each host for a lane, from the `lane_path` and `harness_commands` in its
/// status. An older daemon reports neither, and used its default lane `PATH` and the host names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneEnv {
    pub(crate) path: String,
    programs: BTreeMap<String, String>,
}

impl LaneEnv {
    pub(crate) fn from_status(status: &Value) -> Self {
        let path = status.get("lane_path").and_then(Value::as_str);
        let programs = status.get("harness_commands").and_then(Value::as_object);
        Self {
            path: path.unwrap_or(foreman_ipc::DEFAULT_LAUNCHD_PATH).to_owned(),
            programs: programs
                .into_iter()
                .flatten()
                .filter_map(|(host, program)| Some((host.clone(), program.as_str()?.to_owned())))
                .collect(),
        }
    }

    pub(crate) fn program<'a>(&'a self, host: &'a str) -> &'a str {
        self.programs.get(host).map_or(host, String::as_str)
    }

    /// `env` arguments that run the plan command `argv`, whose first word is a host or `node`.
    pub(crate) fn argv(&self, argv: &[String]) -> Vec<String> {
        let mut out = vec![format!("PATH={}", self.path)];
        if let Some((first, rest)) = argv.split_first() {
            out.push(self.program(first).to_owned());
            out.extend(rest.iter().cloned());
        }
        out
    }
}

/// The shell command that runs `/usr/bin/env <args>` as `user`, quoted for copying.
pub(crate) fn lane_command(user: &str, args: &[String]) -> String {
    let mut argv: Vec<String> = sudo_env(user).iter().map(|a| (*a).to_owned()).collect();
    argv.extend(args.iter().cloned());
    format!("/usr/bin/sudo {}", quote_posix_argv(&argv))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanePair {
    /// The host is not on the account's `PATH`.
    NoHost,
    Missing,
    Stale,
    Current,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneUser {
    pub(crate) name: String,
    /// The primary account must exist; the routed account is optional.
    pub(crate) required: bool,
}

/// Lane Pair and GitHub wrapper results of the last `foreman upgrade` that checked the accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LaneRecord {
    pub(crate) release: String,
    /// Existing lane accounts it checked.
    pub(crate) accounts: Vec<String>,
    /// Its failed steps.
    pub(crate) failed: Vec<String>,
    #[serde(default)]
    pub(crate) gh_wrapper_checked: bool,
}

/// `sudo` arguments that run `/usr/bin/env` as `user` with its own `HOME`, through the
/// documented `NOPASSWD: SETENV: /usr/bin/env` rule.
pub(crate) fn sudo_env(user: &str) -> [&str; 6] {
    ["-n", "-H", "-u", user, "--", "/usr/bin/env"]
}

pub(crate) fn release_root(releases: &Path, version: &str) -> PathBuf {
    releases
        .join(version)
        .join(format!("foreman-distribution-{version}"))
}

/// The lane accounts in `foremand` status, which lists the primary account, then the routed one.
pub(crate) fn lane_users(status: &Value) -> Vec<LaneUser> {
    let mut users: Vec<LaneUser> = Vec::new();
    let listed = status.get("lane_users").and_then(Value::as_array);
    for (index, user) in listed.into_iter().flatten().enumerate() {
        if let Some(name) = user
            .as_str()
            .filter(|name| foreman_runtime::validate_posix_username(name).is_ok())
            .filter(|name| !users.iter().any(|u| u.name == *name))
        {
            users.push(LaneUser {
                name: name.to_owned(),
                required: index == 0,
            });
        }
    }
    users
}

/// The home directory of `user`, or `None` when the OS has no such account.
pub(crate) fn lane_home(user: &str) -> Result<Option<PathBuf>, String> {
    nix::unistd::User::from_name(user)
        .map(|found| found.map(|u| u.dir))
        .map_err(|e| format!("cannot look up {user}: {e}"))
}

pub(crate) fn release_digests(root: &Path, host: HarnessKind) -> Result<Digests, String> {
    let path = root.join("release.json");
    let bytes = foreman_ipc::read_regular_file_bounded_nofollow(&path, MAX_RECEIPT_BYTES)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let receipt: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid {}: {e}", path.display()))?;
    let prefix = format!("{}/plugins/pair/", host.as_str());
    let digests: Digests = receipt
        .get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(file, entry)| {
            Some((
                file.strip_prefix(&prefix)?.to_owned(),
                entry.get("sha256")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let valid = |file: &str, sha: &str| {
        Path::new(file)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
            && !file.is_empty()
            && is_sha256_hex(sha)
    };
    if digests.is_empty() || !digests.iter().all(|(file, sha)| valid(file, sha)) {
        return Err(format!(
            "{} lists no valid {} Pair plugin files",
            path.display(),
            host.as_str()
        ));
    }
    Ok(digests)
}

/// `/usr/bin/env` arguments that print the digest of each regular file below `dir`. `find`
/// never opens anything else, so a FIFO cannot block it.
pub(crate) fn digest_args(dir: &Path) -> Vec<String> {
    let mut args = vec!["-C".to_owned(), dir.display().to_string()];
    args.extend(["/usr/bin/find", ".", "-type", "f", "-exec"].map(str::to_owned));
    args.extend(SHA256.iter().map(|s| (*s).to_owned()));
    args.extend(["{}", "+"].map(str::to_owned));
    args
}

/// The error for a lane command that could not run or exited non-zero.
fn failed(command: &str, user: &str, why: &str) -> String {
    format!(
        "`{command}` {why}; fix: make that command work from / (sudoers: `<founder> ALL = ({user}) NOPASSWD: SETENV: /usr/bin/env`), then rerun foreman upgrade"
    )
}

/// The error for a lane command that succeeded but printed what foreman cannot use.
fn unusable(command: &str, problem: &str, fix: &str) -> String {
    format!("`{command}` succeeded, but {problem}; fix: {fix}, then rerun foreman upgrade")
}

/// Runs `args` as `user`; an error names the command that failed, as `user` would run it.
pub(super) fn run_checked(
    run: LaneRun<'_>,
    user: &str,
    args: &[String],
) -> Result<CmdOutput, String> {
    run(args).map_err(|e| failed(&lane_command(user, args), user, &format!("failed: {e}")))
}

/// A host's JSON output and the command, as the account runs it, that printed it.
struct Listing {
    command: String,
    json: Value,
}

impl Listing {
    fn entries(&self, key: Option<&str>) -> Option<&[Value]> {
        key.map_or(Some(&self.json), |key| self.json.get(key))?
            .as_array()
            .map(Vec::as_slice)
    }
}

/// Runs a host command as the account; `None` when the host is not on its `PATH`.
fn run_host(
    run: LaneRun<'_>,
    user: &str,
    host: HarnessKind,
    env: &LaneEnv,
    args: &[&str],
) -> Result<Option<Listing>, String> {
    let argv: Vec<String> = std::iter::once(host.as_str())
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let mut argv = env.argv(&argv);
    argv.insert(1, "LC_ALL=C".to_owned());
    let out = run_checked(run, user, &argv)?;
    let command = lane_command(user, &argv);
    match out.exit_code {
        0 => match serde_json::from_str(&out.stdout) {
            Ok(json) => Ok(Some(Listing { command, json })),
            Err(e) => Err(unusable(
                &command,
                &format!("it printed invalid JSON ({e})"),
                &update_host(user, host),
            )),
        },
        // `env` exits 127 when it cannot find the command.
        127 if command_not_found(&out.stderr, env.program(host.as_str())) => Ok(None),
        code => Err(failed(
            &command,
            user,
            &format!("exited {code}: {}", out.stderr.trim()),
        )),
    }
}

pub(super) fn command_not_found(stderr: &str, program: &str) -> bool {
    stderr.lines().any(|line| {
        let diagnostic = line
            .strip_prefix("env: ")
            .or_else(|| line.strip_prefix("/usr/bin/env: "));
        diagnostic
            .and_then(|line| line.rsplit_once(": "))
            .is_some_and(|(command, why)| {
                command.trim_matches(['\'', '‘', '’']) == program
                    && why == "No such file or directory"
            })
    })
}

pub(super) struct LaneHost<'a> {
    pub(super) user: &'a str,
    pub(super) host: HarnessKind,
    pub(super) home: &'a Path,
    pub(super) env: &'a LaneEnv,
}

fn update_host(user: &str, host: HarnessKind) -> String {
    format!("update {} for {user}", host.as_str())
}

/// Compares the Pair plugin that `host` loads for the account with `reference`. Without a
/// reference, an installed plugin counts as stale.
pub(super) fn lane_pair(
    run: LaneRun<'_>,
    lane: &LaneHost<'_>,
    reference: Option<&Digests>,
) -> Result<LanePair, String> {
    let LaneHost {
        user,
        host,
        home,
        env,
    } = *lane;
    let args = host_descriptor(host).plugin_discovery.list_args;
    let Some(listing) = run_host(run, user, host, env, args)? else {
        return Ok(LanePair::NoHost);
    };
    let Some(dir) = installed_pair(user, host, &listing, home)? else {
        return Ok(LanePair::Missing);
    };
    let Some(reference) = reference else {
        return Ok(LanePair::Stale);
    };
    let args = digest_args(&dir);
    let out = run_checked(run, user, &args)?;
    if out.exit_code != 0 {
        return Ok(LanePair::Stale);
    }
    let actual = parse_digests(&out.stdout);
    Ok(
        if reference
            .iter()
            .all(|(file, sha)| actual.get(file.as_str()) == Some(&sha.as_str()))
        {
            LanePair::Current
        } else {
            LanePair::Stale
        },
    )
}

fn parse_digests(output: &str) -> BTreeMap<&str, &str> {
    output
        .lines()
        .filter_map(|line| {
            let (sha, path) = line.split_once("  ")?;
            let file = path.strip_prefix("./")?;
            is_sha256_hex(sha).then_some((file, sha))
        })
        .collect()
}

/// The version of the release in `lane_releases` that `host`'s `vulcancode-local` marketplace is
/// registered from, for `install.mjs plan --previous`. A registration anywhere else is an error,
/// since the plan cannot switch without verifying it, and nothing outside `lane_releases` is
/// looked at. Antigravity copies plugins and registers no marketplace.
pub(crate) fn registered_release(
    run: LaneRun<'_>,
    user: &str,
    host: HarnessKind,
    env: &LaneEnv,
    lane_releases: &Path,
) -> Result<Option<String>, String> {
    let Some(marketplace) = host_descriptor(host).plugin_discovery.marketplace else {
        return Ok(None);
    };
    let listing = run_host(
        run,
        user,
        host,
        env,
        &["plugin", "marketplace", "list", "--json"],
    )?
    .ok_or_else(|| {
        format!(
            "{} is no longer on {user}'s lane PATH; fix: rerun foreman upgrade",
            host.as_str()
        )
    })?;
    let roots: Vec<PathBuf> = listing
        .entries(marketplace.entries_key)
        .ok_or_else(|| {
            unusable(
                &listing.command,
                "it printed no list of marketplaces",
                &update_host(user, host),
            )
        })?
        .iter()
        .filter(|e| e.get("name").and_then(Value::as_str) == Some(MARKETPLACE))
        .filter_map(|e| e.get(marketplace.root_key).and_then(Value::as_str))
        .filter_map(|location| Path::new(location).parent().map(Path::to_path_buf))
        .collect();
    if roots.iter().any(|r| !r.is_absolute()) || roots.len() > 1 {
        return Err(unusable(
            &listing.command,
            &format!("it registers {MARKETPLACE} from more than one root or a relative one"),
            &format!(
                "remove {user}'s extra {MARKETPLACE} marketplace registrations until that command lists one absolute root"
            ),
        ));
    }
    let Some(root) = roots.into_iter().next() else {
        return Ok(None);
    };
    root.parent()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
        .filter(|v| release_root(lane_releases, v) == root)
        .map(|v| Some(v.to_owned()))
        .ok_or_else(|| {
            unusable(
                &listing.command,
                &format!(
                    "it registers {MARKETPLACE} from {}, which is not a release in {}",
                    quote_posix_argv(&[root.display().to_string()]),
                    lane_releases.display()
                ),
                &stale_registration_fix(user, host),
            )
        })
}

/// Clears a `vulcancode-local` registration that `install.mjs plan` cannot switch from.
pub(crate) fn stale_registration_fix(user: &str, host: HarnessKind) -> String {
    format!(
        "as {user}, uninstall pair@{MARKETPLACE} from {} and remove its {MARKETPLACE} marketplace",
        host.as_str()
    )
}

/// Where `host` keeps the enabled Pair plugin it loads, from its `plugin list --json`.
fn installed_pair(
    user: &str,
    host: HarnessKind,
    listing: &Listing,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    let descriptor = host_descriptor(host);
    let discovery = descriptor.plugin_discovery;
    let entries = listing.entries(discovery.entries_key).ok_or_else(|| {
        unusable(
            &listing.command,
            "it printed no list of plugins",
            &update_host(user, host),
        )
    })?;
    let (identity_key, identity) = discovery.pair_identity;
    let dirs: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.get("enabled") == Some(&Value::Bool(true)))
        .filter(|e| e.get(identity_key).and_then(Value::as_str) == Some(identity))
        .filter(|e| {
            discovery
                .installed_key
                .is_none_or(|key| e.get(key) == Some(&Value::Bool(true)))
        })
        .filter_map(|e| match discovery.install_location {
            PluginInstallLocation::PathField(key) => e.get(key)?.as_str().map(PathBuf::from),
            PluginInstallLocation::CachedVersionField(key) => {
                let version = e.get(key)?.as_str()?;
                let mut parts = Path::new(version).components();
                matches!(
                    (parts.next(), parts.next()),
                    (Some(Component::Normal(_)), None)
                )
                .then(|| home.join(descriptor.pair_plugin_rel).join(version))
            }
        })
        .collect();
    if dirs.iter().any(|d| !d.is_absolute()) || dirs.len() > 1 {
        return Err(unusable(
            &listing.command,
            "it lists more than one enabled Pair plugin or a relative path",
            "leave one enabled Pair plugin, at an absolute path, in that command's list",
        ));
    }
    Ok(dirs.into_iter().next())
}

#[cfg(test)]
#[path = "../../tests/integration/upgrade/lane_pair_support.rs"]
pub(crate) mod testing;
#[cfg(test)]
#[path = "../../tests/integration/upgrade/lane_pair.rs"]
mod tests;

#[cfg(test)]
mod releases_dir_tests {
    use super::*;

    #[test]
    fn only_linux_reads_the_shared_release_directory_override() {
        let dir = |platform, configured: Option<&str>| {
            lane_releases_dir(platform, configured.map(OsString::from)).ok()
        };
        for (platform, configured, expected) in [
            (Platform::MacOs, None, Some(MACOS_LANE_RELEASES_DIR)),
            (
                Platform::MacOs,
                Some("/srv/pair"),
                Some(MACOS_LANE_RELEASES_DIR),
            ),
            (Platform::Linux, None, Some(LINUX_LANE_RELEASES_DIR)),
            (Platform::Linux, Some(""), Some(LINUX_LANE_RELEASES_DIR)),
            (Platform::Linux, Some("/srv/pair"), Some("/srv/pair")),
            (Platform::Linux, Some("srv/pair"), None),
        ] {
            let expected = expected.map(PathBuf::from);
            assert_eq!(
                dir(platform, configured),
                expected,
                "{platform:?} {configured:?}"
            );
        }
    }
}
