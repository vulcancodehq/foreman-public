use super::authority::staged_grant;
use super::github::{
    PairReviewRecord, extract_reviewer_workload_digest, fetch_pair_review_for_head,
};
use super::inputs::{declaration_identity, effective_budget, find_workload, spec_digest};
use super::publish::{decision_json, performance_summary};
use super::ticket_state::{StoredTicketPayload, parse_ticket_payload};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_ops::load_issue_for_write;
use foreman_contract::body::{ForemanBlockRead, PerformanceObligation, read_foreman_block};
use foreman_contract::config::ForemanConfig;
use foreman_contract::performance::{JudgeInputs, judge_performance};
use foreman_protocol::{
    MeasureIssueDecision, MeasureObligationDecision, MeasurePerformanceDecision, MeasureStage,
    MeasureVerdictKind,
};
use foreman_store::{MeasureTicketStatus, format_rfc3339_utc, parse_rfc3339_to_unix};
use std::collections::{BTreeSet, HashSet};

const MAX_DECISION_SUMMARY_CHARS: usize = 60_000;

pub(super) struct ResolvePerfContext<'a> {
    pub(super) repo: &'a str,
    pub(super) pr: u64,
    pub(super) config_yaml: &'a str,
    pub(super) config: Option<&'a ForemanConfig>,
    pub(super) head_sha: &'a str,
    pub(super) closing_issues: &'a [u64],
    pub(super) live: bool,
}

pub(super) async fn resolve_pr_performance(
    core: &DaemonCore,
    ctx: ResolvePerfContext<'_>,
    projected: Option<&StoredTicketPayload>,
) -> ForemandResult<Result<MeasurePerformanceDecision, &'static str>> {
    let decl_id = declaration_identity(ctx.config_yaml);
    let review = if ctx.live {
        let github = GitHubGateway::for_repo(core, ctx.repo)?;
        Some(fetch_pair_review_for_head(&github, ctx.head_sha).await?)
    } else {
        None
    };
    let records = core.store.list_measure_tickets(ctx.repo, None).await?;
    let mut tickets: Vec<_> = records
        .iter()
        .filter_map(|rec| parse_ticket_payload(rec).ok())
        .collect();
    if let Some(ticket) = projected {
        tickets.retain(|stored| stored.id != ticket.id);
        tickets.push(ticket.clone());
    }

    let inputs = CurrentPerformance {
        ctx: &ctx,
        declaration: &decl_id,
        review: review.as_ref(),
        tickets: &tickets,
    };
    let sorted: BTreeSet<_> = ctx.closing_issues.iter().copied().collect();
    let mut issues = Vec::new();
    for issue in sorted {
        match inputs.judge_issue(core, issue).await? {
            Ok(Some(decision)) => issues.push(decision),
            Ok(None) => {}
            Err(reason) => return Ok(Err(reason)),
        }
    }
    let decision = MeasurePerformanceDecision {
        version: 1,
        repo: ctx.repo.to_owned(),
        pr: ctx.pr,
        head: ctx.head_sha.to_owned(),
        decided_at: format_rfc3339_utc(core.clock.now_unix()),
        declaration_identity: decl_id,
        verdict: overall_verdict(&issues),
        issues,
    };
    let summary = performance_summary(&decision, &decision_json(&decision)?.to_string());
    if summary.chars().count() > MAX_DECISION_SUMMARY_CHARS {
        return Ok(Err("decision-too-large"));
    }
    Ok(Ok(decision))
}

struct CurrentPerformance<'a> {
    ctx: &'a ResolvePerfContext<'a>,
    declaration: &'a str,
    review: Option<&'a PairReviewRecord>,
    tickets: &'a [StoredTicketPayload],
}

impl CurrentPerformance<'_> {
    async fn judge_issue(
        &self,
        core: &DaemonCore,
        number: u64,
    ) -> ForemandResult<Result<Option<MeasureIssueDecision>, &'static str>> {
        let issue = match load_issue_for_write(core, self.ctx.repo, number, !self.ctx.live).await {
            Ok((record, _)) => record,
            Err(ForemandError::NotFound { .. }) => return Ok(Ok(None)),
            Err(err) => return Err(err),
        };
        let (fence, obligations) = match read_foreman_block(&issue.body) {
            ForemanBlockRead::Absent { .. } => return Ok(Ok(None)),
            ForemanBlockRead::Invalid { .. } => return Ok(Err("specification-unavailable")),
            ForemanBlockRead::Valid { fence, block } => (
                fence,
                block
                    .lane
                    .and_then(|lane| lane.performance)
                    .unwrap_or_default(),
            ),
        };
        if obligations.is_empty() {
            return Ok(Ok(None));
        }
        let mut seen = HashSet::new();
        if obligations.iter().any(|ob| !seen.insert(ob.id.as_str())) {
            return Ok(Err("specification-unavailable"));
        }
        let block_digest = spec_digest(&fence);
        let mut judged = Vec::new();
        for obligation in &obligations {
            judged.push(
                self.judge_obligation(core, number, &block_digest, obligation)
                    .await?,
            );
        }
        Ok(Ok(Some(MeasureIssueDecision {
            number,
            block_digest,
            obligations: judged,
        })))
    }

    async fn judge_obligation(
        &self,
        core: &DaemonCore,
        issue: u64,
        block_digest: &str,
        obligation: &PerformanceObligation,
    ) -> ForemandResult<MeasureObligationDecision> {
        let workload = self
            .ctx
            .config
            .and_then(|cfg| find_workload(cfg, obligation));
        let budget = workload.and_then(|w| effective_budget(w, obligation));
        let ticket = self
            .tickets
            .iter()
            .filter(|t| {
                t.stage == MeasureStage::Candidate
                    && t.state == MeasureTicketStatus::Imported
                    && t.pr == Some(self.ctx.pr)
                    && t.root_issue == issue
                    && t.obligation == obligation.id
            })
            .max_by_key(|t| (imported_unix(t), std::cmp::Reverse(t.id.as_str())));
        let parameter_set = self
            .tickets
            .iter()
            .filter(|t| {
                t.workload == obligation.workload && t.input_class == obligation.input_class
            })
            .max_by_key(|t| t.parameter_set.version)
            .map(|t| &t.parameter_set);
        let digest = workload
            .filter(|w| w.capture.is_some())
            .and(self.review)
            .filter(|review| review.approved)
            .and_then(|review| {
                extract_reviewer_workload_digest(&review.text, issue, &obligation.id)
            });
        let staging_grant = staged_grant(core, self.ctx.repo, issue, obligation).await?;
        Ok(judge_performance(
            ticket.map(StoredTicketPayload::judge_input),
            &JudgeInputs {
                obligation,
                workload,
                budget: budget.as_ref(),
                head: Some(self.ctx.head_sha),
                declaration_identity: self.declaration,
                spec_digest: block_digest,
                parameter_set,
                workload_digest: digest.as_deref(),
                staging_grant,
            },
        ))
    }
}

fn imported_unix(ticket: &StoredTicketPayload) -> i64 {
    ticket
        .observation
        .as_ref()
        .and_then(|o| parse_rfc3339_to_unix(&o.imported_at))
        .unwrap_or(0)
}

fn overall_verdict(issues: &[MeasureIssueDecision]) -> MeasureVerdictKind {
    use MeasureVerdictKind::{Blocked, Failed, Inconclusive, None, Passed, Staged};
    [Failed, Blocked, Inconclusive, Staged, Passed]
        .into_iter()
        .find(|verdict| {
            issues
                .iter()
                .flat_map(|i| &i.obligations)
                .any(|ob| ob.verdict == *verdict)
        })
        .unwrap_or(None)
}
