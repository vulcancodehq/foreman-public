use foreman_protocol::{
    AuthorityAction, AuthorityDecisionKind, BlockerRef, EXIT_FINDINGS, EXIT_OK,
    EXIT_USAGE_OR_ERROR, FilingBasis, IssueIntakeAction, IssueIntakeCandidate, IssueIntakeCreation,
    IssueIntakeParams, IssueIntakeResult, IssueIntakeTarget, IssueLinkage, IssueWriteAction,
    IssueWriteOp, IssueWriteParams, TrackerIssueState, TrackerKind,
};
use foreman_store::IssueRecord;

use super::{
    eval_authority, handle_issue_write, invalid, is_open, load_issue_for_write, load_repo,
    norm_repo, require_pos,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{intake_marker, is_lowercase_slug};

pub async fn handle_issue_intake(
    core: &DaemonCore,
    params: IssueIntakeParams,
) -> ForemandResult<IssueIntakeResult> {
    let repo = norm_repo(&params.repo)?;
    let dest = norm_repo(&params.destination)?;
    validate_request(&params, &repo, &dest)?;

    let mut res = IssueIntakeResult {
        dry_run: params.dry_run,
        source_repo: repo.clone(),
        source_issue: params.subject,
        destination: dest.clone(),
        action: IssueIntakeAction::Refused,
        issue: None,
        url: None,
        authority: None,
        link_confirmed: false,
        creation: None,
        reasons: vec![],
        candidates: vec![],
        planned_ops: vec![],
        exit_code: EXIT_FINDINGS,
    };

    let auth = eval_authority(
        core,
        &repo,
        AuthorityAction::OrganizationIssueIntake,
        Some(params.subject),
        Some(dest.clone()),
    )
    .await?;
    let allowed = auth.decision == AuthorityDecisionKind::Allow;
    let refusals: Vec<String> = auth
        .reasons
        .iter()
        .map(|r| r.reason.as_str().to_owned())
        .collect();
    res.authority = Some(auth);
    if !allowed {
        res.reasons
            .push(format!("authority refused: {}", refusals.join(", ")));
        return Ok(res);
    }
    let _ = load_repo(core, &repo).await?;
    let (src_rec, live_src) =
        match load_issue_for_write(core, &repo, params.subject, params.dry_run).await {
            Ok(pair) => pair,
            Err(ForemandError::NotFound { .. }) => {
                res.reasons
                    .push("source must be an actual issue in the granted repository".into());
                return Ok(res);
            }
            Err(err) => return Err(err),
        };
    if !is_open(&src_rec.state) {
        res.reasons.push("source issue is closed".into());
        return Ok(res);
    }

    let marker = intake_marker(&repo, params.subject, &dest, &params.key);
    if !resolve_destination(core, params.target, &marker, &mut res).await? {
        return Ok(res);
    }
    link_destination(core, live_src.as_ref(), &mut res).await?;
    Ok(res)
}

fn validate_request(params: &IssueIntakeParams, repo: &str, dest: &str) -> ForemandResult<()> {
    if params.action != AuthorityAction::OrganizationIssueIntake
        || params.subject == 0
        || dest == repo
        || !is_lowercase_slug(&params.key)
    {
        return Err(invalid(
            "invalid intake request: requires organization-issue-intake, distinct destination, positive subject, and slug key",
        ));
    }
    match &params.target {
        IssueIntakeTarget::Existing { existing } => require_pos(*existing, "--existing")?,
        IssueIntakeTarget::Create { title, body, .. }
            if title.trim().is_empty() || body.trim().is_empty() =>
        {
            return Err(invalid("intake creation requires non-empty title and body"));
        }
        _ => {}
    }
    Ok(())
}

async fn resolve_destination(
    core: &DaemonCore,
    target: IssueIntakeTarget,
    marker: &str,
    res: &mut IssueIntakeResult,
) -> ForemandResult<bool> {
    let dest = &res.destination;
    let dest_rec = core.store.get_repo(dest).await?;
    match target {
        IssueIntakeTarget::Existing { existing } => {
            if dest_rec.is_some() && core.store.get_issue(dest, existing).await?.is_none() {
                res.reasons
                    .push(format!("destination issue #{existing} not found"));
                return Ok(false);
            }
            res.issue = Some(existing);
            res.url = Some(format!("https://github.com/{dest}/issues/{existing}"));
            res.creation = Some(IssueIntakeCreation::Reused);
        }
        IssueIntakeTarget::Create {
            title,
            body,
            issue_type,
            labels,
            milestone,
            tracker,
        } => {
            if dest_rec.is_some() && !reuse_marked_issue(core, marker, res).await? {
                return Ok(false);
            }
            if res.issue.is_none() {
                let body_marked = format!("{}\n\n{marker}\n", body.trim_end());
                let create_op = if tracker == TrackerKind::Unmanaged {
                    IssueWriteOp::CreateUnmanaged {
                        basis: FilingBasis::Blocking,
                        title,
                        issue_type,
                        labels,
                        milestone,
                        blocked_by: None,
                        parent: None,
                        body: body_marked,
                    }
                } else {
                    IssueWriteOp::Create {
                        basis: FilingBasis::Blocking,
                        title,
                        issue_type: issue_type.unwrap_or_default(),
                        labels,
                        milestone,
                        linkage: IssueLinkage::None,
                        parent: None,
                        remediation_for: None,
                        gap_kind: None,
                        leaked_stage: None,
                        body: body_marked,
                    }
                };
                return create_destination(core, create_op, res).await;
            }
        }
    }

    Ok(true)
}

async fn reuse_marked_issue(
    core: &DaemonCore,
    marker: &str,
    res: &mut IssueIntakeResult,
) -> ForemandResult<bool> {
    let dest = &res.destination;
    let matches: Vec<IssueRecord> = core
        .store
        .list_issues(dest, None)
        .await?
        .into_iter()
        .filter(|i| i.body.lines().any(|l| l.trim_end_matches('\r') == marker))
        .collect();
    if matches.len() > 1 || matches.iter().any(|i| !is_open(&i.state)) {
        res.candidates = matches
            .iter()
            .map(|i| IssueIntakeCandidate {
                number: i.number,
                url: Some(format!("https://github.com/{dest}/issues/{}", i.number)),
                state: if is_open(&i.state) {
                    TrackerIssueState::Open
                } else {
                    TrackerIssueState::Closed
                },
            })
            .collect();
        res.reasons.push(
            "ambiguous or closed intake marker; reconcile candidates before proceeding".into(),
        );
        return Ok(false);
    }
    if let Some(found) = matches.first() {
        res.issue = Some(found.number);
        res.url = Some(format!("https://github.com/{dest}/issues/{}", found.number));
        res.creation = Some(IssueIntakeCreation::Reused);
    }
    Ok(true)
}

async fn create_destination(
    core: &DaemonCore,
    create_op: IssueWriteOp,
    res: &mut IssueIntakeResult,
) -> ForemandResult<bool> {
    let dest = &res.destination;
    let created = handle_issue_write(
        core,
        IssueWriteParams {
            repo: dest.clone(),
            dry_run: res.dry_run,
            op: create_op,
        },
    )
    .await?;
    res.planned_ops.extend(created.planned_ops);
    if created.action != IssueWriteAction::Created {
        res.action = match created.action {
            IssueWriteAction::Refused => IssueIntakeAction::Refused,
            IssueWriteAction::Uncertain => IssueIntakeAction::Uncertain,
            _ => IssueIntakeAction::Failed,
        };
        res.creation = (created.action == IssueWriteAction::Uncertain)
            .then_some(IssueIntakeCreation::Uncertain);
        res.reasons = created.reasons;
        res.exit_code = if res.action == IssueIntakeAction::Refused {
            EXIT_FINDINGS
        } else {
            EXIT_USAGE_OR_ERROR
        };
        return Ok(false);
    }
    res.issue = created.issue;
    res.url = created.url;
    res.creation = Some(if res.dry_run {
        IssueIntakeCreation::Planned
    } else {
        IssueIntakeCreation::Created
    });
    Ok(true)
}

async fn link_destination(
    core: &DaemonCore,
    live_src: Option<&crate::github_gateway::LiveIssue>,
    res: &mut IssueIntakeResult,
) -> ForemandResult<()> {
    let repo = &res.source_repo;
    let dest = &res.destination;
    if let Some(target_num) = res.issue
        && live_src.as_ref().is_some_and(|live| {
            live.blocked_by
                .iter()
                .any(|(r, n)| r.eq_ignore_ascii_case(dest) && *n == target_num)
        })
    {
        res.link_confirmed = true;
        res.action = IssueIntakeAction::AlreadyLinked;
        res.exit_code = EXIT_OK;
        return Ok(());
    }

    if res.dry_run {
        let dn = res
            .issue
            .map_or_else(|| "<created>".into(), |n| n.to_string());
        res.planned_ops.push(format!(
            "GRAPHQL addBlockedBy {repo}#{} <- {dest}#{dn}",
            res.source_issue
        ));
        res.action = IssueIntakeAction::Completed;
        res.exit_code = EXIT_OK;
        return Ok(());
    }
    let target_num = res
        .issue
        .ok_or_else(|| ForemandError::Plan("intake target number is unavailable".into()))?;
    match handle_issue_write(
        core,
        IssueWriteParams {
            repo: repo.clone(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: res.source_issue,
                body: None,
                expect_revision: None,
                add_label: None,
                remove_label: None,
                set_labels: vec![],
                issue_type: None,
                milestone: None,
                add_blocked_by: Some(BlockerRef {
                    number: target_num,
                    repo: Some(dest.clone()),
                }),
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await
    {
        Ok(link) if link.action == IssueWriteAction::Edited => {
            res.link_confirmed = true;
            res.action = IssueIntakeAction::Completed;
            res.exit_code = EXIT_OK;
        }
        Ok(link) => {
            res.action = IssueIntakeAction::Partial;
            res.reasons = link.reasons;
            res.exit_code = EXIT_USAGE_OR_ERROR;
        }
        Err(err) => {
            res.action = IssueIntakeAction::Partial;
            res.reasons.push(err.to_string());
            res.exit_code = EXIT_USAGE_OR_ERROR;
        }
    }
    Ok(())
}
