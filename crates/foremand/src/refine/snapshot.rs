use super::lane::is_lane_base;
use super::visual::{
    MAX_SCENARIO_BYTES, MAX_SCENARIOS, is_design_directory, load_visual_evidence, scenario_owned_by,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, LivePull};
use crate::snapshot_builder::parse_goal_param;
use crate::tracker_ops::{
    invalid, load_pull_for_write_detailed, load_repo, parse_repo_cfg, require_pos, today_utc,
};
use foreman_contract::body::{
    ForemanBlockProblem, ForemanBlockRead, ForemanLane, read_foreman_block,
};
use foreman_contract::config::{ForemanConfig, VisualQaPolicy};
use foreman_contract::goal::{outside_goal, resolve_goal};
use foreman_contract::lint::{ItemClass, classify};
use foreman_contract::planner::paused_by;
use foreman_contract::planner::state::{design_for, lane_spec};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::snapshot::{Issue, IssueMilestone, IssueState, Snapshot};
use foreman_git::path_guard::{child_stat_nofollow, open_child_dir};
use foreman_git::{BaseTreeManager, RepoSlug, validate_commit_sha, validate_repo_path};
use foreman_github::GitHubError;
use foreman_ipc::{TrustedFileError, open_subdir_nofollow, read_regular_file_at_nofollow};
use foreman_protocol::{OpenPrRefinement, is_zero_sha};
use foreman_store::{IssueRecord, is_active_lane_state};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use nix::dir::{Dir, Type as EntryKind};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::stat::fstat;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet, btree_map::Entry};
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

pub(super) fn short_sha(sha: Option<&str>) -> String {
    let Some(s) = sha else {
        return String::new();
    };
    s.get(..7)
        .filter(|short| is_lane_base(short))
        .unwrap_or(s)
        .to_owned()
}

pub(super) fn draft_path_for(core: &DaemonCore, repo: &str, issue: u64) -> String {
    let mut path: PathBuf = core
        .config
        .db_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for seg in repo.split('/') {
        path.push(seg);
    }
    path.push("drafts");
    path.push(format!("{issue}.md"));
    path.display().to_string()
}

pub(super) fn adoption_command(repo: &str, product: u64, issue: u64) -> String {
    format!(
        "foreman design {repo} {product} --adopt {issue} (--founder | --action design-adoption)"
    )
}

pub(super) fn trusted_design(issue: &Issue) -> bool {
    design_for(&issue.body).is_some()
        && issue
            .issue_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("task"))
        && issue
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("spec: ready"))
}

pub(super) fn declared_not_before(body: &str) -> Option<String> {
    match read_foreman_block(body) {
        ForemanBlockRead::Valid { block, .. } => block.not_before,
        ForemanBlockRead::Invalid {
            problem: ForemanBlockProblem::Schema { value, .. },
            ..
        } => value
            .get("not_before")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn running_issues_set(lanes: &[foreman_store::LaneRecord], snapshot: &Snapshot) -> HashSet<u64> {
    let open: HashSet<u64> = snapshot.issues.iter().map(|i| i.number).collect();
    lanes
        .iter()
        .filter(|l| is_active_lane_state(l.state) && open.contains(&l.issue))
        .map(|l| l.issue)
        .collect()
}

const OPEN_PR_NOT_FOUND: &str = "open PR target not found";
const OPEN_PR_ARMED: &str = "open PR is armed for auto-merge";
const OPEN_PR_MOVED: &str = "open PR head moved";

/// The issues with a running lane, and the open PR that a refinement may target.
pub(super) type InFlight<'a> = (&'a HashSet<u64>, Option<&'a OpenPrRefinement>);

pub(super) fn issue_refusal(
    issue: Option<&Issue>,
    in_flight: InFlight<'_>,
    snapshot: &Snapshot,
    config: Option<&ForemanConfig>,
    reject_design: bool,
) -> Vec<String> {
    let Some(issue) = issue else {
        return vec!["issue is not open".to_owned()];
    };
    if let Some(cfg) = config
        && cfg
            .exempt_issues(std::slice::from_ref(issue))
            .contains(&issue.number)
    {
        return vec![cfg.exempt_refusal(issue.number)];
    }
    if classify(issue) != ItemClass::Agent {
        return vec!["issue is not an agent item".to_owned()];
    }
    if reject_design && let Some(product) = design_for(&issue.body) {
        let suffix = if trusted_design(issue) && lane_spec(issue).is_some() {
            String::new()
        } else {
            format!(
                "; {}",
                adoption_command(&snapshot.repo, product, issue.number)
            )
        };
        return vec![format!(
            "design issue; its lane spec is not drafted{suffix}"
        )];
    }
    if let Some(cfg) = config
        && let Some(&parent) =
            paused_by(snapshot, &cfg.exempt_issues(&snapshot.issues)).get(&issue.number)
    {
        return vec![format!("paused by #{parent}")];
    }
    if issue
        .labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case("needs: decision"))
    {
        return vec!["needs: decision".to_owned()];
    }
    in_flight_refusal(issue.number, in_flight, snapshot)
        .map(str::to_owned)
        .into_iter()
        .collect()
}

pub(super) fn in_flight_refusal(
    issue: u64,
    (running, open_pr): InFlight<'_>,
    snapshot: &Snapshot,
) -> Option<&'static str> {
    if running.contains(&issue) {
        return Some("running lane");
    }
    let mut closing = snapshot
        .pull_requests
        .iter()
        .filter(|pr| pr.closing_issues.contains(&issue));
    let first = closing.next();
    let Some(target) = open_pr else {
        return first.map(|_| "open PR closes issue");
    };
    let Some(pr) = first else {
        return Some(OPEN_PR_NOT_FOUND);
    };
    if closing.next().is_some() {
        Some("multiple open PRs close issue")
    } else if pr.number != target.pr_number {
        Some("another open PR closes issue")
    } else if pr.auto_merge {
        Some(OPEN_PR_ARMED)
    } else if pr.head_sha.as_deref() != Some(target.head_sha.as_str()) {
        Some(OPEN_PR_MOVED)
    } else {
        None
    }
}

pub(super) fn validate_open_pr(
    open_pr: Option<&OpenPrRefinement>,
) -> ForemandResult<Option<&OpenPrRefinement>> {
    if let Some(target) = open_pr {
        require_pos(target.pr_number, "open_pr.pr_number")?;
        if validate_commit_sha(&target.head_sha)? != target.head_sha {
            return Err(invalid("open_pr.head_sha must be lowercase"));
        }
    }
    Ok(open_pr)
}

/// Rechecks an open-PR refinement against GitHub's copy of the PR, then against the lanes and PRs
/// that foremand holds after that read. Either source alone can refuse.
pub(super) async fn live_open_pr_refusal(
    core: &DaemonCore,
    issue: &IssueRecord,
    cfg: &ForemanConfig,
    target: &OpenPrRefinement,
) -> ForemandResult<Vec<String>> {
    let repo = issue.repo.as_str();
    let live = load_pull_for_write_detailed(core, repo, target.pr_number, false).await?;
    let live = live.and_then(|(_, live)| live);
    if let Some(reason) = live_target_refusal(live.as_ref(), issue.number, target) {
        return Ok(vec![reason.to_owned()]);
    }
    let record = load_repo(core, repo).await?;
    let loaded = core.load_repo_state(&record, false).await?;
    let snapshot = loaded.build_snapshot(&record);
    let running = running_issues_set(&loaded.lanes, &snapshot);
    let issue = snapshot
        .issues
        .iter()
        .find(|held| held.number == issue.number);
    let in_flight = (&running, Some(target));
    Ok(issue_refusal(issue, in_flight, &snapshot, Some(cfg), true))
}

fn live_target_refusal(
    live: Option<&LivePull>,
    issue: u64,
    target: &OpenPrRefinement,
) -> Option<&'static str> {
    let Some(live) = live.filter(|live| live.state.eq_ignore_ascii_case("open")) else {
        return Some(OPEN_PR_NOT_FOUND);
    };
    if !live.closing_issues_complete {
        Some("open PR closing issues are incomplete")
    } else if !live.closing_issues.contains(&issue) {
        Some(OPEN_PR_NOT_FOUND)
    } else if live.auto_merge {
        Some(OPEN_PR_ARMED)
    } else if live.head_sha != target.head_sha {
        Some(OPEN_PR_MOVED)
    } else {
        None
    }
}

pub(super) fn validate_positive_list(values: &[u64], flag: &str) -> ForemandResult<()> {
    if values.contains(&0) {
        return Err(invalid(format!("{flag} requires positive issue numbers")));
    }
    Ok(())
}

pub(super) async fn load_snapshot_and_running(
    core: &DaemonCore,
    repo: &str,
) -> ForemandResult<(
    foreman_store::RepoRecord,
    Option<ForemanConfig>,
    Snapshot,
    HashSet<u64>,
)> {
    let repo_rec = load_repo(core, repo).await?;
    let cfg = parse_repo_cfg(&repo_rec)?;
    let loaded = core
        .load_repo_state_with_freshness(&repo_rec, false, None)
        .await?;
    let snapshot = loaded.build_snapshot(&repo_rec);
    let running = running_issues_set(&loaded.lanes, &snapshot);
    Ok((repo_rec, cfg, snapshot, running))
}

pub(super) async fn hydrate_visual_evidence(
    core: &DaemonCore,
    snapshot: &mut Snapshot,
    scenario_dir: &str,
    declared: &[String],
    required: &BTreeSet<String>,
) -> ForemandResult<()> {
    if let Some(tree) = VisualTree::open(core, snapshot)? {
        snapshot.visual_evidence =
            Some(load_visual_evidence(tree, scenario_dir, declared, required).await?);
    }
    Ok(())
}

pub(super) async fn missing_design_scenarios(
    core: &DaemonCore,
    snapshot: &Snapshot,
    scenario_dir: &str,
    issue: u64,
    declared: &[String],
) -> ForemandResult<Vec<String>> {
    let Some(mut tree) = VisualTree::open(core, snapshot)? else {
        return Ok(Vec::new());
    };
    let candidates: Vec<String> = tree
        .inventory(scenario_dir, Some(issue))
        .await?
        .scenarios
        .into_iter()
        .filter(|path| !declared.contains(path) && !path.contains(char::is_whitespace))
        .collect();
    let mut missing = Vec::new();
    for (path, bytes) in tree.read_many(&candidates, MAX_SCENARIO_BYTES).await? {
        let Some(bytes) = bytes else {
            continue;
        };
        if serde_json::from_slice::<Value>(&bytes)
            .is_ok_and(|value| scenario_owned_by(&value, issue))
        {
            missing.push(path);
        }
    }
    Ok(missing)
}

impl DaemonCore {
    pub(crate) async fn design_scenario_paths(
        &self,
        snapshot: &Snapshot,
        policy: Option<&VisualQaPolicy>,
        issue: u64,
    ) -> ForemandResult<Vec<String>> {
        let Some(policy) = policy else {
            return Ok(Vec::new());
        };
        missing_design_scenarios(self, snapshot, &policy.scenario_dir, issue, &[]).await
    }
}

const MAX_TREE_ENTRIES: usize = 2_000;
const MAX_SCENARIO_DEPTH: usize = 4;
const MAX_PATH_DIRECTORY_ENTRIES: usize = 50_000;
const MAX_VISUAL_GITHUB_CONCURRENCY: usize = 8;

fn visual_tree_limit() -> ForemandError {
    ForemandError::Plan("visual scenario tree exceeds the traversal limit".to_owned())
}

fn path_check_limit() -> ForemandError {
    ForemandError::Plan("lane paths exceed the pinned-tree lookup limit".to_owned())
}

#[derive(Default)]
pub(super) struct VisualInventory {
    pub(super) scenarios: Vec<String>,
    pub(super) directory_notes: BTreeMap<String, bool>,
}

enum VisualSource<'a> {
    GitHub {
        gateway: GitHubGateway<'a>,
        sha: String,
    },
    Base(LocalVisualTree),
}

pub(super) struct VisualTree<'a> {
    source: VisualSource<'a>,
    directories: BTreeMap<String, Vec<VisualTreeEntry>>,
}

#[derive(Clone, Deserialize)]
struct VisualTreeEntry {
    name: String,
    mode: u32,
    oid: String,
    size: u64,
}

impl VisualTreeEntry {
    fn is_file(&self) -> bool {
        matches!(self.mode, 0o100644 | 0o100755)
    }
}

impl<'a> VisualTree<'a> {
    pub(super) fn open(
        core: &'a DaemonCore,
        snapshot: &'a Snapshot,
    ) -> ForemandResult<Option<Self>> {
        let Some(sha) = pinned_sha(snapshot) else {
            return Ok(None);
        };
        let repo = &snapshot.repo;
        let canonical = RepoSlug::parse(repo)?.canonical();
        let source =
            if let Some(base) = LocalVisualTree::open(&core.config.bases_root, &canonical, &sha) {
                VisualSource::Base(base)
            } else if let Some(writer) = core.tracker_write() {
                VisualSource::GitHub {
                    gateway: GitHubGateway::new(writer.as_ref(), repo),
                    sha,
                }
            } else {
                return Ok(None);
            };
        Ok(Some(Self {
            source,
            directories: BTreeMap::new(),
        }))
    }

    pub(super) async fn inventory(
        &mut self,
        scenario_dir: &str,
        design_issue: Option<u64>,
    ) -> ForemandResult<VisualInventory> {
        let root = if design_issue.is_some() {
            format!("{scenario_dir}/designs")
        } else {
            scenario_dir.to_owned()
        };
        validate_repo_path(&root)?;
        let mut current_level = vec![root];
        let mut depth = 0;
        let mut inventory = VisualInventory::default();
        let mut visited = 0;
        while !current_level.is_empty() {
            if depth > MAX_SCENARIO_DEPTH {
                return Err(visual_tree_limit());
            }
            if inventory.directory_notes.len() + current_level.len() > MAX_SCENARIOS {
                return Err(visual_tree_limit());
            }
            self.prefetch_directories(&current_level).await?;
            let mut next_level = Vec::new();
            let total_in_level = current_level.len();
            for (index, parent) in current_level.into_iter().enumerate() {
                let entries = self.entries(&parent).await?;
                visited += entries.len();
                let note = entries
                    .iter()
                    .any(|(name, kind)| name == "NOTE.md" && *kind == EntryKind::File);
                inventory.directory_notes.insert(parent.clone(), note);
                for (name, kind) in entries {
                    let path = format!("{parent}/{name}");
                    if name.contains('/') || validate_repo_path(&path).is_err() {
                        continue;
                    }
                    match kind {
                        EntryKind::Directory
                            if design_issue.is_none_or(|issue| {
                                depth == 0 && is_design_directory(&path, scenario_dir, issue)
                            }) =>
                        {
                            next_level.push(path);
                        }
                        EntryKind::File
                            if name.ends_with(".json") && (design_issue.is_none() || depth > 0) =>
                        {
                            inventory.scenarios.push(path);
                        }
                        _ => {}
                    }
                }
                let remaining_in_level = total_in_level - index - 1;
                if visited > MAX_TREE_ENTRIES
                    || inventory.directory_notes.len() + remaining_in_level + next_level.len()
                        > MAX_SCENARIOS
                    || inventory.scenarios.len() > MAX_SCENARIOS
                {
                    return Err(visual_tree_limit());
                }
            }
            current_level = next_level;
            depth += 1;
        }
        inventory.scenarios.sort_unstable();
        Ok(inventory)
    }

    async fn prefetch_directories(&mut self, parents: &[String]) -> ForemandResult<()> {
        let VisualSource::GitHub { gateway, sha } = &self.source else {
            return Ok(());
        };
        let missing: Vec<String> = parents
            .iter()
            .filter(|parent| !self.directories.contains_key(parent.as_str()))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let fetched: Vec<(String, Vec<VisualTreeEntry>)> = stream::iter(missing)
            .map(|parent| async move {
                let entries = github_visual_entries(gateway, sha, &parent).await?;
                Ok::<_, ForemandError>((parent, entries))
            })
            .buffered(MAX_VISUAL_GITHUB_CONCURRENCY)
            .try_collect()
            .await?;
        for (parent, entries) in fetched {
            self.directories.insert(parent, entries);
        }
        Ok(())
    }

    async fn entries(&mut self, parent: &str) -> ForemandResult<Vec<(String, EntryKind)>> {
        match &self.source {
            VisualSource::GitHub { gateway, sha } => {
                Ok(
                    cached_visual_entries(&mut self.directories, gateway, sha, parent)
                        .await?
                        .iter()
                        .filter_map(|entry| {
                            let kind = match entry.mode {
                                0o040000 => EntryKind::Directory,
                                _ if entry.is_file() => EntryKind::File,
                                _ => return None,
                            };
                            Some((entry.name.clone(), kind))
                        })
                        .collect(),
                )
            }
            VisualSource::Base(base) => base.entries(parent),
        }
    }

    pub(super) async fn read(
        &mut self,
        path: &str,
        limit: usize,
    ) -> ForemandResult<Option<Vec<u8>>> {
        let Some((parent, name)) = path.rsplit_once('/') else {
            return Ok(None);
        };
        if validate_repo_path(path).is_err() {
            return Ok(None);
        }
        match &self.source {
            VisualSource::GitHub { gateway, sha } => {
                let entry = cached_visual_entries(&mut self.directories, gateway, sha, parent)
                    .await?
                    .iter()
                    .find(|entry| entry.name == name && entry.is_file());
                match entry {
                    Some(entry) => read_github_visual_file(gateway, entry, limit).await,
                    None => Ok(None),
                }
            }
            VisualSource::Base(base) => base.read(parent, name, limit),
        }
    }

    pub(super) async fn read_many(
        &mut self,
        paths: &[String],
        limit: usize,
    ) -> ForemandResult<Vec<(String, Option<Vec<u8>>)>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        match &self.source {
            VisualSource::Base(base) => paths
                .iter()
                .map(|path| {
                    let bytes = match split_parent(path) {
                        (parent, name) if validate_repo_path(path).is_ok() => {
                            base.read(parent, name, limit)?
                        }
                        _ => None,
                    };
                    Ok((path.clone(), bytes))
                })
                .collect(),
            VisualSource::GitHub { .. } => {
                let parents: Vec<String> = paths
                    .iter()
                    .filter(|path| validate_repo_path(path).is_ok())
                    .map(|path| split_parent(path).0.to_owned())
                    .collect();
                self.prefetch_directories(&parents).await?;
                let targets: Vec<(String, Option<VisualTreeEntry>)> = paths
                    .iter()
                    .map(|path| {
                        let entry = match split_parent(path) {
                            (parent, name) if validate_repo_path(path).is_ok() => self
                                .directories
                                .get(parent)
                                .and_then(|entries| {
                                    entries
                                        .iter()
                                        .find(|entry| entry.name == name && entry.is_file())
                                })
                                .cloned(),
                            _ => None,
                        };
                        (path.clone(), entry)
                    })
                    .collect();
                let VisualSource::GitHub { gateway, .. } = &self.source else {
                    unreachable!();
                };
                stream::iter(targets)
                    .map(|(path, entry)| async move {
                        let bytes = match entry {
                            Some(entry) => read_github_visual_file(gateway, &entry, limit).await?,
                            None => None,
                        };
                        Ok::<_, ForemandError>((path, bytes))
                    })
                    .buffered(MAX_VISUAL_GITHUB_CONCURRENCY)
                    .try_collect()
                    .await
            }
        }
    }
}

fn split_parent(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn pinned_sha(snapshot: &Snapshot) -> Option<String> {
    let sha = validate_commit_sha(snapshot.default_branch_sha.as_deref()?).ok()?;
    (!is_zero_sha(&sha)).then_some(sha)
}

/// Returns the `paths` that Git records in the pinned commit, and whether each is a directory.
/// A materialized base tree cannot answer this: it leaves out submodules and may ignore case.
pub(super) async fn pinned_paths(
    core: &DaemonCore,
    snapshot: &Snapshot,
    paths: &BTreeSet<String>,
) -> ForemandResult<BTreeMap<String, bool>> {
    let (Some(sha), Some(writer)) = (pinned_sha(snapshot), core.tracker_write()) else {
        return Err(ForemandError::Plan("no pinned tree source".to_owned()));
    };
    let parents: BTreeSet<String> = paths
        .iter()
        .flat_map(|path| {
            path.match_indices('/')
                .map(|(end, _)| path[..end].to_owned())
        })
        .chain([String::new()])
        .collect();
    if parents.len().max(paths.len()) > MAX_SCENARIOS {
        return Err(path_check_limit());
    }
    let gateway = GitHubGateway::new(writer.as_ref(), &snapshot.repo);
    let (gateway, sha) = (&gateway, &sha);
    let listings: Vec<(String, Vec<VisualTreeEntry>)> = stream::iter(parents)
        .map(|parent| async move {
            let entries = github_tree_entries(gateway, sha, &parent, MAX_PATH_DIRECTORY_ENTRIES)
                .await?
                .ok_or_else(path_check_limit)?;
            Ok::<_, ForemandError>((parent, entries))
        })
        .buffered(MAX_VISUAL_GITHUB_CONCURRENCY)
        .try_collect()
        .await?;
    if listings
        .iter()
        .any(|(at, rows)| at.is_empty() && rows.is_empty())
    {
        return Err(ForemandError::Plan(
            "pinned commit has no readable tree".to_owned(),
        ));
    }
    let mut found = BTreeMap::new();
    for (parent, entries) in listings {
        for entry in entries {
            let path = if parent.is_empty() {
                entry.name
            } else {
                format!("{parent}/{}", entry.name)
            };
            if paths.contains(&path) {
                found.insert(path, matches!(entry.mode, 0o040000 | 0o160000));
            }
        }
    }
    Ok(found)
}

async fn cached_visual_entries<'a>(
    directories: &'a mut BTreeMap<String, Vec<VisualTreeEntry>>,
    github: &GitHubGateway<'_>,
    sha: &str,
    parent: &str,
) -> ForemandResult<&'a [VisualTreeEntry]> {
    Ok(match directories.entry(parent.to_owned()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(github_visual_entries(github, sha, parent).await?),
    })
}

struct LocalVisualTree {
    /// Locked, so that pruning defers the deletion of the tree until the reads are done.
    root: Flock<OwnedFd>,
    path: PathBuf,
}

impl LocalVisualTree {
    fn open(root: &Path, repo: &RepoSlug, sha: &str) -> Option<Self> {
        let path = BaseTreeManager::new(root).base_tree_path(repo, sha).ok()?;
        let relative = path.strip_prefix(root).ok()?.to_str()?;
        let (repo_dir, name) = relative.rsplit_once('/')?;
        let dirs: Vec<_> = repo_dir.split('/').collect();
        let repo_dir = open_subdir_nofollow(root, &dirs).ok()?;
        let tree = open_child_dir(&repo_dir, OsStr::new(name)).ok()?;
        let root = Flock::lock(tree, FlockArg::LockSharedNonblock).ok()?;
        let locked = fstat(&*root).ok()?;
        let named = child_stat_nofollow(&repo_dir, &CString::new(name).ok()?).ok()?;
        ((locked.st_dev, locked.st_ino) == (named.st_dev, named.st_ino))
            .then_some(Self { root, path })
    }

    fn directory(&self, path: &str) -> ForemandResult<Option<OwnedFd>> {
        let mut dir = self.root.try_clone()?;
        for name in path.split_terminator('/') {
            dir = match open_child_dir(dir, OsStr::new(name)) {
                Ok(child) => child,
                Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => return Ok(None),
                Err(err) => return Err(io::Error::from(err).into()),
            };
        }
        Ok(Some(dir))
    }

    fn entries(&self, parent: &str) -> ForemandResult<Vec<(String, EntryKind)>> {
        let Some(dir) = self.directory(parent)? else {
            return Ok(Vec::new());
        };
        let mut listing = Dir::from_fd(dir.try_clone()?).map_err(io::Error::from)?;
        let mut entries = Vec::new();
        for (index, entry) in listing.iter().enumerate() {
            if index == MAX_TREE_ENTRIES + 2 {
                return Err(visual_tree_limit());
            }
            let entry = entry.map_err(io::Error::from)?;
            let name = entry.file_name();
            let Ok(text) = name.to_str() else { continue };
            if matches!(text, "." | "..") {
                continue;
            }
            let kind = match entry.file_type() {
                Some(kind) => kind,
                None => match child_stat_nofollow(&dir, name)
                    .map_err(io::Error::from)?
                    .st_mode
                    & libc::S_IFMT
                {
                    libc::S_IFDIR => EntryKind::Directory,
                    libc::S_IFREG => EntryKind::File,
                    _ => continue,
                },
            };
            if matches!(kind, EntryKind::Directory | EntryKind::File) {
                entries.push((text.to_owned(), kind));
            }
        }
        Ok(entries)
    }

    fn read(&self, parent: &str, name: &str, limit: usize) -> ForemandResult<Option<Vec<u8>>> {
        let Some(dir) = self.directory(parent)? else {
            return Ok(None);
        };
        match read_regular_file_at_nofollow(&dir, name, &self.path.join(parent).join(name), limit) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(TrustedFileError::Io { path, source })
                if !matches!(
                    source.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                Err(ForemandError::IoPath { path, source })
            }
            Err(_) => Ok(None),
        }
    }
}

async fn github_visual_entries(
    github: &GitHubGateway<'_>,
    sha: &str,
    parent: &str,
) -> ForemandResult<Vec<VisualTreeEntry>> {
    github_tree_entries(github, sha, parent, MAX_TREE_ENTRIES)
        .await?
        .ok_or_else(visual_tree_limit)
}

/// Lists a directory at `sha`, empty when absent and `None` beyond `limit` entries.
async fn github_tree_entries(
    github: &GitHubGateway<'_>,
    sha: &str,
    parent: &str,
    limit: usize,
) -> ForemandResult<Option<Vec<VisualTreeEntry>>> {
    const QUERY: &str = "query RefineVisualTree($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { ... on Tree { entries { name mode oid size } } } } }";
    let data = github
        .repo_query(QUERY, json!({ "expr": format!("{sha}:{parent}") }))
        .await?;
    let entries = &data["repository"]["object"]["entries"];
    if entries.as_array().is_some_and(|rows| rows.len() > limit) {
        return Ok(None);
    }
    if entries.is_null() {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(Vec::deserialize(entries)?))
}

async fn read_github_visual_file(
    github: &GitHubGateway<'_>,
    entry: &VisualTreeEntry,
    limit: usize,
) -> ForemandResult<Option<Vec<u8>>> {
    let Some(size) = usize::try_from(entry.size)
        .ok()
        .filter(|size| *size <= limit)
    else {
        return Ok(None);
    };
    let Ok(oid) = validate_commit_sha(&entry.oid) else {
        return Ok(None);
    };
    match github.git_blob(&oid, size).await {
        Ok(bytes) => Ok(bytes.filter(|bytes| bytes.len() == size)),
        Err(ForemandError::GitHub(err)) if unavailable_blob(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

fn unavailable_blob(error: &GitHubError) -> bool {
    if error.status_code() == Some(404) {
        return true;
    }
    let GitHubError::Api {
        status: 403,
        message,
        body,
    } = error.root_cause()
    else {
        return false;
    };
    message == "too_large"
        || body
            .as_deref()
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .is_some_and(|data| {
                data["code"] == "too_large"
                    || data["errors"].as_array().is_some_and(|errors| {
                        errors.iter().any(|entry| entry["code"] == "too_large")
                    })
            })
}

pub(super) fn check_goal_scope(
    snapshot: &Snapshot,
    goal: Option<&Value>,
    issue: u64,
) -> ForemandResult<Option<String>> {
    let Some(goal) = parse_goal_param(goal)? else {
        return Ok(None);
    };
    let scope = resolve_goal(snapshot, &goal).map_err(|e| ForemandError::Plan(e.to_string()))?;
    Ok(outside_goal(&scope, issue))
}

pub(super) fn resolve_today(core: &DaemonCore, requested: Option<&str>) -> ForemandResult<String> {
    if let Some(t) = requested {
        if !is_valid_calendar_date(t) {
            return Err(invalid(format!(
                "today must be a valid YYYY-MM-DD date, got {t:?}"
            )));
        }
        return Ok(t.to_owned());
    }
    Ok(today_utc(core))
}

pub(super) fn apply_live_record_to_snapshot_issue(orig: &Issue, live_rec: &IssueRecord) -> Issue {
    let mut updated = orig.clone();
    updated.title = live_rec.title.clone();
    updated.body = live_rec.body.clone();
    updated.labels = live_rec.labels.clone();
    updated.issue_type = live_rec.issue_type.clone();
    updated.milestone = live_rec.milestone.as_ref().map(|title| {
        let state = orig
            .milestone
            .as_ref()
            .filter(|m| m.title == *title)
            .map_or(IssueState::Open, |m| m.state);
        IssueMilestone {
            title: title.clone(),
            state,
        }
    });
    updated
}

pub(super) fn replace_issue_in_snapshot(snapshot: &Snapshot, updated_issue: &Issue) -> Snapshot {
    let mut next = snapshot.clone();
    for item in &mut next.issues {
        if item.number == updated_issue.number {
            item.title = updated_issue.title.clone();
            item.body = updated_issue.body.clone();
            item.labels = updated_issue.labels.clone();
            item.issue_type = updated_issue.issue_type.clone();
            item.milestone = updated_issue.milestone.clone();
        }
    }
    next
}

pub(super) fn has_comparison(snapshot: &Snapshot, base: &str) -> bool {
    snapshot
        .base_comparisons
        .as_ref()
        .is_some_and(|m| m.contains_key(base))
}

pub(super) async fn ensure_comparison(
    core: &DaemonCore,
    snapshot: &mut Snapshot,
    lane: &ForemanLane,
    config: &ForemanConfig,
) -> ForemandResult<()> {
    if let Some(head) = snapshot.default_branch_sha.as_deref()
        && let Some(comparison) = core
            .hydrate_lane_base_comparison(&snapshot.repo, head, lane, config)
            .await?
    {
        snapshot
            .base_comparisons
            .get_or_insert_with(BTreeMap::new)
            .insert(lane.base.clone(), comparison);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockTrackerClient, RecordedCall};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use foreman_contract::sha256::sha256_hex;
    use std::sync::Arc;
    use std::{fs, os::unix::fs::symlink};

    #[tokio::test]
    async fn visual_snapshot_reads_pinned_base_without_following_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::TempDir::new()?;
        let repo = RepoSlug::parse("acme/app")?;
        let sha = "0123456789012345678901234567890123456789";
        let base = BaseTreeManager::new(root.path()).base_tree_path(&repo, sha)?;
        let scenarios = base.join("scenarios/nested");
        fs::create_dir_all(&scenarios)?;
        let png = foreman_test_support::make_seeded_png(2, 3, 5);
        fs::write(scenarios.join("good.png"), &png)?;
        for (scenario, reference) in [
            ("-good", "good.png"),
            ("symlink", "link.png"),
            ("traversal", "../outside.png"),
        ] {
            fs::write(
                scenarios.join(format!("{scenario}.json")),
                serde_json::to_vec(&json!({
                    "recipe": { "reference": "recipes/ui#main" },
                    "reference": { "path": reference }
                }))?,
            )?;
        }
        fs::write(base.join("scenarios/outside.png"), &png)?;
        symlink("../outside.png", scenarios.join("link.png"))?;
        fs::write(scenarios.join("undeclared.json"), b"{}")?;
        symlink("undeclared.json", scenarios.join("alias.json"))?;
        symlink("nested", base.join("scenarios/alias"))?;
        fs::create_dir_all(base.join("recipes/ui"))?;
        fs::write(
            base.join("recipes/ui/checks.json"),
            br#"{"checks":[{"id":"main"}]}"#,
        )?;
        let source = LocalVisualTree::open(root.path(), &repo, sha).ok_or("missing base tree")?;
        let mut tree = VisualTree {
            source: VisualSource::Base(source),
            directories: BTreeMap::new(),
        };
        assert_eq!(
            tree.inventory("scenarios", None).await?.scenarios,
            ["-good", "symlink", "traversal", "undeclared"]
                .map(|name| format!("scenarios/nested/{name}.json"))
        );
        let declared = ["-good", "symlink", "traversal", "-good"]
            .map(|name| format!("scenarios/nested/{name}.json"));
        let evidence = load_visual_evidence(tree, "scenarios", &declared, &BTreeSet::new()).await?;
        assert_eq!(evidence.scenarios.len(), 3);
        assert_eq!(
            evidence.recipes.get("recipes/ui"),
            Some(&Some(vec!["main".into()]))
        );
        let reference_for = |path| {
            evidence
                .scenarios
                .iter()
                .find(|scenario| scenario.path == path)
                .and_then(|scenario| scenario.reference.as_ref())
                .ok_or("missing scenario reference")
        };
        let good = reference_for("scenarios/nested/-good.json")?;
        assert_eq!(good.digest, Some(sha256_hex(&png)));
        assert_eq!(
            good.image
                .flatten()
                .map(|image| (image.width, image.height)),
            Some((2, 3))
        );
        for name in [
            "scenarios/nested/symlink.json",
            "scenarios/nested/traversal.json",
        ] {
            let reference = reference_for(name)?;
            assert!(reference.digest.is_none() && reference.error.is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_open_visual_base_stays_readable_until_a_prune_after_its_last_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::TempDir::new()?;
        let repo = RepoSlug::parse("acme/app")?;
        let sha = "0123456789012345678901234567890123456789";
        let bases = BaseTreeManager::new(root.path());
        let base = bases.base_tree_path(&repo, sha)?;
        fs::create_dir_all(base.join("scenarios"))?;
        fs::write(base.join("scenarios/a.json"), b"{}")?;
        let open = || LocalVisualTree::open(root.path(), &repo, sha);

        let removing = Flock::lock(fs::File::open(&base)?, FlockArg::LockExclusive);
        assert!(open().is_none());
        drop(removing);

        let tree = open().ok_or("missing base tree")?;
        assert_eq!(bases.prune_base_trees(&repo, &[], 0).await?, 1);
        assert!(open().is_none());
        assert_eq!(tree.read("scenarios", "a.json", 16)?, Some(b"{}".to_vec()));

        drop(tree);
        bases.prune_base_trees(&repo, &[], 0).await?;
        let repo_dir = base.parent().ok_or("missing repository directory")?;
        assert_eq!(fs::read_dir(repo_dir)?.count(), 0);
        Ok(())
    }

    fn mock_visual_tree(writer: &MockTrackerClient, sha: &'static str, image: &[u8]) {
        const OVERSIZE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const BLOCKED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let files = [
            (
                "oversized.json",
                br#"{"reference":{"path":"oversized.png"}}"#.as_slice(),
            ),
            (
                "blocked.json",
                br#"{"reference":{"path":"blocked.png"}}"#.as_slice(),
            ),
            (
                "good.json",
                br#"{"reference":{"path":"good.png"}}"#.as_slice(),
            ),
            ("good.png", image),
        ];
        let mut blobs = BTreeMap::new();
        let mut entries: Vec<_> = files.into_iter().enumerate().map(|(index, (name, bytes))| {
            let oid = format!("{:040x}", index + 1);
            blobs.insert(oid.clone(), json!({
                "sha": oid, "size": bytes.len(), "encoding": "base64", "content": STANDARD.encode(bytes)
            }));
            json!({ "name": name, "mode": 0o100644, "oid": oid, "size": bytes.len() })
        }).collect();
        entries.extend([
            json!({ "name": "oversized.png", "mode": 0o100644, "oid": OVERSIZE, "size": 32 * 1024 * 1024 + 1 }),
            json!({ "name": "blocked.png", "mode": 0o100644, "oid": BLOCKED, "size": 48 }),
        ]);
        let tree = json!({ "repository": { "object": { "entries": entries } } });
        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::GraphqlQuery(_, variables) => {
                assert_eq!(variables["expr"], format!("{sha}:scenarios"));
                Some(Ok(tree.clone()))
            }
            RecordedCall::RestGet(path) => {
                let oid = path.strip_prefix("/repos/acme/app/git/blobs/")?;
                if oid == BLOCKED {
                    return Some(Err(ForemandError::GitHub(GitHubError::Api {
                        status: 403,
                        message: "requested blob is too large".to_owned(),
                        body: Some(r#"{"errors":[{"code":"too_large"}]}"#.to_owned()),
                    })));
                }
                blobs.get(oid).cloned().map(Ok)
            }
            _ => None,
        }));
    }

    #[tokio::test]
    async fn visual_snapshot_isolates_invalid_paths_and_unavailable_blobs()
    -> Result<(), Box<dyn std::error::Error>> {
        let writer = MockTrackerClient::new(1);
        let sha = "0123456789012345678901234567890123456789";
        let image = foreman_test_support::make_seeded_png(2, 3, 5);
        mock_visual_tree(&writer, sha, &image);
        let tree = VisualTree {
            source: VisualSource::GitHub {
                gateway: GitHubGateway::new(&writer, "acme/app"),
                sha: sha.to_owned(),
            },
            directories: BTreeMap::new(),
        };
        let declared = ["../invalid", "oversized", "blocked", "good"]
            .map(|name| format!("scenarios/{name}.json"));
        let evidence = load_visual_evidence(tree, "scenarios", &declared, &BTreeSet::new()).await?;
        let [invalid, oversized, blocked, good] = evidence.scenarios.as_slice() else {
            return Err("missing scenario evidence".into());
        };
        assert!(invalid.error.is_some() && invalid.reference.is_none());
        for scenario in [oversized, blocked] {
            let reference = scenario
                .reference
                .as_ref()
                .ok_or("missing reference evidence")?;
            assert!(reference.digest.is_none() && reference.error.is_some());
        }
        let good = good.reference.as_ref().ok_or("missing good reference")?;
        assert_eq!(good.digest, Some(sha256_hex(&image)));
        assert!(good.error.is_none());
        Ok(())
    }

    struct DelayedVisualGitHub {
        sha: &'static str,
        trees: BTreeMap<String, Value>,
        blobs: BTreeMap<String, Value>,
        delay: std::time::Duration,
        in_flight: std::sync::atomic::AtomicUsize,
        peak_in_flight: std::sync::atomic::AtomicUsize,
    }

    impl DelayedVisualGitHub {
        fn new(
            sha: &'static str,
            design_dirs: usize,
            per_dir: usize,
            delay: std::time::Duration,
        ) -> Self {
            use std::collections::BTreeMap;
            let mut trees_raw: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
            let mut blobs = BTreeMap::new();
            let mut idx = 1usize;
            for dir_idx in 0..design_dirs {
                let dir = format!("scenarios/designs/{:02}-area", dir_idx + 1);
                for file_idx in 0..per_dir {
                    let path = format!("{dir}/screen-{file_idx:02}.json");
                    let content = serde_json::to_vec(&json!({
                        "recipe": { "reference": "recipes/ui#main" },
                        "reference": { "kind": "approved_design" },
                        "acceptance": { "details": ["Keep heading visible"] }
                    }))
                    .unwrap();
                    let oid = format!("{idx:040x}");
                    idx += 1;
                    blobs.insert(
                        oid.clone(),
                        json!({
                            "sha": oid,
                            "size": content.len(),
                            "encoding": "base64",
                            "content": STANDARD.encode(&content)
                        }),
                    );
                    let (mut parent, name) = path.rsplit_once('/').unwrap();
                    trees_raw.entry(parent.into()).or_default().insert(
                        name.into(),
                        json!({ "name": name, "mode": 0o100644, "oid": oid, "size": content.len() }),
                    );
                    while let Some((up, seg)) = parent.rsplit_once('/') {
                        trees_raw.entry(up.into()).or_default().insert(
                            seg.into(),
                            json!({ "name": seg, "mode": 0o040000, "oid": sha, "size": 0 }),
                        );
                        parent = up;
                    }
                }
            }
            let trees = trees_raw
                .into_iter()
                .map(|(k, v)| (k, json!({ "entries": v.into_values().collect::<Vec<_>>() })))
                .collect();
            Self {
                sha,
                trees,
                blobs,
                delay,
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                peak_in_flight: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        async fn wait_rtt(&self) {
            use std::sync::atomic::Ordering;
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl crate::github_gateway::TrackerWriteClient for DelayedVisualGitHub {
        fn rest_get<'a>(
            &'a self,
            _repo: &'a str,
            path: &'a str,
        ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Value>> {
            Box::pin(async move {
                self.wait_rtt().await;
                let oid = path.strip_prefix("/repos/acme/app/git/blobs/").unwrap();
                Ok(self.blobs.get(oid).unwrap().clone())
            })
        }

        fn rest_json<'a>(
            &'a self,
            _repo: &'a str,
            _method: crate::github_gateway::WriteMethod,
            _path: &'a str,
            _body: Option<Value>,
        ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Value>> {
            Box::pin(async { Ok(Value::Null) })
        }

        fn graphql_query<'a>(
            &'a self,
            _repo: &'a str,
            _query: &'a str,
            variables: Value,
        ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Value>> {
            Box::pin(async move {
                self.wait_rtt().await;
                let expr = variables["expr"].as_str().unwrap();
                let (sha, path) = expr.split_once(':').unwrap();
                assert_eq!(sha, self.sha);
                let object = self.trees.get(path).cloned();
                Ok(json!({ "repository": { "object": object } }))
            })
        }

        fn graphql_mutation<'a>(
            &'a self,
            _repo: &'a str,
            _query: &'a str,
            _variables: Value,
        ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Value>> {
            Box::pin(async { Ok(Value::Null) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn visual_snapshot_github_hydration_stays_within_rpc_timeout_for_large_tree()
    -> Result<(), Box<dyn std::error::Error>> {
        let sha = "0123456789012345678901234567890123456789";
        let client = DelayedVisualGitHub::new(sha, 18, 6, std::time::Duration::from_millis(400));
        let mut tree = VisualTree {
            source: VisualSource::GitHub {
                gateway: GitHubGateway::new(&client, "acme/app"),
                sha: sha.to_owned(),
            },
            directories: BTreeMap::new(),
        };
        let loaded = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let inventory = tree.inventory("scenarios", None).await?;
            tree.read_many(&inventory.scenarios, MAX_SCENARIO_BYTES)
                .await
        })
        .await??;
        assert_eq!(loaded.len(), 108);
        assert!(loaded.iter().all(|(_, bytes)| bytes.is_some()));
        let peak = client
            .peak_in_flight
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            peak > 1 && peak <= MAX_VISUAL_GITHUB_CONCURRENCY,
            "expected bounded concurrent GitHub reads, peak={peak}"
        );
        Ok(())
    }
}
