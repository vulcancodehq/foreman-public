use std::collections::BTreeSet;
use std::sync::Arc;

use foreman_contract::config::{VisualQaPolicy, parse_config};
use foreman_contract::sha256::canonical_json_digest;
use foreman_protocol::{is_zero_sha, validate_commit_sha};
use foreman_store::RepoRecord;
use serde_json::{Value, json};
use tracing::warn;

use super::dispatch::{Assessment, DefaultLookup};
use super::evidence::{Screens, insufficient_evidence, read_scenario};
use super::scenario::warn_rejected;
use super::tree::Tree;
use super::{PullRevision, latest_check, qa_peer};
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;
use crate::ingress::SyncContext;

const DEFAULT_CHECK: &str = "Visual QA (default branch)";

pub(in crate::ingress) enum DefaultHead<'a> {
    Observed(&'a str),
    Merged(&'a str),
}

pub(in crate::ingress) async fn reconcile_default_visual_qa(
    ctx: &SyncContext,
    record: &RepoRecord,
    trigger: Option<DefaultHead<'_>>,
) {
    if ctx.core.tracker_write().is_none()
        || record
            .config_yaml
            .as_deref()
            .and_then(|yaml| parse_config(yaml).ok())
            .is_none_or(|cfg| cfg.visual_qa.is_none())
    {
        return;
    }
    let (raw, retry_missing) = match trigger {
        Some(DefaultHead::Observed(head)) => (head, false),
        Some(DefaultHead::Merged(head)) => (head, true),
        None => return,
    };
    let Some(head) = validate_commit_sha(raw).filter(|sha| !is_zero_sha(sha)) else {
        return;
    };
    if let Err(error) = reconcile(ctx, record, &head, retry_missing).await {
        warn!(repo = %record.repo, %head, %error, "could not reconcile default-branch Visual QA");
    }
}

async fn reconcile(
    ctx: &SyncContext,
    record: &RepoRecord,
    head: &str,
    retry_missing: bool,
) -> ForemandResult<()> {
    let repo = record.repo.as_str();
    let _guard = ctx
        .visual_qa_locks
        .get((repo.to_owned(), 0))
        .lock_owned()
        .await;
    if ctx
        .visual_qa_jobs
        .observed_default(repo, head, retry_missing)
    {
        return Ok(());
    }
    let github = GitHubGateway::for_repo(&ctx.core, repo)?;
    let Some(mut merged) = merged_pull(&github, &record.default_branch, head).await? else {
        ctx.visual_qa_jobs
            .remember_default(repo, head, DefaultLookup::Missing);
        return Ok(());
    };
    let Some(policy) = github
        .file_at_ref(head, ".github/foreman.yml")
        .await?
        .and_then(|yaml| parse_config(&yaml).ok())
        .and_then(|cfg| cfg.visual_qa)
    else {
        ctx.visual_qa_jobs
            .remember_default(repo, head, DefaultLookup::Complete);
        return Ok(());
    };
    let digest = canonical_json_digest(&serde_json::to_value(&policy)?);
    let (pool, pins) = qa_peer(ctx).await?;
    let runs = github.all_commit_check_runs(head).await?;
    let pr = merged.pr;
    let external_id = format!("foreman-visual-default:v1:{pr}:{head}:{digest}");
    if latest_check(&runs, (DEFAULT_CHECK, &external_id), head, pins.qa_app_id)
        .is_some_and(|check| check.status.as_deref() == Some("completed"))
    {
        ctx.visual_qa_jobs
            .remember_default(repo, head, DefaultLookup::Complete);
        return Ok(());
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
    if let Some(screens) =
        new_screens(ctx, &github, revision, &policy, &merged.closing_issues).await?
    {
        ctx.visual_qa_jobs.default_branch(
            ctx,
            pool,
            repo,
            Assessment {
                revision,
                policy: &digest,
                screens: Arc::new(screens),
            },
        );
    } else {
        ctx.visual_qa_jobs
            .remember_default(repo, head, DefaultLookup::Missing);
    }
    Ok(())
}

struct MergedPull {
    pr: u64,
    base: String,
    closing_issues: BTreeSet<u64>,
}

async fn merged_pull(
    github: &GitHubGateway<'_>,
    default_branch: &str,
    head: &str,
) -> ForemandResult<Option<MergedPull>> {
    const QUERY: &str = "query VisualQaMerge($owner: String!, $repo: String!, $sha: String!) { repository(owner: $owner, name: $repo) { object(expression: $sha) { ... on Commit { parents(first: 1) { nodes { oid } } associatedPullRequests(first: 20) { nodes { number baseRefName merged mergeCommit { oid } closingIssuesReferences(first: 50) { nodes { number repository { nameWithOwner } } } } } } } } }";
    let data = github.repo_query(QUERY, json!({"sha": head})).await?;
    let Some(commit) = data.pointer("/repository/object") else {
        return Ok(None);
    };
    let parent = commit
        .pointer("/parents/nodes/0/oid")
        .and_then(Value::as_str)
        .and_then(validate_commit_sha)
        .filter(|sha| !is_zero_sha(sha));
    let merged = commit
        .pointer("/associatedPullRequests/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|pr| {
            pr["merged"] == true
                && pr["baseRefName"] == default_branch
                && pr.pointer("/mergeCommit/oid").and_then(Value::as_str) == Some(head)
        });
    Ok(merged.zip(parent).and_then(|(pull, base)| {
        let pr = pull["number"].as_u64().filter(|&pr| pr > 0)?;
        let closing_issues = pull
            .pointer("/closingIssuesReferences/nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|issue| {
                issue["repository"]["nameWithOwner"]
                    .as_str()
                    .is_some_and(|repo| repo.eq_ignore_ascii_case(github.repo()))
            })
            .filter_map(|issue| issue["number"].as_u64())
            .collect();
        Some(MergedPull {
            pr,
            base,
            closing_issues,
        })
    }))
}

async fn new_screens(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    policy: &VisualQaPolicy,
    closing_issues: &BTreeSet<u64>,
) -> ForemandResult<Option<Screens>> {
    let Some(files) = github
        .compare(revision.base, revision.head)
        .await?
        .complete_files()
    else {
        return Ok(None);
    };
    let root = format!("{}/", policy.scenario_dir);
    let design_root = format!("{root}designs/");
    let mut previous = Tree::new(github, revision.base);
    let mut current = Tree::new(github, revision.head);
    let mut paths: BTreeSet<_> = files
        .into_iter()
        .filter(|path| path.starts_with(&root) && path.ends_with(".json"))
        .collect();
    paths.extend(closing_design_paths(&mut current, &design_root, closing_issues).await?);
    let mut screens = Screens::default();
    for path in paths {
        let Some(scenario) = read_scenario(github, &mut current, path.clone()).await? else {
            warn_rejected(
                github.repo(),
                &path,
                "",
                "default-branch scenario unavailable",
            );
            continue;
        };
        let product_issue = scenario
            .path
            .starts_with(&design_root)
            .then(|| scenario.owner(&policy.scenario_dir))
            .flatten();
        let closes_product = product_issue.is_some_and(|issue| closing_issues.contains(&issue));
        if !closes_product
            && (pending_design(ctx, github.repo(), product_issue).await?
                || read_scenario(github, &mut previous, scenario.path.clone())
                    .await?
                    .is_some())
        {
            continue;
        }
        let screen = scenario
            .screen(github, &mut current, revision.head)
            .await?
            .ok_or_else(insufficient_evidence)?;
        if !screens.push(github.repo(), screen)? {
            return Err(insufficient_evidence());
        }
    }
    Ok(Some(screens))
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
