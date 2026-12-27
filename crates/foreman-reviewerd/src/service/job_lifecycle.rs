use std::sync::{Arc, OnceLock};
use std::time::Duration;

use foreman_protocol::{RpcError, RpcResponse};
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use uuid::Uuid;

use super::ActiveJobHandle;
use super::ReviewerService;
use super::github_ops::CHECK_FINALIZE_WAIT;
use super::telemetry::JobTelemetry;
use crate::backend::BackendError;
use crate::comparison::JobComparisonAnchor;
use crate::rpc::{
    ERR_BACKEND_ERROR, ERR_CANCELLED, ERR_CONCURRENCY_LIMIT, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_JOB_CONFLICT, ERR_NOT_FOUND, ERR_SHUTTING_DOWN, ERR_STALE_PR, ERR_TIMEOUT,
};
use crate::store::{
    AdmitOutcome, AdmittedReviewJob, JobCompletionUpdate, JobPayload, JobState, JobTiming,
    ReviewTrackKey, ReviewVerdict,
};

const REPLY_WAIT: Duration = Duration::from_secs(60);

pub(super) type JobPermits = (OwnedSemaphorePermit, OwnedSemaphorePermit);

pub(super) struct JobRun {
    pub admitted: AdmittedReviewJob,
    pub state_tx: watch::Sender<JobState>,
    pub cancel_rx: watch::Receiver<Option<String>>,
    pub check_run_id: Arc<OnceLock<u64>>,
    pub telemetry: Arc<JobTelemetry>,
}

/// RAII guard guaranteeing that even if a spawned job task panics, its `active_jobs` entry is
/// removed and any `reviewer.wait` listeners are woken with `JobState::Failed`.
struct ActiveJobPanicGuard {
    service: Arc<ReviewerService>,
    job_id: String,
    armed: bool,
}

impl ActiveJobPanicGuard {
    fn new(service: Arc<ReviewerService>, job_id: String) -> Self {
        Self {
            service,
            job_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveJobPanicGuard {
    fn drop(&mut self) {
        if self.armed {
            tracing::error!(job_id = %self.job_id, "reviewer job task exited unexpectedly; waking waiters");
            if let Some(handle) = self
                .service
                .active_jobs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.job_id)
            {
                let _ = handle.state_tx.send(JobState::Failed);
            }
        }
    }
}

impl ReviewerService {
    pub(super) fn try_acquire_job_permits(&self, repo_key: &str) -> Result<JobPermits, RpcError> {
        if *self.shutting_down.borrow() {
            return Err(RpcError::new(
                ERR_SHUTTING_DOWN,
                "foreman-reviewerd is shutting down",
            ));
        }
        let total = Arc::clone(&self.total_slots)
            .try_acquire_owned()
            .map_err(|_| {
                RpcError::new(ERR_CONCURRENCY_LIMIT, "global concurrency limit reached")
            })?;
        let repo_sem = {
            let mut g = self.repo_slots.lock().unwrap_or_else(|p| p.into_inner());
            g.retain(|_, slots| slots.strong_count() > 0);
            let entry = g.entry(repo_key.to_owned()).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let slots = Arc::new(Semaphore::new(self.config.max_concurrent_per_repo.max(1)));
                *entry = Arc::downgrade(&slots);
                slots
            })
        };
        let repo = repo_sem.try_acquire_owned().map_err(|_| {
            RpcError::new(
                ERR_CONCURRENCY_LIMIT,
                format!("per-repo concurrency limit reached for {repo_key}"),
            )
        })?;
        Ok((total, repo))
    }

    fn register_active_job(
        &self,
        admitted: &AdmittedReviewJob,
        track: ReviewTrackKey<'_>,
    ) -> (watch::Sender<JobState>, watch::Receiver<Option<String>>) {
        let (state_tx, _) = watch::channel(JobState::Queued);
        let (cancel_tx, cancel_rx) = watch::channel(None);
        self.active_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                admitted.job_id.clone(),
                ActiveJobHandle {
                    repo: track.repo.to_owned(),
                    pr: track.pr_number,
                    reviewer_id: track.reviewer_id.to_owned(),
                    origin: admitted.origin.clone(),
                    state_tx: state_tx.clone(),
                    cancel_tx,
                },
            );
        (state_tx, cancel_rx)
    }

    async fn store_outcome(&self, update: JobCompletionUpdate) {
        let job_id = update.job_id.clone();
        let final_state = update.state;
        let stored = self.store.complete_job(update).await.inspect_err(|error| {
            tracing::error!(%job_id, %error, "failed to persist terminal job state");
        });
        if matches!(stored, Ok(false)) {
            tracing::warn!(job_id = %job_id, state = final_state.as_str(), "job was already terminal in store");
        }
    }

    fn announce_outcome(&self, job_id: &str, final_state: JobState) {
        if let Some(handle) = self
            .active_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(job_id)
        {
            let _ = handle.state_tx.send(final_state);
        }
    }

    pub(super) async fn mark_running(
        &self,
        run: &JobRun,
        anchor: &JobComparisonAnchor,
        current_base: &str,
    ) -> Result<(), JobFailure> {
        check_not_cancelled(&run.cancel_rx)?;
        let transitioned = self
            .store
            .mark_job_running(
                &run.admitted.job_id,
                (&anchor.head_sha, current_base, &anchor.merge_base_sha),
                self.clock.now_unix(),
            )
            .await
            .map_err(store_failed)?;
        if !transitioned {
            return Err(JobFailure::cancelled(run.cancel_rx.borrow().clone()));
        }
        let _ = run.state_tx.send(JobState::Running);
        Ok(())
    }

    pub(super) async fn spawn_tracked_job<F, Fut>(
        self: &Arc<Self>,
        (id, track): (Uuid, ReviewTrackKey<'_>),
        admitted: AdmittedReviewJob,
        permits: JobPermits,
        work: F,
    ) -> RpcResponse
    where
        F: FnOnce(Arc<Self>, JobRun) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<JobSuccess, JobFailure>> + Send + 'static,
    {
        let job_id = admitted.job_id.clone();
        let mut tasks = self.job_tasks.lock().await;
        if *self.shutting_down.borrow() {
            drop(tasks);
            let failure = JobFailure::cancelled(Some("reviewer daemon shutting down".to_owned()));
            let telemetry = self.job_telemetry(&job_id);
            let mut update = failure.into_update(job_id.clone(), self.clock.now_unix());
            telemetry.end(&mut update);
            self.store_outcome(update).await;
            telemetry.close().await;
            self.publish_job_outcome(&job_id).await;
            return RpcResponse::err(
                id,
                RpcError::new(ERR_SHUTTING_DOWN, "reviewer daemon is shutting down"),
            );
        }
        let (state_tx, cancel_rx) = self.register_active_job(&admitted, track);
        let response = json!({
            "job_id": job_id,
            "loop_id": admitted.loop_id,
            "round": admitted.round,
            "state": JobState::Queued.as_str(),
            "reviewer_id": track.reviewer_id,
        });
        let svc = Arc::clone(self);
        let (repo, pr, mut stop) = (track.repo.to_owned(), track.pr_number, cancel_rx.clone());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let mut panic_guard = ActiveJobPanicGuard::new(Arc::clone(&svc), job_id.clone());
            let check_run_id = Arc::new(OnceLock::new());
            let telemetry = Arc::new(svc.job_telemetry(&job_id));
            let run = JobRun {
                admitted,
                state_tx,
                cancel_rx,
                check_run_id: Arc::clone(&check_run_id),
                telemetry: Arc::clone(&telemetry),
            };
            let result = Box::pin(work(Arc::clone(&svc), run)).await;
            let now = svc.clock.now_unix();
            let mut update = match result {
                Ok(done) => done.into_update(job_id.clone(), now),
                Err(fail) => fail.into_update(job_id.clone(), now),
            };
            update.check_run_id = check_run_id.get().copied();
            let state = update.state;
            telemetry.end(&mut update);
            svc.store_outcome(update).await;
            telemetry.close().await;
            drop(permits);
            let publisher = (Arc::clone(&svc), job_id.clone());
            let mut check = tokio::spawn(async move {
                let (svc, job_id) = publisher;
                svc.publish_job_outcome(&job_id).await;
            });
            let wait = if state == JobState::Completed {
                Duration::MAX
            } else {
                CHECK_FINALIZE_WAIT
            };
            let published = tokio::time::timeout(wait, &mut check).await.is_ok();
            let mut replies = std::pin::pin!(svc.post_pending_replies(Some((&repo, pr))));
            let posted = tokio::select! {
                () = &mut replies => true,
                _ = stop.wait_for(Option::is_some) => false,
                () = tokio::time::sleep(REPLY_WAIT) => false,
            };
            svc.announce_outcome(&job_id, state);
            panic_guard.disarm();
            if !published {
                let _ = check.await;
            }
            if !posted {
                replies.await;
            }
        });
        RpcResponse::ok(id, response)
    }
}

pub(super) struct JobSuccess {
    pub(super) verdict: ReviewVerdict,
    pub(super) summary: String,
    pub(super) payload: JobPayload,
    pub(super) review_url: Option<String>,
}

impl JobSuccess {
    fn into_update(self, job_id: String, now: i64) -> JobCompletionUpdate {
        JobCompletionUpdate {
            job_id,
            state: JobState::Completed,
            verdict: Some(self.verdict),
            summary: Some(self.summary),
            review_url: self.review_url,
            check_run_id: None,
            error_code: None,
            error_message: None,
            payload_json: serde_json::to_string(&self.payload).ok(),
            updated_at: now,
            completed_at: Some(now),
            timing: JobTiming::default(),
        }
    }
}

pub(super) fn wrong_answer() -> JobFailure {
    JobFailure::failed(
        ERR_BACKEND_ERROR,
        "the backend answered another kind of question".to_owned(),
    )
}

pub(super) struct JobFailure {
    pub(super) state: JobState,
    pub(super) code: &'static str,
    pub(super) message: String,
    /// Set when the job had already posted its review.
    pub(super) review_url: Option<String>,
}

impl JobFailure {
    pub(super) fn failed(code: &'static str, message: String) -> Self {
        Self {
            state: JobState::Failed,
            code,
            message,
            review_url: None,
        }
    }
    pub(super) fn stale(message: String) -> Self {
        Self {
            state: JobState::Stale,
            code: ERR_STALE_PR,
            message,
            review_url: None,
        }
    }
    pub(super) fn cancelled(reason: Option<String>) -> Self {
        Self {
            state: JobState::Cancelled,
            code: ERR_CANCELLED,
            message: reason.unwrap_or_else(|| "job cancelled".into()),
            review_url: None,
        }
    }
    fn into_update(self, job_id: String, now: i64) -> JobCompletionUpdate {
        JobCompletionUpdate {
            job_id,
            state: self.state,
            verdict: None,
            summary: None,
            review_url: self.review_url,
            check_run_id: None,
            error_code: Some(self.code.to_owned()),
            error_message: Some(self.message),
            payload_json: None,
            updated_at: now,
            completed_at: Some(now),
            timing: JobTiming::default(),
        }
    }
}

pub(super) fn check_not_cancelled(
    cancel_rx: &watch::Receiver<Option<String>>,
) -> Result<(), JobFailure> {
    if let Some(reason) = cancel_rx.borrow().clone() {
        return Err(JobFailure::cancelled(Some(reason)));
    }
    Ok(())
}

pub(super) async fn run_cancellable<T, E, F, M>(
    cancel_rx: &mut watch::Receiver<Option<String>>,
    fut: F,
    map_err: M,
) -> Result<T, JobFailure>
where
    F: std::future::Future<Output = Result<T, E>>,
    M: FnOnce(E) -> JobFailure,
{
    check_not_cancelled(cancel_rx)?;
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            changed = cancel_rx.changed() => {
                if let Some(reason) = cancel_rx.borrow().clone() {
                    return Err(JobFailure::cancelled(Some(reason)));
                }
                if changed.is_err() {
                    return Err(JobFailure::cancelled(None));
                }
            }
            res = &mut fut => return res.map_err(map_err),
        }
    }
}

pub(super) fn map_backend_failure(
    err: BackendError,
    cancel_rx: &watch::Receiver<Option<String>>,
) -> JobFailure {
    match err {
        BackendError::Cancelled => JobFailure::cancelled(cancel_rx.borrow().clone()),
        BackendError::Timeout(_) => JobFailure::failed(ERR_TIMEOUT, err.to_string()),
        other => JobFailure::failed(ERR_BACKEND_ERROR, other.to_string()),
    }
}

pub(super) fn map_admit_error<T>(outcome: AdmitOutcome<T>) -> RpcError {
    match outcome {
        AdmitOutcome::ActiveJobExists { existing_job_id } => RpcError::new(
            ERR_JOB_CONFLICT,
            format!("an active reviewer job ({existing_job_id}) is already running for this PR"),
        ),
        AdmitOutcome::LoopNotFound => RpcError::new(ERR_NOT_FOUND, "review loop not found"),
        AdmitOutcome::LoopWrongPr => {
            RpcError::new(ERR_INVALID_PARAMS, "review loop belongs to a different PR")
        }
        AdmitOutcome::LoopSuperseded => RpcError::new(
            ERR_INVALID_PARAMS,
            "a later review of this PR belongs to another loop; continue that one",
        ),
        AdmitOutcome::RoundNotFound => RpcError::new(ERR_NOT_FOUND, "review round not found"),
        AdmitOutcome::FindingNotFound => RpcError::new(ERR_NOT_FOUND, "finding not found in round"),
        AdmitOutcome::FindingNotOpen => RpcError::new(
            ERR_INVALID_PARAMS,
            "the finding is no longer open: the reviewer closed it or raised it again under a new ID, or the PR is approved",
        ),
        AdmitOutcome::MaxRoundsReached { max_rounds } => RpcError::new(
            ERR_INVALID_PARAMS,
            format!("review loop reached max_rounds ({max_rounds})"),
        ),
        AdmitOutcome::MaxExchangesReached { max_exchanges } => RpcError::new(
            ERR_INVALID_PARAMS,
            format!("finding reached max_exchanges ({max_exchanges})"),
        ),
        AdmitOutcome::PrAllowanceSpent { allowance } => RpcError::new(
            ERR_INVALID_PARAMS,
            format!(
                "the pull request spent its allowance of {allowance} reviews and discussions (pr_job_allowance)"
            ),
        ),
        AdmitOutcome::TrackAllowanceSpent { allowance } => RpcError::new(
            ERR_INVALID_PARAMS,
            format!(
                "the reviewer spent its allowance of {allowance} reviews and discussions on this pull request (pr_track_job_allowance)"
            ),
        ),
        AdmitOutcome::ApprovalRequired => RpcError::new(
            ERR_INVALID_PARAMS,
            "this scope follows an approval, and the loop's latest review is not one; use scope `full`",
        ),
        AdmitOutcome::ScopeLimitReached { scope, limit } => RpcError::new(
            ERR_INVALID_PARAMS,
            format!(
                "review loop reached its limit of {limit} `{}` reviews; use scope `full`",
                scope.as_str()
            ),
        ),
        AdmitOutcome::Admitted(_) => RpcError::new(ERR_INTERNAL, "job unexpectedly admitted"),
    }
}

pub(super) fn store_failed(error: foreman_store::StoreError) -> JobFailure {
    JobFailure::failed(ERR_INTERNAL, error.to_string())
}
