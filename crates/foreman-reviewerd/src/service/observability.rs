//! Founder-only reads of jobs and transcripts, and their retention.

use std::sync::Arc;
use std::time::Duration;

use foreman_ipc::transcript::{
    TELEMETRY_TTL_MS, TRANSCRIPT_SWEEP, read_transcript, spawn_periodic, sweep_transcripts,
};
use foreman_protocol::observability::{
    ListJobsParams, ListJobsResult, ListRequest, ResponseBudget, ReviewJobSummary,
    ReviewTranscriptParams,
};
use foreman_protocol::{RpcError, RpcResponse};
use foreman_store::StoreError;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::ReviewerService;
use crate::rpc::{
    ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ReviewerOp, canonical_repo,
    parse_strict_params, validate_id,
};
use crate::store::{JobFilter, JobKind, JobPosition};

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_INVALID_PARAMS, message)
}

fn unreadable(error: StoreError) -> RpcError {
    RpcError::new(ERR_INTERNAL, error.to_string())
}

pub(super) fn founder_only(op: ReviewerOp) -> RpcError {
    RpcError::new(ERR_FORBIDDEN, format!("{} is founder-only", op.as_str()))
}

impl ReviewerService {
    /// Answers a founder. Every response, errors included, fits the budget of the request.
    pub(super) async fn handle_founder_read(
        &self,
        id: Uuid,
        op: ReviewerOp,
        params: Value,
    ) -> RpcResponse {
        let budget = ResponseBudget::of_request(&params, self.limits.frame_bytes());
        let result = match op {
            ReviewerOp::ListJobs => self.list_jobs(params).await,
            ReviewerOp::Transcript => self.read_transcript(params).await,
            _ => Err(founder_only(op)),
        };
        match result {
            Ok(result) => RpcResponse::ok(id, result),
            Err(error) => RpcResponse::err(id, budget.fit_error(error)),
        }
    }

    async fn list_jobs(&self, params: Value) -> Result<Value, RpcError> {
        let p: ListJobsParams = parse_strict_params(params, "list_jobs")?;
        let budget = ResponseBudget::new(p.max_response_bytes, self.limits.frame_bytes())?;
        let request = ListRequest::new((p.limit, p.cursor.as_deref()), budget, self.now_ms())?;
        if let Some(job_id) = &p.job_id {
            validate_id("job_id", job_id)?;
        }
        let filter = JobFilter {
            job_id: p.job_id,
            repo: p.repo.as_deref().map(canonical_repo).transpose()?,
            pr: p.pr,
            issue: p.issue,
            attempt_id: p.attempt_id,
            round: p.round,
            reviewer_id: p.reviewer_id,
            kind: p
                .kind
                .map(|kind| kind.parse::<JobKind>())
                .transpose()
                .map_err(|error| invalid(error.to_string()))?,
            since_ms: p.since_ms,
        };
        let rows = self
            .store
            .list_jobs(
                filter,
                request.cutoff_ms,
                request.after.clone(),
                request.rows_to_read(),
            )
            .await
            .map_err(unreadable)?;
        let position = |job: &ReviewJobSummary| JobPosition {
            order_ts_ms: job.order_ts_ms,
            job_id: job.job_id.clone(),
        };
        request.page(&rows, position, |jobs, next_cursor| ListJobsResult {
            cutoff_ms: request.cutoff_ms,
            jobs,
            next_cursor,
        })
    }

    async fn read_transcript(&self, params: Value) -> Result<Value, RpcError> {
        let p: ReviewTranscriptParams = parse_strict_params(params, "transcript")?;
        let (job_id, range) = p.into_parts();
        let status = async || self.store.capture_status(&job_id).await.map_err(unreadable);
        let server_max = self.limits.frame_bytes();
        read_transcript(&self.transcripts, (&job_id, range), server_max, status).await
    }

    /// Removes old transcripts, phase times and base trees. A failure of one leaves the others in
    /// effect.
    pub async fn prune_observability(&self) {
        let now_ms = self.now_ms();
        let swept = sweep_transcripts(&self.transcripts, &self.store, now_ms, TRANSCRIPT_SWEEP);
        let swept = swept.await.map_err(|error| error.to_string());
        let pruned = self.store.prune_phases(now_ms - TELEMETRY_TTL_MS).await;
        let pruned = pruned.map_err(|error| error.to_string());
        for error in [swept, pruned].into_iter().filter_map(Result::err) {
            tracing::warn!(%error, "cannot apply the retention of reviewer job history");
        }
        self.workspaces.prune_base_trees().await;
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
