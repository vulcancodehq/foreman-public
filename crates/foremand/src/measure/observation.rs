use super::inputs::workload_digest;
use super::ticket_state::{StoredTicketPayload, TicketImportedObservation};
use foreman_contract::performance::{ObservationAttempt, ObservationWindow};
use foreman_contract::sha256::canonical_json_digest;
use foreman_protocol::MeasureStage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use foreman_contract::schema::validate_measure_observation_paths;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ObservationParamSet {
    pub(super) id: String,
    pub(super) version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ObservationRunConditions {
    pub(super) load: String,
    pub(super) environment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ObservationPublic {
    pub(super) ticket: String,
    pub(super) claim: String,
    pub(super) workload: String,
    pub(super) input_class: String,
    pub(super) parameter_set: ObservationParamSet,
    pub(super) unit: String,
    pub(super) run_conditions: ObservationRunConditions,
    pub(super) attempts: Vec<ObservationAttempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) window: Option<ObservationWindow>,
}

#[derive(Deserialize)]
struct ObservationInput {
    public: ObservationPublic,
    private: PrivateInput,
}

#[derive(Deserialize)]
struct PrivateInput {
    capture_output: Option<String>,
}

pub(super) struct IncomingObservation {
    pub(super) public: ObservationPublic,
    pub(super) public_digest: String,
    pub(super) private_digest: String,
    pub(super) capture_output: Option<String>,
}

impl IncomingObservation {
    pub(super) fn parse(raw: &str) -> Result<Self, Vec<String>> {
        let value: Value = serde_json::from_str(raw).map_err(|_| vec!["/".to_owned()])?;
        let fields = invalid_observation_fields(&value);
        if !fields.is_empty() {
            return Err(fields);
        }
        let public_digest = canonical_json_digest(&value["public"]);
        let private_digest = canonical_json_digest(&value["private"]);
        let doc: ObservationInput =
            serde_json::from_value(value).map_err(|_| vec!["/".to_owned()])?;
        Ok(Self {
            public: doc.public,
            public_digest,
            private_digest,
            capture_output: doc.private.capture_output,
        })
    }

    pub(super) fn matches_record(&self, obs: &TicketImportedObservation) -> bool {
        obs.public_digest == self.public_digest && obs.private_digest == self.private_digest
    }

    pub(super) fn matches_cohort(&self, ticket: &StoredTicketPayload) -> bool {
        let public = &self.public;
        let cohort = &ticket.cohort;
        public.workload == ticket.workload
            && public.input_class == ticket.input_class
            && public.parameter_set.id == ticket.parameter_set.id
            && public.parameter_set.version == ticket.parameter_set.version
            && public.run_conditions.environment == ticket.environment
            && public.unit == ticket.budget.unit
            && Some(public.attempts.len() as u64) == cohort.warmup.checked_add(cohort.samples)
            && public.attempts.iter().enumerate().all(|(i, attempt)| {
                attempt.n == i as u64 + 1 && attempt.warmup == ((i as u64) < cohort.warmup)
            })
    }

    pub(super) fn matches_capture(&self, ticket: &StoredTicketPayload) -> bool {
        let Some(expected) = &ticket.workload_digest else {
            return true;
        };
        self.capture_output.as_deref().is_some_and(|output| {
            &workload_digest(
                &ticket.workload,
                &ticket.input_class,
                &ticket.declaration_identity,
                output,
            ) == expected
        })
    }

    pub(super) fn meets_window(&self, ticket: &StoredTicketPayload) -> bool {
        ticket.stage != MeasureStage::Confirm
            || self
                .public
                .window
                .as_ref()
                .is_some_and(|window| window.meets_minimum_days(ticket.window_days.unwrap_or(0)))
    }
}

fn invalid_observation_fields(value: &Value) -> Vec<String> {
    let mut fields = validate_measure_observation_paths(value)
        .err()
        .unwrap_or_default();
    for path in &mut fields {
        if path.is_empty() {
            path.push('/');
        }
    }

    if value
        .get("version")
        .is_some_and(|version| version.as_u64() != Some(1))
    {
        fields.push("/version".to_owned());
    }
    let parameter_version = "/public/parameter_set/version";
    if value
        .pointer(parameter_version)
        .is_some_and(|version| version.as_u64().is_none())
    {
        fields.push(parameter_version.to_owned());
    }
    if let Some(attempts) = value.pointer("/public/attempts").and_then(Value::as_array) {
        for (index, attempt) in attempts.iter().enumerate() {
            if attempt
                .get("n")
                .is_some_and(|number| number.as_u64().is_none())
            {
                fields.push(format!("/public/attempts/{index}/n"));
            }
        }
    }

    fields.sort_unstable();
    fields.dedup();
    fields
}
