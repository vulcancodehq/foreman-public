#[path = "discussion_backend.rs"]
mod backend;

use std::path::Path;
use std::sync::Arc;

use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use foreman_protocol::observability::ReviewPhase;
use foreman_protocol::{RpcError, RpcResponse};
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::ReviewerService;
use super::github_ops::{ensure_pr_matches, format_stale_reason, review_body};
use super::job_lifecycle::{
    JobFailure, JobRun, JobSuccess, check_not_cancelled, map_admit_error, run_cancellable,
    store_failed, wrong_answer,
};
use super::lane_auth::{Caller, PullTarget};
use super::review_track::{ReviewTrack, workspace_failed};
use super::telemetry::JobTelemetry;
use crate::backend::ReviewerAnswer;
use crate::comparison::{ComparisonOutcome, JobComparisonAnchor};
use crate::decision::{NextStep, after_discussion};
use crate::rpc::{
    DiscussParams, ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INTERNAL, parse_discuss_params,
    parse_respond_params,
};
use crate::store::{
    AdmitOutcome, AdmittedDiscussJob, AdmittedReviewJob, FindingResolution, FindingTarget,
    JobPayload, PendingReply, ReviewVerdict, SettledFinding,
};
use crate::workspace::ProvisionedJobWorkspace;

struct Discussion<'a> {
    params: &'a DiscussParams,
    slug: &'a RepoSlug,
    admitted: &'a AdmittedDiscussJob,
    track: ReviewTrack<'a>,
    telemetry: &'a JobTelemetry,
}

struct DiscussionWorkspace {
    workspace: ProvisionedJobWorkspace,
    anchor: JobComparisonAnchor,
    token: SecretString,
}

struct DiscussionResult {
    summary: String,
    payload: JobPayload,
    settled: SettledFinding,
}

impl ReviewerService {
    pub(super) async fn handle_discuss(
        self: &Arc<Self>,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let (parsed, slug) = match parse_discuss_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        let pull = PullTarget {
            repo: &parsed.repo,
            pr: parsed.pr,
            head: None,
        };
        if let Err(err) = caller.check_hint(parsed.corr_issue, parsed.corr_attempt_id) {
            return RpcResponse::err(id, err);
        }
        let origin = match self.authorize_pull(caller, pull).await {
            Ok(origin) => origin,
            Err(err) => return RpcResponse::err(id, err),
        };
        let repo = parsed.repo.clone();
        let (key, profile) =
            match self.select_job_reviewer(&repo, parsed.pr, parsed.reviewer_id.as_deref()) {
                Ok(selection) => selection,
                Err(err) => return RpcResponse::err(id, err),
            };
        let facts = self.admission_facts(&profile, (parsed.corr_issue, parsed.corr_attempt_id));
        let permits = match self.try_acquire_job_permits(&parsed.repo) {
            Ok(p) => p,
            Err(err) => return RpcResponse::err(id, err),
        };
        let target = FindingTarget {
            track: key,
            loop_id: &parsed.loop_id,
            round: parsed.round,
            finding_id: &parsed.finding_id,
        };
        let admitted = match self
            .store
            .admit_discuss_job(
                target,
                origin.as_ref(),
                self.config.max_exchanges,
                (self.clock.now_unix(), facts),
            )
            .await
        {
            Ok(AdmitOutcome::Admitted(a)) => a,
            Ok(other) => return RpcResponse::err(id, map_admit_error(other)),
            Err(err) => return RpcResponse::err(id, RpcError::new(ERR_INTERNAL, err.to_string())),
        };
        let job = AdmittedReviewJob {
            job_id: admitted.job_id.clone(),
            loop_id: admitted.round_record.loop_id.clone(),
            round: admitted.round_record.round,
            origin,
        };
        self.spawn_tracked_job((id, key), job, permits, move |svc, run| async move {
            let discussion = Discussion {
                params: &parsed,
                slug: &slug,
                admitted: &admitted,
                track: ReviewTrack::new(&profile, &parsed.repo, parsed.pr),
                telemetry: &run.telemetry,
            };
            svc.execute_discussion(&discussion, &run).await
        })
        .await
    }

    async fn prepare_discussion(
        &self,
        discussion: &Discussion<'_>,
        run: &JobRun,
    ) -> Result<DiscussionWorkspace, JobFailure> {
        let params = discussion.params;
        let round = &discussion.admitted.round_record;
        let anchor = JobComparisonAnchor {
            head_sha: round.head_sha.clone(),
            base_sha: round.base_sha.clone(),
            base_ref_name: round.base_ref_name.clone(),
            merge_base_sha: round.merge_base_sha.clone(),
        };
        discussion.telemetry.enter(ReviewPhase::ContextFetch).await;
        let token = self
            .broker
            .reviewer_token(&params.repo)
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        discussion.telemetry.protect(&token);
        let pre_pr = self
            .fetch_pr_comparison(&token, &params.repo, params.pr)
            .await?;
        ensure_pr_matches(&pre_pr, &anchor.head_sha, &anchor.base_ref_name)?;
        discussion.telemetry.enter(ReviewPhase::WorkspacePrep).await;
        let workspace = run_cancellable(
            &mut run.cancel_rx.clone(),
            self.workspaces.prepare_job_workspace(
                (discussion.slug, params.pr),
                (&anchor.head_sha, &pre_pr.base_sha),
                Some(&token),
                &run.admitted.job_id,
            ),
            workspace_failed,
        )
        .await?;

        let current_base = pre_pr.base_sha.clone();
        if let ComparisonOutcome::Stale(reason) = self
            .compare_commits(workspace.mirror_path.clone(), anchor.clone(), pre_pr)
            .await?
        {
            return Err(JobFailure::stale(format_stale_reason(params.pr, &reason)));
        }
        self.mark_running(run, &anchor, &current_base).await?;
        Ok(DiscussionWorkspace {
            workspace,
            anchor,
            token,
        })
    }

    async fn execute_discussion(
        &self,
        discussion: &Discussion<'_>,
        run: &JobRun,
    ) -> Result<JobSuccess, JobFailure> {
        let cancel_rx = &run.cancel_rx;
        check_not_cancelled(cancel_rx)?;
        let ready = self.prepare_discussion(discussion, run).await?;
        let out = self.ask_discussion(discussion, &ready, run).await?;
        discussion.telemetry.enter(ReviewPhase::Publish).await;
        let ReviewerAnswer::Discussion { disposition, reply } = out.answer else {
            return Err(wrong_answer());
        };
        let params = discussion.params;
        let mut history = self
            .store
            .loop_history(discussion.track.key, &params.loop_id)
            .await
            .map_err(store_failed)?;
        history.push_exchange(
            (params.round, &params.finding_id),
            &params.message,
            &reply,
            disposition,
        );
        let decision = after_discussion(
            &history,
            params.round,
            self.config.max_rounds,
            self.config.max_exchanges,
        );
        let settled = SettledFinding {
            round: params.round,
            finding_id: params.finding_id.clone(),
            resolution: FindingResolution {
                finding: params.finding_id.clone(),
                disposition,
                reply: reply.clone(),
            },
            turn_id: Uuid::new_v4().to_string(),
        };
        let payload = JobPayload {
            resolutions: vec![settled.resolution.clone()],
            decision: Some(decision),
            pending_replies: vec![PendingReply::of(&settled)],
            ..JobPayload::default()
        };
        self.ensure_readable(&reply, &payload)?;

        self.publish_discussion(
            discussion,
            ready,
            DiscussionResult {
                summary: reply,
                payload,
                settled,
            },
            cancel_rx,
        )
        .await
    }

    async fn publish_discussion(
        &self,
        discussion: &Discussion<'_>,
        ready: DiscussionWorkspace,
        result: DiscussionResult,
        cancel_rx: &watch::Receiver<Option<String>>,
    ) -> Result<JobSuccess, JobFailure> {
        let DiscussionWorkspace {
            workspace: ws,
            anchor,
            ..
        } = ready;
        let DiscussionResult {
            summary,
            payload,
            settled,
        } = result;
        let params = discussion.params;
        let job_id = &discussion.admitted.job_id;
        let approves = payload
            .decision
            .as_ref()
            .is_some_and(|decision| decision.next == NextStep::Stop);
        check_not_cancelled(cancel_rx)?;

        let fresh_token = self
            .broker
            .reviewer_token(&params.repo)
            .await
            .map_err(|e| JobFailure::failed(ERR_BROKER_ERROR, e.to_string()))?;
        discussion.telemetry.protect(&fresh_token.token);
        let post_pr = self
            .confirm_current_comparison(
                &fresh_token.token,
                (discussion.slug, params.pr),
                (&ws.mirror_path, &anchor),
            )
            .await?;

        check_not_cancelled(cancel_rx)?;

        self.store
            .record_discuss_exchange(
                (job_id, &params.loop_id),
                serde_json::to_string(&payload)
                    .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?,
                (&params.message, settled),
                self.clock.now_unix(),
            )
            .await
            .map_err(store_failed)?;

        let mut done = JobSuccess {
            verdict: discussion.admitted.round_record.verdict,
            summary,
            payload,
            review_url: None,
            check_run_id: None,
        };
        if approves {
            let (url, check) = self
                .post_closing_approval(
                    &fresh_token.token,
                    discussion,
                    &post_pr.base_sha,
                    (&ws.mirror_path, &anchor),
                )
                .await?;
            done.verdict = ReviewVerdict::Approve;
            done.review_url = Some(url);
            done.check_run_id = check;
        }
        Ok(done)
    }

    /// Approves the head that the discussion settled. The review is recorded before the check is
    /// posted, so a successful check never stands for an approval that the daemon does not know. The
    /// check belongs to the head alone, so the comparison is confirmed once more before it.
    async fn post_closing_approval(
        &self,
        token: &SecretString,
        discussion: &Discussion<'_>,
        base_sha: &str,
        (mirror_path, anchor): (&Path, &JobComparisonAnchor),
    ) -> Result<(String, Option<u64>), JobFailure> {
        let github_failed = |e: GitHubError| JobFailure::failed(ERR_GITHUB_ERROR, e.to_string());
        let track = discussion.track;
        let (repo, pr) = (track.key.repo, track.key.pr_number);
        let (slug, round) = (discussion.slug, discussion.params.round);
        let job_id = &discussion.admitted.job_id;
        let head_sha = &anchor.head_sha;
        let approval = if track.is_primary() {
            "the PR is approved without new commits".to_owned()
        } else {
            format!(
                "reviewer {} approved the head without new commits",
                track.key.reviewer_id
            )
        };
        let summary = format!(
            "Every finding of round {round} was settled in discussion at {head_sha}, so {approval}."
        );
        let body = review_body(
            &format!(
                "{} (discussion of round {round}, verdict: approve)",
                track.label()
            ),
            &summary,
            &[],
            &track.profile.attribution(),
        );
        let url = self
            .post_review(
                token,
                (repo, pr),
                head_sha,
                (track.github_verdict(ReviewVerdict::Approve), &body, &[]),
            )
            .await
            .map_err(github_failed)?
            .ok_or_else(|| {
                let message = "GitHub returned no URL for the approving review";
                JobFailure::failed(ERR_GITHUB_ERROR, message.to_owned())
            })?;
        let after_posting = |failure: JobFailure| JobFailure {
            review_url: Some(url.clone()),
            ..failure
        };
        self.store
            .confirm_closing_approval(job_id, base_sha, &url, self.clock.now_unix())
            .await
            .map_err(|e| JobFailure::failed(ERR_INTERNAL, e.to_string()))
            .map_err(after_posting)?;
        if !track.is_primary() {
            return Ok((url, None));
        }
        self.confirm_current_comparison(token, (slug, pr), (mirror_path, anchor))
            .await
            .map_err(after_posting)?;
        let check = self
            .post_check(
                token,
                (repo, head_sha),
                (
                    &format!("Pair review round {round}: approve after discussion"),
                    &summary,
                ),
                ReviewVerdict::Approve,
            )
            .await
            .map_err(github_failed)
            .map_err(after_posting)?;
        Ok((url, check))
    }

    pub(super) async fn handle_respond(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let (parsed, _) = match parse_respond_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        let pull = PullTarget {
            repo: &parsed.repo,
            pr: parsed.pr,
            head: None,
        };
        if let Err(err) = self.authorize_pull(caller, pull).await {
            return RpcResponse::err(id, err);
        }
        let key = match self
            .panel(&parsed.repo, parsed.pr)
            .select_key(parsed.reviewer_id.as_deref())
        {
            Ok(key) => key,
            Err(err) => return RpcResponse::err(id, err),
        };
        match self
            .store
            .record_respond_turn(
                FindingTarget {
                    track: key,
                    loop_id: &parsed.loop_id,
                    round: parsed.round,
                    finding_id: &parsed.finding_id,
                },
                &parsed.response,
                parsed.disposition,
                self.clock.now_unix(),
            )
            .await
        {
            Ok(AdmitOutcome::Admitted((discussion_id, exchange_index))) => RpcResponse::ok(
                id,
                json!({
                    "recorded": true,
                    "discussion_id": discussion_id,
                    "loop_id": parsed.loop_id,
                    "round": parsed.round,
                    "finding_id": parsed.finding_id,
                    "exchange_index": exchange_index,
                }),
            ),
            Ok(other) => RpcResponse::err(id, map_admit_error(other)),
            Err(e) => RpcResponse::err(id, RpcError::new(ERR_INTERNAL, e.to_string())),
        }
    }
}
