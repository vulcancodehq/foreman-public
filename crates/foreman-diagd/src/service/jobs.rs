use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use foreman_ipc::CancelTarget;
use foreman_protocol::RpcError;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::{err, to_json};
use crate::peer::Clock;
use crate::rpc::{
    CancelResponse, DiagJobState, ERR_CANCELLED, ERR_CONCURRENCY_LIMIT, ERR_JOB_CONFLICT,
    ERR_NOT_FOUND, ERR_SHUTTING_DOWN, is_configured_job_id,
};

const MAX_HISTORY: usize = 512;

pub(super) type Cancellation = watch::Receiver<Option<String>>;

enum JobSlot {
    Running {
        repo: String,
        pr: Option<u64>,
        cancel: watch::Sender<Option<String>>,
    },
    Finished {
        state: DiagJobState,
        completed_at: i64,
    },
}

#[derive(Default)]
struct JobTable {
    closed: bool,
    jobs: HashMap<String, JobSlot>,
}

impl JobTable {
    fn finish(&mut self, id: String, state: DiagJobState, completed_at: i64) {
        if self.jobs.len() + usize::from(!self.jobs.contains_key(&id)) > MAX_HISTORY
            && let Some(oldest) = self
                .jobs
                .iter()
                .filter_map(|(known, slot)| match slot {
                    JobSlot::Finished { completed_at, .. } if known != &id => {
                        Some((known, *completed_at))
                    }
                    _ => None,
                })
                .min_by_key(|(_, completed_at)| *completed_at)
                .map(|(known, _)| known.clone())
        {
            self.jobs.remove(&oldest);
        }
        self.jobs.insert(
            id,
            JobSlot::Finished {
                state,
                completed_at,
            },
        );
    }
}

pub(super) struct JobRegistry {
    table: Mutex<JobTable>,
    slots: Arc<Semaphore>,
    clock: Arc<dyn Clock>,
}

impl JobRegistry {
    pub(super) fn new(limit: usize, clock: Arc<dyn Clock>) -> Self {
        Self {
            table: Mutex::default(),
            slots: Arc::new(Semaphore::new(limit)),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, JobTable> {
        self.table.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn admit(
        &self,
        id: &str,
        repo: String,
        pr: Option<u64>,
    ) -> Result<(Job<'_>, Cancellation), RpcError> {
        let mut table = self.lock();
        if table.closed {
            return Err(err(ERR_SHUTTING_DOWN, "foreman-diagd shutting down"));
        }
        if is_configured_job_id(id)
            && matches!(
                table.jobs.get(id),
                Some(JobSlot::Finished {
                    state: DiagJobState::Cancelled,
                    ..
                })
            )
        {
            return Err(err(ERR_CANCELLED, "configured job was cancelled"));
        }
        let permit = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| err(ERR_CONCURRENCY_LIMIT, "concurrency limit reached"))?;
        if matches!(table.jobs.get(id), Some(JobSlot::Running { .. })) {
            return Err(err(ERR_JOB_CONFLICT, format!("job `{id}` already running")));
        }
        let (cancel, rx) = watch::channel(None);
        table
            .jobs
            .insert(id.to_owned(), JobSlot::Running { repo, pr, cancel });
        Ok((
            Job {
                registry: self,
                id: Some(id.to_owned()),
                _permit: permit,
            },
            rx,
        ))
    }

    pub(super) fn close(&self) {
        let mut table = self.lock();
        table.closed = true;
        for slot in table.jobs.values() {
            if let JobSlot::Running { cancel, .. } = slot {
                let _ = cancel.send(Some("daemon shutting down".into()));
            }
        }
    }

    pub(super) fn cancel(
        &self,
        target: CancelTarget,
        reason: Option<String>,
        allow_configured: bool,
    ) -> Result<Value, RpcError> {
        let reason = reason.unwrap_or_else(|| "cancelled".into());
        match target {
            CancelTarget::JobId(job_id) => to_json(self.cancel_job(job_id, reason)?),
            CancelTarget::RepoPr { repo, pr_number } => {
                let cancelled_jobs = self.cancel_pr(&repo, pr_number, &reason, allow_configured);
                let count = cancelled_jobs.len();
                Ok(json!({
                    "repo": repo,
                    "pr": pr_number,
                    "cancelled": count > 0,
                    "cancelled_jobs": cancelled_jobs,
                    "count": count,
                }))
            }
        }
    }

    fn cancel_job(&self, job_id: String, reason: String) -> Result<CancelResponse, RpcError> {
        let mut table = self.lock();
        let (cancelled, state) = match table.jobs.get(&job_id) {
            Some(JobSlot::Running { cancel, .. }) => {
                let _ = cancel.send(Some(reason));
                (true, DiagJobState::Running)
            }
            Some(JobSlot::Finished { state, .. }) => (false, *state),
            None if is_configured_job_id(&job_id) => {
                table.finish(
                    job_id.clone(),
                    DiagJobState::Cancelled,
                    self.clock.now_unix(),
                );
                (true, DiagJobState::Cancelled)
            }
            None => return Err(err(ERR_NOT_FOUND, format!("job `{job_id}` not found"))),
        };
        Ok(CancelResponse {
            job_id,
            cancelled,
            state,
        })
    }

    fn cancel_pr(
        &self,
        repo: &str,
        pr_number: u64,
        reason: &str,
        allow_configured: bool,
    ) -> Vec<String> {
        self.lock()
            .jobs
            .iter()
            .filter_map(|(id, slot)| match slot {
                JobSlot::Running {
                    repo: job_repo,
                    pr: Some(pr),
                    cancel,
                } if job_repo == repo
                    && *pr == pr_number
                    && (allow_configured || !is_configured_job_id(id)) =>
                {
                    let _ = cancel.send(Some(reason.to_owned()));
                    Some(id.clone())
                }
                _ => None,
            })
            .collect()
    }
}

pub(super) struct Job<'a> {
    registry: &'a JobRegistry,
    id: Option<String>,
    _permit: OwnedSemaphorePermit,
}

impl Job<'_> {
    fn finish(&mut self, state: DiagJobState) {
        let Some(id) = self.id.take() else { return };
        self.registry
            .lock()
            .finish(id, state, self.registry.clock.now_unix());
    }

    pub(super) fn complete<T: serde::Serialize>(
        mut self,
        result: Result<T, RpcError>,
        state: impl FnOnce(&T) -> DiagJobState,
    ) -> Result<Value, RpcError> {
        self.finish(match &result {
            Ok(response) => state(response),
            Err(error) if error.code == ERR_CANCELLED => DiagJobState::Cancelled,
            Err(_) => DiagJobState::Failed,
        });
        to_json(result?)
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        self.finish(DiagJobState::Cancelled);
    }
}
