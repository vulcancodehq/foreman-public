use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;

use foreman_protocol::events::DiffGrowth;
use foreman_protocol::observability::ReviewPhase;
use foreman_protocol::{RpcError, RpcResponse};
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::ReviewerService;
use super::job_lifecycle::{
    JobFailure, JobRun, JobSuccess, check_not_cancelled, map_admit_error, map_backend_failure,
    run_cancellable, store_failed, wrong_answer,
};
use super::lane_auth::{Caller, PullTarget};
use super::review_track::{PreparedReview, ReviewMaterials, ReviewRun, ReviewTrack};
use crate::backend::{Question, ReviewBackendOutput, ReviewerAnswer};
use crate::config::ReviewerProfile;
use crate::context::{ReviewContext, clip_middle};
use crate::decision::{LoopLimits, LoopStopCause, after_review};
use crate::history::{OpenFinding, SettledReview, argued_before, open_findings, settle_review};
use crate::panel_authority::PanelPolicySnapshot;
use crate::performance::{self, CaptureEnvironment, CaptureInterrupted, PerformanceCapture};
use crate::prompt::{ReviewTask, build_verification_prompt};
use crate::rpc::{
    ERR_BACKEND_ERROR, ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_GITHUB_ERROR, ERR_INCOMPLETE_REVIEW,
    ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_ROLES_FILE, ReviewPanelSummary, ReviewTrackSummary,
    parse_review_params,
};
use crate::split::{self, Concern, ReviewStrategy};
use crate::store::{
    AdmitOutcome, JobPayload, JobState, PRIMARY_REVIEWER, PendingReply, ReviewAdmission,
    ReviewScope, ReviewTrackKey, ReviewVerdict, VerifiedCandidate,
};
use crate::workspace::DiffSummary;

const SPLIT_FAILURE_DETAIL_BYTES: usize = 4 * 1024;

impl ReviewerService {
    /// The tracks of `policy`, or of every configured reviewer while it is undecided.
    pub(super) fn panel<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        policy: Option<&PanelPolicySnapshot>,
    ) -> ReviewPanel<'a> {
        let secondaries = self
            .config
            .all_secondaries()
            .filter(|profile| policy.is_none_or(|policy| policy.requires(&profile.reviewer_id)));
        ReviewPanel::new(secondaries, repo, pr)
    }

    pub(super) fn select_job_reviewer<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        reviewer_id: Option<&str>,
    ) -> Result<(ReviewTrackKey<'a>, ReviewerProfile), RpcError> {
        let key = self.panel(repo, pr, None).select_key(reviewer_id)?;
        let secondary = self
            .config
            .all_secondaries()
            .find(|profile| profile.reviewer_id == key.reviewer_id);
        let profile = self
            .config
            .select_reviewer(secondary)
            .map_err(|error| RpcError::new(ERR_ROLES_FILE, error.message))?;
        Ok((key, profile))
    }

    pub(super) async fn handle_review(
        self: &Arc<Self>,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let (parsed, slug) = match parse_review_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        if matches!(caller, Caller::Lane { .. }) && parsed.scope == ReviewScope::NewLoop {
            let refusal = "a lane cannot start another review loop; continue the current one, or hand back when its rounds are spent";
            return RpcResponse::err(id, RpcError::new(ERR_FORBIDDEN, refusal));
        }
        let target = PullTarget {
            repo: &parsed.repo,
            pr: parsed.pr,
            head: Some(&parsed.head_sha),
        };
        if let Err(err) = caller.check_hint(parsed.corr_issue, parsed.corr_attempt_id) {
            return RpcResponse::err(id, err);
        }
        let origin = match self.authorize_pull(caller, target).await {
            Ok(origin) => origin,
            Err(err) => return RpcResponse::err(id, err),
        };
        let repo = parsed.repo.clone();
        let (key, profile) =
            match self.select_job_reviewer(&repo, parsed.pr, parsed.reviewer_id.as_deref()) {
                Ok(selection) => selection,
                Err(err) => return RpcResponse::err(id, err),
            };
        if let Err(err) = self.require_eligible(&slug, key).await {
            return RpcResponse::err(id, err);
        }
        let facts = self.admission_facts(&profile, (parsed.corr_issue, parsed.corr_attempt_id));
        let permits = match self.try_acquire_job_permits(&parsed.repo) {
            Ok(p) => p,
            Err(err) => return RpcResponse::err(id, err),
        };
        let admitted = match self
            .store
            .admit_review_job(ReviewAdmission {
                track: key,
                scope: parsed.scope,
                loop_id: parsed.loop_id.as_deref(),
                head_sha: &parsed.head_sha,
                base_sha: &parsed.base_sha,
                base_ref_name: &parsed.base_ref_name,
                max_rounds: self.config.max_rounds,
                now: self.clock.now_unix(),
                origin: origin.as_ref(),
                facts,
            })
            .await
        {
            Ok(AdmitOutcome::Admitted(a)) => a,
            Ok(other) => return RpcResponse::err(id, map_admit_error(other)),
            Err(err) => return RpcResponse::err(id, RpcError::new(ERR_INTERNAL, err.to_string())),
        };
        self.spawn_tracked_job((id, key), admitted, permits, move |svc, run| async move {
            ReviewRun {
                svc: &svc,
                job: &run.admitted,
                params: &parsed,
                slug: &slug,
                track: ReviewTrack::new(&profile, &parsed.repo, parsed.pr),
                telemetry: &run.telemetry,
            }
            .execute(&run)
            .await
        })
        .await
    }
}

pub(super) struct ReviewPanel<'a> {
    tracks: Vec<ReviewTrackKey<'a>>,
}

impl<'a> ReviewPanel<'a> {
    fn new(secondaries: impl Iterator<Item = &'a ReviewerProfile>, repo: &'a str, pr: u64) -> Self {
        let primary = ReviewTrackKey::primary(repo, pr);
        Self {
            tracks: std::iter::once(primary)
                .chain(secondaries.map(|profile| ReviewTrackKey {
                    reviewer_id: &profile.reviewer_id,
                    ..primary
                }))
                .collect(),
        }
    }

    pub(super) fn select_key(
        &self,
        reviewer_id: Option<&str>,
    ) -> Result<ReviewTrackKey<'a>, RpcError> {
        let reviewer_id = reviewer_id.unwrap_or(PRIMARY_REVIEWER);
        self.tracks
            .iter()
            .copied()
            .find(|key| key.reviewer_id == reviewer_id)
            .ok_or_else(|| {
                RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("unknown reviewer ID {reviewer_id:?}"),
                )
            })
    }

    pub(super) fn summarize(&self, verdicts: &TrackVerdicts) -> Option<ReviewPanelSummary> {
        let tracks: Vec<_> = self
            .tracks
            .iter()
            .map(|key| ReviewTrackSummary {
                reviewer_id: key.reviewer_id.to_owned(),
                verdict: verdicts.get(key.reviewer_id).copied(),
            })
            .collect();
        (tracks.len() > 1).then(|| ReviewPanelSummary {
            approvals: tracks
                .iter()
                .filter(|track| track.verdict == Some(ReviewVerdict::Approve))
                .count(),
            tracks,
        })
    }
}

/// The verdict of each reviewer whose review counts for a comparison.
pub(super) type TrackVerdicts = BTreeMap<String, ReviewVerdict>;

pub(super) struct PanelResult {
    pub(super) summary: String,
    pub(super) settled: SettledReview,
    pub(super) payload: JobPayload,
    pub(super) session_id: Option<String>,
}

impl ReviewRun<'_> {
    async fn execute(&self, run: &JobRun) -> Result<JobSuccess, JobFailure> {
        let (svc, job) = (self.svc, self.job);
        let mut cancel = run.cancel_rx.clone();
        check_not_cancelled(&cancel)?;
        let prepared = self.prepare(run).await?;
        let open = open_findings(&prepared.history.rounds);
        let task = run_cancellable(&mut cancel, self.task(&prepared, open.len()), |failure| {
            failure
        })
        .await?;

        if let Some(mode) = task.mode() {
            svc.store
                .record_review_mode(&job.job_id, mode.clone(), task.changed_lines())
                .await
                .map_err(store_failed)?;
        }
        let (context, credentials, performance) = self.fetch_inputs(&prepared, &mut cancel).await?;
        let inputs = ReviewMaterials {
            prepared: &prepared,
            context: &context,
            task: &task,
            tracked_files: svc
                .review_tracked_files(self.track, &prepared.workspace, &mut cancel)
                .await?,
            credentials,
            performance: performance.as_ref(),
        };
        self.telemetry.enter(ReviewPhase::Backend).await;
        let (out, verification) = match &task {
            ReviewTask::Whole { diff, mode, .. } if mode.mode == ReviewStrategy::Split => {
                self.split(&inputs, diff, &cancel).await?
            }
            _ => (self.review(&inputs, None, &cancel).await?, Vec::new()),
        };

        self.telemetry.enter(ReviewPhase::Publish).await;
        let result = self.settle(&inputs, &open, (out, verification))?;
        let success = self.publish(&inputs, result, &cancel).await?;
        self.record_oscillation(&success.payload);
        self.record_diff_growth(&success.payload);
        Ok(success)
    }

    fn record_oscillation(&self, payload: &JobPayload) {
        let Some(decision) = payload.decision.as_ref() else {
            return;
        };
        let Some(warning) = decision.oscillation_warning.as_ref() else {
            return;
        };
        let hand_back_triggered = decision.stop_cause == Some(LoopStopCause::Oscillation);
        let (round, consecutive_heads) = (self.job.round, warning.consecutive_heads);
        let findings_count = warning.finding_ids.len();
        tracing::info!(job_id = %self.job.job_id, round, consecutive_heads, findings_count, hand_back_triggered, "oscillation_warning_shadow");
        self.telemetry.job_scope().event(
            "oscillation_warning_shadow",
            json!({
                "round": round,
                "consecutive_heads": consecutive_heads,
                "findings_count": findings_count,
                "hand_back_triggered": hand_back_triggered,
            }),
        );
    }

    async fn capture_performance(
        &self,
        prepared: &PreparedReview,
        context: &ReviewContext,
        cancel: &mut watch::Receiver<Option<String>>,
    ) -> Result<Option<PerformanceCapture>, JobFailure> {
        if !self.track.is_primary() {
            return Ok(None);
        }
        let mut record = performance::extract(context.performance_issue_bodies());
        if record.obligations.is_empty() {
            return Ok(None);
        }
        let default_branch = context.default_branch_name();
        let mut captures = BTreeMap::new();
        if default_branch != Some(self.params.base_ref_name.as_str()) {
            performance::mark_open(&mut record, "base-not-default");
        } else if performance::has_open(&record) {
            let branch = default_branch.unwrap_or_default();
            let fetch = async {
                Ok::<_, std::convert::Infallible>(
                    self.svc
                        .fetch_default_branch_declaration(
                            &prepared.token,
                            &self.params.repo,
                            branch,
                        )
                        .await
                        .ok()
                        .flatten(),
                )
            };
            let declaration = run_cancellable(cancel, fetch, |never| match never {}).await?;
            let jobs = performance::plan_captures(&mut record, declaration.as_deref());
            let environment = CaptureEnvironment {
                workspaces: &self.svc.workspaces,
                reviewer_home: &self.svc.config.reviewer_home,
                slug: self.slug,
                pr: self.params.pr,
                job_id: &self.job.job_id,
                head_sha: &prepared.anchor.head_sha,
                base_sha: &prepared.anchor.base_sha,
                token: Some(&prepared.token),
            };
            match performance::run_captures(&mut record, jobs, &environment, cancel).await {
                Ok(captured) => captures = captured,
                Err(CaptureInterrupted::Cancelled(reason)) => {
                    return Err(JobFailure::cancelled(reason));
                }
            }
        }
        let prompt = performance::render_prompt(&record, &captures);
        Ok(Some(PerformanceCapture { record, prompt }))
    }

    fn record_diff_growth(&self, payload: &JobPayload) {
        let Some(DiffGrowth {
            initial_lines,
            current_lines,
            delta_lines,
            growth_pct,
        }) = payload.decision.as_ref().and_then(|d| d.diff_growth)
        else {
            return;
        };
        let round = self.job.round;
        tracing::info!(job_id = %self.job.job_id, round, initial_lines, current_lines, delta_lines, growth_pct, "review_diff_growth");
        self.telemetry.job_scope().event(
            "review_diff_growth",
            json!({
                "round": round,
                "initial_lines": initial_lines,
                "current_lines": current_lines,
                "delta_lines": delta_lines,
                "growth_pct": growth_pct,
            }),
        );
    }

    async fn fetch_inputs(
        &self,
        prepared: &PreparedReview,
        cancel: &mut watch::Receiver<Option<String>>,
    ) -> Result<
        (
            ReviewContext,
            HashMap<String, SecretString>,
            Option<PerformanceCapture>,
        ),
        JobFailure,
    > {
        let (svc, params) = (self.svc, self.params);
        self.telemetry.enter(ReviewPhase::ContextFetch).await;
        let context = run_cancellable(
            cancel,
            ReviewContext::fetch(&svc.github, &prepared.token, &params.repo, params.pr),
            |error| JobFailure::failed(ERR_GITHUB_ERROR, error.to_string()),
        )
        .await?;
        let credentials = svc
            .broker
            .reviewer_credential()
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .env;
        self.telemetry.protect_all(&credentials);
        self.telemetry.enter(ReviewPhase::WorkspacePrep).await;
        let performance = self.capture_performance(prepared, &context, cancel).await?;
        Ok((context, credentials, performance))
    }

    fn settle(
        &self,
        inputs: &ReviewMaterials<'_>,
        open: &[OpenFinding<'_>],
        (out, verification): (ReviewBackendOutput, Vec<VerifiedCandidate>),
    ) -> Result<PanelResult, JobFailure> {
        let ReviewRun {
            svc, params, job, ..
        } = *self;
        let ReviewerAnswer::Review {
            summary,
            findings,
            resolutions,
            ..
        } = out.answer
        else {
            return Err(wrong_answer());
        };
        let settled = settle_review(job.round, findings, resolutions, open);
        let history = &inputs.prepared.history;
        let mut payload = JobPayload {
            findings: settled.findings.clone(),
            resolutions: settled
                .resolutions
                .iter()
                .map(|finding| finding.resolution.clone())
                .collect(),
            decision: Some(after_review(
                history,
                (
                    params.scope,
                    &inputs.prepared.anchor.head_sha,
                    inputs.task.changed_lines(),
                ),
                job.round,
                &settled,
                LoopLimits {
                    max_rounds: svc.config.max_rounds,
                    oscillation_heads: svc.config.oscillation_hand_back_heads,
                    bloat_lines: svc.config.bloat_hand_back_lines,
                },
            )),
            pending_replies: settled
                .resolutions
                .iter()
                .filter(|finding| argued_before(&history.rounds, &finding.resolution.finding))
                .map(PendingReply::of)
                .collect(),
            review_mode: inputs.task.mode().cloned(),
            changed_lines: inputs.task.changed_lines(),
            verification,
            performance: inputs.performance.map(PerformanceCapture::record).cloned(),
        };
        if svc.ensure_readable(&summary, &payload).is_err()
            && let Some(decision) = payload.decision.as_mut()
        {
            decision.oscillation_warning = None;
            decision.diff_growth = None;
        }
        svc.ensure_readable(&summary, &payload)?;
        Ok(PanelResult {
            summary,
            settled,
            payload,
            session_id: out.session_id,
        })
    }

    async fn split(
        &self,
        inputs: &ReviewMaterials<'_>,
        diff: &DiffSummary,
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<(ReviewBackendOutput, Vec<VerifiedCandidate>), JobFailure> {
        let results = run_concerns(|concern| self.review(inputs, Some(concern), cancel)).await;
        check_not_cancelled(cancel)?;
        let SplitResponses {
            summaries,
            candidates,
        } = SplitResponses::aggregate(&self.job.job_id, results)?;
        let (summary, findings, verification, session_id) = if candidates.is_empty() {
            self.telemetry
                .job_scope()
                .event("verifier_skipped", json!({"reason": "no_candidates"}));
            let summary = format!(
                "No split reviewer reported a candidate finding, so no verifier ran.\n\n{}",
                summaries.join("\n\n")
            );
            (summary, Vec::new(), Vec::new(), None)
        } else {
            self.telemetry.enter(ReviewPhase::SplitVerify).await;
            let out = self.verify(inputs, diff, &candidates, cancel).await?;
            let ReviewerAnswer::Verification {
                summary,
                findings,
                verification,
            } = out.answer
            else {
                return Err(wrong_answer());
            };
            let (findings, verification) = split::verified(&candidates, findings, verification)
                .map_err(|error| JobFailure::failed(ERR_BACKEND_ERROR, error))?;
            (summary, findings, verification, out.session_id)
        };
        let answer = ReviewerAnswer::Review {
            verdict: if findings.iter().any(|f| f.severity.requests_changes()) {
                ReviewVerdict::RequestChanges
            } else {
                ReviewVerdict::Approve
            },
            summary,
            findings,
            resolutions: Vec::new(),
        };
        Ok((ReviewBackendOutput { answer, session_id }, verification))
    }

    async fn verify(
        &self,
        inputs: &ReviewMaterials<'_>,
        diff: &DiffSummary,
        candidates: &[split::Candidate],
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<ReviewBackendOutput, JobFailure> {
        let ReviewRun {
            svc, job, params, ..
        } = *self;
        let setup = inputs.prepared;
        let prompt = build_verification_prompt(
            params,
            &setup.anchor,
            inputs.prompt_context(),
            diff,
            candidates,
        )
        .with_tracked_files(inputs.tracked_files.as_ref());
        let id = format!("{}-verifier", job.job_id);
        let request = svc.backend_request(
            (self.track, id, Question::Verification),
            &setup.workspace.path,
            (prompt, None),
            (
                inputs.credentials.clone(),
                self.telemetry.invocation("verifier"),
            ),
        );
        match svc.execute_backend(request, cancel).await {
            Ok(out) => Ok(out),
            Err(error) => {
                check_not_cancelled(cancel)?;
                let failure = map_backend_failure(error, cancel);
                let message = format!("the split review's verifier failed: {}", failure.code);
                if failure.state != JobState::Failed {
                    return Err(JobFailure { message, ..failure });
                }
                let detail = clip_middle(&failure.message, SPLIT_FAILURE_DETAIL_BYTES);
                tracing::warn!(job_id = %job.job_id, code = failure.code, ?detail, "the split review's verifier failed");
                let message = format!("{message}: {detail}");
                Err(JobFailure { message, ..failure })
            }
        }
    }
}

struct SplitResponses {
    summaries: Vec<String>,
    candidates: Vec<split::Candidate>,
}

impl SplitResponses {
    fn aggregate(
        job_id: &str,
        results: Vec<(Concern, Result<ReviewBackendOutput, JobFailure>)>,
    ) -> Result<Self, JobFailure> {
        let (mut summaries, mut finds, mut failures) = (Vec::new(), Vec::new(), Vec::new());
        for (concern, result) in results {
            match result.and_then(|out| match out.answer {
                ReviewerAnswer::Review {
                    summary, findings, ..
                } => Ok((summary, findings)),
                _ => Err(wrong_answer()),
            }) {
                Ok((summary, findings)) => {
                    summaries.push(format!("{concern}: {summary}"));
                    finds.push((concern, findings));
                }
                Err(mut failure) => {
                    let detail = clip_middle(&failure.message, SPLIT_FAILURE_DETAIL_BYTES);
                    tracing::warn!(%job_id, %concern, code = failure.code, ?detail, "a split reviewer failed");
                    if let std::borrow::Cow::Owned(detail) = detail {
                        failure.message = detail;
                    }
                    failures.push((concern, failure));
                }
            }
        }
        if let Some((_, first)) = failures.first() {
            let scope = if summaries.is_empty() {
                "every split reviewer failed"
            } else {
                "a required split reviewer failed"
            };
            let details = failures
                .iter()
                .map(|(concern, failure)| {
                    if first.state == JobState::Failed {
                        format!("{concern} ({}): {}", failure.code, failure.message)
                    } else {
                        format!("{concern} ({})", failure.code)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let reported = failures
                .iter()
                .position(|(_, failure)| failure.code == ERR_INCOMPLETE_REVIEW)
                .filter(|_| first.state == JobState::Failed)
                .unwrap_or(0);
            let (_, reported) = failures.swap_remove(reported);
            return Err(JobFailure {
                message: format!("{scope}: {details}"),
                ..reported
            });
        }
        Ok(Self {
            summaries,
            candidates: split::candidates(finds),
        })
    }
}

async fn run_concerns<T, F: Future<Output = T>>(run: impl Fn(Concern) -> F) -> Vec<(Concern, T)> {
    let [correctness, compatibility] = Concern::ALL;
    let (correctness_result, compatibility_result) =
        tokio::join!(run(correctness), run(compatibility));
    vec![
        (correctness, correctness_result),
        (compatibility, compatibility_result),
    ]
}

#[cfg(test)]
#[path = "review_panel_tests.rs"]
mod tests;
