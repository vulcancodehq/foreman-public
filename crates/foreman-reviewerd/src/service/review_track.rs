use std::collections::HashMap;
use std::fmt::Display;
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
use crate::backend::{Question, ReviewBackendOutput, ReviewBackendRequest, ReviewerAnswer};
use crate::comparison::JobComparisonAnchor;
use crate::config::{ReviewMode, ReviewerConfig, ReviewerProfile};
use crate::context::ReviewContext;
use crate::history::render_history;
use crate::performance::PerformanceCapture;
use crate::prompt::{
    Blocks, ChangedRange, EarlierRounds, MAX_RANGE_BYTES, MAX_REBASE_DIFF_BYTES, PromptContext,
    ReviewTask, build_review_prompt,
};
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_INCOMPLETE_REVIEW, ERR_INTERNAL, ERR_SCOPE_MISMATCH, ERR_WORKSPACE_ERROR,
    ReviewParams,
};
use crate::split::{Concern, ModeSelection, ReviewStrategy};
use crate::store::{
    AdmittedReviewJob, LoopHistory, PRIMARY_REVIEWER, ReviewScope, ReviewTrackKey, ReviewVerdict,
    ShadowTriageRecord,
};
use crate::triage::{ShadowTriageAssessment, ShadowTriageInput};
use crate::workspace::{
    ChangedPaths, DEFAULT_GIT_DIFF_TIMEOUT, DEFAULT_MAX_DIFF_BYTES, DiffSummary,
    ProvisionedJobWorkspace, TrackedFiles, WorkspaceError,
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
    pub workflow_checklist: bool,
}

pub(super) struct ReviewMaterials<'a> {
    pub prepared: &'a PreparedReview,
    pub context: &'a ReviewContext,
    pub task: &'a ReviewTask<'a>,
    pub tracked_files: Option<TrackedFiles>,
    pub credentials: HashMap<String, SecretString>,
    pub performance: Option<&'a PerformanceCapture>,
}

impl ReviewMaterials<'_> {
    pub(super) fn prompt_context(&self) -> PromptContext<'_> {
        PromptContext {
            context: self.context,
            performance: self.performance.map(PerformanceCapture::prompt),
            workflow_checklist: self.prepared.workflow_checklist,
        }
    }
}

fn assess(
    changed: &ChangedPaths,
    docs_only: bool,
    changed_lines: u64,
    labels: &[String],
) -> ShadowTriageAssessment {
    ShadowTriageAssessment::assess(&ShadowTriageInput {
        paths: &changed.paths,
        paths_truncated: changed.truncated,
        docs_only,
        changed_lines,
        labels,
    })
}

/// Without an assessment, `auto` selects as if the PR had no risk floors.
fn first_mode(
    config: &ReviewerConfig,
    assessment: Option<&ShadowTriageAssessment>,
    labels: &[String],
    docs_only: bool,
    lines: u64,
) -> ModeSelection {
    let risk_floors = assessment
        .filter(|_| config.auto_split_risk_floors)
        .map_or(&[][..], ShadowTriageAssessment::split_floors);
    ModeSelection::select(
        (config.review_mode, config.split_min_lines),
        labels,
        risk_floors,
        docs_only,
        lines,
    )
}

/// The mode of a review that does not select one. A forced mode never yields to a stale review,
/// which can predate a change of the configuration.
fn reused_mode(
    review_mode: ReviewMode,
    (scope, has_earlier): (ReviewScope, bool),
    stale: Option<&(ReviewScope, ModeSelection)>,
    lines: u64,
) -> Option<ModeSelection> {
    let auto = review_mode == ReviewMode::Auto;
    let first = match scope {
        ReviewScope::Full => !has_earlier,
        ReviewScope::NewLoop => !auto,
        _ => false,
    };
    if !first {
        return Some(ModeSelection::later_review(lines));
    }
    stale
        .filter(|(prior, _)| auto && *prior == scope)
        .map(|(_, mode)| mode.clone())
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
        let workflow_checklist = self.start_check_run(run, &anchor).await?;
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
            workflow_checklist,
        })
    }

    /// Returns whether the comparison needs the workflow checklist.
    async fn start_check_run(
        &self,
        run: &JobRun,
        anchor: &JobComparisonAnchor,
    ) -> Result<bool, JobFailure> {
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
        let (policy, check) = svc
            .ensure_panel_check_started(&panel, self.track.key.reviewer_id, &cause)
            .await?;
        let workflow_checklist = policy.mode.workflow_checklist;
        let Some(id) = check else {
            return Ok(workflow_checklist);
        };
        let _ = run.check_run_id.set(id);
        let recorded = svc
            .store
            .record_check_run_id(job_id, id, svc.clock.now_unix())
            .await;
        if !matches!(recorded, Ok(true)) {
            tracing::warn!(%job_id, check_run_id = id, ?recorded, "could not record the Pair review check");
        }
        Ok(workflow_checklist)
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
            ..
        } = setup;
        let (base, head) = (&anchor.merge_base_sha, &anchor.head_sha);
        let lines = self
            .svc
            .workspaces
            .changed_lines(&workspace.mirror_path, base, head)
            .await
            .map_err(workspace_failed)?;
        let earlier = self.earlier_rounds(setup, open_findings).await?;
        let scope = self.params.scope;
        let reused = reused_mode(
            self.svc.config.review_mode,
            (scope, earlier.is_some()),
            history.stale_review.as_ref(),
            lines,
        );
        let docs_only = self
            .svc
            .workspaces
            .docs_only(&workspace.mirror_path, base, head)
            .await;
        let (mode, assessment) = self.select_mode(setup, lines, reused, docs_only).await?;
        let diff = self
            .diff(setup, (base, head), DEFAULT_MAX_DIFF_BYTES)
            .await?;
        if let Some(assessment) = assessment {
            self.record_triage(setup, mode.mode, assessment).await;
        }
        Ok(ReviewTask::Whole {
            diff,
            earlier,
            mode,
            changed_lines: lines,
        })
    }

    /// `reused` is the mode that a later review or a stale retry already has. Only a first review needs
    /// `docs_only`; any other lookup failure leaves the PR without an assessment.
    async fn select_mode(
        &self,
        setup: &PreparedReview,
        lines: u64,
        reused: Option<ModeSelection>,
        docs_only: Result<bool, WorkspaceError>,
    ) -> Result<(ModeSelection, Option<ShadowTriageAssessment>), JobFailure> {
        let (mode, assessment) = match (reused, docs_only) {
            (Some(mode), Err(error)) => {
                self.warn_unassessed(&error);
                (mode, None)
            }
            (reused, docs_only) => {
                let docs_only = docs_only.map_err(workspace_failed)?;
                let labels = &setup.labels;
                let (base, head) = (&setup.anchor.merge_base_sha, &setup.anchor.head_sha);
                let changed = self
                    .svc
                    .workspaces
                    .changed_paths(&setup.workspace.mirror_path, base, head)
                    .await;
                let assessment = match changed {
                    Ok(changed) => Some(assess(&changed, docs_only, lines, labels)),
                    Err(error) => {
                        self.warn_unassessed(&error);
                        None
                    }
                };
                let mode = reused.unwrap_or_else(|| {
                    let config = &self.svc.config;
                    first_mode(config, assessment.as_ref(), labels, docs_only, lines)
                });
                (mode, assessment)
            }
        };
        self.log_selection(setup, lines, &mode, assessment.as_ref());
        Ok((mode, assessment))
    }

    fn warn_unassessed(&self, reason: &dyn Display) {
        tracing::warn!(
            job_id = %self.job.job_id,
            loop_id = %self.job.loop_id,
            %reason,
            "risk floors cannot select the review mode"
        );
    }

    async fn record_triage(
        &self,
        setup: &PreparedReview,
        live_strategy: ReviewStrategy,
        assessment: ShadowTriageAssessment,
    ) {
        let record = ShadowTriageRecord {
            repo: self.params.repo.clone(),
            pr_number: self.params.pr,
            head_sha: setup.anchor.head_sha.clone(),
            merge_base_sha: setup.anchor.merge_base_sha.clone(),
            job_id: self.job.job_id.clone(),
            scope: self.params.scope,
            live_strategy,
            assessment,
            recorded_at: self.svc.clock.now_unix(),
        };
        if let Err(error) = self.svc.store.record_shadow_triage(&record).await {
            tracing::warn!(job_id = %record.job_id, %error, "could not record shadow triage");
        }
    }

    fn log_selection(
        &self,
        setup: &PreparedReview,
        changed_lines: u64,
        mode: &ModeSelection,
        assessment: Option<&ShadowTriageAssessment>,
    ) {
        if assessment.is_some_and(|a| a.paths_truncated) {
            self.warn_unassessed(&"the list of changed paths is incomplete");
        }
        let selected_by: &str = (&mode.by).into();
        let risk_floors: Vec<_> = assessment
            .iter()
            .flat_map(|a| &a.risk_floors)
            .map(|floor| floor.as_str())
            .collect();
        tracing::info!(
            target: "foreman_reviewerd::triage",
            repo = %self.params.repo,
            pr = self.params.pr,
            loop_id = %self.job.loop_id,
            job_id = %self.job.job_id,
            head_sha = %setup.anchor.head_sha,
            scope = self.params.scope.as_str(),
            live_strategy = mode.mode.as_str(),
            selected_by,
            assessment_unavailable = assessment.is_none().then_some(true),
            shadow_tier = assessment.map(|a| a.tier.as_str()),
            recommended_arm = assessment.map(|a| a.recommended_arm.as_str()),
            ?risk_floors,
            risk_floors_count = risk_floors.len(),
            changed_files_count = assessment.map(|a| a.changed_files_count),
            changed_lines,
            paths_truncated = assessment.map(|a| a.paths_truncated),
            "shadow triage"
        );
    }

    async fn earlier_rounds<'a>(
        &self,
        setup: &'a PreparedReview,
        open_findings: usize,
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
        let range = if history.latest_is_lost
            || latest.merge_base_sha != anchor.merge_base_sha
            || latest.base_ref_name != anchor.base_ref_name
        {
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
            inputs.prompt_context(),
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
        let output = self
            .svc
            .execute_backend(request, cancel)
            .await
            .map_err(|error| map_backend_failure(error, cancel))?;
        check_review_answer(&output.answer)?;
        Ok(output)
    }
}

/// A model that refuses to review reports nothing and does not approve.
fn check_review_answer(answer: &ReviewerAnswer) -> Result<(), JobFailure> {
    match answer {
        ReviewerAnswer::Review {
            verdict,
            findings,
            resolutions,
            ..
        } if findings.is_empty()
            && resolutions.is_empty()
            && *verdict != ReviewVerdict::Approve =>
        {
            Err(JobFailure::failed(
                ERR_INCOMPLETE_REVIEW,
                format!(
                    "the reviewer answered `{}` without a finding or a resolution",
                    verdict.as_str()
                ),
            ))
        }
        _ => Ok(()),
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use foreman_test_support::TestGitRepo;

    use super::*;
    use crate::backend::OsReviewBackend;
    use crate::broker::UnixReviewerBrokerClient;
    use crate::config::{PairConfigLayer, ReviewerEffort};

    #[test]
    fn unknown_changed_paths_leave_auto_to_its_other_rules() {
        let system = serde_json::json!({ "review_mode": "auto", "split_min_lines": 600 });
        let layer: PairConfigLayer = serde_json::from_value(system).unwrap();
        let config = ReviewerConfig::from_layers(layer, None, Path::new("/reviewer")).unwrap();
        let listed = |truncated| {
            let paths = vec!["contract/CONTRACT.md".to_owned()];
            Some(ChangedPaths { paths, truncated })
        };
        for (changed, docs_only, lines, by, split) in [
            (listed(false), true, 20, "risk_floor", true),
            (listed(true), true, 20, "docs", false),
            (listed(true), false, 599, "lines", false),
            (listed(true), false, 600, "lines", true),
            (None, true, 20, "docs", false),
            (None, false, 599, "lines", false),
            (None, false, 600, "lines", true),
        ] {
            let assessment = changed.map(|changed| assess(&changed, docs_only, lines, &[]));
            let mode = first_mode(&config, assessment.as_ref(), &[], docs_only, lines);
            let selected: &str = (&mode.by).into();
            assert_eq!(selected, by, "{lines} lines");
            assert_eq!(mode.mode.as_str() == "split", split, "{lines} lines");
        }
    }

    #[test]
    fn only_auto_reuses_the_mode_of_a_stale_review() {
        use ReviewMode::{Auto, Single, Split};
        use ReviewScope::{FollowUp, Full, NewLoop};
        let stale = ModeSelection {
            mode: ReviewStrategy::Single,
            by: crate::split::SelectedBy::Docs,
            lines: 2,
        };
        let later = ModeSelection::later_review(4);
        for (review_mode, scope, has_earlier, expected) in [
            (Auto, Full, false, Some(&stale)),
            (Auto, Full, true, Some(&later)),
            (Auto, NewLoop, false, Some(&later)),
            (Split, Full, false, None),
            (Split, NewLoop, false, None),
            (Single, NewLoop, false, None),
            (Split, FollowUp, true, Some(&later)),
        ] {
            let prior = (scope, stale.clone());
            let reused = reused_mode(review_mode, (scope, has_earlier), Some(&prior), 4);
            assert_eq!(reused.as_ref(), expected, "{review_mode:?} {scope:?}");
        }
    }

    #[derive(Clone, Default)]
    struct TriageLog(Arc<Mutex<Vec<HashMap<String, String>>>>);

    struct EventFields(HashMap<String, String>);

    impl tracing::field::Visit for EventFields {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl TriageLog {
        fn take(&self) -> Vec<[Option<String>; 6]> {
            let events = std::mem::take(&mut *self.0.lock().unwrap());
            let fields = [
                "job_id",
                "loop_id",
                "live_strategy",
                "selected_by",
                "risk_floors",
                "assessment_unavailable",
            ];
            events
                .iter()
                .map(|event| fields.map(|name| event.get(name).cloned()))
                .collect()
        }
    }

    impl tracing::Subscriber for TriageLog {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == "foreman_reviewerd::triage"
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if self.enabled(event.metadata()) {
                let mut fields = EventFields(HashMap::new());
                event.record(&mut fields);
                self.0.lock().unwrap().push(fields.0);
            }
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn service(home: &Path, git_base_url: &url::Url) -> ReviewerService {
        let system = serde_json::json!({
            "review_mode": "auto", "split_min_lines": 600,
            "api_base_url": "https://api.invalid", "git_base_url": git_base_url.as_str(),
        });
        let layer = serde_json::from_value(system).unwrap();
        let config = ReviewerConfig::from_layers(layer, None, home).unwrap();
        let broker = UnixReviewerBrokerClient::new(home.join("broker.sock"));
        let backend = OsReviewBackend::new(Duration::ZERO);
        ReviewerService::with_system_defaults(config, Arc::new(broker), Arc::new(backend)).unwrap()
    }

    async fn prepared(
        svc: &ReviewerService,
        slug: &RepoSlug,
        head: &str,
        base: &str,
    ) -> PreparedReview {
        let workspace = svc
            .workspaces
            .prepare_job_workspace((slug, 5), (head, base), None, "job")
            .await
            .unwrap();
        PreparedReview {
            anchor: JobComparisonAnchor {
                head_sha: workspace.head_sha.clone(),
                base_sha: workspace.base_sha.clone(),
                base_ref_name: "main".to_owned(),
                merge_base_sha: workspace.merge_base_sha.clone(),
            },
            workspace,
            history: LoopHistory::default(),
            token: SecretString::from(""),
            labels: Vec::new(),
            workflow_checklist: false,
        }
    }

    #[tokio::test]
    async fn every_selection_is_logged_but_only_an_assessment_is_stored() {
        let log = TriageLog::default();
        // With one dispatcher, tracing caches a callsite's interest from whichever thread reaches it first.
        let _second = tracing::Dispatch::new(TriageLog::default());
        let _logging = tracing::subscriber::set_default(log.clone());
        for (file, by, strategy, floors) in [
            ("feature.txt", "lines", "single", "[]"),
            ("contract/a.md", "risk_floor", "split", r#"["contract"]"#),
        ] {
            let (repo, base, head) = TestGitRepo::with_pr_branch(
                "acme",
                "loop",
                "next",
                &[("a", b"a")],
                &[(file, b"b\n")],
            );
            let home = tempfile::tempdir().unwrap();
            let svc = service(home.path(), &repo.git_base_url);
            let slug = RepoSlug::parse("acme/loop").unwrap();
            let mut setup = prepared(&svc, &slug, &head, &base).await;
            let params = serde_json::json!({
                "repo": "acme/loop", "pr": 5, "head_sha": head, "base_sha": base, "base_ref_name": "main"
            });
            let params: ReviewParams = serde_json::from_value(params).unwrap();
            let profile = ReviewerProfile {
                reviewer_id: PRIMARY_REVIEWER.to_owned(),
                backend: HarnessKind::Codex,
                model: "gpt-6.2-sol".to_owned(),
                effort: ReviewerEffort::High,
            };
            let job = AdmittedReviewJob {
                job_id: "job".to_owned(),
                loop_id: "loop".to_owned(),
                round: 1,
                origin: None,
            };
            let run = ReviewRun {
                svc: &svc,
                job: &job,
                params: &params,
                slug: &slug,
                track: ReviewTrack::new(&profile, "acme/loop", 5),
                telemetry: &svc.job_telemetry("job"),
            };
            let select = async |setup: &PreparedReview, reused, docs_only| {
                let selected = run.select_mode(setup, 1, reused, docs_only).await;
                if let Ok((mode, Some(assessment))) = selected {
                    run.record_triage(setup, mode.mode, assessment).await;
                    return true;
                }
                selected.is_ok()
            };
            let stored = async || {
                let rows = svc.store.list_shadow_triage("acme/loop", 5).await;
                rows.unwrap().len()
            };
            let event = |by: &str, strategy: &str, floors: &str, unavailable: Option<&str>| {
                let [by, strategy, floors] = [by, strategy, floors].map(|v| Some(v.to_owned()));
                let unavailable = unavailable.map(str::to_owned);
                [
                    Some("job".to_owned()),
                    Some("loop".to_owned()),
                    strategy,
                    by,
                    floors,
                    unavailable,
                ]
            };

            let mirror =
                std::mem::replace(&mut setup.workspace.mirror_path, home.path().join("gone"));
            let docs_only = async || {
                let gone = &setup.workspace.mirror_path;
                svc.workspaces.docs_only(gone, &base, &head).await
            };
            let stale = ModeSelection::select((ReviewMode::Split, None), &[], &[], false, 1);
            let later = ModeSelection::later_review(1);
            assert!(select(&setup, None, Ok(false)).await);
            assert!(select(&setup, Some(later.clone()), Ok(false)).await);
            assert!(select(&setup, Some(later), docs_only().await).await);
            assert!(select(&setup, Some(stale), docs_only().await).await);
            assert!(!select(&setup, None, docs_only().await).await);
            assert_eq!(
                log.take(),
                [
                    event("lines", "single", "[]", Some("true")),
                    event("later_review", "single", "[]", Some("true")),
                    event("later_review", "single", "[]", Some("true")),
                    event("config", "split", "[]", Some("true")),
                ]
            );
            assert_eq!(stored().await, 0);

            setup.workspace.mirror_path = mirror;
            assert!(select(&setup, None, Ok(false)).await);
            assert_eq!(log.take(), [event(by, strategy, floors, None)]);
            assert_eq!(stored().await, 1);
        }
    }
}
