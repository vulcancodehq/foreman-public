use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::time::Duration;

use foreman_git::{ConflictCandidate, RepoSlug};
use foreman_ipc::transcript::TranscriptScope;
use foreman_protocol::observability::ReviewPhase;
use foreman_protocol::{HarnessKind, MergeableLocal};
use secrecy::SecretString;
use tokio::sync::watch;

use super::ReviewerService;
use super::github_ops::ensure_pr_matches;
use super::job_lifecycle::{
    JobFailure, JobRun, map_backend_failure, run_cancellable, store_failed,
};
use super::panel_owner::CheckCause;
use super::telemetry::JobTelemetry;
use crate::backend::{Question, ReviewBackendOutput, ReviewBackendRequest};
use crate::comparison::JobComparisonAnchor;
use crate::config::ReviewerProfile;
use crate::context::ReviewContext;
use crate::history::{BoundaryAuditContext, render_history};
use crate::performance::PerformanceCapture;
use crate::prompt::{
    Blocks, ChangedRange, EarlierRounds, MAX_RANGE_BYTES, MAX_REBASE_DIFF_BYTES, PromptContext,
    ReviewTask, build_review_prompt,
};
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_INTERNAL, ERR_SCOPE_MISMATCH, ERR_WORKSPACE_ERROR, ReviewParams,
};
use crate::split::{Concern, ModeSelection, ReviewStrategy};
use crate::store::{
    AdmittedReviewJob, LoopHistory, PRIMARY_REVIEWER, ReviewScope, ReviewTrackKey, ReviewVerdict,
    ShadowTriageRecord,
};
use crate::triage::{ShadowTriageAssessment, ShadowTriageInput};
use crate::workspace::{
    DEFAULT_GIT_DIFF_TIMEOUT, DEFAULT_MAX_DIFF_BYTES, DiffSummary, ProvisionedJobWorkspace,
    TrackedFiles, WorkspaceError,
};

#[derive(Clone, Copy)]
pub(super) struct ReviewTrack<'a> {
    pub key: ReviewTrackKey<'a>,
    pub profile: &'a ReviewerProfile,
}

impl<'a> ReviewTrack<'a> {
    pub(super) fn new(profile: &'a ReviewerProfile, repo: &'a str, pr_number: u64) -> Self {
        Self {
            key: ReviewTrackKey {
                repo,
                pr_number,
                reviewer_id: &profile.reviewer_id,
            },
            profile,
        }
    }

    pub(super) fn is_primary(self) -> bool {
        self.key.reviewer_id == PRIMARY_REVIEWER
    }

    pub(super) fn label(self) -> String {
        if self.is_primary() {
            "Pair review".into()
        } else {
            format!("Pair review [{}]", self.key.reviewer_id)
        }
    }

    pub(super) fn github_verdict(self, verdict: ReviewVerdict) -> ReviewVerdict {
        if self.is_primary() {
            verdict
        } else {
            ReviewVerdict::Comment
        }
    }
}

pub(super) struct ReviewRun<'a> {
    pub svc: &'a ReviewerService,
    pub job: &'a AdmittedReviewJob,
    pub params: &'a ReviewParams,
    pub slug: &'a RepoSlug,
    pub track: ReviewTrack<'a>,
    pub telemetry: &'a JobTelemetry,
}

pub(super) struct PreparedReview {
    pub workspace: ProvisionedJobWorkspace,
    pub history: LoopHistory,
    pub anchor: JobComparisonAnchor,
    pub token: SecretString,
    pub labels: Vec<String>,
}

pub(super) struct ReviewMaterials<'a> {
    pub prepared: &'a PreparedReview,
    pub context: &'a ReviewContext,
    pub task: &'a ReviewTask<'a>,
    pub tracked_files: Option<TrackedFiles>,
    pub credentials: HashMap<String, SecretString>,
    pub performance: Option<&'a PerformanceCapture>,
}

impl ReviewRun<'_> {
    pub(super) async fn prepare(&self, run: &JobRun) -> Result<PreparedReview, JobFailure> {
        let params = self.params;
        self.telemetry.enter(ReviewPhase::ContextFetch).await;
        let token = self
            .svc
            .broker
            .reviewer_token(&params.repo)
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        self.telemetry.protect(&token);
        let (initial, labels) = self.svc.fetch_pull(&token, &params.repo, params.pr).await?;
        ensure_pr_matches(&initial, &params.head_sha, &params.base_ref_name)?;

        self.telemetry.enter(ReviewPhase::WorkspacePrep).await;
        let workspace = run_cancellable(
            &mut run.cancel_rx.clone(),
            self.svc.workspaces.prepare_job_workspace(
                (self.slug, params.pr),
                (&initial.head_sha, &initial.base_sha),
                Some(&token),
                &self.job.job_id,
            ),
            workspace_failed,
        )
        .await?;

        let anchor = JobComparisonAnchor {
            head_sha: workspace.head_sha.clone(),
            base_sha: workspace.base_sha.clone(),
            base_ref_name: initial.base_ref_name,
            merge_base_sha: workspace.merge_base_sha.clone(),
        };
        self.svc
            .mark_running(run, &anchor, &anchor.base_sha)
            .await?;
        self.start_check_run(run, &anchor).await?;
        let history = self
            .svc
            .store
            .loop_history(self.track.key, &self.job.loop_id)
            .await
            .map_err(store_failed)?;
        Ok(PreparedReview {
            workspace,
            history,
            anchor,
            token,
            labels,
        })
    }

    async fn start_check_run(
        &self,
        run: &JobRun,
        anchor: &JobComparisonAnchor,
    ) -> Result<(), JobFailure> {
        let (svc, params, job) = (self.svc, self.params, self.job);
        let job_id = &job.job_id;
        let cause = CheckCause {
            job_id: Some(job_id),
            compared: true,
            note: format!(
                "Reviewer `{}` · Job `{job_id}` · Loop `{}` · Round {} · Scope `{}`\n\nHead `{}`",
                self.track.key.reviewer_id,
                job.loop_id,
                job.round,
                params.scope.as_str(),
                anchor.head_sha,
            ),
        };
        let panel = anchor.panel(&params.repo, params.pr);
        let Some(id) = svc.ensure_panel_check_started(&panel, &cause).await? else {
            return Ok(());
        };
        let _ = run.check_run_id.set(id);
        let recorded = svc
            .store
            .record_check_run_id(job_id, id, svc.clock.now_unix())
            .await;
        if !matches!(recorded, Ok(true)) {
            tracing::warn!(%job_id, check_run_id = id, ?recorded, "could not record the Pair review check");
        }
        Ok(())
    }

    pub(super) async fn task<'a>(
        &self,
        setup: &'a PreparedReview,
        open_findings: usize,
    ) -> Result<ReviewTask<'a>, JobFailure> {
        if self.params.scope.after_approval_limit().is_some() {
            return self.approved_task(setup).await;
        }

        let PreparedReview {
            history,
            anchor,
            workspace,
            labels,
            ..
        } = setup;
        let (base, head) = (&anchor.merge_base_sha, &anchor.head_sha);
        let lines = self
            .svc
            .workspaces
            .changed_lines(&workspace.mirror_path, base, head)
            .await
            .map_err(workspace_failed)?;
        let earlier = self.earlier_rounds(setup, open_findings, lines).await?;
        let scope = self.params.scope;
        let first = matches!(scope, ReviewScope::Full | ReviewScope::NewLoop);
        let mut docs_only = None;
        let mode = if !first || earlier.is_some() {
            ModeSelection::later_review(lines)
        } else if let Some((_, mode)) = history
            .stale_review
            .as_ref()
            .filter(|(prior, _)| *prior == scope)
        {
            mode.clone()
        } else {
            let docs = self
                .svc
                .workspaces
                .docs_only(&workspace.mirror_path, base, head)
                .await
                .map_err(workspace_failed)?;
            docs_only = Some(docs);
            let config = &self.svc.config;
            ModeSelection::select(
                config.review_mode,
                config.split_min_lines,
                labels,
                docs,
                lines,
            )
        };
        let diff = self
            .diff(setup, (base, head), DEFAULT_MAX_DIFF_BYTES)
            .await?;
        self.shadow_triage(setup, docs_only, lines, mode.mode).await;
        Ok(ReviewTask::Whole {
            diff,
            earlier,
            mode,
            changed_lines: lines,
        })
    }

    async fn shadow_triage(
        &self,
        setup: &PreparedReview,
        docs_only: Option<bool>,
        lines: u64,
        live: ReviewStrategy,
    ) {
        let recorded = self.record_shadow_triage(setup, docs_only, lines, live);
        if let Err(error) = recorded.await {
            tracing::warn!(job_id = %self.job.job_id, %error, "could not record shadow triage");
        }
    }

    async fn record_shadow_triage(
        &self,
        setup: &PreparedReview,
        docs_only: Option<bool>,
        changed_lines: u64,
        live_strategy: ReviewStrategy,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (workspaces, mirror) = (&self.svc.workspaces, &setup.workspace.mirror_path);
        let (base, head) = (&setup.anchor.merge_base_sha, &setup.anchor.head_sha);
        let changed = workspaces.changed_paths(mirror, base, head).await?;
        let docs_only = match docs_only {
            Some(docs_only) => docs_only,
            None => workspaces.docs_only(mirror, base, head).await?,
        };
        let record = ShadowTriageRecord {
            repo: self.params.repo.clone(),
            pr_number: self.params.pr,
            head_sha: head.clone(),
            merge_base_sha: base.clone(),
            job_id: self.job.job_id.clone(),
            scope: self.params.scope,
            assessment: ShadowTriageAssessment::assess(&ShadowTriageInput {
                paths: &changed.paths,
                paths_truncated: changed.truncated,
                docs_only,
                changed_lines,
                labels: &setup.labels,
                live_strategy,
            }),
            recorded_at: self.svc.clock.now_unix(),
        };
        self.svc.store.record_shadow_triage(&record).await?;
        let assessment = &record.assessment;
        tracing::info!(
            target: "foreman_reviewerd::triage",
            repo = %record.repo,
            pr = record.pr_number,
            head_sha = %record.head_sha,
            scope = record.scope.as_str(),
            live_strategy = live_strategy.as_str(),
            shadow_tier = assessment.tier.as_str(),
            recommended_arm = assessment.recommended_arm.as_str(),
            risk_floors_count = assessment.risk_floors.len(),
            changed_files_count = assessment.changed_files_count,
            changed_lines,
            paths_truncated = assessment.paths_truncated,
            "shadow triage"
        );
        Ok(())
    }

    async fn earlier_rounds<'a>(
        &self,
        setup: &'a PreparedReview,
        open_findings: usize,
        changed_lines: u64,
    ) -> Result<Option<EarlierRounds<'a>>, JobFailure> {
        let PreparedReview {
            history,
            anchor,
            token,
            ..
        } = setup;
        let Some(latest) = history
            .rounds
            .last()
            .map(|round| &round.record)
            .filter(|_| self.params.scope != ReviewScope::NewLoop)
        else {
            return Ok(None);
        };
        let range = if history.latest_is_lost || latest.merge_base_sha != anchor.merge_base_sha {
            ChangedRange::NotShown
        } else if latest.head_sha == anchor.head_sha {
            ChangedRange::SameHead
        } else if let Err(error) = self
            .svc
            .workspaces
            .ensure_commit_in_mirror(self.slug, self.params.pr, &latest.head_sha, Some(token))
            .await
        {
            tracing::warn!(%error, "the last reviewed head is unavailable");
            ChangedRange::NotShown
        } else {
            let range = self
                .diff(setup, (&latest.head_sha, &anchor.head_sha), MAX_RANGE_BYTES)
                .await?;
            if range.truncated {
                ChangedRange::NotShown
            } else {
                ChangedRange::Since(range)
            }
        };
        Ok(Some(EarlierRounds {
            latest,
            history: render_history(&history.rounds),
            open_findings,
            range,
            boundary_audit: BoundaryAuditContext::due(&history.rounds, changed_lines),
        }))
    }

    async fn approved_task<'a>(
        &self,
        setup: &'a PreparedReview,
    ) -> Result<ReviewTask<'a>, JobFailure> {
        let PreparedReview {
            history,
            anchor,
            token,
            ..
        } = setup;
        let (base, head) = (&anchor.merge_base_sha, &anchor.head_sha);
        let scope = self.params.scope;
        let number = 1 + history.rounds.iter().filter(|r| r.scope == scope).count() as u32;
        let approved = history
            .rounds
            .last()
            .filter(|round| round.approves())
            .map(|round| &round.record)
            .ok_or_else(|| mismatch("the latest round is not an approval"))?;
        if approved.base_ref_name != anchor.base_ref_name {
            return Err(mismatch("the base branch changed since the approval"));
        }
        self.svc
            .workspaces
            .ensure_commit_in_mirror(self.slug, self.params.pr, &approved.head_sha, Some(token))
            .await
            .map_err(workspace_failed)?;

        if scope == ReviewScope::CiFix {
            let extends = self
                .svc
                .workspaces
                .extends(self.slug, &approved.head_sha, head)
                .await
                .map_err(workspace_failed)?;
            if !extends || approved.merge_base_sha != *base {
                return Err(mismatch(
                    "a CI fix must only add commits to the approved head, without newer base commits",
                ));
            }
            let diff = self
                .diff(setup, (&approved.head_sha, head), DEFAULT_MAX_DIFF_BYTES)
                .await?;
            if diff.truncated {
                return Err(mismatch("the CI fix is too large to show in full"));
            }
            return Ok(ReviewTask::CiFix {
                number,
                approved,
                diff,
            });
        }

        self.ensure_rebase_comparison(setup, approved).await?;
        Ok(ReviewTask::Rebase {
            number,
            approved,
            diff: self
                .diff(setup, (base, head), MAX_REBASE_DIFF_BYTES)
                .await?,
            base_changes: self
                .diff(
                    setup,
                    (&approved.merge_base_sha, base),
                    MAX_REBASE_DIFF_BYTES,
                )
                .await?,
        })
    }

    async fn ensure_rebase_comparison(
        &self,
        setup: &PreparedReview,
        approved: &crate::store::ReviewRoundRecord,
    ) -> Result<(), JobFailure> {
        let (base, head) = (&setup.anchor.merge_base_sha, &setup.anchor.head_sha);
        let (oracle, mirror, onto) = (
            self.svc.oracle.clone(),
            setup.workspace.mirror_path.clone(),
            base.clone(),
        );
        let candidate = ConflictCandidate::new(self.params.pr, &approved.head_sha);
        let replayed =
            tokio::task::spawn_blocking(move || oracle.check_one(&mirror, &onto, &candidate))
                .await
                .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?
                .map_err(|error| workspace_failed(error.into()))?;
        let tree = replayed.tree_oid.as_ref().filter(|_| {
            replayed.mergeable == MergeableLocal::Clean
                && replayed.merge_base_sha.as_ref() == Some(&approved.merge_base_sha)
        });
        let Some(tree) = tree else {
            return Err(mismatch("the PR's own diff changed since the approval"));
        };
        if !self
            .svc
            .workspaces
            .same_files(&setup.workspace.mirror_path, tree, head)
            .await
            .map_err(workspace_failed)?
        {
            return Err(mismatch("the PR's own diff changed since the approval"));
        }
        Ok(())
    }

    async fn diff(
        &self,
        setup: &PreparedReview,
        (from, to): (&str, &str),
        cap: usize,
    ) -> Result<DiffSummary, JobFailure> {
        self.svc
            .workspaces
            .compute_diff_summary(
                &setup.workspace.mirror_path,
                (from, to),
                cap,
                DEFAULT_GIT_DIFF_TIMEOUT,
            )
            .await
            .map_err(workspace_failed)
    }

    pub(super) async fn review(
        &self,
        inputs: &ReviewMaterials<'_>,
        concern: Option<Concern>,
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<ReviewBackendOutput, JobFailure> {
        let setup = inputs.prepared;
        let (id, isolated) = match concern {
            Some(concern) => {
                let id = format!("{}-{concern}", self.job.job_id);
                let ws = run_cancellable(
                    &mut cancel.clone(),
                    self.svc.workspaces.prepare_job_workspace(
                        (self.slug, self.params.pr),
                        (&setup.anchor.head_sha, &setup.anchor.base_sha),
                        Some(&setup.token),
                        &id,
                    ),
                    workspace_failed,
                )
                .await?;
                (id, Some(ws))
            }
            None => (self.job.job_id.clone(), None),
        };
        let subtask = concern.map_or_else(|| "review".to_owned(), |concern| concern.to_string());
        let workspace = isolated.as_ref().unwrap_or(&setup.workspace);
        let prompt = build_review_prompt(
            (self.params, self.job.round),
            &setup.anchor,
            PromptContext {
                context: inputs.context,
                performance: inputs.performance.map(PerformanceCapture::prompt),
            },
            inputs.task,
            concern,
        )
        .with_tracked_files(inputs.tracked_files.as_ref());
        let request = self.svc.backend_request(
            (self.track, id, Question::Review),
            &workspace.path,
            (prompt, None),
            (
                inputs.credentials.clone(),
                self.telemetry.invocation(&subtask),
            ),
        );
        self.svc
            .execute_backend(request, cancel)
            .await
            .map_err(|error| map_backend_failure(error, cancel))
    }
}

impl ReviewerService {
    pub(super) async fn review_tracked_files(
        &self,
        track: ReviewTrack<'_>,
        workspace: &ProvisionedJobWorkspace,
        cancel: &mut watch::Receiver<Option<String>>,
    ) -> Result<Option<TrackedFiles>, JobFailure> {
        if track.profile.backend != HarnessKind::Agy {
            return Ok(None);
        }
        run_cancellable(
            cancel,
            self.workspaces
                .list_tracked_files(&workspace.mirror_path, &workspace.head_sha),
            workspace_failed,
        )
        .await
        .map(Some)
        .or_else(|failure| {
            if failure.code != ERR_WORKSPACE_ERROR {
                return Err(failure);
            }
            tracing::warn!(repo = track.key.repo, head = %workspace.head_sha, error = %failure.message, "could not list tracked reviewer files");
            Ok(None)
        })
    }

    pub(super) fn backend_request(
        &self,
        (track, job_id, kind): (ReviewTrack<'_>, String, Question),
        workspace_dir: &Path,
        (blocks, resume_session_id): (Blocks<'_>, Option<String>),
        (credential_env, transcript): (HashMap<String, SecretString>, TranscriptScope),
    ) -> ReviewBackendRequest {
        ReviewBackendRequest {
            repo: track.key.repo.to_owned(),
            job_id,
            kind,
            workspace_dir: workspace_dir.to_owned(),
            reviewer_home: self.config.reviewer_home.clone(),
            state_dir: self.config.state_dir.clone(),
            prompt: blocks.finish(track.profile.backend),
            backend: track.profile.backend,
            model: track.profile.model.clone(),
            effort: track.profile.effort,
            backend_command: self
                .config
                .backend_command
                .as_ref()
                .filter(|_| {
                    track.is_primary() && track.profile.backend == self.config.command_backend
                })
                .cloned(),
            resume_session_id,
            credential_env,
            timeout: Duration::from_secs(self.config.backend_timeout_secs),
            transcript,
        }
    }
}

fn mismatch(reason: &str) -> JobFailure {
    JobFailure::failed(
        ERR_SCOPE_MISMATCH,
        format!("{reason}; start a review with scope `full` in this loop"),
    )
}

pub(super) fn workspace_failed(error: WorkspaceError) -> JobFailure {
    JobFailure::failed(ERR_WORKSPACE_ERROR, error.to_string())
}
