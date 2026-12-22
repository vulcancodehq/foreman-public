use foreman_contract::body::outside_fences;
use foreman_contract::config::ForemanConfig;
use foreman_protocol::{IssueRelationKind, MeasureStage, MeasureVerdictKind};
use foreman_store::{IssueRecord, MeasureTicketStatus, parse_rfc3339_to_unix};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_ops::record_relation;

use super::confirmation::{RecordedReceipt, corroborate_receipt};
use super::github::{DraftIssue, file_draft_issue, is_commit_sha};
use super::ticket_state::{StoredTicketPayload, parse_ticket_payload};
use super::verification_body::{ConfirmationPolicy, VerificationRoot};

pub(super) struct HistoricalReceipt {
    root: String,
    issued: i64,
    imported: i64,
    receipt: RecordedReceipt,
    ticket: String,
}

pub(super) async fn receipt_history(
    core: &DaemonCore,
    repo: &str,
    ticket: &StoredTicketPayload,
    comments: &[(u64, String)],
    config: &ForemanConfig,
) -> ForemandResult<Vec<HistoricalReceipt>> {
    let records = core
        .store
        .list_measure_tickets(repo, Some(MeasureTicketStatus::Imported))
        .await?;
    let mut history: Vec<_> = records
        .iter()
        .filter_map(|r| parse_ticket_payload(r).ok())
        .filter(|r| {
            r.stage == MeasureStage::Confirm
                && r.root_issue == ticket.root_issue
                && r.issue == ticket.issue
                && r.pr == ticket.pr
        })
        .filter_map(|r| {
            let receipt = corroborate_receipt(&r, config, comments)?;
            Some(HistoricalReceipt {
                root: r.obligation,
                issued: parse_rfc3339_to_unix(&r.issued_at)?,
                imported: parse_rfc3339_to_unix(&r.observation?.imported_at)?,
                receipt,
                ticket: r.id,
            })
        })
        .collect();
    history.sort_by_key(|r| std::cmp::Reverse((r.imported, r.receipt.id)));
    Ok(history)
}

pub(super) fn all_passed(roots: &[VerificationRoot], history: &[HistoricalReceipt]) -> bool {
    !roots.is_empty()
        && roots.iter().all(|root| {
            history
                .iter()
                .find(|r| r.root == root.id)
                .is_some_and(|r| r.receipt.verdict == MeasureVerdictKind::Passed)
        })
}

pub(super) fn repeated_failure(
    history: &[HistoricalReceipt],
    ticket: &StoredTicketPayload,
    receipt: RecordedReceipt,
) -> bool {
    use MeasureVerdictKind::{Failed, Passed};
    let mut relevant = history.iter().filter(|entry| {
        entry.root == ticket.obligation && matches!(entry.receipt.verdict, Failed | Passed)
    });
    let (Some(latest), Some(previous)) = (relevant.next(), relevant.next()) else {
        return false;
    };
    latest.receipt.id == receipt.id
        && latest.ticket != previous.ticket
        && previous.receipt.verdict == Failed
        && latest.issued > previous.imported
}

pub(super) async fn file_failure_bug(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    verification: &IssueRecord,
    ticket: &StoredTicketPayload,
    policy: ConfirmationPolicy,
) -> ForemandResult<Option<u64>> {
    let Some(pr) = ticket.pr else { return Ok(None) };
    let Some(merge) = ticket.merge_commit.as_deref().filter(|s| is_commit_sha(s)) else {
        return Ok(None);
    };
    let marker = format!(
        "<!-- foreman-verification-bug: issue={} pr={pr} obligation={} -->",
        verification.number, ticket.obligation
    );
    let receipt = format!("Confirmation ticket: {}", ticket.id);
    let existing = existing_bug(core, github, &verification.repo, &marker, &receipt).await?;
    let bug = if let Some((number, state)) = existing {
        if !state.eq_ignore_ascii_case("open") {
            return Ok(Some(number));
        }
        number
    } else {
        let (title, body) =
            failure_draft(verification.number, &ticket.obligation, pr, merge, policy);
        let body = format!("{body}\n{marker}\n{receipt}\n");
        file_draft_issue(
            core,
            github,
            verification,
            DraftIssue {
                title: &title,
                body: &body,
                kind: "Bug",
            },
        )
        .await?
    };
    let repo = &verification.repo;
    let already_linked = core
        .store
        .list_issue_relations(repo, Some(IssueRelationKind::BlockedBy))
        .await?
        .iter()
        .any(|r| r.parent_or_blocked == verification.number && r.child_or_blocker == bug);
    if !already_linked {
        github
            .blocked_by(verification.number, repo, bug, false)
            .await?;
        record_relation(
            core,
            repo,
            verification.number,
            bug,
            IssueRelationKind::BlockedBy,
        )
        .await?;
    }
    Ok(Some(bug))
}

async fn existing_bug(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    repo: &str,
    marker: &str,
    receipt: &str,
) -> ForemandResult<Option<(u64, String)>> {
    let matching = |state: &str, body: &str| {
        outside_fences(body).lines().any(|line| line == marker)
            && (state.eq_ignore_ascii_case("open") || body.lines().any(|line| line == receipt))
    };
    let recent = github.recent_issues().await?;
    if let Some((number, state, _)) = recent.iter().find(|(_, state, body)| matching(state, body)) {
        return Ok(Some((*number, state.clone())));
    }
    for issue in core
        .store
        .list_issues(repo, None)
        .await?
        .into_iter()
        .filter(|issue| {
            !recent.iter().any(|(n, _, _)| *n == issue.number)
                && matching(&issue.state, &issue.body)
        })
    {
        match github.live_issue(issue.number).await {
            Ok(live) if matching(&live.state, &live.body) => {
                return Ok(Some((issue.number, live.state)));
            }
            Ok(_) | Err(ForemandError::NotFound { .. }) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

fn failure_draft(
    verification: u64,
    obligation: &str,
    pr: u64,
    merge: &str,
    policy: ConfirmationPolicy,
) -> (String, String) {
    let (title, goal, done) = match policy {
        ConfirmationPolicy::FixForward => (
            format!(
                "Fix performance shortfall for #{} ({})",
                verification, obligation
            ),
            format!(
                "Fix the confirmed performance shortfall for `{}` from PR #{pr}.",
                obligation
            ),
            "- [ ] The affected workload meets its accepted performance budget.",
        ),
        ConfirmationPolicy::Revert => (
            format!("Revert PR #{pr} for confirmed performance failure"),
            format!(
                "Remove PR #{pr} (merge commit `{merge}`) following confirmed performance failure for `{}`.",
                obligation
            ),
            "- [ ] The change from the named merge commit is removed.",
        ),
    };
    let body = format!(
        "## Goal\n{goal}\n\n## Done when\n{done}\n\n## Out of scope\nAutomatic reverts and redeploys.\n\n## Choices made\n- Follow the declared `on_fail: {}` policy for verification #{}.\n\n",
        policy.as_str(),
        verification,
    );
    (title, body)
}
