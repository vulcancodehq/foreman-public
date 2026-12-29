use std::time::Duration;

use foreman_protocol::{RpcError, RpcResponse};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::lane_auth::{Caller, PullTarget};
use super::{ReviewerService, github_ops::clip, replies::MAX_REPLY_ERROR_BYTES};
use crate::rpc::{
    CancelTarget, ERR_INTERNAL, ERR_NOT_FOUND, ERR_STALE_PR, ERR_TIMEOUT, JobHeader, JobIdParams,
    JobResultResponse, JobStatusResponse, PendingReplyResponse, parse_cancel_params,
    parse_strict_params, parse_wait_params, validate_id,
};
use crate::store::{JobPayload, JobState, PendingReply, ReviewJobRecord};

const MAX_ALL_REPLY_ERROR_BYTES: usize = 16 * 1024;

impl ReviewerService {
    pub(super) async fn load_job(&self, job_id: &str) -> Result<ReviewJobRecord, RpcError> {
        validate_id("job_id", job_id)?;
        self.store
            .get_job(job_id)
            .await
            .map_err(|e| RpcError::new(ERR_INTERNAL, e.to_string()))?
            .ok_or_else(|| RpcError::new(ERR_NOT_FOUND, format!("job {job_id} not found")))
    }

    pub(super) async fn handle_status(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let p: JobIdParams = match parse_strict_params(params, "status") {
            Ok(p) => p,
            Err(err) => return RpcResponse::err(id, err),
        };
        if let Err(err) = self.authorize_job(caller, &p.job_id).await {
            return RpcResponse::err(id, err);
        }
        match self.load_job(&p.job_id).await {
            Ok(job) => serialize_result(id, job_to_status(job)),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    pub(super) async fn handle_result(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let p: JobIdParams = match parse_strict_params(params, "result") {
            Ok(p) => p,
            Err(err) => return RpcResponse::err(id, err),
        };
        if let Err(err) = self.authorize_job(caller, &p.job_id).await {
            return RpcResponse::err(id, err);
        }
        match self.load_job(&p.job_id).await {
            Ok(job) => serialize_result(id, job_to_result(job)),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    /// Whether the job has its outcome, which it stores before it posts its replies.
    async fn is_over(&self, job_id: &str) -> bool {
        let job = self.store.get_job(job_id).await;
        job.ok().flatten().is_some_and(|j| j.state.is_terminal())
    }

    pub(super) async fn handle_wait(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let (job_id, timeout_ms) = match parse_wait_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        if let Err(err) = self.authorize_job(caller, &job_id).await {
            return RpcResponse::err(id, err);
        }

        let maybe_rx = self
            .active_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&job_id)
            .map(|h| h.state_tx.subscribe());

        if let Some(mut rx) = maybe_rx {
            let fut = async {
                let _ = rx.wait_for(|s| s.is_terminal()).await;
            };
            if tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
                .await
                .is_err()
                && !self.is_over(&job_id).await
            {
                return RpcResponse::err(
                    id,
                    RpcError::new(ERR_TIMEOUT, format!("timed out waiting for job {job_id}")),
                );
            }
        }

        match self.load_job(&job_id).await {
            Ok(job)
                if job.state == JobState::Stale
                    || job.error_code.as_deref() == Some(ERR_STALE_PR) =>
            {
                RpcResponse::err(
                    id,
                    RpcError::new(
                        ERR_STALE_PR,
                        job.error_message
                            .unwrap_or_else(|| "PR comparison became stale".to_owned()),
                    ),
                )
            }
            Ok(job) => serialize_result(id, job_to_result(job)),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    pub(super) async fn handle_cancel(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let parsed = match parse_cancel_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        let authorized = match &parsed.target {
            CancelTarget::JobId(job_id) => self.authorize_job(caller, job_id).await,
            CancelTarget::RepoPr { repo, pr_number } => {
                let target = PullTarget {
                    repo,
                    pr: *pr_number,
                    head: None,
                };
                self.authorize_pull(caller, target).await.map(|_| ())
            }
        };
        if let Err(err) = authorized {
            return RpcResponse::err(id, err);
        }
        let reason_str = parsed
            .reason
            .unwrap_or_else(|| "job cancelled by caller".to_owned());

        match parsed.target {
            CancelTarget::JobId(job_id) => self.cancel_job(id, job_id, reason_str).await,
            CancelTarget::RepoPr {
                repo,
                pr_number: pr,
            } => {
                let matched: Vec<_> = {
                    let g = self.active_jobs.lock().unwrap_or_else(|p| p.into_inner());
                    g.iter()
                        .filter(|(_, h)| {
                            h.repo == repo
                                && h.pr == pr
                                && parsed
                                    .reviewer_id
                                    .as_ref()
                                    .is_none_or(|id| id == &h.reviewer_id)
                        })
                        .map(|(jid, h)| (jid.clone(), h.cancel_tx.clone(), h.state_tx.subscribe()))
                        .collect()
                };
                for (_, cancel_tx, _) in &matched {
                    let _ = cancel_tx.send(Some(reason_str.clone()));
                }
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let mut cancelled_jobs = Vec::with_capacity(matched.len());
                for (jid, _, mut state_rx) in matched {
                    let settled =
                        tokio::time::timeout_at(deadline, state_rx.wait_for(|s| s.is_terminal()))
                            .await;
                    if matches!(settled, Ok(Ok(s)) if *s == JobState::Cancelled) {
                        cancelled_jobs.push(jid);
                    }
                }
                let count = cancelled_jobs.len();
                RpcResponse::ok(
                    id,
                    json!({
                        "repo": repo,
                        "pr": pr,
                        "cancelled": count > 0,
                        "cancelled_jobs": cancelled_jobs,
                        "count": count,
                    }),
                )
            }
        }
    }

    async fn cancel_job(&self, id: Uuid, job_id: String, reason_str: String) -> RpcResponse {
        let active = self
            .active_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&job_id)
            .map(|h| (h.cancel_tx.clone(), h.state_tx.subscribe()));

        if let Some((cancel_tx, mut state_rx)) = active {
            let _ = cancel_tx.send(Some(reason_str));
            let settled = tokio::time::timeout(
                Duration::from_secs(3),
                state_rx.wait_for(|s| s.is_terminal()),
            )
            .await;
            return match settled {
                Ok(Ok(final_state)) => RpcResponse::ok(
                    id,
                    json!({
                        "job_id": job_id,
                        "cancelled": *final_state == JobState::Cancelled,
                        "state": final_state.as_str(),
                    }),
                ),
                _ => RpcResponse::ok(
                    id,
                    json!({
                        "job_id": job_id,
                        "cancelled": false,
                        "state": "cancelling",
                    }),
                ),
            };
        }

        match self.load_job(&job_id).await {
            Ok(job) => RpcResponse::ok(
                id,
                json!({
                    "job_id": job.job_id,
                    "cancelled": job.state == JobState::Cancelled,
                    "state": job.state.as_str(),
                }),
            ),
            Err(err) => RpcResponse::err(id, err),
        }
    }
}
pub(super) fn result_size(summary: &str, payload: &JobPayload) -> usize {
    let unposted = JobPayload {
        pending_replies: Vec::new(),
        ..payload.clone()
    };
    let pending: Vec<_> = payload
        .pending_replies
        .iter()
        .map(|reply| PendingReplyResponse {
            finding: reply.finding.clone(),
            error: String::new(),
        })
        .collect();
    serde_json::to_string(&(summary, unposted, pending)).map_or(usize::MAX, |json| json.len())
}

fn shown_replies(pending: Vec<PendingReply>) -> Vec<PendingReplyResponse> {
    let max_error = MAX_REPLY_ERROR_BYTES.min(MAX_ALL_REPLY_ERROR_BYTES / pending.len().max(1));
    let shown = |reply: PendingReply| PendingReplyResponse {
        finding: reply.finding,
        error: clip(
            reply.error.as_deref().unwrap_or("not posted yet"),
            max_error,
        )
        .to_owned(),
    };
    pending.into_iter().map(shown).collect()
}

fn job_header(j: &ReviewJobRecord) -> JobHeader {
    JobHeader {
        job_id: j.job_id.clone(),
        loop_id: j.loop_id.clone(),
        repo: j.repo.clone(),
        pr: j.pr_number,
        reviewer_id: j.reviewer_id.clone(),
        kind: j.kind,
        scope: j.scope,
        round: j.round,
        state: j.state,
        head_sha: j.head_sha.clone(),
        base_sha: j.base_sha.clone(),
        base_ref_name: j.base_ref_name.clone(),
        merge_base_sha: j.merge_base_sha.clone(),
    }
}

fn job_to_status(j: ReviewJobRecord) -> JobStatusResponse {
    JobStatusResponse {
        header: job_header(&j),
        created_at: j.created_at,
        updated_at: j.updated_at,
        completed_at: j.completed_at,
        check_run_id: j.check_run_id,
    }
}

fn job_to_result(j: ReviewJobRecord) -> JobResultResponse {
    let payload = j
        .payload_json
        .as_deref()
        .and_then(|json| JobPayload::parse(json).ok())
        .unwrap_or_default();
    let decision = payload.decision.filter(|_| j.state == JobState::Completed);
    JobResultResponse {
        header: job_header(&j),
        verdict: j.verdict,
        summary: j.summary,
        findings: payload.findings,
        resolutions: payload.resolutions,
        decision,
        pending_replies: shown_replies(payload.pending_replies),
        review_mode: payload.review_mode,
        verification: payload.verification,
        performance: payload.performance,
        review_url: j.review_url,
        check_run_id: j.check_run_id,
        error_code: j.error_code,
        error_message: j.error_message,
    }
}

pub(super) fn serialize_result<T: Serialize>(id: Uuid, value: T) -> RpcResponse {
    match serde_json::to_value(value) {
        Ok(value) => RpcResponse::ok(id, value),
        Err(error) => RpcResponse::err(id, RpcError::new(ERR_INTERNAL, error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        DEFAULT_REVIEWER_MAX_FRAME_BYTES, ReviewerServerLimits, rpc_server::RESULT_ENVELOPE_BYTES,
    };
    use super::*;
    use crate::store::{FindingDisposition, FindingResolution};
    use foreman_protocol::MAX_CONTROL_FRAME_BYTES;

    #[test]
    fn the_result_budget_follows_the_configured_frame() {
        for (max_frame_bytes, budget) in [
            (DEFAULT_REVIEWER_MAX_FRAME_BYTES, 960 * 1024),
            (128 * 1024, 64 * 1024),
            (1_000, 0),
            (usize::MAX, MAX_CONTROL_FRAME_BYTES - 64 * 1024),
        ] {
            let limits = ReviewerServerLimits {
                max_frame_bytes,
                ..ReviewerServerLimits::default()
            };
            assert_eq!(limits.result_bytes(), budget);
        }
    }

    #[test]
    fn a_result_counts_what_it_shows_of_its_replies() {
        let ids = (1..=1_800).map(|n| format!("1.{n}"));
        let payload = JobPayload {
            resolutions: ids
                .clone()
                .map(|finding| FindingResolution {
                    finding,
                    disposition: FindingDisposition::Resolved,
                    reply: "k".to_owned(),
                })
                .collect(),
            pending_replies: ids
                .map(|finding| PendingReply {
                    turn_id: Uuid::nil().to_string(),
                    round: 1,
                    finding_id: finding.clone(),
                    finding,
                    sent_at: Some(1_700_000_000),
                    error: Some("\"".repeat(MAX_REPLY_ERROR_BYTES)),
                })
                .collect(),
            ..JobPayload::default()
        };
        let counted = result_size("s", &payload);
        assert!(counted < ReviewerServerLimits::default().result_bytes());
        let shown = shown_replies(payload.pending_replies);
        assert!(shown.iter().all(|reply| !reply.error.is_empty()));
        let sent = serde_json::to_string(&("s", payload.resolutions, shown)).unwrap();
        assert!(sent.len() < counted + RESULT_ENVELOPE_BYTES / 2 + 1_024);
    }
}
