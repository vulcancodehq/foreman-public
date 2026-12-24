//! The assessment history: its records, the founder-only reads of it and its retention.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use foreman_ipc::transcript::{
    TELEMETRY_TTL_MS, TRANSCRIPT_SWEEP, Transcript, TranscriptIndex, TranscriptUse,
    canonical_transcript_id, read_transcript, spawn_periodic, sweep_transcripts,
};
use foreman_protocol::observability::{
    AssessmentDetailParams, AssessmentSummary, AssessmentTargetKind, ListAssessmentsParams,
    ListAssessmentsResult, ListRequest, QaTranscriptParams, ResponseBudget,
};
use foreman_protocol::{MAX_CONTROL_FRAME_BYTES, RpcError, parse_strict_params};
use foreman_qa::pipeline::PinnedScreen;
use foreman_qa::{AssessmentConclusion, AssessmentRecorder};
use foreman_store::{
    NewQaAssessment, NewQaAssessmentScreen, QaAssessmentFilter, QaAssessmentPosition,
    QaTranscriptUse, Store, StoreError, StoreResult,
};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{AssessmentOutcome, QaAssessor, QadService, map_store, rpc_err};
use crate::config::validate_repo_slug;
use crate::rpc::{
    AssessParams, AssessmentTarget, ERR_CANCELLED, ERR_INVALID_PARAMS, ERR_NOT_FOUND,
    ERR_UNKNOWN_OP, QaOp,
};
use crate::vision_backend::VisionSelection;

const MAX_TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// Below the frame limit of the socket, because clients read control frames unless told otherwise.
const MAX_HISTORY_RESPONSE_BYTES: usize = MAX_CONTROL_FRAME_BYTES;

fn invalid(message: impl Into<String>) -> RpcError {
    rpc_err(ERR_INVALID_PARAMS, message)
}

fn assessment_uuid(id: &str) -> Result<Uuid, RpcError> {
    canonical_transcript_id(id).ok_or_else(|| invalid("`assessment_id` must be a canonical UUID"))
}

pub(super) fn conclusion(
    result: &Result<(Value, AssessmentOutcome), RpcError>,
) -> AssessmentConclusion {
    match result {
        Ok((_, AssessmentOutcome::AlreadyAssessed)) => AssessmentConclusion::AlreadyAssessed,
        Ok(_) => AssessmentConclusion::Finished,
        Err(error) => {
            let error_code = error.code.clone();
            if error_code == ERR_CANCELLED {
                let reason = error.message.clone();
                AssessmentConclusion::Cancelled { error_code, reason }
            } else {
                AssessmentConclusion::Failed { error_code }
            }
        }
    }
}

struct AssessmentTranscripts<'a>(&'a Store);

impl TranscriptIndex for AssessmentTranscripts<'_> {
    type Error = StoreError;

    async fn transcript_uses(&self, ids: Vec<Uuid>) -> StoreResult<HashMap<Uuid, TranscriptUse>> {
        let known = ids.iter().map(Uuid::to_string).collect();
        let mut uses = self.0.qa_transcript_uses(known).await?;
        let found = |id: Uuid| {
            let found = match uses.remove(&id.to_string())? {
                QaTranscriptUse::InUse => TranscriptUse::InUse,
                QaTranscriptUse::Completed { at_ms } => TranscriptUse::Completed { at_ms },
                QaTranscriptUse::Pruned => TranscriptUse::Pruned,
            };
            Some((id, found))
        };
        Ok(ids.into_iter().filter_map(found).collect())
    }

    async fn mark_transcript_pruned(&self, id: Uuid) -> StoreResult<()> {
        self.0.mark_qa_transcript_pruned(&id.to_string()).await
    }
}

impl QadService {
    pub(super) fn now_ms(&self) -> i64 {
        self.clock.now_utc().timestamp_millis()
    }

    /// Records an admitted assessment under a new ID, before anything is captured for it.
    pub(super) async fn begin_assessment(
        &self,
        input: &AssessParams<PinnedScreen>,
        request_task_id: String,
        (selection, started_at_ms): (Option<&VisionSelection>, i64),
    ) -> Result<Arc<AssessmentRecorder>, RpcError> {
        let id = Uuid::new_v4();
        let clock = Arc::clone(&self.clock);
        let open = || {
            Transcript::open(&self.transcripts, id, MAX_TRANSCRIPT_BYTES, move || {
                clock.now_utc().timestamp_millis()
            })
        };
        let screens = input.screens.iter().map(|screen| NewQaAssessmentScreen {
            scenario_id: screen.spec.scenario_id.clone(),
            review_id: screen.spec.review_id.clone(),
            run_name: screen.spec.run_name.clone(),
            viewport_key: screen.spec.viewport_key.clone(),
        });
        let new = NewQaAssessment {
            assessment_id: id.to_string(),
            request_task_id,
            repo: input.repo.clone(),
            pr: input.pr,
            head_sha: input.head_sha.clone(),
            base_sha: input.base_sha.clone(),
            target_kind: match input.target {
                AssessmentTarget::Pull => AssessmentTargetKind::PrScreens,
                AssessmentTarget::DefaultBranch => AssessmentTargetKind::DefaultBranch,
            },
            corr_issue: input.corr_issue,
            corr_attempt_id: input.corr_attempt_id.map(|id| id.to_string()),
            harness: selection.map(|selection| selection.backend),
            model: selection.map(|selection| selection.model.clone()),
            effort: selection.and_then(|selection| selection.effort.clone()),
            started_at_ms,
            screens: screens.collect(),
        };
        let store = self.store.clone();
        let recorder = AssessmentRecorder::begin(store, open, new, &input.screens)
            .await
            .map_err(map_store)?;
        if let QaAssessor::Harness(backend) = &self.assessor {
            recorder.protect(backend.credential_values());
        }
        Ok(recorder)
    }

    /// Answers a founder on the founder channel. Every response, errors included, fits the budget
    /// of the request.
    pub(super) async fn read_history(&self, op: QaOp, params: Value) -> Result<Value, RpcError> {
        let budget = ResponseBudget::of_request(&params, MAX_HISTORY_RESPONSE_BYTES);
        match op {
            QaOp::ListAssessments => self.list_assessments(params).await,
            QaOp::AssessmentDetail => self.assessment_detail(params).await,
            QaOp::Transcript => self.read_transcript(params).await,
            _ => Err(rpc_err(ERR_UNKNOWN_OP, "not a history operation")),
        }
        .map_err(|error| budget.fit_error(error))
    }

    async fn list_assessments(&self, params: Value) -> Result<Value, RpcError> {
        let p: ListAssessmentsParams = parse_strict_params(params, "list_assessments")?;
        let budget = ResponseBudget::new(p.max_response_bytes, MAX_HISTORY_RESPONSE_BYTES)?;
        let request = ListRequest::new((p.limit, p.cursor.as_deref()), budget, self.now_ms())?;
        if let Some(id) = &p.assessment_id {
            assessment_uuid(id)?;
        }
        let filter = QaAssessmentFilter {
            assessment_id: p.assessment_id,
            repo: p
                .repo
                .map(|repo| validate_repo_slug(&repo))
                .transpose()
                .map_err(|error| invalid(error.to_string()))?,
            pr: p.pr,
            issue: p.issue,
            attempt_id: p.attempt_id.map(|id| id.to_string()),
            scenario_id: p.scenario_id,
            target_kind: p.target_kind,
            since_ms: p.since_ms,
        };
        let rows = self
            .store
            .list_qa_assessments(
                filter,
                request.cutoff_ms,
                request.after.clone(),
                request.rows_to_read(),
            )
            .await
            .map_err(map_store)?;
        let position = |row: &AssessmentSummary| QaAssessmentPosition {
            started_at_ms: row.started_at_ms,
            assessment_id: row.assessment_id.clone(),
        };
        request.page(&rows, position, |assessments, next_cursor| {
            ListAssessmentsResult {
                cutoff_ms: request.cutoff_ms,
                assessments,
                next_cursor,
            }
        })
    }

    async fn assessment_detail(&self, params: Value) -> Result<Value, RpcError> {
        let p: AssessmentDetailParams = parse_strict_params(params, "assessment_detail")?;
        let budget = ResponseBudget::new(p.max_response_bytes, MAX_HISTORY_RESPONSE_BYTES)?;
        assessment_uuid(&p.assessment_id)?;
        let detail = self
            .store
            .qa_assessment_detail(&p.assessment_id)
            .await
            .map_err(map_store)?
            .ok_or_else(|| rpc_err(ERR_NOT_FOUND, "assessment not found"))?;
        budget.fit(0, |_| Ok(&detail))
    }

    async fn read_transcript(&self, params: Value) -> Result<Value, RpcError> {
        let p: QaTranscriptParams = parse_strict_params(params, "transcript")?;
        let (assessment_id, range) = p.into_parts();
        let status = async || {
            let status = self.store.qa_capture_status(&assessment_id).await;
            status.map_err(map_store)
        };
        let server_max = MAX_HISTORY_RESPONSE_BYTES;
        read_transcript(
            &self.transcripts,
            (&assessment_id, range),
            server_max,
            status,
        )
        .await
    }

    /// Removes old transcripts and assessments. A failure of one leaves the other in effect.
    pub async fn prune_observability(&self) {
        let now_ms = self.now_ms();
        let index = AssessmentTranscripts(&self.store);
        let swept = sweep_transcripts(&self.transcripts, &index, now_ms, TRANSCRIPT_SWEEP);
        let swept = swept.await.map_err(|error| error.to_string());
        let pruned = self
            .store
            .prune_qa_assessments(now_ms - TELEMETRY_TTL_MS)
            .await;
        let pruned = pruned.map_err(|error| error.to_string());
        for error in [swept, pruned].into_iter().filter_map(Result::err) {
            tracing::warn!(%error, "cannot apply the retention of the assessment history");
        }
    }

    pub fn spawn_observability_pruning(
        self: &Arc<Self>,
        interval: Duration,
        shutdown: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let service = Arc::clone(self);
        spawn_periodic(interval, shutdown, move || {
            let service = Arc::clone(&service);
            async move { service.prune_observability().await }
        })
    }
}
