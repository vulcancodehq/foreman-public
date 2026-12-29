use std::collections::BTreeSet;
use std::sync::Arc;

use foreman_contract::config::{VisualQaPolicy, parse_config};
use foreman_contract::sha256::canonical_json_digest;
use foreman_protocol::{is_zero_sha, validate_commit_sha};
use foreman_store::RepoRecord;
use serde_json::{Value, json};
use tracing::warn;

use super::dispatch::{Assessment, Availability, DefaultPass, Target};
use super::evidence::{SCREEN_LIMIT, Screens, insufficient_evidence, read_scenario};
use super::scenario::{Rejection, Report};
use super::tree::{Tree, answered_object, file_text};
use super::{PullRevision, incomplete_answer, keep_deadline, latest_check, qa_peer};
use crate::core::wakes::{WakeKey, WakeRun};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{ChangedFile, GitHubGateway};
use crate::ingress::SyncContext;

const DEFAULT_CHECK: &str = "Visual QA (default branch)";

pub(in crate::ingress) enum DefaultHead<'a> {
    Observed(&'a str),
    Merged(&'a str),
}

pub(in crate::ingress) async fn reconcile_default_visual_qa(
    ctx: &SyncContext,
    record: &RepoRecord,
    head: Option<DefaultHead<'_>>,
) {
    let (raw, merged) = match head {
        Some(DefaultHead::Observed(head)) => (head, false),
        Some(DefaultHead::Merged(head)) => (head, true),
        None => return,
    };
    let Some(head) = validate_commit_sha(raw).filter(|sha| !is_zero_sha(sha)) else {
        return;
    };
    if let Some(at) = Box::pin(reconcile(ctx, record, &head, merged)).await {
        let key = WakeKey::DefaultQa {
            repo: record.repo.clone(),
            sha: head,
        };
        keep_deadline(ctx, &key, at);
    }
}

pub(in crate::ingress) async fn wake_default_visual_qa(
    ctx: &SyncContext,
    repo: &str,
    head: &str,
) -> ForemandResult<WakeRun> {
    let mut run = WakeRun::default();
    if let Some(record) = ctx.core.store.get_repo(repo).await? {
        run.next = Box::pin(reconcile(ctx, &record, head, false)).await;
    }
    Ok(run)
}

/// Returns when this commit is due again, or `None` once nothing more is owed for it.
async fn reconcile(
    ctx: &SyncContext,
    record: &RepoRecord,
    head: &str,
    merged: bool,
) -> Option<i64> {
    if ctx.core.config.visual_qa.is_disabled()
        || ctx.core.tracker_write().is_none()
        || record
            .config_yaml
            .as_deref()
            .and_then(|yaml| parse_config(yaml).ok())
            .is_none_or(|cfg| cfg.visual_qa.is_none())
    {
        return None;
    }
    let repo = record.repo.as_str();
    let _guard = ctx
        .visual_qa_locks
        .get((repo.to_owned(), Target::DefaultBranch(head.to_owned())))
        .lock_owned()
        .await;
    let jobs = &ctx.visual_qa_jobs;
    match jobs.default_availability(repo, head, merged) {
        availability if availability.can_start() => {}
        Availability::Deferred(at) => return Some(at),
        _ => return None,
    }
    let ended = pass(ctx, record, head).await.inspect_err(
        |error| warn!(%repo, %head, %error, "could not reconcile default-branch Visual QA"),
    );
    jobs.end_default_pass(repo, head, ended)
}

async fn pass(ctx: &SyncContext, record: &RepoRecord, head: &str) -> ForemandResult<DefaultPass> {
    let repo = record.repo.as_str();
    let jobs = &ctx.visual_qa_jobs;
    let github = GitHubGateway::for_repo(&ctx.core, repo)?;
    let Some(mut merged) = merged_pull(&github, &record.default_branch, head).await? else {
        return Ok(DefaultPass::NoPull);
    };
    jobs.default_pull_found(repo, head);
    let Some(policy) = file_text(&github, head, ".github/foreman.yml")
        .await?
        .and_then(|yaml| parse_config(&yaml).ok())
        .and_then(|cfg| cfg.visual_qa)
    else {
        return Ok(DefaultPass::Settled);
    };
    let digest = canonical_json_digest(&serde_json::to_value(&policy)?);
    let (pool, pins) = qa_peer(ctx).await?;
    let runs = github.all_commit_check_runs(head).await?;
    let pr = merged.pr;
    let external_id = format!("foreman-visual-default:v1:{pr}:{head}:{digest}");
    if latest_check(&runs, (DEFAULT_CHECK, &external_id), head, pins.qa_app_id)
        .is_some_and(|check| check.status.as_deref() == Some("completed"))
    {
        return Ok(DefaultPass::Settled);
    }
    if let Some(pull) = ctx.core.store.get_pull(repo, pr).await? {
        merged.closing_issues.extend(pull.closing_issues);
    }
    let revision = PullRevision {
        pr,
        head,
        base: &merged.base,
        base_ref: &record.default_branch,
    };
    let screens = match new_screens(ctx, &github, revision, &policy, &merged.closing_issues).await {
        Err(ForemandError::Plan(defect)) => {
            warn!(%repo, %head, pr, %defect, "default-branch Visual QA evidence rejected");
            return Ok(DefaultPass::Settled);
        }
        read => read?,
    };
    let assessment = Assessment {
        revision,
        policy: &digest,
        screens: Arc::new(screens),
    };
    let deferred = jobs.default_branch(ctx, pool, repo, assessment);
    Ok(DefaultPass::Assessing(deferred))
}

struct MergedPull {
    pr: u64,
    base: String,
    closing_issues: BTreeSet<u64>,
}

/// Returns `None` only when GitHub answers that no pull request merged as this commit.
async fn merged_pull(
    github: &GitHubGateway<'_>,
    default_branch: &str,
    head: &str,
) -> ForemandResult<Option<MergedPull>> {
    const QUERY: &str = "query VisualQaMerge($owner: String!, $repo: String!, $sha: String!) { repository(owner: $owner, name: $repo) { object(expression: $sha) { ... on Commit { parents(first: 1) { nodes { oid } } associatedPullRequests(first: 100) { pageInfo { hasNextPage } nodes { number baseRefName merged mergeCommit { oid } closingIssuesReferences(first: 50) { nodes { number repository { nameWithOwner } } } } } } } } }";
    let data = github.repo_query(QUERY, json!({"sha": head})).await?;
    let commit = answered_object(&data, "Commit")?.ok_or_else(|| incomplete_answer(head))?;
    let associated = &commit["associatedPullRequests"];
    let incomplete = || incomplete_answer("associated pull requests");
    let pulls = associated["nodes"].as_array().ok_or_else(incomplete)?;
    let merged = |pull: &Value| merged_as(pull, default_branch, head);
    let Some(pull) = pulls.iter().find(|pull| merged(pull) == Some(true)) else {
        let conclusive = associated["pageInfo"]["hasNextPage"] == false
            && pulls.iter().all(|pull| merged(pull).is_some());
        return if conclusive {
            Ok(None)
        } else {
            Err(incomplete())
        };
    };
    let base = commit
        .pointer("/parents/nodes/0/oid")
        .and_then(Value::as_str)
        .and_then(validate_commit_sha)
        .filter(|sha| !is_zero_sha(sha))
        .ok_or_else(|| incomplete_answer("merge commit parent"))?;
    let pr = pull["number"]
        .as_u64()
        .filter(|&pr| pr > 0)
        .ok_or_else(|| incomplete_answer("merged pull request number"))?;
    let closing_issues = pull["closingIssuesReferences"]["nodes"]
        .as_array()
        .ok_or_else(|| incomplete_answer("closing issues"))?
        .iter()
        .filter(|issue| {
            issue["repository"]["nameWithOwner"]
                .as_str()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(github.repo()))
        })
        .filter_map(|issue| issue["number"].as_u64())
        .collect();
    Ok(Some(MergedPull {
        pr,
        base,
        closing_issues,
    }))
}

/// Whether this pull request merged as `head`, or `None` if the answer does not say.
fn merged_as(pull: &Value, default_branch: &str, head: &str) -> Option<bool> {
    if !pull["merged"].as_bool()? || pull["baseRefName"].as_str()? != default_branch {
        return Some(false);
    }
    let oid = pull["mergeCommit"]["oid"].as_str();
    let oid = oid
        .and_then(validate_commit_sha)
        .filter(|sha| !is_zero_sha(sha))?;
    Some(oid == head)
}

async fn new_screens(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    policy: &VisualQaPolicy,
    closing_issues: &BTreeSet<u64>,
) -> ForemandResult<Screens> {
    let files = github
        .compare(revision.base, revision.head)
        .await?
        .changed_files()?
        .ok_or_else(insufficient_evidence)?;
    let root = format!("{}/", policy.scenario_dir);
    let design_root = format!("{root}designs/");
    let mut previous = Tree::new(github, revision.base);
    let mut current = Tree::new(github, revision.head);
    for file in files.iter().filter(|file| file.filename.starts_with(&root)) {
        current.confirm_listed(file, &root).await?;
    }
    let mut paths: BTreeSet<_> = files
        .iter()
        .flat_map(ChangedFile::paths)
        .filter(|path| path.starts_with(&root) && path.ends_with(".json"))
        .map(str::to_owned)
        .collect();
    paths.extend(closing_design_paths(&mut current, &design_root, closing_issues).await?);
    let report = Report {
        repo: github.repo(),
        log: Some(&ctx.visual_qa_jobs.rejections),
    };
    let mut screens = Screens::default();
    for path in paths {
        let scenario = match read_scenario(github.repo(), &mut current, &path).await? {
            Ok(scenario) => {
                report.recovered("declaration", &path);
                scenario
            }
            Err(rejection) => {
                report.rejected(&rejection);
                continue;
            }
        };
        let product_issue = scenario
            .path
            .starts_with(&design_root)
            .then(|| scenario.owner(&policy.scenario_dir))
            .flatten();
        let closes_product = product_issue.is_some_and(|issue| closing_issues.contains(&issue));
        if !closes_product
            && (pending_design(ctx, github.repo(), product_issue).await?
                || read_scenario(github.repo(), &mut previous, &path)
                    .await?
                    .is_ok())
        {
            continue;
        }
        let screen = scenario
            .screen(github, &mut current, revision.head, report)
            .await?
            .map_err(|_| insufficient_evidence())?;
        if !screens.push(screen)? {
            let code = "screen_limit_exceeded";
            report.rejected(&Rejection::owed(revision.head, "", code, SCREEN_LIMIT));
            return Err(insufficient_evidence());
        }
    }
    Ok(screens)
}

async fn closing_design_paths(
    tree: &mut Tree<'_>,
    design_root: &str,
    closing_issues: &BTreeSet<u64>,
) -> ForemandResult<Vec<String>> {
    if closing_issues.is_empty() {
        return Ok(Vec::new());
    }
    let directories = tree
        .directory(design_root.trim_end_matches('/'))
        .await?
        .to_vec();
    let mut paths = Vec::new();
    for entry in directories.iter().filter(|entry| entry.is_directory()) {
        let issue = entry
            .name
            .split_once('-')
            .and_then(|(number, _)| number.parse().ok());
        if issue.is_some_and(|issue| closing_issues.contains(&issue)) {
            paths.extend(
                tree.scenario_paths(&format!("{design_root}{}", entry.name))
                    .await?,
            );
        }
    }
    Ok(paths)
}

async fn pending_design(ctx: &SyncContext, repo: &str, issue: Option<u64>) -> ForemandResult<bool> {
    let Some(issue) = issue else {
        return Ok(false);
    };
    Ok(ctx
        .core
        .store
        .get_issue(repo, issue)
        .await?
        .is_some_and(|row| row.state.eq_ignore_ascii_case("open")))
}
