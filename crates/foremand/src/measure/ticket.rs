use super::authority::{ProductionMeasurement, check_production_authority};
use super::github::{is_commit_sha, parse_config_yaml};
use super::inputs::{
    declaration_identity, effective_budget, find_workload, spec_digest, workload_digest,
};
use super::private_store;
use super::ticket_state::{
    StoredTicketPayload, TicketAuthority, TicketCohort, TicketExecutionBudget,
    latest_parameter_set, refuse_ticket, ticket_result,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_body::is_lowercase_slug;
use crate::tracker_ops::{invalid, load_issue_for_write, load_repo, norm_repo, require_pos};
use foreman_contract::body::{ForemanBlockRead, PerformanceObligation, read_foreman_block};
use foreman_contract::config::{PerformanceWorkload, WorkloadBudget};
use foreman_contract::performance::budgets_equal;
use foreman_contract::sha256::{canonical_json_digest, sha256_hex};
use foreman_protocol::{
    MeasureAction, MeasureDigestCheck, MeasureParameterSetRef, MeasureTicketParams,
    MeasureTicketResult,
};
use foreman_store::{MeasureTicketRecord, MeasureTicketStatus, format_rfc3339_utc};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

use super::target::{StageRequest, Target, resolve_target};

const TICKET_TTL_SECS: i64 = 86_400;

pub async fn handle_measure_ticket(
    core: &Arc<DaemonCore>,
    p: MeasureTicketParams,
) -> ForemandResult<MeasureTicketResult> {
    let repo = norm_repo(&p.repo)?;
    require_pos(p.issue, "issue")?;
    if !is_lowercase_slug(&p.obligation) {
        return Err(invalid(format!(
            "obligation must be a lowercase kebab-case slug, got {:?}",
            p.obligation
        )));
    }
    let stage = StageRequest::parse(&p)?;
    private_store::purge_live(core, p.dry_run)?;
    let refuse =
        |reason: &str| refuse_ticket(repo.clone(), p.dry_run, None, vec![reason.to_owned()]);

    let repo_record = load_repo(core, &repo).await?;
    let Some(config_yaml) = repo_record.config_yaml.as_deref() else {
        return Err(ForemandError::InvalidConfig {
            reason: "missing .github/foreman.yml".to_owned(),
        });
    };
    let config = parse_config_yaml(config_yaml)?;
    let root_issue = stage.root_issue(p.issue);
    let (root, _) = load_issue_for_write(core, &repo, root_issue, p.dry_run).await?;
    let Some((fence, obligation)) = find_obligation(&root.body, &p.obligation) else {
        return Ok(refuse("obligation-unavailable"));
    };
    let Some(workload) = find_workload(&config, &obligation) else {
        return Ok(refuse("workload-unavailable"));
    };
    let Some(budget) = effective_budget(workload, &obligation).filter(|b| b.samples > 0) else {
        return Ok(refuse("budget-unavailable"));
    };
    let production = config
        .verification
        .production_environments
        .contains(&obligation.environment);
    if !production && obligation.environment != "isolated" {
        return Ok(refuse("environment-unavailable"));
    }
    let Some(source) = repo_record
        .default_sha
        .as_deref()
        .filter(|s| is_commit_sha(s))
    else {
        return Ok(refuse("source-revision-unavailable"));
    };

    let context = TicketContext {
        params: &p,
        obligation: &obligation,
        workload,
        production,
        root_issue,
    };
    let target = match resolve_target(core, &repo_record, stage, context).await? {
        Ok(target) => target,
        Err(reason) => return Ok(refuse(reason)),
    };
    let decl_id = declaration_identity(config_yaml);
    let (digest, digest_check) = match capture_check(context, &target, &decl_id) {
        Ok(pair) => pair,
        Err(reason) => return Ok(refuse(reason)),
    };

    let proposal = TicketProposal {
        source,
        target,
        budget,
        identity: decl_id,
        fence,
        digest,
    };
    if !p.dry_run
        && let Target::Candidate { head, .. } = &proposal.target
        && !budget_matches_head(core, &repo, head, &obligation, &proposal.budget).await?
    {
        return Ok(refuse("budget-mismatch"));
    }
    authorize_issuance(core, repo, context, proposal, digest_check).await
}

async fn budget_matches_head(
    core: &DaemonCore,
    repo: &str,
    head: &str,
    obligation: &PerformanceObligation,
    budget: &WorkloadBudget,
) -> ForemandResult<bool> {
    let git = GitHubGateway::for_repo(core, repo)?;
    let head_budget = git
        .file_at_ref(head, ".github/foreman.yml")
        .await?
        .and_then(|yaml| parse_config_yaml(&yaml).ok())
        .and_then(|cfg| {
            find_workload(&cfg, obligation)?
                .budgets
                .get(&obligation.input_class)
                .cloned()
        });
    Ok(head_budget
        .as_ref()
        .is_some_and(|head_budget| budgets_equal(head_budget, budget)))
}

struct TicketProposal<'a> {
    source: &'a str,
    target: Target,
    budget: WorkloadBudget,
    identity: String,
    fence: String,
    digest: Option<String>,
}

async fn authorize_issuance(
    core: &DaemonCore,
    repo: String,
    context: TicketContext<'_>,
    proposal: TicketProposal<'_>,
    digest_check: MeasureDigestCheck,
) -> ForemandResult<MeasureTicketResult> {
    let dry_run = context.params.dry_run;
    let refuse = |reason: &str| refuse_ticket(repo.clone(), dry_run, None, vec![reason.to_owned()]);
    let (authority, grant_expires) = match check_production_authority(
        core,
        &repo,
        context.production.then_some(ProductionMeasurement {
            issue: context.root_issue,
            environment: &context.obligation.environment,
            workload: &context.obligation.workload,
        }),
    )
    .await?
    {
        Ok(scope) => scope,
        Err(reasons) => return Ok(refuse_ticket(repo, dry_run, None, reasons)),
    };

    let parameters = match resolve_parameters(core, &repo, context).await? {
        Ok(Some(parameters)) => parameters,
        Ok(None) => return Ok(refuse("parameters-unavailable")),
        Err(reason) => return Ok(refuse(reason)),
    };
    let now = core.clock.now_unix();
    if grant_expires <= now {
        return Ok(refuse("expired"));
    }
    let ticket = Issuance {
        context,
        proposal,
        authority,
        parameters,
        now,
        expires: now.saturating_add(TICKET_TTL_SECS).min(grant_expires),
    };
    persist_issued_ticket(core, repo, ticket, digest_check).await
}

#[derive(Clone, Copy)]
pub(super) struct TicketContext<'a> {
    pub(super) params: &'a MeasureTicketParams,
    pub(super) obligation: &'a PerformanceObligation,
    pub(super) workload: &'a PerformanceWorkload,
    pub(super) production: bool,
    pub(super) root_issue: u64,
}

fn find_obligation(body: &str, id: &str) -> Option<(String, PerformanceObligation)> {
    let ForemanBlockRead::Valid { fence, block } = read_foreman_block(body) else {
        return None;
    };
    let mut matching = block.lane?.performance?.into_iter().filter(|o| o.id == id);
    let obligation = matching.next()?;
    matching.next().is_none().then_some((fence, obligation))
}

fn capture_check(
    ctx: TicketContext<'_>,
    target: &Target,
    declaration: &str,
) -> Result<(Option<String>, MeasureDigestCheck), &'static str> {
    let p = ctx.params;
    if ctx.workload.capture.is_none() {
        return Ok((None, MeasureDigestCheck::NotRequired));
    }
    let digest = p.capture_output.as_deref().map(|output| {
        workload_digest(
            &ctx.workload.id,
            &ctx.obligation.input_class,
            declaration,
            output,
        )
    });
    let candidate = match target {
        Target::Candidate {
            reviewer_digest, ..
        } => Some(reviewer_digest.as_deref()),
        _ => None,
    };
    if let Some(expected) = candidate
        && !p.dry_run
        && (digest.is_none() || digest.as_deref() != expected)
    {
        return Err("workload-digest-mismatch");
    }
    let check = if digest.is_none() || (p.dry_run && candidate.is_some()) {
        MeasureDigestCheck::NotEvaluated
    } else {
        MeasureDigestCheck::Matched
    };
    Ok((digest, check))
}

type ResolvedParameters = (MeasureParameterSetRef, Vec<u8>);

async fn resolve_parameters(
    core: &DaemonCore,
    repo: &str,
    ctx: TicketContext<'_>,
) -> ForemandResult<Result<Option<ResolvedParameters>, &'static str>> {
    let raw = ctx.params.parameters_json.as_deref();
    let records = core.store.list_measure_tickets(repo, None).await?;
    let workload = &ctx.workload.id;
    let input_class = &ctx.obligation.input_class;
    let current = latest_parameter_set(&records, workload, input_class);
    let Some(raw) = raw else {
        let Some(current) = current else {
            return Ok(Err("parameters-unavailable"));
        };
        let Some(expected) = current.parameter_set.digest.as_deref() else {
            return Ok(Err("parameters-unavailable"));
        };
        let Some(bytes) = private_store::read_parameters(core, &current.ticket_id) else {
            return Ok(Err("parameters-unavailable"));
        };
        if sha256_hex(&bytes) != expected {
            return Ok(Err("parameter-set-changed"));
        }
        return Ok(Ok(Some((current.parameter_set, bytes))));
    };
    serde_json::from_str::<Value>(raw)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| invalid("parameter file must contain a JSON object"))?;
    if raw.len() > private_store::MAX_PARAMETER_BYTES {
        return Ok(Err("parameters-unavailable"));
    }
    let digest = sha256_hex(raw.as_bytes());
    let parameter_set = match current {
        Some(current) if current.parameter_set.digest.as_deref() == Some(digest.as_str()) => {
            current.parameter_set
        }
        Some(current) => MeasureParameterSetRef {
            id: current.parameter_set.id,
            version: current.parameter_set.version.saturating_add(1),
            digest: Some(digest),
        },
        None => {
            let id_digest = canonical_json_digest(&json!([workload, input_class]));
            MeasureParameterSetRef {
                id: format!("parameters-{}", &id_digest[..32]),
                version: 1,
                digest: Some(digest),
            }
        }
    };
    Ok(Ok(Some((parameter_set, raw.as_bytes().to_vec()))))
}

struct Issuance<'a> {
    context: TicketContext<'a>,
    proposal: TicketProposal<'a>,
    authority: Option<TicketAuthority>,
    parameters: ResolvedParameters,
    now: i64,
    expires: i64,
}

impl Issuance<'_> {
    fn build(self) -> (StoredTicketPayload, String, Vec<u8>) {
        let p = self.context.params;
        let TicketProposal {
            source,
            target,
            budget,
            identity,
            fence,
            digest,
        } = self.proposal;
        let (parameter_set, raw) = self.parameters;
        let obligation = self.context.obligation;
        let mut ticket = StoredTicketPayload {
            id: Uuid::new_v4().to_string(),
            stage: p.stage,
            issue: p.issue,
            root_issue: self.context.root_issue,
            obligation: obligation.id.clone(),
            workload: self.context.workload.id.clone(),
            input_class: obligation.input_class.clone(),
            environment: obligation.environment.clone(),
            source_revision: source.to_owned(),
            declaration_identity: identity,
            spec_digest: spec_digest(&fence),
            parameter_set,
            authority: self.authority,
            production: self.context.production,
            measure: self.context.workload.measure.clone(),
            issued_at: format_rfc3339_utc(self.now),
            expires_at: format_rfc3339_utc(self.expires),
            execution_budget: TicketExecutionBudget { claims: 1 },
            cohort: TicketCohort::from(&budget),
            state: MeasureTicketStatus::Issued,
            claims_spent: 0,
            budget,
            workload_digest: digest,
            pr: p.pr,
            head: None,
            verification_issue: None,
            merge_commit: None,
            deployed_revision: None,
            accepted_budget: None,
            activation: None,
            window_days: None,
            metric_source: None,
            claim: None,
            claimed_at: None,
            claimed_by: None,
            lease_expires_at: None,
            observation: None,
            confirmation_policy: None,
            confirmation_receipt: None,
        };
        let sha = match target {
            Target::Baseline => source.to_owned(),
            Target::Candidate { head, .. } => {
                ticket.head = Some(head.clone());
                head
            }
            Target::Confirm {
                merge,
                deployed,
                root,
            } => {
                ticket.verification_issue = Some(p.issue);
                ticket.merge_commit = Some(merge.clone());
                ticket.deployed_revision = Some(deployed);
                ticket.cohort = TicketCohort::from(&root.budget);
                ticket.budget = root.budget.clone();
                ticket.accepted_budget = Some(root.budget);
                ticket.confirmation_policy = Some(root.on_fail);
                ticket.activation = Some(root.activation);
                ticket.window_days = Some(root.window_days);
                ticket.metric_source = Some(root.source);
                merge
            }
        };
        (ticket, sha, raw)
    }
}

async fn persist_issued_ticket(
    core: &DaemonCore,
    repo: String,
    issuance: Issuance<'_>,
    digest_check: MeasureDigestCheck,
) -> ForemandResult<MeasureTicketResult> {
    let dry_run = issuance.context.params.dry_run;
    let (ticket, head_sha, parameters_raw) = issuance.build();
    let view = ticket.view()?;
    let json = ticket.to_json()?;
    if !dry_run {
        private_store::write_parameters(core, &ticket.id, &parameters_raw)?;
        let ticket_id = ticket.id.clone();
        if let Err(err) = core
            .store
            .create_measure_ticket(MeasureTicketRecord {
                ticket_id: ticket_id.clone(),
                repo: repo.clone(),
                pr: ticket.pr,
                issue: Some(ticket.issue),
                head_sha,
                status: MeasureTicketStatus::Issued,
                claimed_by: None,
                payload_json: json.to_string(),
                created_at: ticket.issued_at.clone(),
                updated_at: ticket.issued_at,
            })
            .await
        {
            private_store::remove_parameters(core, &ticket_id);
            return Err(err.into());
        }
    }
    let mut result = ticket_result(repo, MeasureAction::Issued, dry_run, Some(view));
    result.digest_check = Some(digest_check);
    Ok(result)
}
