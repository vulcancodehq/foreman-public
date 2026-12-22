use super::github::{
    extract_reviewer_workload_digest, fetch_pair_review_for_head, is_commit_sha, merged_revision,
    pr_target_matches,
};
use super::verification_body::{ConfirmationPolicy, VerificationRoot, verification_root};
use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;
use crate::tracker_ops::{invalid, load_issue_for_write, load_pull_for_write_detailed};
use foreman_protocol::{MeasureStage, MeasureTicketParams};

use foreman_store::RepoRecord;

use super::ticket::TicketContext;

#[derive(Clone, Copy)]
pub(super) enum StageRequest<'a> {
    Baseline,
    Candidate(u64),
    Confirm {
        pr: u64,
        root: u64,
        deployed: &'a str,
    },
}

impl<'a> StageRequest<'a> {
    pub(super) fn parse(p: &'a MeasureTicketParams) -> ForemandResult<Self> {
        let pr = p.pr.filter(|p| *p > 0);
        let root = p.root_issue.filter(|n| *n > 0);
        let deployed = p.deployed.as_deref().filter(|s| is_commit_sha(s));
        let extras = p.root_issue.is_some() || p.deployed.is_some();
        let stage = match (p.stage, pr, root, deployed) {
            (MeasureStage::Baseline, _, _, _) if p.pr.is_some() => {
                return Err(invalid("--pr requires candidate or confirm stage"));
            }
            (MeasureStage::Baseline, _, _, _) if !extras => Self::Baseline,
            (MeasureStage::Baseline, _, _, _) => {
                return Err(invalid(
                    "confirm requires --root-issue and --deployed; baseline rejects them",
                ));
            }
            (MeasureStage::Candidate, None, _, _) => {
                return Err(invalid("candidate stage requires a positive --pr"));
            }
            (MeasureStage::Candidate, Some(pr), _, _) if !extras => Self::Candidate(pr),
            (MeasureStage::Candidate, _, _, _) => {
                return Err(invalid(
                    "confirm requires --root-issue and --deployed; candidate rejects them",
                ));
            }
            (MeasureStage::Confirm, Some(pr), Some(root), Some(deployed)) => {
                Self::Confirm { pr, root, deployed }
            }
            (MeasureStage::Confirm, _, _, _) => {
                return Err(invalid(
                    "confirm stage requires positive --pr, positive --root-issue, and nonzero 40-hex --deployed",
                ));
            }
        };
        Ok(stage)
    }

    pub(super) fn root_issue(self, issue: u64) -> u64 {
        match self {
            Self::Confirm { root, .. } => root,
            _ => issue,
        }
    }
}

pub(super) enum Target {
    Baseline,
    Candidate {
        head: String,
        reviewer_digest: Option<String>,
    },
    Confirm {
        merge: String,
        deployed: String,
        root: Box<VerificationRoot>,
    },
}

pub(super) async fn resolve_target(
    core: &DaemonCore,
    repo: &RepoRecord,
    stage: StageRequest<'_>,
    ctx: TicketContext<'_>,
) -> ForemandResult<Result<Target, &'static str>> {
    match stage {
        StageRequest::Baseline => Ok(Ok(Target::Baseline)),
        StageRequest::Candidate(pr) => resolve_candidate(core, repo, pr, ctx).await,
        StageRequest::Confirm { pr, deployed, .. } => {
            resolve_confirm(core, repo, pr, deployed, ctx).await
        }
    }
}

async fn resolve_candidate(
    core: &DaemonCore,
    repo: &RepoRecord,
    pr: u64,
    ctx: TicketContext<'_>,
) -> ForemandResult<Result<Target, &'static str>> {
    let dry = ctx.params.dry_run;
    let Some((pull, live)) = load_pull_for_write_detailed(core, &repo.repo, pr, dry).await? else {
        return Ok(Err("pr-not-open"));
    };
    if !pull.state.eq_ignore_ascii_case("open") {
        return Ok(Err("pr-not-open"));
    }
    if live
        .as_ref()
        .is_some_and(|live| !pr_target_matches(live, &repo.repo, &repo.default_branch))
    {
        return Ok(Err("pr-target-mismatch"));
    }
    let head = pull.head_sha;
    if !is_commit_sha(&head) {
        return Ok(Err("head-unavailable"));
    }
    let mut reviewer_digest = None;
    if !dry {
        let github = GitHubGateway::for_repo(core, &repo.repo)?;
        let review = fetch_pair_review_for_head(&github, &head).await?;
        if !review.approved {
            return Ok(Err("head-not-approved"));
        }
        if ctx.workload.capture.is_some() {
            reviewer_digest =
                extract_reviewer_workload_digest(&review.text, ctx.root_issue, &ctx.obligation.id);
            if reviewer_digest.is_none() {
                return Ok(Err("reviewer-digest-unavailable"));
            }
        }
    }
    Ok(Ok(Target::Candidate {
        head,
        reviewer_digest,
    }))
}

async fn resolve_confirm(
    core: &DaemonCore,
    repo: &RepoRecord,
    pr: u64,
    deployed: &str,
    ctx: TicketContext<'_>,
) -> ForemandResult<Result<Target, &'static str>> {
    let p = ctx.params;
    let Some((pull, live)) = load_pull_for_write_detailed(core, &repo.repo, pr, p.dry_run).await?
    else {
        return Ok(Err("pr-not-merged"));
    };
    if !pull.state.eq_ignore_ascii_case("merged") {
        return Ok(Err("pr-not-merged"));
    }
    if live.as_ref().is_some_and(|l| l.closing_issues_truncated) {
        return Ok(Err("closing-issues-truncated"));
    }
    let Some((merge, _)) = merged_revision(&pull, live.as_ref()) else {
        return Ok(Err("pr-not-merged"));
    };
    if !pull.closing_issues.contains(&ctx.root_issue) {
        return Ok(Err("pr-issue-mismatch"));
    }
    if !p.dry_run {
        let github = GitHubGateway::for_repo(core, &repo.repo)?;
        let status = github.compare(merge, deployed).await?.status;
        if !matches!(status.as_deref(), Some("ahead" | "identical")) {
            return Ok(Err("deployed-missing-merge"));
        }
    }
    let Some(confirm) = &ctx.obligation.confirm else {
        return Ok(Err("confirmation-unavailable"));
    };
    if ctx.obligation.supports.is_some()
        || confirm.activation.as_deref().is_none_or(str::is_empty)
        || confirm.source.as_deref().is_none_or(str::is_empty)
        || confirm.window_days.is_none_or(|days| days == 0)
    {
        return Ok(Err("confirmation-unavailable"));
    }
    let (verification, _) = load_issue_for_write(core, &repo.repo, p.issue, p.dry_run).await?;
    if !verification.state.eq_ignore_ascii_case("open") {
        return Ok(Err("verification-closed"));
    }
    let root = verification_root(&verification.body, ctx.root_issue, pr, &ctx.obligation.id)
        .filter(|root| {
            root.workload == ctx.obligation.workload
                && root.input_class == ctx.obligation.input_class
                && root.environment == ctx.obligation.environment
                && confirm
                    .on_fail
                    .as_deref()
                    .and_then(ConfirmationPolicy::parse)
                    == Some(root.on_fail)
        });
    let Some(root) = root else {
        return Ok(Err("verification-issue-mismatch"));
    };
    Ok(Ok(Target::Confirm {
        merge: merge.to_owned(),
        deployed: deployed.to_owned(),
        root: Box::new(root),
    }))
}
