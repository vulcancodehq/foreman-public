use super::confirmation_history::{
    all_passed, file_failure_bug, receipt_history, repeated_failure,
};
use super::import::publication_partial;
use super::inputs::{find_workload, spec_digest};
use super::publish::check_decision_numbers;
use super::ticket_state::StoredTicketPayload;
use super::verification_body::{ConfirmationPolicy, VerificationRoot, parse_verification_roots};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_ops::{load_issue_for_write, load_repo, parse_repo_cfg, verify_live_body};
use foreman_contract::body::{
    ForemanBlockRead, PerformanceObligation, read_foreman_block, verification_marker,
};
use foreman_contract::config::ForemanConfig;
use foreman_contract::performance::{JudgeInputs, judge_performance};
use foreman_protocol::{
    MeasureConfirmationNext, MeasureConfirmationView, MeasureObligationDecision,
    MeasureTicketResult, MeasureVerdictKind,
};
use foreman_store::{
    IssueRecord, MeasureTicketStatus, MeasureTicketUpdateOutcome, MeasureTicketUpdateRequest,
    format_rfc3339_utc,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::path::PathBuf;
use std::sync::LazyLock;

use foreman_contract::body::PerformanceBaseline;
use foreman_contract::schema::validate_confirmation_result;
use tokio::sync::OwnedMutexGuard;

use crate::core::WeakLockMap;
use crate::refine::section_bytes;
use crate::tracker_body::{line_starts, splice};

static CONFIRMATIONS: LazyLock<WeakLockMap<(PathBuf, String, u64)>> =
    LazyLock::new(|| WeakLockMap::new(128));

pub(super) struct ConfirmationPlan {
    issue: IssueRecord,
    roots: Vec<VerificationRoot>,
    policy: Option<ConfirmationPolicy>,
    config: ForemanConfig,
    judged: MeasureObligationDecision,
    _reservation: Option<OwnedMutexGuard<()>>,
}

impl ConfirmationPlan {
    pub(super) async fn prepare(
        core: &DaemonCore,
        repo: &str,
        ticket: &StoredTicketPayload,
        dry_run: bool,
    ) -> ForemandResult<Result<Self, &'static str>> {
        let number = ticket.verification_issue.unwrap_or(ticket.issue);
        let reservation = if dry_run {
            None
        } else {
            let lock = CONFIRMATIONS.get((core.config.db_path.clone(), repo.to_owned(), number));
            let Ok(reservation) = lock.try_lock_owned() else {
                return Ok(Err("filing-in-progress"));
            };
            Some(reservation)
        };
        let (issue, _) = load_issue_for_write(core, repo, number, dry_run).await?;
        if !issue.state.eq_ignore_ascii_case("open") {
            return Ok(Err("verification-closed"));
        }
        let Some(pr) = ticket.pr else {
            return Ok(Err("verification-issue-mismatch"));
        };
        let roots = parse_verification_roots(&issue.body);
        let Some(root) = roots
            .iter()
            .find(|r| r.id == ticket.obligation)
            .filter(|_| {
                verification_marker(&issue.body)
                    .is_some_and(|m| m.source == ticket.root_issue && m.pr == pr)
            })
        else {
            return Ok(Err("verification-issue-mismatch"));
        };
        let policy = match ticket.confirmation_policy {
            Some(bound) if bound != root.on_fail => return Ok(Err("verification-issue-mismatch")),
            Some(bound) => Some(bound),
            None => legacy_policy(core, repo, ticket, dry_run)
                .await?
                .filter(|bound| *bound == root.on_fail),
        };
        let repo_record = load_repo(core, repo).await?;
        let Some(cfg) = parse_repo_cfg(&repo_record)? else {
            return Err(ForemandError::InvalidConfig {
                reason: "missing .github/foreman.yml".to_owned(),
            });
        };
        let judged = judge_confirmation(ticket, &cfg);
        check_decision_numbers(&judged)?;
        receipt_body(ticket, &judged)?;
        Ok(Ok(Self {
            issue,
            roots,
            policy,
            config: cfg,
            judged,
            _reservation: reservation,
        }))
    }

    pub(super) async fn publish(
        self,
        core: &DaemonCore,
        ticket: StoredTicketPayload,
        result: &mut MeasureTicketResult,
    ) -> ForemandResult<()> {
        let repo = result.repo.clone();
        let github = GitHubGateway::for_repo(core, &repo)?;
        let PublishedReceipt {
            receipt: recorded,
            comments,
        } = match save_receipt(core, &github, &self.issue, ticket.clone(), &self.judged).await? {
            Ok(receipt) => receipt,
            Err(reason) => {
                publication_partial(result, reason);
                return Ok(());
            }
        };
        let mut view = MeasureConfirmationView {
            verdict: recorded.verdict,
            receipt: recorded.id,
            closed: false,
            bug: None,
            next: if matches!(
                recorded.verdict,
                MeasureVerdictKind::Passed | MeasureVerdictKind::Blocked
            ) {
                MeasureConfirmationNext::Wait
            } else {
                MeasureConfirmationNext::Rerun
            },
        };

        let history = receipt_history(core, &repo, &ticket, &comments, &self.config).await?;
        if all_passed(&self.roots, &history) {
            match close_verification(core, &github, self.issue).await? {
                Ok(closed) => {
                    view.closed = closed;
                    if closed {
                        view.next = MeasureConfirmationNext::Done;
                    }
                }
                Err(reason) => publication_partial(result, reason),
            }
        } else if recorded.verdict == MeasureVerdictKind::Failed
            && let Some(policy) = self.policy
            && repeated_failure(&history, &ticket, recorded)
        {
            match file_failure_bug(core, &github, &self.issue, &ticket, policy).await {
                Ok(number) => view.bug = number,
                Err(err) => publication_partial(result, format!("confirmation-bug-failed: {err}")),
            }
            if view.bug.is_some() {
                view.next = MeasureConfirmationNext::Wait;
            }
        }
        result.confirmation = Some(view);
        Ok(())
    }
}

fn judge_confirmation(
    ticket: &StoredTicketPayload,
    cfg: &ForemanConfig,
) -> MeasureObligationDecision {
    let obligation = PerformanceObligation {
        id: ticket.obligation.clone(),
        workload: ticket.workload.clone(),
        input_class: ticket.input_class.clone(),
        purpose: "regression".to_owned(),
        supports: None,
        baseline: PerformanceBaseline {
            value: 1.0,
            bound: "exact".to_owned(),
            environment: ticket.environment.clone(),
            at: ticket
                .issued_at
                .get(..10)
                .unwrap_or("1970-01-01")
                .to_owned(),
            source: "confirmation".to_owned(),
        },
        budget: None,
        improvement: None,
        environment: ticket.environment.clone(),
        pre_arm: "measured".to_owned(),
        staged: None,
        confirm: None,
    };
    judge_performance(
        Some(ticket.judge_input()),
        &JudgeInputs {
            obligation: &obligation,
            workload: find_workload(cfg, &obligation),
            budget: ticket.accepted_budget.as_ref(),
            head: None,
            declaration_identity: &ticket.declaration_identity,
            spec_digest: &ticket.spec_digest,
            parameter_set: Some(&ticket.parameter_set),
            workload_digest: ticket.workload_digest.as_deref(),
            staging_grant: None,
        },
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct RecordedReceipt {
    pub(super) id: u64,
    pub(super) verdict: MeasureVerdictKind,
}

fn receipt_body(
    ticket: &StoredTicketPayload,
    judged: &MeasureObligationDecision,
) -> ForemandResult<String> {
    let obs = ticket
        .observation
        .as_ref()
        .ok_or_else(|| ForemandError::Plan("confirmation lacks imported observation".to_owned()))?;
    let payload = json!({
        "version": 1, "ticket": ticket.id, "root": ticket.root_issue, "obligation": ticket.obligation,
        "verdict": judged.verdict.as_str(), "reasons": judged.reasons,
        "accepted_budget": judged.budget, "observed": judged.observed, "deployed": ticket.deployed_revision.as_deref().map(str::to_ascii_lowercase),
        "window": obs.public.window, "issued_at": ticket.issued_at, "imported_at": obs.imported_at,
    });
    validate_confirmation_result(&payload).map_err(ForemandError::Plan)?;
    let reasons = if judged.reasons.is_empty() {
        String::new()
    } else {
        format!(" ({})", judged.reasons.join(", "))
    };
    Ok(format!(
        "Confirmation result: {payload}\n#{} {}: {}{reasons}",
        ticket.root_issue,
        ticket.obligation,
        judged.verdict.as_str()
    ))
}

struct PublishedReceipt {
    receipt: RecordedReceipt,
    comments: Vec<(u64, String)>,
}

async fn save_receipt(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &IssueRecord,
    ticket: StoredTicketPayload,
    judged: &MeasureObligationDecision,
) -> ForemandResult<Result<PublishedReceipt, String>> {
    let mut comments = match github.issue_comments(issue.number).await {
        Ok(comments) => comments,
        Err(err) => return Ok(Err(format!("confirmation-comments-fetch-failed: {err}"))),
    };
    if let Some(receipt) = ticket
        .confirmation_receipt
        .filter(|receipt| comments.iter().any(|(id, _)| *id == receipt.id))
    {
        return Ok(Ok(PublishedReceipt { receipt, comments }));
    }

    let body = receipt_body(&ticket, judged)?;
    let id = match comments
        .iter()
        .find_map(|(id, comment)| same_receipt(comment, &body).then_some(*id))
    {
        Some(id) => id,
        None => match github.post_comment(issue.number, &body).await {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(Err("confirmation-comment-invalid-id".to_owned())),
            Err(err) => return Ok(Err(format!("confirmation-comment-failed: {err}"))),
        },
    };
    let receipt = RecordedReceipt {
        id,
        verdict: judged.verdict,
    };
    let payload = StoredTicketPayload {
        confirmation_receipt: Some(receipt),
        ..ticket
    };
    let at = format_rfc3339_utc(core.clock.now_unix());
    let outcome = core
        .store
        .update_measure_ticket_atomic(MeasureTicketUpdateRequest {
            repo: &issue.repo,
            ticket_id: &payload.id,
            expected_statuses: &[MeasureTicketStatus::Imported],
            next_status: MeasureTicketStatus::Imported,
            next_payload_json: payload.to_json()?.to_string(),
            updated_at: at,
        })
        .await?;
    if !matches!(outcome, MeasureTicketUpdateOutcome::Updated(_)) {
        return Ok(Err("confirmation-receipt-persistence-conflict".to_owned()));
    }
    if !comments.iter().any(|(comment_id, _)| *comment_id == id) {
        comments.push((id, body));
    }
    Ok(Ok(PublishedReceipt { receipt, comments }))
}

pub(super) fn corroborate_receipt(
    ticket: &StoredTicketPayload,
    config: &ForemanConfig,
    comments: &[(u64, String)],
) -> Option<RecordedReceipt> {
    if let Some(receipt) = ticket.confirmation_receipt {
        return comments
            .iter()
            .any(|(id, _)| *id == receipt.id)
            .then_some(receipt);
    }
    let judged = judge_confirmation(ticket, config);
    check_decision_numbers(&judged).ok()?;
    let expected = receipt_body(ticket, &judged).ok()?;
    let (id, _) = comments
        .iter()
        .find(|(_, body)| same_receipt(body, &expected))?;
    Some(RecordedReceipt {
        id: *id,
        verdict: judged.verdict,
    })
}

async fn legacy_policy(
    core: &DaemonCore,
    repo: &str,
    ticket: &StoredTicketPayload,
    dry_run: bool,
) -> ForemandResult<Option<ConfirmationPolicy>> {
    let source = match load_issue_for_write(core, repo, ticket.root_issue, dry_run).await {
        Ok((record, _)) => record,
        Err(ForemandError::NotFound { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let ForemanBlockRead::Valid { fence, block } = read_foreman_block(&source.body) else {
        return Ok(None);
    };
    if spec_digest(&fence) != ticket.spec_digest {
        return Ok(None);
    }
    let policy = block
        .lane
        .and_then(|lane| lane.performance)
        .and_then(|obligations| {
            let o = obligations.iter().find(|o| o.id == ticket.obligation)?;
            ConfirmationPolicy::parse(o.confirm.as_ref()?.on_fail.as_deref()?)
        });
    Ok(policy)
}

fn same_receipt(left: &str, right: &str) -> bool {
    let decode = |body: &str| -> Option<Value> {
        serde_json::from_str(body.lines().next()?.strip_prefix("Confirmation result: ")?).ok()
    };
    decode(left).zip(decode(right)).is_some_and(|(l, r)| l == r)
}

async fn close_verification(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    mut issue: IssueRecord,
) -> ForemandResult<Result<bool, String>> {
    let Some(span) = section_bytes(&issue.body, "Done when") else {
        return Ok(Ok(false));
    };
    let raw = &issue.body[span.clone()];
    let checked = checked_tasks(raw);
    let next = splice(&issue.body, span.start, span.end, &checked);
    if let Err(err) = github
        .patch_issue(
            issue.number,
            json!({
                "body": next, "state": "closed", "state_reason": "completed",
            }),
        )
        .await
    {
        return Ok(Err(format!("verification-close-failed: {err}")));
    }
    match verify_live_body(github, issue.number, &next).await {
        Ok(Ok(())) => {}
        Ok(Err(mismatch)) => return Ok(Err(mismatch)),
        Err(err) => return Ok(Err(format!("verification-readback-failed: {err}"))),
    }
    issue.body = next;
    issue.state = "closed".to_owned();
    issue.updated_at = core.clock.now_unix();
    core.store.upsert_issue(issue).await?;
    Ok(Ok(true))
}

fn checked_tasks(body: &str) -> String {
    let mut scanner =
        foreman_contract::body::FenceScanner::new(foreman_contract::body::FenceIndent::Any);
    let starts = line_starts(body);
    let mut checked = String::new();
    for (&start, end) in starts
        .iter()
        .zip(starts.iter().copied().skip(1).chain([body.len()]))
    {
        let line = &body[start..end];
        if !scanner.is_fenced(line.trim_end_matches(['\r', '\n']))
            && let Some(task) = line.strip_prefix("- [ ] ")
        {
            checked.push_str("- [x] ");
            checked.push_str(task);
        } else {
            checked.push_str(line);
        }
    }
    checked
}
