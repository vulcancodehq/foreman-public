//! What a job records about itself while it runs. Failures here never fail the job.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use foreman_ipc::transcript::{PhaseSpans, Transcript, TranscriptScope};
use foreman_protocol::observability::{ReviewPhase, ReviewPhases};
use foreman_protocol::redact::SecretScrubber;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::ReviewerService;
use crate::backend::sensitive_credential_values;
use crate::config::ReviewerProfile;
use crate::peer::Clock;
use crate::store::{
    AdmissionFacts, FounderHint, JobCompletionUpdate, JobState, JobTiming, ReviewerStore,
};

const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;

fn epoch_ms(clock: &dyn Clock) -> i64 {
    clock.now_utc().timestamp_millis()
}

#[derive(Default)]
struct Progress {
    spans: PhaseSpans<5>,
    phase: Option<ReviewPhase>,
}

pub(super) struct JobTelemetry {
    store: ReviewerStore,
    clock: Arc<dyn Clock>,
    job_id: String,
    transcript: Transcript,
    started: Instant,
    progress: Mutex<Progress>,
    secrets: Mutex<Vec<SecretString>>,
}

impl JobTelemetry {
    pub(super) async fn enter(&self, phase: ReviewPhase) {
        {
            let at = self.started.elapsed();
            let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
            if progress.phase == Some(phase) {
                return;
            }
            if let Some(previous) = progress.phase.replace(phase) {
                progress.spans.end(previous as usize, at);
            }
            progress.spans.begin(phase as usize, at);
        }
        self.job_scope()
            .event("phase", json!({"phase": phase.as_str()}));
        let now_ms = epoch_ms(self.clock.as_ref());
        self.warn(self.store.enter_phase(&self.job_id, phase, now_ms).await);
    }

    /// Hides `secret` from every record that is written from now on.
    pub(super) fn protect(&self, secret: &SecretString) {
        self.secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret.clone());
    }

    pub(super) fn protect_all(&self, credentials: &HashMap<String, SecretString>) {
        for secret in sensitive_credential_values(credentials) {
            self.protect(secret);
        }
    }

    fn scope(&self, tags: Value) -> TranscriptScope {
        let secrets = self.secrets.lock().unwrap_or_else(PoisonError::into_inner);
        let known = secrets.iter().map(ExposeSecret::expose_secret);
        let scrubber = Arc::new(SecretScrubber::new(known));
        TranscriptScope::new(self.transcript.clone(), tags, scrubber)
    }

    pub(super) fn job_scope(&self) -> TranscriptScope {
        self.scope(json!({"subtask": "job"}))
    }

    /// The records of one backend process, which answers `subtask` for this job.
    pub(super) fn invocation(&self, subtask: &str) -> TranscriptScope {
        self.scope(json!({"subtask": subtask, "invocation_id": Uuid::new_v4()}))
    }

    /// Times the job up to now, and writes how it ended.
    pub(super) fn end(&self, update: &mut JobCompletionUpdate) {
        let at = self.started.elapsed();
        let (phases, phase) = {
            let progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
            (measured(&progress.spans, at), progress.phase)
        };
        update.timing = JobTiming {
            completed_at_ms: Some(epoch_ms(self.clock.as_ref())),
            duration_ms: u64::try_from(at.as_millis()).ok(),
            phases: Some(phases),
        };
        let scope = self.job_scope();
        scope.event(
            "job_end",
            json!({
                "state": update.state.as_str(),
                "phase": phase.map(ReviewPhase::as_str),
                "error_code": update.error_code,
                "reason": decided_reason(update),
            }),
        );
        if update.state == JobState::Cancelled {
            scope.lose_output();
        }
    }

    /// Closes the transcript of a settled job.
    pub(super) async fn close(&self) {
        let result = self.transcript.close();
        self.warn(result.error.map_or(Ok(()), Err));
        let recorded = self
            .store
            .finish_capture(
                &self.job_id,
                result.status,
                result.transcript_bytes,
                result.bytes_dropped,
            )
            .await;
        self.warn(recorded);
    }

    fn warn(&self, result: Result<(), impl Display>) {
        if let Err(error) = result {
            tracing::warn!(job_id = %self.job_id, %error, "cannot record the history of a reviewer job");
        }
    }
}

/// Why the daemon or its caller ended the job. Any other error can quote the output of a process,
/// which the scrubber may have discarded.
fn decided_reason(update: &JobCompletionUpdate) -> Option<&str> {
    match update.state {
        JobState::Cancelled | JobState::Stale => update.error_message.as_deref(),
        _ => None,
    }
}

fn measured(spans: &PhaseSpans<5>, at: Duration) -> ReviewPhases {
    let ms = |phase: ReviewPhase| spans.elapsed_ms(phase as usize, at);
    ReviewPhases {
        context_ms: ms(ReviewPhase::ContextFetch),
        workspace_ms: ms(ReviewPhase::WorkspacePrep),
        backend_ms: ms(ReviewPhase::Backend),
        verify_ms: ms(ReviewPhase::SplitVerify),
        publish_ms: ms(ReviewPhase::Publish),
    }
}

impl ReviewerService {
    pub(super) fn now_ms(&self) -> i64 {
        epoch_ms(self.clock.as_ref())
    }

    pub(super) fn admission_facts(
        &self,
        profile: &ReviewerProfile,
        (issue, attempt_id): (Option<u64>, Option<Uuid>),
    ) -> AdmissionFacts {
        AdmissionFacts {
            admitted_at_ms: Some(self.now_ms()),
            harness: Some(profile.backend),
            model: Some(profile.model.clone()),
            effort: Some(profile.effort.as_str().to_owned()),
            hint: (issue.is_some() || attempt_id.is_some())
                .then_some(FounderHint { issue, attempt_id }),
        }
    }

    /// Opens the transcript of an admitted job. Admission assigns the ID, so it is a UUID.
    pub(super) fn job_telemetry(&self, job_id: &str) -> JobTelemetry {
        let clock = Arc::clone(&self.clock);
        let id = Uuid::try_parse(job_id).unwrap_or_default();
        let transcript = Transcript::open(&self.transcripts, id, MAX_TRANSCRIPT_BYTES, move || {
            epoch_ms(clock.as_ref())
        });
        JobTelemetry {
            store: self.store.clone(),
            clock: Arc::clone(&self.clock),
            job_id: job_id.to_owned(),
            transcript,
            started: Instant::now(),
            progress: Mutex::default(),
            secrets: Mutex::default(),
        }
    }
}
