mod draft;

use std::collections::HashSet;

use foreman_contract::body::closure_remediation_carrier;
use foreman_contract::closure_remediations;
use foreman_contract::vocab::vocabulary;
use foreman_protocol::observability::{ClosureFollowupResolution, ClosureFollowupSummary};
use foreman_protocol::{
    FilingBasis, HoldBodyStep, HoldLinkStep, HoldParams, HoldResult, HoldStatus, HoldSteps,
    HoldSummary, IssueLinkage, IssueRelationKind, IssueWriteAction, IssueWriteOp, IssueWriteResult,
    TrackerKind,
};
use foreman_store::IssueRecord;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{CreatedIssue, GitHubGateway, NewIssue, store_created_issue};
use crate::tracker_body::plan_hold_body;

use super::{
    foreman_block_json_for, handle_hold, is_closed, is_open, load_issue_for_write, new_iw_result,
    parse_repo_cfg, record_relation, today_utc, validate_blocker,
};
use draft::IssueDraft;
pub(super) use draft::{ClosureAttribution, closure_attribution};

const CLOSURE_WAVE: u64 = 1;

pub(super) async fn handle_issue_create(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    op: IssueWriteOp,
) -> ForemandResult<IssueWriteResult> {
    let mut res = new_iw_result(repo, dry_run, None);
    let unmanaged = matches!(op, IssueWriteOp::CreateUnmanaged { .. });
    res.tracker = Some(if unmanaged {
        TrackerKind::Unmanaged
    } else {
        TrackerKind::Managed
    });
    let repo_rec = core.store.get_repo(repo).await?;
    let cfg = repo_rec.as_ref().map(parse_repo_cfg).transpose()?.flatten();
    if unmanaged && cfg.is_some() {
        res.reasons.push("repository is managed".to_owned());
        return Ok(res);
    }
    if !unmanaged && cfg.is_none() {
        return Err(ForemandError::InvalidConfig {
            reason: "repository has no .github/foreman.yml; use --unmanaged for an ordinary issue"
                .to_owned(),
        });
    }

    let vocab = vocabulary(cfg.as_ref().map_or(&[], |c| c.areas.as_slice()))
        .into_iter()
        .collect();
    let attribution = create_attribution(&op, &mut res.reasons);
    let draft = IssueDraft::from_op(op, &vocab, &mut res.reasons)?;
    let blocked_by = draft
        .blocker
        .as_ref()
        .map(|b| validate_blocker(b, repo))
        .transpose()?;
    if !res.reasons.is_empty() {
        return Ok(res);
    }
    if repo_rec.is_some() && reconcile_existing(core, &draft, &mut res).await? {
        let reused = (res.issue, ClosureFollowupResolution::Reused);
        record_closure_followup(core, &res, attribution, reused).await;
        return Ok(res);
    }
    if let Some((issue, reason)) = &draft.prerequisite {
        let refusal = prerequisite_refusal(core, repo, *issue, reason).await?;
        if let Some(refusal) = refusal {
            res.reasons.push(refusal);
            return Ok(res);
        }
    }
    if let Some((carrier, basis)) = draft.remediation
        && let Some(refusal) = remediation_refusal(core, repo, carrier, basis, dry_run).await?
    {
        res.reasons.push(refusal);
        return Ok(res);
    }

    preview_creation(&draft, blocked_by.as_ref(), &mut res);
    if dry_run {
        res.action = IssueWriteAction::Created;
        if draft.prerequisite.is_some() {
            res.hold = Some(HoldSummary {
                status: HoldStatus::Held,
                decision: None,
                steps: HoldSteps {
                    link: HoldLinkStep::Added,
                    body: HoldBodyStep::Written,
                },
            });
        }
    } else {
        write_issue(core, draft, blocked_by, repo_rec.is_some(), &mut res).await?;
        if res.action == IssueWriteAction::Created {
            let created = (res.issue, ClosureFollowupResolution::Created);
            record_closure_followup(core, &res, attribution, created).await;
        }
    }
    Ok(res)
}

fn create_attribution(op: &IssueWriteOp, reasons: &mut Vec<String>) -> Option<ClosureAttribution> {
    let IssueWriteOp::Create {
        remediation_for,
        gap_kind,
        leaked_stage,
        ..
    } = op
    else {
        return None;
    };
    let flags = (*gap_kind, *leaked_stage);
    closure_attribution(flags, *remediation_for, "--remediation-for", reasons)
}

/// Records the issue of a live write as a follow-up of the attributed closure review. GitHub already
/// holds the issue, so a store failure is only logged.
pub(super) async fn record_closure_followup(
    core: &DaemonCore,
    res: &IssueWriteResult,
    attribution: Option<ClosureAttribution>,
    (issue, resolution): (Option<u64>, ClosureFollowupResolution),
) {
    let (Some(attribution), Some(issue), false) = (attribution, issue, res.dry_run) else {
        return;
    };
    let followup = ClosureFollowupSummary {
        repo: res.repo.clone(),
        source_issue: attribution.source_issue,
        followup_issue: issue,
        wave: CLOSURE_WAVE,
        resolution,
        gap_kind: attribution.gap_kind,
        leaked_stage: attribution.leaked_stage,
        created_at_ms: core.clock.now_utc().timestamp_millis(),
    };
    if let Err(error) = core.store.record_closure_followup(followup).await {
        tracing::warn!(issue, %error, "could not record a closure follow-up");
    }
}

async fn reconcile_existing(
    core: &DaemonCore,
    draft: &IssueDraft,
    res: &mut IssueWriteResult,
) -> ForemandResult<bool> {
    let existing = core.store.list_issues(&res.repo, None).await?;
    let normalized_body = |s: &str| s.replace("\r\n", "\n").trim_end().to_owned();
    let Some(duplicate) = existing.iter().find(|i| {
        i.title.trim() == draft.title.trim()
            && normalized_body(&i.body) == normalized_body(&draft.body)
    }) else {
        return Ok(false);
    };
    res.issue = Some(duplicate.number);
    res.url = Some(format!(
        "https://github.com/{}/issues/{}",
        res.repo, duplicate.number
    ));
    if let Some((issue, reason)) = &draft.prerequisite
        && can_resume_prerequisite(core, draft, duplicate).await?
    {
        let held = handle_hold(
            core,
            HoldParams {
                repo: res.repo.clone(),
                issue: *issue,
                until: duplicate.number,
                reason: reason.clone(),
                dry_run: res.dry_run,
            },
        )
        .await?;
        record_hold(res, held, IssueWriteAction::Refused);
    } else {
        res.reasons.push(format!(
            "matching issue already exists: #{}",
            duplicate.number
        ));
    }
    Ok(true)
}

async fn can_resume_prerequisite(
    core: &DaemonCore,
    draft: &IssueDraft,
    existing: &IssueRecord,
) -> ForemandResult<bool> {
    let labels = |labels: &[String]| {
        labels
            .iter()
            .map(|l| l.to_ascii_lowercase())
            .collect::<HashSet<_>>()
    };
    if !is_open(&existing.state)
        || existing.issue_type != draft.issue_type
        || existing.milestone != draft.milestone
        || labels(&existing.labels) != labels(&draft.labels)
    {
        return Ok(false);
    }
    let parent = core
        .store
        .list_issue_relations(&existing.repo, Some(IssueRelationKind::SubIssue))
        .await?
        .into_iter()
        .find(|rel| rel.child_or_blocker == existing.number)
        .map(|rel| rel.parent_or_blocked);
    let already_blocked = core
        .store
        .list_issue_relations(&existing.repo, Some(IssueRelationKind::BlockedBy))
        .await?
        .iter()
        .any(|rel| rel.parent_or_blocked == existing.number);
    Ok(parent == draft.parent && !already_blocked)
}

async fn prerequisite_refusal(
    core: &DaemonCore,
    repo: &str,
    target: u64,
    reason: &str,
) -> ForemandResult<Option<String>> {
    Ok(match core.store.get_issue(repo, target).await? {
        None => Some("prerequisite target issue is not found".to_owned()),
        Some(issue) if !is_open(&issue.state) => {
            Some("prerequisite target issue is closed".to_owned())
        }
        Some(issue) => plan_hold_body(&issue.body, u64::MAX, reason, &today_utc(core)).err(),
    })
}

async fn remediation_refusal(
    core: &DaemonCore,
    repo: &str,
    carrier: u64,
    basis: FilingBasis,
    dry_run: bool,
) -> ForemandResult<Option<String>> {
    let body = match load_issue_for_write(core, repo, carrier, dry_run).await {
        Err(ForemandError::NotFound { .. }) => {
            return Ok(Some(format!("remediation carrier #{carrier} is not found")));
        }
        loaded => loaded?.0.body,
    };
    if basis == FilingBasis::FounderRequest {
        return Ok(None);
    }
    if let Some(origin) = closure_remediation_carrier(&body) {
        return Ok(Some(format!(
            "#{carrier} is itself closure remediation for #{origin}; second remediation round requires --founder"
        )));
    }
    let review = closure_remediations(&body);
    if let Some(reviewed) = review.carrier {
        return Ok(Some(format!(
            "#{carrier} points to the goal closure review on #{reviewed}; use --remediation-for {reviewed}"
        )));
    }
    for issue in review.issues {
        let linked = match load_issue_for_write(core, repo, issue, dry_run).await {
            Err(ForemandError::NotFound { .. }) => continue,
            loaded => loaded?.0,
        };
        if is_closed(&linked.state) {
            return Ok(Some(format!(
                "closure remediation round already completed for #{carrier}; second remediation round requires --founder"
            )));
        }
    }
    Ok(None)
}

fn preview_creation(
    draft: &IssueDraft,
    blocker: Option<&(String, u64)>,
    res: &mut IssueWriteResult,
) {
    let repo = &res.repo;
    res.planned_ops
        .push(format!("POST /repos/{repo}/issues title={:?}", draft.title));
    if let Some((name, issue)) = blocker {
        res.planned_ops.push(format!(
            "GRAPHQL addBlockedBy {repo}#<created> <- {name}#{issue}"
        ));
    }
    if let Some(parent) = draft.parent {
        res.planned_ops
            .push(format!("GRAPHQL addSubIssue {repo}#{parent} -> <created>"));
    }
    if let Some((issue, _)) = &draft.prerequisite {
        res.planned_ops
            .push(format!("HOLD {repo}#{issue} until #<created>"));
    }
}

/// The number of the open milestone `title`, if one is named, or why it cannot be used.
pub(crate) async fn open_milestone(
    github: &GitHubGateway<'_>,
    title: Option<&str>,
) -> ForemandResult<Result<Option<u64>, String>> {
    let Some(title) = title else {
        return Ok(Ok(None));
    };
    let number = github.milestone_number(title).await?;
    Ok(match number {
        Some(number) => Ok(Some(number)),
        None => Err(format!("milestone is not an open milestone: {title}")),
    })
}

impl IssueDraft {
    async fn post(
        &self,
        github: &GitHubGateway<'_>,
        milestone: Option<u64>,
    ) -> ForemandResult<CreatedIssue> {
        let issue = NewIssue {
            title: &self.title,
            body: &self.body,
            labels: &self.labels,
            issue_type: self.issue_type.as_deref(),
            milestone,
        };
        github.create_issue(issue).await
    }

    fn record(&self, repo: &str, created: &CreatedIssue) -> IssueRecord {
        IssueRecord {
            repo: repo.to_owned(),
            number: created.number,
            state: "open".to_owned(),
            title: self.title.clone(),
            foreman_block_json: foreman_block_json_for(&self.body),
            body: self.body.clone(),
            labels: self.labels.clone(),
            milestone: self.milestone.clone(),
            issue_type: self.issue_type.clone(),
            updated_at: created.updated_at,
        }
    }
}

/// A Bug that passed the checks of a managed repository and is not posted yet.
pub(crate) struct ManagedBug {
    draft: IssueDraft,
    milestone: Option<u64>,
}

impl ManagedBug {
    pub(crate) fn new(
        areas: &[String],
        (title, body): (String, String),
        labels: Vec<String>,
        milestone: Option<(String, u64)>,
    ) -> ForemandResult<Self> {
        let (milestone_title, milestone) = milestone.unzip();
        let op = IssueWriteOp::Create {
            basis: FilingBasis::FounderRequest,
            title,
            issue_type: "Bug".to_owned(),
            labels,
            milestone: milestone_title,
            linkage: IssueLinkage::None,
            parent: None,
            remediation_for: None,
            gap_kind: None,
            leaked_stage: None,
            body,
        };
        let mut reasons = Vec::new();
        let vocab = vocabulary(areas).into_iter().collect();
        let draft = IssueDraft::from_op(op, &vocab, &mut reasons)?;
        if reasons.is_empty() {
            Ok(Self { draft, milestone })
        } else {
            Err(ForemandError::InvalidParams(reasons.join("; ")))
        }
    }

    /// Posts the Bug once. GitHub already holds it when it is stored, so a store failure is only
    /// logged.
    pub(crate) async fn post(
        self,
        core: &DaemonCore,
        github: &GitHubGateway<'_>,
        repo: &str,
    ) -> ForemandResult<u64> {
        let created = self.draft.post(github, self.milestone).await?;
        let stored = store_created_issue(core, self.draft.record(repo, &created));
        if let Err(error) = stored.await {
            tracing::warn!(issue = created.number, %error, "could not store a filed Bug");
        }
        Ok(created.number)
    }
}

async fn write_issue(
    core: &DaemonCore,
    draft: IssueDraft,
    blocker: Option<(String, u64)>,
    registered: bool,
    res: &mut IssueWriteResult,
) -> ForemandResult<()> {
    let repo = res.repo.clone();
    let github = GitHubGateway::for_repo(core, &repo)?;
    let milestone = match open_milestone(&github, draft.milestone.as_deref()).await? {
        Ok(milestone) => milestone,
        Err(reason) => {
            res.reasons.push(reason);
            return Ok(());
        }
    };
    let created = draft.post(&github, milestone).await?;
    let number = created.number;
    if registered {
        store_created_issue(core, draft.record(&repo, &created)).await?;
    }
    res.issue = Some(number);
    res.url = Some(created.url);

    let links = CreatedIssueLinks {
        number,
        registered,
        blocker,
        parent: draft.parent,
    };
    if let Err(reason) = links.apply(core, &github, &repo).await? {
        res.action = IssueWriteAction::Failed;
        res.reasons.push(reason);
        return Ok(());
    }
    res.action = IssueWriteAction::Created;
    if let Some((issue, reason)) = draft.prerequisite {
        let held = handle_hold(
            core,
            HoldParams {
                repo,
                issue,
                until: number,
                reason,
                dry_run: false,
            },
        )
        .await?;
        record_hold(res, held, IssueWriteAction::Failed);
    }
    Ok(())
}

struct CreatedIssueLinks {
    number: u64,
    registered: bool,
    blocker: Option<(String, u64)>,
    parent: Option<u64>,
}

impl CreatedIssueLinks {
    async fn apply(
        &self,
        core: &DaemonCore,
        github: &GitHubGateway<'_>,
        repo: &str,
    ) -> ForemandResult<Result<(), String>> {
        if let Some((name, issue)) = &self.blocker {
            if let Err(err) = github.blocked_by(self.number, name, *issue, false).await {
                return Ok(Err(format!(
                    "blocked-by link failed after issue creation: {err}"
                )));
            }
            if self.registered && name == repo {
                record_relation(
                    core,
                    repo,
                    self.number,
                    *issue,
                    IssueRelationKind::BlockedBy,
                )
                .await?;
            }
        }
        if let Some(parent) = self.parent {
            if let Err(err) = github.add_sub_issue(parent, self.number).await {
                return Ok(Err(format!(
                    "sub-issue link failed after issue creation: {err}"
                )));
            }
            if self.registered {
                record_relation(core, repo, parent, self.number, IssueRelationKind::SubIssue)
                    .await?;
            }
        }
        Ok(Ok(()))
    }
}

fn record_hold(res: &mut IssueWriteResult, held: HoldResult, on_refusal: IssueWriteAction) {
    res.action = match held.status {
        HoldStatus::Refused => on_refusal,
        HoldStatus::Failed | HoldStatus::Partial => IssueWriteAction::Failed,
        _ => IssueWriteAction::Created,
    };
    res.hold = Some(HoldSummary {
        status: if held.status == HoldStatus::Refused {
            HoldStatus::Failed
        } else {
            held.status
        },
        decision: held.decision,
        steps: held.steps,
    });
    res.reasons.extend(held.reasons);
}
