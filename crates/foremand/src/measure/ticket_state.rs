use super::confirmation::RecordedReceipt;
use super::inputs::require_finite_number;
use super::observation::ObservationPublic;
use super::verification_body::ConfirmationPolicy;
use crate::error::{ForemandError, ForemandResult};
use foreman_contract::config::WorkloadBudget;
use foreman_contract::performance::{JudgeObservation, JudgeTicket};
use foreman_protocol::{MeasureAction, MeasureParameterSetRef, MeasureStage, MeasureTicketResult};
use foreman_store::{MeasureTicketRecord, MeasureTicketStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TicketAuthority {
    pub(super) grant_id: String,
    pub(super) revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) receipt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TicketCohort {
    pub(super) warmup: u64,
    pub(super) samples: u64,
}

impl From<&WorkloadBudget> for TicketCohort {
    fn from(budget: &WorkloadBudget) -> Self {
        Self {
            warmup: budget.warmup,
            samples: budget.samples,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TicketExecutionBudget {
    pub(super) claims: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TicketImportedObservation {
    pub(super) public: ObservationPublic,
    pub(super) public_digest: String,
    pub(super) private_digest: String,
    pub(super) imported_at: String,
    pub(super) warmup_attempts: u64,
    pub(super) sample_attempts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredTicketPayload {
    pub(super) id: String,
    pub(super) stage: MeasureStage,
    pub(super) issue: u64,
    pub(super) root_issue: u64,
    pub(super) obligation: String,
    pub(super) workload: String,
    pub(super) input_class: String,
    pub(super) environment: String,
    pub(super) source_revision: String,
    pub(super) declaration_identity: String,
    pub(super) spec_digest: String,
    pub(super) parameter_set: MeasureParameterSetRef,
    pub(super) authority: Option<TicketAuthority>,
    pub(super) production: bool,
    pub(super) measure: Vec<String>,
    pub(super) issued_at: String,
    pub(super) expires_at: String,
    pub(super) execution_budget: TicketExecutionBudget,
    pub(super) cohort: TicketCohort,
    pub(super) state: MeasureTicketStatus,
    pub(super) claims_spent: u64,
    pub(super) budget: WorkloadBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) workload_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) verification_issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) merge_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) deployed_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) accepted_budget: Option<WorkloadBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) activation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) window_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) metric_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claim: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claimed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claimed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lease_expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) observation: Option<TicketImportedObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmation_policy: Option<ConfirmationPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmation_receipt: Option<RecordedReceipt>,
}

impl StoredTicketPayload {
    pub(super) fn judge_input(&self) -> JudgeTicket<'_> {
        let imported_observation = self
            .observation
            .as_ref()
            .filter(|_| self.state == MeasureTicketStatus::Imported)
            .map(|record| {
                let public = &record.public;
                JudgeObservation {
                    workload: &public.workload,
                    input_class: &public.input_class,
                    parameter_set_id: &public.parameter_set.id,
                    parameter_set_version: public.parameter_set.version,
                    environment: &public.run_conditions.environment,
                    load: &public.run_conditions.load,
                    attempts: &public.attempts,
                    window: public.window.as_ref(),
                }
            });
        JudgeTicket {
            id: &self.id,
            stage: self.stage,
            head: self.head.as_deref(),
            workload: &self.workload,
            input_class: &self.input_class,
            environment: &self.environment,
            declaration_identity: &self.declaration_identity,
            spec_digest: &self.spec_digest,
            parameter_set: &self.parameter_set,
            workload_digest: self.workload_digest.as_deref(),
            budget: &self.budget,
            accepted_budget: self.accepted_budget.as_ref(),
            samples: self.cohort.samples,
            window_days: self.window_days.unwrap_or(0),
            imported_observation,
        }
    }
}

pub(super) fn parse_ticket_payload(
    rec: &MeasureTicketRecord,
) -> ForemandResult<StoredTicketPayload> {
    serde_json::from_str(&rec.payload_json).map_err(|e| {
        ForemandError::Plan(format!(
            "corrupted measure_ticket payload for {}: {e}",
            rec.ticket_id
        ))
    })
}

pub(super) struct LatestParameterSet {
    pub(super) ticket_id: String,
    pub(super) parameter_set: MeasureParameterSetRef,
}

pub(super) fn latest_parameter_set(
    tickets: &[MeasureTicketRecord],
    workload: &str,
    input_class: &str,
) -> Option<LatestParameterSet> {
    tickets
        .iter()
        .filter_map(|record| {
            let parsed = parse_ticket_payload(record).ok()?;
            (parsed.workload == workload && parsed.input_class == input_class)
                .then_some((record.ticket_id.clone(), parsed.parameter_set))
        })
        .max_by_key(|(_, parameter_set)| parameter_set.version)
        .map(|(ticket_id, parameter_set)| LatestParameterSet {
            ticket_id,
            parameter_set,
        })
}

pub(super) fn ticket_result(
    repo: String,
    action: MeasureAction,
    dry_run: bool,
    ticket: Option<Value>,
) -> MeasureTicketResult {
    MeasureTicketResult {
        repo,
        action,
        dry_run,
        ticket,
        reasons: Vec::new(),
        fields: Vec::new(),
        decision: None,
        publication: None,
        confirmation: None,
        digest_check: None,
        command: None,
        environment: None,
    }
}

pub(super) fn refuse_ticket(
    repo: String,
    dry_run: bool,
    ticket: Option<Value>,
    reasons: Vec<String>,
) -> MeasureTicketResult {
    let mut result = ticket_result(repo, MeasureAction::Refused, dry_run, ticket);
    result.reasons = reasons;
    result
}

impl StoredTicketPayload {
    pub(super) fn view(&self) -> ForemandResult<Value> {
        let mut json = self.to_json()?;
        if let Some(object) = json.as_object_mut() {
            object.remove("confirmation_policy");
            object.remove("confirmation_receipt");
        }
        Ok(json)
    }

    pub(super) fn to_json(&self) -> ForemandResult<Value> {
        require_finite_number(self.budget.ceiling, "ticket.budget.ceiling")?;
        if let Some(budget) = &self.accepted_budget {
            require_finite_number(budget.ceiling, "ticket.accepted_budget.ceiling")?;
        }
        if let Some(obs) = &self.observation {
            for attempt in &obs.public.attempts {
                for elapsed in attempt.elapsed_ms.into_iter().chain(attempt.lower_bound_ms) {
                    require_finite_number(elapsed, "observation.attempts")?;
                }
            }
        }
        Ok(serde_json::to_value(self)?)
    }
}
