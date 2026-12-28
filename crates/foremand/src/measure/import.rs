use super::claim::is_identifier_slug;
use super::confirmation::ConfirmationPlan;
use super::decision::{ResolvePerfContext, resolve_pr_performance};
use super::github::{is_commit_sha, parse_config_yaml, pull_scope_refusal};
use super::observation::IncomingObservation;
use super::private_store;
use super::publish::publish_performance_check_run;
use super::ticket_state::{
    StoredTicketPayload, TicketImportedObservation, parse_ticket_payload, refuse_ticket,
    ticket_result,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_ops::{invalid, load_pull_for_write_detailed, load_repo, norm_repo};
use foreman_protocol::{
    MeasureAction, MeasureImportParams, MeasurePerformanceDecision, MeasureStage,
    MeasureTicketResult,
};
use foreman_store::{
    MeasureTicketStatus, MeasureTicketUpdateOutcome, MeasureTicketUpdateRequest, format_rfc3339_utc,
};
use serde_json::Value;
use std::sync::Arc;

use std::borrow::Cow;

pub async fn handle_measure_import(
    core: &Arc<DaemonCore>,
    p: MeasureImportParams,
) -> ForemandResult<MeasureTicketResult> {
    let repo = norm_repo(&p.repo)?;
    if !is_identifier_slug(&p.ticket_id) {
        return Err(invalid(format!("invalid ticket_id: {:?}", p.ticket_id)));
    }
    private_store::purge_live(core, p.dry_run)?;
    let reject = |ticket, reason: &str| {
        refuse_ticket(repo.clone(), p.dry_run, ticket, vec![reason.to_owned()])
    };
    let observation = match IncomingObservation::parse(&p.observation_json) {
        Ok(obs) => obs,
        Err(fields) => {
            let mut result = reject(None, "schema-invalid");
            result.fields = fields;
            return Ok(result);
        }
    };
    let Some(record) = core
        .store
        .get_measure_ticket(&p.ticket_id)
        .await?
        .filter(|record| record.repo.eq_ignore_ascii_case(&repo))
    else {
        return Ok(reject(None, "unclaimed"));
    };
    let ticket = parse_ticket_payload(&record)?;
    let observed = ticket.view()?;
    let evidence = match ImportEvidence::validate(core, record.status, ticket, observation) {
        Ok(evidence) => evidence,
        Err(reason) => return Ok(reject(Some(observed), reason)),
    };

    let projected = evidence.preview();
    let plan = match prepare_publication(core, &repo, &projected, &p).await? {
        Ok(plan) => plan,
        Err(reason) => return Ok(reject(Some(observed), reason)),
    };
    if p.dry_run {
        let mut result = ticket_result(repo, evidence.action(), true, Some(projected.view()?));
        if let PublishPlan::Candidate { decision, .. } = plan {
            result.decision = Some(decision);
        }
        return Ok(result);
    }

    let committed = match evidence.persist(core, &repo, &projected).await? {
        Ok(committed) => committed,
        Err(refusal) => return Ok(reject(refusal.ticket, refusal.reason)),
    };
    committed.publish(core, repo, plan).await
}

struct ImportEvidence {
    original: StoredTicketPayload,
    pending: Option<TicketImportedObservation>,
}

impl ImportEvidence {
    fn validate(
        core: &DaemonCore,
        status: MeasureTicketStatus,
        ticket: StoredTicketPayload,
        observation: IncomingObservation,
    ) -> Result<Self, &'static str> {
        if !matches!(
            status,
            MeasureTicketStatus::Claimed | MeasureTicketStatus::Imported
        ) || observation.public.ticket != ticket.id
            || ticket.claim.as_deref() != Some(observation.public.claim.as_str())
        {
            return Err("unclaimed");
        }
        if !observation.matches_capture(&ticket) {
            return Err("workload-digest-mismatch");
        }
        if !observation.matches_cohort(&ticket) {
            return Err("cohort-mismatch");
        }
        if !observation.meets_window(&ticket) {
            return Err("window-too-short");
        }
        let pending = if status == MeasureTicketStatus::Imported {
            if !ticket
                .observation
                .as_ref()
                .is_some_and(|obs| observation.matches_record(obs))
            {
                return Err("observation-conflict");
            }
            None
        } else {
            Some(TicketImportedObservation {
                public: observation.public,
                public_digest: observation.public_digest,
                private_digest: observation.private_digest,
                imported_at: format_rfc3339_utc(core.clock.now_unix()),
                warmup_attempts: ticket.cohort.warmup,
                sample_attempts: ticket.cohort.samples,
            })
        };
        Ok(Self {
            original: ticket,
            pending,
        })
    }

    fn action(&self) -> MeasureAction {
        if self.pending.is_some() {
            MeasureAction::Imported
        } else {
            MeasureAction::Unchanged
        }
    }

    fn preview(&self) -> Cow<'_, StoredTicketPayload> {
        match &self.pending {
            None => Cow::Borrowed(&self.original),
            Some(observation) => Cow::Owned(StoredTicketPayload {
                state: MeasureTicketStatus::Imported,
                observation: Some(observation.clone()),
                ..self.original.clone()
            }),
        }
    }

    async fn persist(
        &self,
        core: &DaemonCore,
        repo: &str,
        projected: &StoredTicketPayload,
    ) -> ForemandResult<Result<CommittedImport, ImportRefusal>> {
        let Some(pending) = &self.pending else {
            return Ok(Ok(CommittedImport {
                ticket: self.original.clone(),
                action: MeasureAction::Unchanged,
            }));
        };
        let outcome = core
            .store
            .update_measure_ticket_atomic(MeasureTicketUpdateRequest {
                repo,
                ticket_id: &projected.id,
                expected_statuses: &[MeasureTicketStatus::Claimed],
                next_status: MeasureTicketStatus::Imported,
                next_payload_json: projected.to_json()?.to_string(),
                updated_at: pending.imported_at.clone(),
            })
            .await?;
        let (ticket, action) = match outcome {
            MeasureTicketUpdateOutcome::Updated(record) => {
                (parse_ticket_payload(&record)?, MeasureAction::Imported)
            }
            MeasureTicketUpdateOutcome::StatusConflict { current } => {
                let ticket = parse_ticket_payload(&current)?;
                if current.status != MeasureTicketStatus::Imported
                    || !ticket.observation.as_ref().is_some_and(|obs| {
                        obs.public_digest == pending.public_digest
                            && obs.private_digest == pending.private_digest
                    })
                {
                    return Ok(Err(ImportRefusal {
                        ticket: Some(ticket.view()?),
                        reason: "observation-conflict",
                    }));
                }
                (ticket, MeasureAction::Unchanged)
            }
            MeasureTicketUpdateOutcome::NotFound | MeasureTicketUpdateOutcome::WrongRepo => {
                return Ok(Err(ImportRefusal {
                    ticket: None,
                    reason: "unclaimed",
                }));
            }
        };
        Ok(Ok(CommittedImport { ticket, action }))
    }
}

struct ImportRefusal {
    ticket: Option<Value>,
    reason: &'static str,
}

struct CommittedImport {
    ticket: StoredTicketPayload,
    action: MeasureAction,
}

impl CommittedImport {
    async fn publish(
        self,
        core: &DaemonCore,
        repo: String,
        plan: PublishPlan,
    ) -> ForemandResult<MeasureTicketResult> {
        let mut result = ticket_result(repo, self.action, false, Some(self.ticket.view()?));
        match plan {
            PublishPlan::None => {}
            PublishPlan::Candidate {
                decision,
                projected_at,
            } => {
                let durable = self.ticket.observation.as_ref().map(|obs| &obs.imported_at);
                publish_candidate(
                    core,
                    &self.ticket,
                    decision,
                    durable != projected_at.as_ref(),
                    &mut result,
                )
                .await;
            }
            PublishPlan::Confirmation(plan) => {
                plan.publish(core, self.ticket, &mut result).await?;
            }
        }
        Ok(result)
    }
}

enum PublishPlan {
    None,
    Candidate {
        decision: MeasurePerformanceDecision,
        projected_at: Option<String>,
    },
    Confirmation(Box<ConfirmationPlan>),
}

async fn prepare_publication(
    core: &DaemonCore,
    repo: &str,
    projected: &StoredTicketPayload,
    p: &MeasureImportParams,
) -> ForemandResult<Result<PublishPlan, &'static str>> {
    if !p.publish {
        return Ok(Ok(PublishPlan::None));
    }
    match projected.stage {
        MeasureStage::Baseline => Ok(Err("stage-not-publishable")),
        MeasureStage::Candidate => Ok(prepare_candidate(core, repo, projected, p.dry_run)
            .await?
            .map(|decision| PublishPlan::Candidate {
                decision,
                projected_at: projected
                    .observation
                    .as_ref()
                    .map(|obs| obs.imported_at.clone()),
            })),
        MeasureStage::Confirm => Ok(ConfirmationPlan::prepare(core, repo, projected, p.dry_run)
            .await?
            .map(|plan| PublishPlan::Confirmation(Box::new(plan)))),
    }
}

async fn prepare_candidate(
    core: &DaemonCore,
    repo: &str,
    ticket: &StoredTicketPayload,
    dry_run: bool,
) -> ForemandResult<Result<MeasurePerformanceDecision, &'static str>> {
    let Some(pr) = ticket.pr else {
        return Ok(Err("head-moved"));
    };
    let record = load_repo(core, repo).await?;
    let Some(config_yaml) = record.config_yaml.as_deref() else {
        return Err(ForemandError::InvalidConfig {
            reason: "missing .github/foreman.yml".to_owned(),
        });
    };
    let config = parse_config_yaml(config_yaml)?;
    let Some((pull, live)) = load_pull_for_write_detailed(core, repo, pr, dry_run).await? else {
        return Ok(Err("head-moved"));
    };
    if let Some(reason) = pull_scope_refusal(live.as_ref(), repo, &record.default_branch) {
        return Ok(Err(reason));
    }
    if !pull.state.eq_ignore_ascii_case("open")
        || !is_commit_sha(&pull.head_sha)
        || ticket.head.as_deref() != Some(pull.head_sha.as_str())
    {
        return Ok(Err("head-moved"));
    }
    resolve_pr_performance(
        core,
        ResolvePerfContext {
            repo,
            pr,
            config_yaml,
            config: Some(&config),
            head_sha: &pull.head_sha,
            closing_issues: &pull.closing_issues,
            live: !dry_run,
        },
        Some(ticket),
    )
    .await
}

async fn publish_candidate(
    core: &DaemonCore,
    ticket: &StoredTicketPayload,
    forecast: MeasurePerformanceDecision,
    rejudge: bool,
    result: &mut MeasureTicketResult,
) {
    let decision = if rejudge {
        match prepare_candidate(core, &result.repo, ticket, false).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(reason)) => {
                publication_partial(result, format!("publish-failed: {reason}"));
                return;
            }
            Err(err) => {
                publication_partial(result, format!("publish-failed: {err}"));
                return;
            }
        }
    } else {
        forecast
    };
    match publish_performance_check_run(core, &decision).await {
        Ok(publication) => result.publication = Some(publication),
        Err(err) => publication_partial(result, format!("publish-failed: {err}")),
    }
    result.decision = Some(decision);
}

pub(super) fn publication_partial(result: &mut MeasureTicketResult, reason: String) {
    result.action = MeasureAction::Partial;
    result.reasons.push(reason);
}
