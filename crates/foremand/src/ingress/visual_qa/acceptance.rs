use std::collections::BTreeSet;

use foreman_contract::body::{ForemanBlock, outside_fences};
use foreman_contract::config::VisualQaPolicy;
use foreman_contract::planner::state::design_for;
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{AuthorityAction, AuthorityDecisionKind, is_clean_relative_path};
use serde::Deserialize;
use serde_json::{Value, json};

use super::evidence::acceptance_uncertified_references;
use super::scenario::{MAX_SCENARIO_BYTES, Scenario};
use super::tree::Tree;
use super::{PullRevision, same_head_repository};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{ChangedFile, GitHubGateway, LiveIssue, LivePull};
use crate::refine::visual_acceptance_matcher;
use crate::tracker_body::branch_issue;
use crate::tracker_ops::{eval_authority, trusted_design_block};

const MAX_ACCEPTANCE_JSON_BYTES: usize = 1024 * 1024;
const MAX_DESIGN_TEXT_BYTES: usize = 8 * MAX_ACCEPTANCE_JSON_BYTES;

pub(super) enum Outcome {
    Delegated(Acceptance),
    Withheld(String),
}

pub(super) struct Validation<'a> {
    pub(super) policy: &'a VisualQaPolicy,
    pub(super) seed_export: Option<&'a str>,
    pub(super) files: &'a [ChangedFile],
}

/// The authority that accepting a pull request's changed inputs takes.
pub(in crate::ingress) struct Acceptance {
    action: AuthorityAction,
    subject: u64,
}

impl Acceptance {
    /// Returns the grant that covers this at the moment of the call, or why none does.
    pub(in crate::ingress) async fn delegation(
        &self,
        core: &DaemonCore,
        repo: &str,
    ) -> ForemandResult<Result<Value, String>> {
        let Self { action, subject } = *self;
        let check = eval_authority(core, repo, action, Some(subject), None).await?;
        Ok(check
            .grant_id
            .filter(|_| check.decision == AuthorityDecisionKind::Allow)
            .map(|grant| json!({"grant": grant, "revision": check.policy_revision, "decision_id": check.decision_id}))
            .ok_or_else(|| format!("{action} authority does not cover issue #{subject}")))
    }
}

pub(super) async fn evaluate(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    validation: Validation<'_>,
    previous: Option<&Value>,
) -> ForemandResult<Outcome> {
    let acceptance = match find_acceptance(core, github, revision, &validation).await? {
        Ok(acceptance) => acceptance,
        Err(reason) => return Ok(Outcome::Withheld(reason)),
    };
    let delegation = match acceptance.delegation(core, github.repo()).await? {
        Ok(delegation) => delegation,
        Err(reason) => return Ok(Outcome::Withheld(reason)),
    };
    if previous.and_then(|payload| payload.get("delegation")) != Some(&delegation) {
        match validation_defect(github, revision, validation).await {
            Ok(Some(defect)) | Err(ForemandError::Plan(defect)) => {
                return Ok(Outcome::Withheld(defect));
            }
            result => {
                result?;
            }
        }
    }
    Ok(Outcome::Delegated(acceptance))
}

/// Reads from GitHub which authority the changed inputs need, or why none can cover them.
pub(super) async fn find_acceptance(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    validation: &Validation<'_>,
) -> ForemandResult<Result<Acceptance, String>> {
    let matches = visual_acceptance_matcher(validation.policy);
    if let Some(path) = validation
        .files
        .iter()
        .flat_map(ChangedFile::paths)
        .find(|path| !is_clean_relative_path(path) || !matches(path))
    {
        return Ok(Err(format!("{path}: outside visual acceptance inputs")));
    }
    let (same_repository, live) = tokio::join!(
        same_head_repository(github, revision.pr),
        github.live_pull(revision.pr),
    );
    if !same_repository? {
        return Ok(Err("unverified head repository".into()));
    }
    let live = live?;
    if live.state != "open"
        || !live.head_sha.eq_ignore_ascii_case(revision.head)
        || live.base_sha.as_deref() != Some(revision.base)
        || live.base_ref_name.as_deref() != Some(revision.base_ref)
    {
        return Ok(Err("pull request revision changed".into()));
    }
    let Some(subject) = resolve_subject(core, github.repo(), revision.pr, &live).await? else {
        return Ok(Err("no unambiguous issue for delegated acceptance".into()));
    };
    let issue = match github.live_issue(subject).await {
        Err(ForemandError::NotFound { .. }) => {
            return Ok(Err(format!("issue #{subject}: not found")));
        }
        result => result?,
    };
    if issue.body.trim().is_empty() {
        return Ok(Err(format!("issue #{subject}: body unavailable")));
    }
    Ok(required_acceptance(&issue, subject, validation))
}

fn required_acceptance(
    issue: &LiveIssue,
    subject: u64,
    validation: &Validation<'_>,
) -> Result<Acceptance, String> {
    let Some(product) = design_for(&issue.body) else {
        return Ok(Acceptance {
            action: AuthorityAction::AcceptanceChange,
            subject,
        });
    };
    let block = trusted_design_block(&issue.body, issue.issue_type.as_deref(), &issue.labels)
        .filter(|_| issue.state.eq_ignore_ascii_case("open"))
        .ok_or_else(|| format!("issue #{subject}: design is not open and ready"))?;
    if let Some(path) = outside_design_scope(product, &block, validation) {
        return Err(format!(
            "{path}: outside the scope of design approval for issue #{product}"
        ));
    }
    Ok(Acceptance {
        action: AuthorityAction::DesignApproval,
        subject: product,
    })
}

fn outside_design_scope<'a>(
    product: u64,
    block: &ForemanBlock,
    validation: &Validation<'a>,
) -> Option<&'a str> {
    let policy = validation.policy;
    let scenario_root = format!("{}/", policy.scenario_dir);
    let design_prefix = format!("{scenario_root}designs/{product}-");
    let touches = block
        .lane
        .as_ref()
        .map_or(&[][..], |lane| lane.touches.as_slice());
    let recipe_dirs: BTreeSet<_> = policy
        .ui_paths
        .iter()
        .flat_map(|area| &area.recipes)
        .chain(policy.shared_paths.iter().flat_map(|entry| &entry.affects))
        .filter_map(|recipe| recipe.rsplit_once('#').map(|(dir, _)| dir))
        .collect();
    validation
        .files
        .iter()
        .flat_map(ChangedFile::paths)
        .find(|path| {
            if *path == ".github/foreman.yml" {
                return true;
            }
            if path
                .strip_prefix(&design_prefix)
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(slug, _)| !slug.is_empty())
            {
                return false;
            }
            let declared = touches.iter().any(|touch| touch == *path);
            let scenario = path.starts_with(&scenario_root) && path.ends_with(".json");
            let recipe = path
                .strip_suffix("/checks.json")
                .or_else(|| path.strip_suffix("/SKILL.md"))
                .is_some_and(|dir| recipe_dirs.contains(dir));
            let companion = policy
                .generated_acceptance
                .iter()
                .flatten()
                .any(|input| input.path == *path);
            !(declared && (scenario || recipe || companion))
        })
}

async fn resolve_subject(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    live: &LivePull,
) -> ForemandResult<Option<u64>> {
    if live.closing_issues_truncated {
        return Ok(None);
    }
    match live.closing_issues.as_slice() {
        [issue] => return Ok(Some(*issue)),
        [] => {}
        _ => return Ok(None),
    }
    let branch = if let Some(issue) = branch_issue(&live.branch).filter(|&issue| issue != pr) {
        core.store
            .list_lanes_for_issue(repo, issue)
            .await?
            .iter()
            .any(|lane| lane.pr_number.is_none_or(|number| number == pr))
            .then_some(issue)
    } else {
        None
    };
    let refs = outside_fences(live.body.as_deref().unwrap_or_default());
    let referenced: BTreeSet<_> = refs
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let refs = words.next()?.eq_ignore_ascii_case("Refs");
            let number = words.next()?.strip_prefix('#')?.parse::<u64>().ok()?;
            (refs && words.next().is_none() && number != 0 && number != pr).then_some(number)
        })
        .collect();
    Ok(match (referenced.len(), branch) {
        (1, branch) => referenced
            .first()
            .copied()
            .filter(|issue| branch.is_none_or(|branch| *issue == branch)),
        (_, branch) => branch,
    })
}

async fn validation_defect(
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    Validation {
        policy,
        seed_export,
        files,
    }: Validation<'_>,
) -> ForemandResult<Option<String>> {
    let mut tree = Tree::new(github, revision.head);
    let mut directories = BTreeSet::new();
    let scenario_root = format!("{}/", policy.scenario_dir);
    for file in files {
        let path = &file.filename;
        if !matches!(
            file.status.as_deref(),
            Some("added" | "modified" | "removed" | "renamed")
        ) {
            return Ok(Some(format!("{path}: unverified file change")));
        }
        directories.extend(
            file.paths()
                .filter_map(|path| design_directory(path, &scenario_root)),
        );
        if file.status.as_deref() == Some("removed") || !path.starts_with(&scenario_root) {
            continue;
        }
        tree.confirm_listed(file, &scenario_root).await?;
        if !path.ends_with(".json") {
            continue;
        }
        let Some(scenario) = read_scenario(&mut tree, github.repo(), path).await? else {
            return Ok(Some(format!("{path}: invalid or unreadable scenario")));
        };
        let pin = scenario.recipe_revision().unwrap_or_default();
        if pin != "declaration" && !on_default_branch(github, pin, revision.base).await? {
            return Ok(Some(format!(
                "{path}: recipe.revision {pin} is not on the default branch"
            )));
        }
    }
    let mut trusted_tree = Tree::new(github, revision.base);
    for directory in directories {
        if let Some(defect) = design_defect(
            github.repo(),
            &mut tree,
            directory,
            seed_export.map(|path| (&mut trusted_tree, path)),
            files,
        )
        .await?
        {
            return Ok(Some(defect));
        }
    }
    companion_defect(&mut tree, policy, &scenario_root, files).await
}

async fn companion_defect(
    tree: &mut Tree<'_>,
    policy: &VisualQaPolicy,
    scenario_root: &str,
    files: &[ChangedFile],
) -> ForemandResult<Option<String>> {
    for companion in policy.generated_acceptance.iter().flatten() {
        if !files
            .iter()
            .flat_map(ChangedFile::paths)
            .any(|path| path == companion.path)
        {
            continue;
        }
        let paired = companion.recipes.iter().any(|recipe| {
            let Some((directory, _)) = recipe.rsplit_once('#') else {
                return false;
            };
            let checks = format!("{directory}/checks.json");
            files
                .iter()
                .any(|file| file.filename == checks && file.status.as_deref() != Some("removed"))
        });
        if !paired {
            return Ok(Some(format!(
                "{}: associated recipe checks.json did not change",
                companion.path
            )));
        }
        for file in files.iter().filter(|file| file.filename == companion.path) {
            tree.confirm_listed(file, scenario_root).await?;
        }
        let data = tree
            .read(&companion.path, MAX_ACCEPTANCE_JSON_BYTES)
            .await?;
        if !data.is_some_and(|bytes| serde_json::from_slice::<Value>(&bytes).is_ok()) {
            return Ok(Some(format!(
                "{}: companion is missing, invalid or exceeds 1 MiB",
                companion.path
            )));
        }
    }
    Ok(None)
}

async fn read_scenario(
    tree: &mut Tree<'_>,
    repo: &str,
    path: &str,
) -> ForemandResult<Option<Scenario>> {
    Ok(tree
        .read(path, MAX_SCENARIO_BYTES)
        .await?
        .and_then(|bytes| Scenario::parse(repo, path.into(), &bytes)))
}

async fn on_default_branch(
    github: &GitHubGateway<'_>,
    pin: &str,
    base: &str,
) -> ForemandResult<bool> {
    let Some(sha) = foreman_protocol::validate_commit_sha(pin)
        .filter(|sha| sha == pin && !foreman_protocol::is_zero_sha(sha))
    else {
        return Ok(false);
    };
    Ok(sha == base
        || matches!(
            github.compare(&sha, base).await?.relation()?,
            Some("ahead" | "identical")
        ))
}

fn design_directory<'a>(path: &'a str, scenario_root: &str) -> Option<&'a str> {
    let (directory, _) = path
        .strip_prefix(scenario_root)?
        .strip_prefix("designs/")?
        .split_once('/')?;
    let (issue, slug) = directory.split_once('-')?;
    (issue.parse::<u64>().ok()? > 0 && !slug.is_empty())
        .then(|| &path[..scenario_root.len() + "designs/".len() + directory.len()])
}

async fn design_defect(
    repo: &str,
    tree: &mut Tree<'_>,
    directory: &str,
    seed: Option<(&mut Tree<'_>, &str)>,
    files: &[ChangedFile],
) -> ForemandResult<Option<String>> {
    let entries = tree.directory(directory).await?.to_vec();
    let mut declarations = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.name.ends_with(".json") && !entry.is_directory())
    {
        let path = format!("{directory}/{}", entry.name);
        let Some(scenario) = read_scenario(tree, repo, &path).await? else {
            return Ok(Some(format!("{path}: invalid or unreadable scenario")));
        };
        declarations.push(scenario);
    }
    let references = declarations
        .iter()
        .map(|scenario| scenario.reference_path.clone())
        .collect();
    let uncertified = match acceptance_uncertified_references(tree, directory, &references).await? {
        Ok(references) => references,
        Err(defect) => return Ok(Some(format!("{directory}/uncertified.yml: {defect}"))),
    };
    for file in files {
        let path = &file.filename;
        if file.status.as_deref() != Some("removed")
            && path.ends_with(".png")
            && path
                .rsplit_once('/')
                .is_some_and(|(parent, _)| parent == directory)
            && (!tree.has_file(path).await?
                || (!references.contains(path) && !uncertified.contains(path)))
        {
            return Ok(Some(format!(
                "{path}: reference has no certified declaration or uncertified state"
            )));
        }
    }
    if let Some((trusted_tree, export)) = seed {
        return seed_defect(tree, trusted_tree, directory, &declarations, export).await;
    }
    Ok(None)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedCheck {
    version: u64,
    mockup_sha256: String,
    export_sha256: String,
    states: Vec<SeedState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedState {
    state: String,
    checked: u64,
}

async fn seed_defect(
    tree: &mut Tree<'_>,
    trusted_tree: &mut Tree<'_>,
    directory: &str,
    declarations: &[Scenario],
    export: &str,
) -> ForemandResult<Option<String>> {
    let path = format!("{directory}/mockup.html");
    let mockup = tree.read(&path, MAX_DESIGN_TEXT_BYTES).await?;
    let Some(mockup) = mockup
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return Ok((!declarations.is_empty()).then(|| format!("{path}: mockup is unreadable")));
    };
    let normalized = mockup.to_ascii_lowercase();
    if !normalized.match_indices("data-seed").any(|(index, attr)| {
        normalized[..index].ends_with(char::is_whitespace)
            && normalized[index + attr.len()..]
                .trim_start()
                .starts_with('=')
    }) {
        return Ok(None);
    }
    let path = format!("{directory}/seed-check.yml");
    let record = tree
        .read(&path, MAX_DESIGN_TEXT_BYTES)
        .await?
        .and_then(|bytes| serde_yaml_ng::from_slice::<SeedCheck>(&bytes).ok());
    let Some(record) = record.filter(|record| record.version == 1) else {
        return Ok(Some(format!("{path}: missing or invalid seed check")));
    };
    let trusted_export = trusted_tree.read(export, MAX_DESIGN_TEXT_BYTES).await?;
    if record.mockup_sha256 != sha256_hex(mockup.as_bytes())
        || trusted_export.is_none_or(|bytes| record.export_sha256 != sha256_hex(&bytes))
    {
        return Ok(Some(format!(
            "{path}: seed check does not match the mockup and trusted export"
        )));
    }
    let checked: BTreeSet<_> = record
        .states
        .iter()
        .filter(|state| state.checked > 0)
        .map(|state| state.state.as_str())
        .collect();
    Ok(declarations
        .iter()
        .find(|scenario| scenario.state_id().is_none_or(|id| !checked.contains(id)))
        .map(|scenario| format!("{path}: no positive seed check for {}", scenario.path)))
}
