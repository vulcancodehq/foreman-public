#[cfg(target_os = "linux")]
#[path = "lane_access/linux.rs"]
mod acl;
#[cfg(target_os = "macos")]
#[path = "lane_access/macos.rs"]
mod acl;

use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_protocol::LaneAccount;
use foreman_protocol::fs::{is_trusted_ancestor_meta, is_trusted_test_dir};
use foreman_runtime::seatbelt::{LANE_DEFAULT_LC_ALL, LANE_TOOLCHAIN_CACHES, LANE_ZDOTDIR};
#[cfg(target_os = "linux")]
use nix::unistd::getgrouplist;
use nix::unistd::{Gid, Uid, User};
use serde_json::Value;

use super::{BoundedCmdOutput, CheckStatus, DoctorCheck, check};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Access {
    Search,
    TrustedSearch,
    ReadAndSearch,
}

impl Access {
    fn bits(self) -> u8 {
        match self {
            Self::Search | Self::TrustedSearch => 0o1,
            Self::ReadAndSearch => 0o5,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Search | Self::TrustedSearch => "traverse to",
            Self::ReadAndSearch => "read",
        }
    }
}

pub(super) struct LaneIdentity {
    uid: u32,
    #[cfg(target_os = "linux")]
    groups: Vec<Gid>,
    #[cfg(target_os = "macos")]
    gid: Gid,
    #[cfg(target_os = "macos")]
    uuid: acl::Uuid,
}

impl LaneIdentity {
    fn mode_access(&self, meta: &Metadata, wanted: u8) -> io::Result<bool> {
        let shift = if self.uid == meta.uid() {
            6
        } else if self.in_group(meta.gid())? {
            3
        } else {
            0
        };
        Ok((meta.mode() >> shift) & u32::from(wanted) == u32::from(wanted))
    }

    fn in_group(&self, gid: u32) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        return Ok(self.groups.contains(&Gid::from_raw(gid)));
        #[cfg(target_os = "macos")]
        {
            if self.gid.as_raw() == gid {
                return Ok(true);
            }
            acl::in_group(&self.uuid, gid)
        }
    }
}

pub(super) fn lookup_lane(name: &str) -> io::Result<Option<LaneIdentity>> {
    let Some(user) = User::from_name(name)? else {
        return Ok(None);
    };
    let uid = user.uid.as_raw();
    #[cfg(target_os = "linux")]
    let groups = getgrouplist(&CString::new(user.name)?, user.gid)?;
    Ok(Some(LaneIdentity {
        uid,
        #[cfg(target_os = "linux")]
        groups,
        #[cfg(target_os = "macos")]
        gid: user.gid,
        #[cfg(target_os = "macos")]
        uuid: acl::user_uuid(uid)?,
    }))
}

/// The keys that the host's provider routes need, or `None` without such routes.
pub(super) struct RoutedCredentials<'a> {
    keys: Option<&'a BTreeSet<String>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LaneProbeFailure {
    Sudo,
    Credentials(String),
}

impl LaneProbeFailure {
    fn describe(self, user: &str) -> (String, String) {
        match self {
            Self::Sudo => (
                format!("cannot run the stop-signal helper as {user} with sudo -n"),
                format!("add the sudoers rule <founder> ALL = ({user}) {SUDO_REPAIR}"),
            ),
            Self::Credentials(reason) => (
                format!("{user} cannot use its provider keys: {reason}"),
                CREDENTIALS_REPAIR.to_owned(),
            ),
        }
    }
}

/// Runs as the lane account with `$1` its home, `$2` its cache directory and `$3` a Seatbelt
/// profile, each empty when it does not apply, then the managed cache names. Prints one word per finding, then `complete`.
const LANE_PROBE_SCRIPT: &str = r#"
/bin/kill -l >/dev/null || exit 1
[ ! -e "$ZDOTDIR/.zshenv" ] || echo zdotdir
[ "$(/usr/bin/locale charmap 2>/dev/null)" = UTF-8 ] || echo locale
[ -z "$1" ] || [ ! -f "$1/.zshenv" ] ||
  ! /usr/bin/grep -Eq -e '^[[:space:]]*[^#[:space:]]' -- "$1/.zshenv" || echo zshenv
[ -z "$2" ] || { [ -w "$2" ] && [ -x "$2" ]; } || echo cache
[ -z "$3" ] || /usr/bin/sandbox-exec -p "$3" /usr/bin/true >/dev/null 2>&1 || echo sandbox
cache=$2
shift 3
for name do
  dir=$cache/$name
  [ -z "$cache" ] || { [ ! -e "$dir" ] && [ ! -L "$dir" ]; } ||
    { [ -d "$dir" ] && [ ! -L "$dir" ] && [ -r "$dir" ] && [ -x "$dir" ]; } || echo cache
done
echo complete
"#;

/// Write-fence profile for the live check, or `None` where Seatbelt does not exist.
pub(super) fn smoke_profile() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let policy = foreman_runtime::SandboxPolicy::new("/private/tmp", "/private/var/tmp");
    foreman_runtime::seatbelt::render_seatbelt_profile(&policy).ok()
}

/// A word that [`LANE_PROBE_SCRIPT`] prints, the problem of the account it stands for, and the fix.
pub(super) type LaneFinding = (&'static str, &'static str, &'static str);

pub(super) const LANE_FINDINGS: [LaneFinding; 5] = [
    (
        "zdotdir",
        "has a .zshenv in the lane ZDOTDIR, which its lanes run",
        "remove /var/empty/.zshenv",
    ),
    (
        "locale",
        "has no UTF-8 locale for the default LC_ALL",
        "install the locale in docs/isolation.md#lane-shell-environment",
    ),
    (
        "zshenv",
        "has a ~/.zshenv with commands. Lanes ignore it, but other shells of the account run it",
        "review and remove .zshenv in the home directory of the account",
    ),
    (
        "cache",
        "cannot use its cache directory or a toolchain directory in it",
        "check the account directory setup in docs/isolation.md#per-account-toolchain-caches",
    ),
    (
        "sandbox",
        "cannot run a write-fenced command with sandbox-exec",
        "check that /usr/bin/sandbox-exec runs outside any other sandbox",
    ),
];
const INCOMPLETE: LaneFinding = (
    "incomplete",
    "did not finish the environment probe",
    "run foreman doctor again",
);

fn parse_findings(stdout: &str) -> Vec<LaneFinding> {
    let reported = |word: &str| stdout.lines().any(|line| line == word);
    let mut findings = LANE_FINDINGS.to_vec();
    findings.retain(|&(word, ..)| reported(word));
    findings.extend((!reported("complete")).then_some(INCOMPLETE));
    findings
}

pub(super) struct LaneSudoProbe<'a> {
    pub(super) primary_user: Option<&'a str>,
    pub(super) caches_dir: Option<&'a Path>,
    pub(super) sandbox_profile: Option<String>,
    pub(super) foremand: Option<&'a Path>,
    pub(super) home_of: fn(&str) -> Result<Option<PathBuf>, String>,
    pub(super) timeout: Duration,
}

impl LaneSudoProbe<'_> {
    /// Runs the stop-signal helper and the environment checks as `user` in one `sudo` call.
    /// With `credentials`, the helper runs through `foremand lane-exec`, which first applies the launch rules to the credential
    /// file and names the first refused file or key, never a value.
    pub(super) fn check(
        &self,
        user: &str,
        credentials: Option<&RoutedCredentials<'_>>,
        run: impl FnOnce(&str, &[&str], Duration) -> io::Result<BoundedCmdOutput>,
    ) -> Result<Vec<LaneFinding>, LaneProbeFailure> {
        let wrapper = self
            .credential_wrapper(user, credentials)
            .map_err(LaneProbeFailure::Credentials)?;
        let home = (self.home_of)(user).ok().flatten();
        let home = home.as_deref().and_then(Path::to_str).unwrap_or_default();
        let cache = self.cache_dir(user);
        let cache = cache.as_deref().and_then(Path::to_str).unwrap_or_default();
        let locale = format!("LC_ALL={LANE_DEFAULT_LC_ALL}");
        let zdotdir = format!("ZDOTDIR={LANE_ZDOTDIR}");
        let mut args = vec!["-n", "-u", user, "--", "/usr/bin/env", "--"];
        args.extend([locale.as_str(), zdotdir.as_str()]);
        args.extend(wrapper.iter().map(String::as_str));
        args.extend(["/bin/sh", "-c", LANE_PROBE_SCRIPT, "foreman-doctor"]);
        args.extend([
            home,
            cache,
            self.sandbox_profile.as_deref().unwrap_or_default(),
        ]);
        args.extend(LANE_TOOLCHAIN_CACHES.iter().map(|(name, _)| *name));
        match run("/usr/bin/sudo", &args, self.timeout) {
            Ok(out) if out.status_ok => Ok(parse_findings(&out.stdout)),
            Ok(out) if !wrapper.is_empty() && out.code != SUDO_REFUSED => {
                let reason = out
                    .stderr
                    .lines()
                    .find_map(|line| line.strip_prefix("foremand: "))
                    .map_or_else(
                        || format!("foremand lane-exec exited with {}", out.code),
                        str::to_owned,
                    );
                Err(LaneProbeFailure::Credentials(reason))
            }
            _ => Err(LaneProbeFailure::Sudo),
        }
    }

    fn cache_dir(&self, user: &str) -> Option<PathBuf> {
        let account = match self.primary_user {
            Some(primary) if primary.eq_ignore_ascii_case(user) => LaneAccount::Primary,
            _ => LaneAccount::Routed,
        };
        self.caches_dir.map(|dir| dir.join(account.as_str()))
    }

    fn credential_wrapper(
        &self,
        user: &str,
        credentials: Option<&RoutedCredentials<'_>>,
    ) -> Result<Vec<String>, String> {
        let Some(RoutedCredentials { keys }) = credentials else {
            return Ok(Vec::new());
        };
        let foremand = self
            .foremand
            .ok_or("foremand is not installed beside foreman")?;
        let home = (self.home_of)(user)?.unwrap_or_default();
        let (Some(foremand), Some(home)) = (foremand.to_str(), home.to_str()) else {
            return Err("the foremand path or the lane home is not UTF-8".to_owned());
        };
        let mut wrapper = [foremand, "lane-exec", "--home", home]
            .map(str::to_owned)
            .to_vec();
        match keys {
            Some(keys) if !keys.is_empty() => wrapper.extend(
                keys.iter()
                    .flat_map(|key| ["--required-credential".to_owned(), format!("{key}={key}")]),
            ),
            _ => wrapper.push("--provider-keys-only".to_owned()),
        }
        wrapper.push("--".to_owned());
        Ok(wrapper)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PathAccess {
    Accessible,
    Inaccessible,
    UntrustedAncestor(PathBuf),
    UntrustedHomeAncestor(PathBuf),
}

pub(super) fn check_path_access(lane: &LaneIdentity, root: &LaneRoot) -> PathAccess {
    check_path_access_with_home(lane, root, |uid| {
        User::from_uid(uid).ok().flatten().map(|user| user.dir)
    })
}

fn check_path_access_with_home(
    lane: &LaneIdentity,
    root: &LaneRoot,
    owner_home: impl FnOnce(Uid) -> Option<PathBuf>,
) -> PathAccess {
    let Ok(canonical) = fs::canonicalize(&root.path) else {
        return PathAccess::Inaccessible;
    };
    let permits = |dir: &Path, access: Access| {
        fs::metadata(dir).is_ok_and(|meta| {
            meta.is_dir() && acl::permits(dir, &meta, lane, access.bits()).unwrap_or(false)
        })
    };
    if !permits(&canonical, root.access)
        || !canonical
            .ancestors()
            .skip(1)
            .chain(
                root.path
                    .ancestors()
                    .skip(1)
                    .filter(|dir| !canonical.starts_with(dir)),
            )
            .all(|dir| permits(dir, Access::Search))
    {
        return PathAccess::Inaccessible;
    }
    if root.access == Access::TrustedSearch {
        check_workspace_ancestors(&canonical, lane.uid, owner_home)
    } else {
        PathAccess::Accessible
    }
}

fn check_workspace_ancestors(
    canonical: &Path,
    lane_uid: u32,
    owner_home: impl FnOnce(Uid) -> Option<PathBuf>,
) -> PathAccess {
    let ancestors: Vec<_> = canonical.ancestors().collect();
    for dir in ancestors.into_iter().rev() {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return PathAccess::Inaccessible;
        };
        if !meta.is_dir() {
            return PathAccess::Inaccessible;
        }
        if dir != canonical && is_trusted_test_dir(meta.dev(), meta.ino()) {
            continue;
        }
        if !is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), Some(lane_uid)) {
            let home = owner_home(Uid::from_raw(meta.uid()));
            return if home.is_some_and(|home| is_in_owner_home(dir, home)) {
                PathAccess::UntrustedHomeAncestor(dir.to_path_buf())
            } else {
                PathAccess::UntrustedAncestor(dir.to_path_buf())
            };
        }
    }
    PathAccess::Accessible
}

fn is_in_owner_home(dir: &Path, home: PathBuf) -> bool {
    if !home.is_absolute() {
        return false;
    }
    let home = home.canonicalize().unwrap_or(home);
    home != Path::new("/")
        && dir.starts_with(&home)
        && !home
            .symlink_metadata()
            .is_ok_and(|meta| is_trusted_test_dir(meta.dev(), meta.ino()))
}

pub(super) struct LaneRoot {
    path: PathBuf,
    access: Access,
}

fn lane_roots(status: &Value) -> Vec<LaneRoot> {
    let mut roots = BTreeSet::new();
    for (field, child) in [
        ("workspaces_dir", None),
        ("mirrors_dir", Some("mirrors")),
        ("bases_dir", Some("bases")),
    ] {
        let Some(path) = status
            .get(field)
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(path);
        if let Some(child) = child {
            roots.insert((path.join(child), Access::ReadAndSearch));
            roots.insert((path, Access::ReadAndSearch));
        } else {
            roots.insert((path, Access::TrustedSearch));
        }
    }
    roots
        .into_iter()
        .map(|(path, access)| LaneRoot { path, access })
        .collect()
}

/// `sudo` exits with 1 when it refuses to run a command. `lane-exec` exits with 2 and `env` with
/// 126 or 127.
const SUDO_REFUSED: i32 = 1;
const CREDENTIALS_REPAIR: &str = "correct the routed account's model-env.json, a mode-0600 file that it owns, and check that foremand is installed beside foreman. See docs/setup.md#routed-account";
const ROUTED_USER_REPAIR: &str = "create the routed lane account, or remove the provider routes with foreman roles unset implementer --route <NAME>. See docs/setup.md#routed-account";
const SUDO_REPAIR: &str = "NOPASSWD: SETENV: /usr/bin/env";
const ACCESS_REPAIR: &str = "keep mirrors_root, bases_root and workspaces_root outside any home directory the lane users cannot traverse, then restart foremand so it grants them read access";

fn workspace_ancestor_repair(access: PathAccess) -> Option<String> {
    match access {
        PathAccess::UntrustedHomeAncestor(_) => Some(
            "move workspaces_root to a root-owned shared directory outside any user home directory"
                .to_owned(),
        ),
        PathAccess::UntrustedAncestor(dir) => {
            let owner = if cfg!(target_os = "macos") {
                "root:wheel"
            } else {
                "root:root"
            };
            Some(format!(
                "set ownership of {} to {owner} and mode to 0755 on this directory only",
                dir.display()
            ))
        }
        PathAccess::Accessible | PathAccess::Inaccessible => None,
    }
}

fn configured_lanes(status: Option<&Value>) -> Result<(&Value, &[Value]), DoctorCheck> {
    let Some(status) = status else {
        return Err(report(
            CheckStatus::Skip,
            "foremand status unavailable".to_owned(),
            None,
        ));
    };
    let Some(users) = status
        .get("lane_users")
        .and_then(Value::as_array)
        .filter(|u| !u.is_empty())
    else {
        return Err(report(
            CheckStatus::Skip,
            "lane identity is not restricted_users".to_owned(),
            None,
        ));
    };
    if users.len() > 2 {
        return Err(report(
            CheckStatus::Fail,
            "foremand reported more than two lane users".to_owned(),
            None,
        ));
    }
    Ok((status, users))
}

fn report(status: CheckStatus, detail: String, fix: Option<String>) -> DoctorCheck {
    check("filesystem", "lane_root_access", status, detail, fix)
}

fn root_failure(user: &str, root: &LaneRoot, access: &PathAccess) -> Option<String> {
    let path = root.path.display();
    match access {
        PathAccess::Accessible => None,
        PathAccess::Inaccessible => Some(format!("{user} cannot {} {path}", root.access.verb())),
        PathAccess::UntrustedAncestor(ancestor) | PathAccess::UntrustedHomeAncestor(ancestor) => {
            Some(format!(
                "workspaces_dir {path} has an untrusted path component {} for {user}",
                ancestor.display()
            ))
        }
    }
}

/// `routed_keys` holds the credential keys of the host's provider routes, or `None` without routes.
pub(super) fn probe_lane_root_access(
    status: Option<&Value>,
    routed_keys: Option<&BTreeSet<String>>,
    lookup: impl Fn(&str) -> io::Result<Option<LaneIdentity>>,
    ready: impl Fn(&str, Option<&RoutedCredentials<'_>>) -> Result<(), LaneProbeFailure>,
    accessible: impl Fn(&LaneIdentity, &LaneRoot) -> PathAccess,
) -> DoctorCheck {
    let (status, users) = match configured_lanes(status) {
        Ok(configured) => configured,
        Err(finding) => return finding,
    };
    let roots = lane_roots(status);
    let mut failures = Vec::new();
    let mut checked = Vec::new();
    let mut fix = None;
    let mut untrusted_ancestor = None;
    let routed_user = users.get(1).and_then(Value::as_str);
    if routed_keys.is_some() && routed_user.is_none() {
        failures.push("provider routes in the roles file need a routed lane user".to_owned());
        fix.get_or_insert_with(|| ROUTED_USER_REPAIR.to_owned());
    }
    for (index, user) in users.iter().enumerate() {
        let Some(user) = user
            .as_str()
            .filter(|name| foreman_runtime::validate_posix_username(name).is_ok())
        else {
            failures.push("invalid lane user in foremand status".to_owned());
            continue;
        };
        if checked.contains(&user) {
            continue;
        }
        let lane = match lookup(user) {
            Ok(Some(lane)) => lane,
            Ok(None) if index == 1 && routed_keys.is_none() => continue,
            Ok(None) if index == 1 => {
                failures.push(format!(
                    "provider routes in the roles file need lane user {user}, which does not exist"
                ));
                fix.get_or_insert_with(|| ROUTED_USER_REPAIR.to_owned());
                continue;
            }
            Ok(None) => {
                failures.push(format!("required lane user {user} does not exist"));
                continue;
            }
            Err(err) => {
                failures.push(format!("cannot resolve lane user {user}: {err}"));
                continue;
            }
        };
        checked.push(user);
        let single_account = index == 0 && routed_user == Some(user);
        let credentials = (index == 1 || (single_account && routed_keys.is_some()))
            .then_some(RoutedCredentials { keys: routed_keys });
        if let Err(failure) = ready(user, credentials.as_ref()) {
            let (failure, repair) = failure.describe(user);
            failures.push(failure);
            fix.get_or_insert(repair);
        }
        for root in &roots {
            let access = accessible(&lane, root);
            failures.extend(root_failure(user, root, &access));
            match access {
                PathAccess::Accessible => {}
                PathAccess::Inaccessible => {
                    fix.get_or_insert_with(|| ACCESS_REPAIR.to_owned());
                }
                _ => {
                    untrusted_ancestor.get_or_insert(access);
                }
            }
        }
    }
    if failures.is_empty() {
        report(
            CheckStatus::Pass,
            format!(
                "{} can run the stop-signal helper, traverse to workspaces_dir and read mirrors_dir and bases_dir and their code directories",
                checked.join(", ")
            ),
            None,
        )
    } else {
        let fix = fix.or_else(|| untrusted_ancestor.and_then(workspace_ancestor_repair));
        report(CheckStatus::Fail, failures.join("; "), fix)
    }
}

pub(super) const PF_ANCHOR_PATH: &str = "/etc/pf.anchors/foreman-lane";
const PF_RULES_COMMAND: &str = "sudo pfctl -a com.apple/foreman-lane -sr";

/// Audits the lane network rules without root: a note for the report, or a finding. The usual
/// mode 0600 hides the rules from the founder, so only `pfctl` as root can prove coverage.
pub(super) fn audit_pf_anchor(
    path: &Path,
    owner_uid: u32,
    users: &[&str],
) -> Result<String, String> {
    let shown = path.display();
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(format!("PF anchor {shown} is not installed"));
        }
        Err(err) => return Err(format!("cannot inspect PF anchor {shown}: {err}")),
    };
    if !meta.is_file() || meta.uid() != owner_uid || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "PF anchor {shown} must be a root-owned file that only root can write"
        ));
    }
    let rules = match fs::read_to_string(path) {
        Ok(rules) => rules,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(format!(
                "PF anchor {shown} is installed, confirm its rules with {PF_RULES_COMMAND}"
            ));
        }
        Err(err) => return Err(format!("cannot read PF anchor {shown}: {err}")),
    };
    match users.iter().find(|user| !pf_blocks_user(&rules, user)) {
        Some(user) => Err(format!("PF anchor {shown} has no block rule for {user}")),
        None => Ok(format!(
            "PF anchor {shown} has block rules for each account"
        )),
    }
}

/// Whether a `block` rule names `user`, alone or in a `{ … }` list. A quoted string stays inside
/// one word, and only a backslash continues a rule on the next line, as in `pf.conf(5)`.
fn pf_blocks_user(rules: &str, user: &str) -> bool {
    let (mut text, mut quote, mut comment) = (String::new(), None, false);
    for c in rules.replace("\\\n", " ").chars() {
        match (quote, c) {
            (Some(_), ' ' | '\t' | '\n') => text.push('_'),
            (Some(open), _) => {
                text.push(c);
                quote = (c != open).then_some(open);
            }
            (_, '\n') => {
                comment = false;
                text.push(c);
            }
            _ if comment => {}
            (_, '#') => comment = true,
            (_, ',') => text.push(' '),
            (_, '{' | '}') => text.extend([' ', c, ' ']),
            _ => {
                quote = matches!(c, '"' | '\'').then_some(c);
                text.push(c);
            }
        }
    }
    text.lines().any(|rule| {
        let words: Vec<_> = rule.split_whitespace().collect();
        let operand = words.iter().position(|word| *word == "user");
        let names = match operand.map_or(&[][..], |at| &words[at + 1..]) {
            ["{", list @ ..] => list.split(|word| *word == "}").next().unwrap_or_default(),
            ["=", name, ..] | [name, ..] => std::slice::from_ref(name),
            [] => &[],
        };
        words.first() == Some(&"block")
            && names.iter().enumerate().any(|(at, name)| {
                name.trim_matches(['"', '\'']) == user && (at == 0 || names[at - 1] != "!=")
            })
    })
}

/// Reports what [`LaneSudoProbe::check`] observed for each account that it could run as.
pub(super) fn probe_lane_environment(
    status: Option<&Value>,
    observed: &[(String, Vec<LaneFinding>)],
    pf_audit: impl FnOnce(&[&str]) -> Option<Result<String, String>>,
) -> DoctorCheck {
    let finding =
        |severity, detail, fix| check("sandbox", "lane_environment", severity, detail, fix);
    let skip = |why: &str| finding(CheckStatus::Skip, why.to_owned(), None);
    let Some(status) = status else {
        return skip("foremand status unavailable");
    };
    let mut problems = Vec::new();
    let caches_dir = status.get("caches_dir").and_then(Value::as_str);
    if status.get("seatbelt_write_fence").and_then(Value::as_bool) == Some(true)
        && caches_dir.is_none()
    {
        problems.push((
            "seatbelt_write_fence is on but caches_root is not set, so lanes cannot write toolchain caches".to_owned(),
            "set caches_root. See docs/isolation.md#per-account-toolchain-caches".to_owned(),
        ));
    }
    for (user, findings) in observed {
        for (_, what, fix) in findings {
            problems.push((format!("{user} {what}"), (*fix).to_owned()));
        }
    }
    let users: Vec<_> = observed.iter().map(|(user, _)| user.as_str()).collect();
    let mut network = None;
    if !users.is_empty() {
        match pf_audit(&users) {
            Some(Err(problem)) => problems.push((
                problem,
                "install the rules in docs/setup.md#lane-network-egress".to_owned(),
            )),
            Some(Ok(note)) => network = Some(note),
            None => {}
        }
    }
    if !problems.is_empty() {
        let mut findings = observed.iter().flat_map(|(_, findings)| findings);
        let severity = match findings.any(|(word, ..)| *word == "sandbox") {
            true => CheckStatus::Fail,
            false => CheckStatus::Warn,
        };
        let (details, fixes): (Vec<_>, Vec<_>) = problems.into_iter().unzip();
        return finding(severity, details.join("; "), Some(fixes.join("; ")));
    }
    if users.is_empty() {
        return skip("no restricted lane account could be probed");
    }
    let detail = format!(
        "{} lanes default to LC_ALL={LANE_DEFAULT_LC_ALL} and ZDOTDIR={LANE_ZDOTDIR}, with {}{}",
        users.join(", "),
        caches_dir.map_or_else(
            || "no managed caches".to_owned(),
            |dir| format!("writable caches under {dir}")
        ),
        network.map_or_else(String::new, |note| format!("; {note}")),
    );
    finding(CheckStatus::Pass, detail, None)
}

#[cfg(test)]
#[path = "../../tests/integration/doctor_lane_access.rs"]
mod tests;
