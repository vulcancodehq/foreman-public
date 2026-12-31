//! Owns the `Pair review` check of every head. One check run says what all required reviewers decided
//! together about the comparison that the PR has, and only this module writes it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use foreman_git::{ConflictCandidate, RepoSlug};
use foreman_github::GitHubError;
use foreman_protocol::RpcError;
use foreman_store::StoreResult;
use secrecy::SecretString;

use super::ReviewerService;
use super::github_ops::{
    CheckOutput, CheckWrite, MAX_GITHUB_TEXT_BYTES, clip, incomplete_job_details,
};
use super::job_lifecycle::{JobFailure, store_failed};
use super::review_track::workspace_failed;
use crate::comparison::{JobComparisonAnchor, PrComparisonSnapshot};
use crate::panel_authority::{
    AggregateDecision, PanelHeadAnchor, PanelPolicySnapshot, TrackHeadStatus,
    touches_workflow_policy_files,
};
use crate::performance::{MARKER_OVERFLOW_PREFIX, escape_check_note};
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_ROLES_FILE,
    ERR_WORKSPACE_ERROR,
};
use crate::store::{
    JobKind, JobState, PRIMARY_REVIEWER, PanelHeadRecord, ReviewJobRecord, ReviewTrackKey,
};

/// Startup waits this long for one check before it leaves the check to the next job or restart.
const RECOVERY_WAIT: Duration = Duration::from_secs(10);

/// Comparisons of one head share a lock, because the newest check run of a commit outranks the others.
type HeadKey = (String, u64, String);
pub(super) type PanelLocks = Mutex<HashMap<HeadKey, Weak<tokio::sync::Mutex<()>>>>;
type TrackStatuses = BTreeMap<String, TrackHeadStatus>;

/// The job that a check write follows.
#[derive(Default)]
pub(super) struct CheckCause<'a> {
    pub job_id: Option<&'a str>,
    pub note: String,
    /// The caller has just seen that the PR still compares as the panel does.
    pub compared: bool,
}

impl JobComparisonAnchor {
    pub(super) fn panel(&self, repo: &str, pr_number: u64) -> PanelHeadAnchor {
        PanelHeadAnchor {
            repo: repo.to_ascii_lowercase(),
            pr_number,
            head_sha: self.head_sha.to_ascii_lowercase(),
            merge_base_sha: self.merge_base_sha.to_ascii_lowercase(),
        }
    }
}

impl ReviewerService {
    /// What the comparison requires under the policy in force. It fails while the changed files that
    /// select a configured `workflow_panel` are not all known.
    pub(super) async fn comparison_policy(
        &self,
        anchor: &PanelHeadAnchor,
        token: Option<&SecretString>,
    ) -> Result<PanelPolicySnapshot, JobFailure> {
        let config = &self.config;
        let primary = config
            .select_reviewer(None)
            .map_err(|issue| JobFailure::failed(ERR_ROLES_FILE, issue.message))?;
        let slug = RepoSlug::parse(&anchor.repo)
            .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?;
        let mirror = self
            .workspaces
            .ensure_commit_in_mirror(&slug, anchor.pr_number, &anchor.head_sha, token)
            .await
            .map_err(workspace_failed)?;
        let changed = self
            .workspaces
            .changed_paths(&mirror, &anchor.merge_base_sha, &anchor.head_sha)
            .await
            .map_err(workspace_failed)?;
        if changed.truncated && !config.workflow_panel.is_empty() {
            let reason =
                "the list of changed files is incomplete, so the required reviewers are undecided";
            return Err(JobFailure::failed(ERR_WORKSPACE_ERROR, reason.to_owned()));
        }
        let workflow_files = changed.truncated || touches_workflow_policy_files(&changed.paths);
        let policy = PanelPolicySnapshot::from_profiles(
            &primary,
            config.required_secondaries(workflow_files),
            config.review_mode,
            config.split_min_lines,
        );
        Ok(if workflow_files {
            policy.with_workflow_checklist()
        } else {
            policy
        })
    }

    async fn lock_head(&self, anchor: &PanelHeadAnchor) -> tokio::sync::OwnedMutexGuard<()> {
        let key = (
            anchor.repo.to_ascii_lowercase(),
            anchor.pr_number,
            anchor.head_sha.to_ascii_lowercase(),
        );
        let lock = {
            let mut locks = self.panel_locks.lock().unwrap_or_else(|p| p.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            let entry = locks.entry(key).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lock = Arc::default();
                *entry = Arc::downgrade(&lock);
                lock
            })
        };
        lock.lock_owned().await
    }

    /// Refuses a reviewer that the PR does not require now, before a job of theirs is admitted. Only one
    /// that is not in both panels needs the comparison.
    pub(super) async fn require_eligible(
        &self,
        slug: &RepoSlug,
        key: ReviewTrackKey<'_>,
    ) -> Result<(), RpcError> {
        let listed = |workflow_files| {
            let mut panel = self.config.required_secondaries(workflow_files).iter();
            panel.any(|profile| profile.reviewer_id == key.reviewer_id)
        };
        if key.reviewer_id == PRIMARY_REVIEWER || (listed(false) && listed(true)) {
            return Ok(());
        }
        let token = self.broker.reviewer_token(key.repo).await;
        let token = token
            .map_err(|error| RpcError::new(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        let checked = async {
            let live = self
                .fetch_pr_comparison(&token, key.repo, key.pr_number)
                .await?;
            let (_, policy) = self.policy_of(slug, &live, Some(&token)).await?;
            ensure_required(&policy, key.reviewer_id)
        };
        let checked: Result<(), JobFailure> = checked.await;
        checked.map_err(|failure| RpcError::new(failure.code, failure.message))
    }

    /// The panel that `compared` belongs to, and what it requires.
    pub(super) async fn policy_of(
        &self,
        slug: &RepoSlug,
        compared: &PrComparisonSnapshot,
        token: Option<&SecretString>,
    ) -> Result<(PanelHeadAnchor, PanelPolicySnapshot), JobFailure> {
        let merge_base = self.merge_base(slug, compared, token).await?;
        let merge_base_sha = merge_base.ok_or_else(|| {
            let reason = "the PR has no common commit with its base";
            JobFailure::failed(ERR_WORKSPACE_ERROR, reason.to_owned())
        })?;
        let anchor = JobComparisonAnchor {
            head_sha: compared.head_sha.clone(),
            base_sha: compared.base_sha.clone(),
            base_ref_name: compared.base_ref_name.clone(),
            merge_base_sha,
        }
        .panel(&compared.repo, compared.pr_number);
        let policy = self.comparison_policy(&anchor, token).await?;
        Ok((anchor, policy))
    }

    /// Records what the comparison requires now, before a job adds to it.
    pub(super) async fn require_panel(
        &self,
        anchor: &PanelHeadAnchor,
        reviewer_id: &str,
    ) -> Result<(), JobFailure> {
        let _held = self.lock_head(anchor).await;
        self.upsert_panel(anchor, reviewer_id).await.map(|_| ())
    }

    async fn upsert_panel(
        &self,
        anchor: &PanelHeadAnchor,
        reviewer_id: &str,
    ) -> Result<PanelPolicySnapshot, JobFailure> {
        let policy = self.comparison_policy(anchor, None).await?;
        ensure_required(&policy, reviewer_id)?;
        self.store
            .upsert_panel_head(anchor, &policy, self.clock.now_unix())
            .await
            .map_err(store_failed)?;
        Ok(policy)
    }

    /// Opens the comparison's check for a running review, or reopens the one it has. A review goes on
    /// without a check that GitHub refused, because the outcome is published again when it ends.
    pub(super) async fn ensure_panel_check_started(
        &self,
        anchor: &PanelHeadAnchor,
        reviewer_id: &str,
        cause: &CheckCause<'_>,
    ) -> Result<(PanelPolicySnapshot, Option<u64>), JobFailure> {
        let _held = self.lock_head(anchor).await;
        let policy = self.upsert_panel(anchor, reviewer_id).await?;
        let started = self.reconcile_held(anchor, cause).await;
        let check = started.unwrap_or_else(|error| {
            tracing::warn!(job_id = cause.job_id, error = %error.message, "could not start the Pair review check");
            None
        });
        Ok((policy, check))
    }

    /// Makes the check show what the required reviewers say now. Returns the check run, or `None` when
    /// the comparison has no panel.
    async fn reconcile_panel_check(
        &self,
        anchor: &PanelHeadAnchor,
        cause: &CheckCause<'_>,
    ) -> Result<Option<u64>, JobFailure> {
        let _held = self.lock_head(anchor).await;
        self.reconcile_held(anchor, cause).await
    }

    async fn reconcile_held(
        &self,
        anchor: &PanelHeadAnchor,
        cause: &CheckCause<'_>,
    ) -> Result<Option<u64>, JobFailure> {
        let now = self.clock.now_unix();
        let Some((record, decision)) = self
            .store
            .recompute_and_persist_panel_state(anchor, now)
            .await
            .map_err(store_failed)?
        else {
            return Ok(None);
        };
        if record.published_state == Some(record.aggregate_state) {
            return Ok(record.check_run_id);
        }
        self.write_panel_check(&record, &decision, cause)
            .await
            .map(Some)
    }

    async fn write_panel_check(
        &self,
        record: &PanelHeadRecord,
        decision: &AggregateDecision,
        cause: &CheckCause<'_>,
    ) -> Result<u64, JobFailure> {
        let (anchor, now) = (&record.anchor, self.clock.now_unix());
        let statuses = self
            .store
            .summarize_panel_tracks(anchor)
            .await
            .map_err(store_failed)?;
        let token = self
            .broker
            .reviewer_token(&anchor.repo)
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        if *decision == AggregateDecision::Approved {
            self.confirm_panel_approval(&token, record, &statuses)
                .await?;
        } else if !cause.compared && may_create_check(record, decision) {
            self.confirm_current(&token, anchor).await?;
        }
        let markers = if *decision == AggregateDecision::Approved {
            self.store
                .panel_performance_record(anchor)
                .await
                .map_err(store_failed)?
                .as_ref()
                .map(crate::performance::format_check_markers)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let (title, summary, text) = describe(record, (decision, &statuses), &cause.note, &markers);
        let check = CheckWrite {
            conclusion: decision.github_check_conclusion(),
            output: CheckOutput {
                title,
                summary: &summary,
                text: &text,
            },
        };
        let updated_run = match record.check_run_id {
            Some(id) => {
                let updated = self.update_check(&token, (&anchor.repo, id), &check).await;
                updated.map_err(github_failed)?.then_some(id)
            }
            None => None,
        };
        let written = match updated_run {
            Some(id) => id,
            None => {
                self.open_check_run(&token, anchor, cause.job_id, &check)
                    .await?
            }
        };
        let marked = self
            .store
            .mark_panel_published(
                anchor,
                (&record.policy.policy_rev, record.state_rev),
                (record.aggregate_state, written),
                now,
            )
            .await
            .map_err(store_failed)?;
        if !marked {
            let reason = "the panel changed while its check was written";
            return Err(JobFailure::stale(reason.to_owned()));
        }
        Ok(written)
    }

    /// Opens a run, which outranks every earlier one of the head. The comparisons give up theirs first,
    /// so that none can still own an outranked run if the new one is never stored.
    async fn open_check_run(
        &self,
        token: &SecretString,
        anchor: &PanelHeadAnchor,
        job_id: Option<&str>,
        check: &CheckWrite<'_>,
    ) -> Result<u64, JobFailure> {
        let cleared = self.store.clear_head_check_runs(anchor);
        cleared.await.map_err(store_failed)?;
        let id = self
            .create_check(token, (&anchor.repo, &anchor.head_sha), job_id, check)
            .await
            .map_err(github_failed)?;
        let now = self.clock.now_unix();
        let owned = self.store.own_panel_check_run(anchor, id, now);
        if owned.await.map_err(store_failed)? {
            return Ok(id);
        }
        let reason = "the head owns another check run";
        Err(JobFailure::stale(reason.to_owned()))
    }

    /// An approval is published only for the policy in force and for a PR that still compares as every
    /// reviewer saw it.
    async fn confirm_panel_approval(
        &self,
        token: &SecretString,
        record: &PanelHeadRecord,
        statuses: &TrackStatuses,
    ) -> Result<(), JobFailure> {
        let policy = self.comparison_policy(&record.anchor, Some(token)).await?;
        if policy.policy_rev != record.policy.policy_rev {
            return Err(JobFailure::stale("the review policy changed".to_owned()));
        }
        let anchor = &record.anchor;
        let slug = RepoSlug::parse(&anchor.repo)
            .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?;
        let comparisons = approved_comparisons(record, statuses)
            .ok_or_else(|| JobFailure::stale("another review started".to_owned()))?;
        for (base_sha, base_ref_name) in comparisons {
            let mirror = self
                .workspaces
                .ensure_commit_in_mirror(&slug, anchor.pr_number, base_sha, Some(token))
                .await
                .map_err(workspace_failed)?;
            let compared = comparison(anchor, base_sha, base_ref_name);
            self.confirm_current_comparison(token, (&slug, anchor.pr_number), (&mirror, &compared))
                .await?;
        }
        Ok(())
    }

    /// A new run outranks every other one on the head, so it may only show the comparison that the PR
    /// has now.
    async fn confirm_current(
        &self,
        token: &SecretString,
        anchor: &PanelHeadAnchor,
    ) -> Result<(), JobFailure> {
        let pull = (anchor.repo.as_str(), anchor.pr_number);
        let current = self.current_panel(token, pull, std::slice::from_ref(anchor));
        if current.await?.is_some() {
            return Ok(());
        }
        let reason = "the PR no longer has the reviewed comparison";
        Err(JobFailure::stale(reason.to_owned()))
    }

    /// The one of `panels` that the PR compares as on GitHub now.
    async fn current_panel<'a>(
        &self,
        token: &SecretString,
        (repo, pr): (&str, u64),
        panels: &'a [PanelHeadAnchor],
    ) -> Result<Option<&'a PanelHeadAnchor>, JobFailure> {
        let live = self.fetch_pr_comparison(token, repo, pr).await?;
        if panels.iter().all(|at| at.head_sha != live.head_sha) {
            return Ok(None);
        }
        let slug = RepoSlug::parse(repo)
            .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?;
        let merge_base = self.merge_base(&slug, &live, Some(token)).await?;
        Ok(panels.iter().find(|at| {
            at.head_sha == live.head_sha && Some(&at.merge_base_sha) == merge_base.as_ref()
        }))
    }

    pub(super) async fn merge_base(
        &self,
        slug: &RepoSlug,
        compared: &PrComparisonSnapshot,
        token: Option<&SecretString>,
    ) -> Result<Option<String>, JobFailure> {
        let (pr, base) = (compared.pr_number, compared.base_sha.clone());
        let mirror = self
            .workspaces
            .ensure_commit_in_mirror(slug, pr, &base, token)
            .await
            .map_err(workspace_failed)?;
        self.workspaces
            .ensure_commit_in_mirror(slug, pr, &compared.head_sha, token)
            .await
            .map_err(workspace_failed)?;
        let (oracle, head) = (self.oracle.clone(), compared.head_sha.clone());
        let checked = tokio::task::spawn_blocking(move || {
            oracle.check_one(&mirror, &base, &ConflictCandidate::new(pr, &head))
        });
        let checked = checked
            .await
            .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?
            .map_err(|error| workspace_failed(error.into()))?;
        Ok(checked.merge_base_sha)
    }

    /// Publishes what a finished job changed. It runs once the job's outcome is stored, because only a
    /// completed job approves.
    pub(super) async fn publish_job_outcome(&self, job_id: &str) {
        if let Err(error) = self.try_publish_job_outcome(job_id).await {
            tracing::warn!(%job_id, code = error.code, error = %error.message, "the Pair review check is left to the next job or restart");
        }
    }

    async fn try_publish_job_outcome(&self, job_id: &str) -> Result<(), JobFailure> {
        let found = self.job_with_panels(job_id).await.map_err(store_failed)?;
        let Some((job, anchors)) = found else {
            return Ok(());
        };
        let mut published = Ok(());
        for anchor in &anchors {
            published = published.and(self.publish_outcome_of(&job, anchor).await);
        }
        published
    }

    async fn publish_outcome_of(
        &self,
        job: &ReviewJobRecord,
        anchor: &PanelHeadAnchor,
    ) -> Result<(), JobFailure> {
        let cause = CheckCause {
            job_id: Some(&job.job_id),
            note: outcome_note(job),
            compared: false,
        };
        let check = self.reconcile_panel_check(anchor, &cause).await?;
        if let Some(id) = check.filter(|id| job.check_run_id != Some(*id)) {
            self.store
                .record_check_run_id(&job.job_id, id, self.clock.now_unix())
                .await
                .map_err(store_failed)?;
        }
        Ok(())
    }

    /// The panels that a job belongs to. One that ended before it had a merge base belongs to every
    /// panel of its head.
    async fn job_with_panels(
        &self,
        job_id: &str,
    ) -> StoreResult<Option<(ReviewJobRecord, Vec<PanelHeadAnchor>)>> {
        let Some(job) = self.store.get_job(job_id).await? else {
            return Ok(None);
        };
        let panels = self
            .store
            .panel_heads_for_head(&job.repo, job.pr_number, &job.head_sha)
            .await?;
        let anchors = panels
            .into_iter()
            .map(|panel| panel.anchor)
            .filter(|at| job.merge_base_sha.is_empty() || job.merge_base_sha == at.merge_base_sha)
            .collect();
        Ok(Some((job, anchors)))
    }

    /// Publishes the checks that do not show their panel's state. An orphan from before panels existed
    /// completes its own check.
    pub(super) async fn recover_panels(&self, orphans: &[String]) -> StoreResult<()> {
        self.fail_unrecorded_orphans(orphans).await?;
        for ((repo, pr), anchors) in self.lagging_panels().await? {
            let published = self.publish_lagging_check((&repo, pr), &anchors);
            let error = match tokio::time::timeout(RECOVERY_WAIT, published).await {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error.message,
                Err(elapsed) => elapsed.to_string(),
            };
            tracing::warn!(%repo, pr, %error, "could not reconcile the Pair review check");
        }
        Ok(())
    }

    async fn fail_unrecorded_orphans(&self, orphans: &[String]) -> StoreResult<()> {
        for job_id in orphans {
            if let Some((job, anchors)) = self.job_with_panels(job_id).await?
                && let Some(check_run_id) = job.check_run_id.filter(|_| anchors.is_empty())
            {
                self.fail_orphaned_check(&job, check_run_id).await;
            }
        }
        Ok(())
    }

    /// The panels of each PR whose check may be written again under the policy in force. An undecided
    /// one stays listed, because only a decided policy lets its approval be published.
    async fn lagging_panels(&self) -> StoreResult<BTreeMap<(String, u64), Vec<PanelHeadAnchor>>> {
        let mut lagging = BTreeMap::<_, Vec<_>>::new();
        for PanelHeadRecord {
            anchor, policy: of, ..
        } in self.store.list_unreconciled_panel_heads().await?
        {
            let policy = self.comparison_policy(&anchor, None);
            let policy = tokio::time::timeout(RECOVERY_WAIT, policy).await;
            if !matches!(policy, Ok(Ok(now)) if now.policy_rev != of.policy_rev) {
                let pull = (anchor.repo.clone(), anchor.pr_number);
                lagging.entry(pull).or_default().push(anchor);
            }
        }
        Ok(lagging)
    }

    /// Publishes the panel that the PR compares as now. The others are superseded and stay as they are.
    async fn publish_lagging_check(
        &self,
        (repo, pr): (&str, u64),
        anchors: &[PanelHeadAnchor],
    ) -> Result<(), JobFailure> {
        let token = self
            .broker
            .reviewer_token(repo)
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        let Some(anchor) = self.current_panel(&token, (repo, pr), anchors).await? else {
            return Ok(());
        };
        let cause = CheckCause {
            compared: true,
            ..CheckCause::default()
        };
        self.reconcile_panel_check(anchor, &cause).await.map(|_| ())
    }
}

fn ensure_required(policy: &PanelPolicySnapshot, reviewer_id: &str) -> Result<(), JobFailure> {
    if policy.requires(reviewer_id) {
        return Ok(());
    }
    let reason = format!("this comparison does not require reviewer {reviewer_id:?}");
    Err(JobFailure::failed(ERR_INVALID_PARAMS, reason))
}

fn github_failed(error: GitHubError) -> JobFailure {
    JobFailure::failed(ERR_GITHUB_ERROR, error.to_string())
}

/// GitHub does not reopen a completed run, so a write that keeps the check open may need a new one.
fn may_create_check(record: &PanelHeadRecord, decision: &AggregateDecision) -> bool {
    record.check_run_id.is_none() || decision.github_check_conclusion().is_none()
}

pub(super) fn comparison(
    anchor: &PanelHeadAnchor,
    base_sha: &str,
    base_ref_name: &str,
) -> JobComparisonAnchor {
    JobComparisonAnchor {
        head_sha: anchor.head_sha.clone(),
        base_sha: base_sha.to_owned(),
        base_ref_name: base_ref_name.to_owned(),
        merge_base_sha: anchor.merge_base_sha.clone(),
    }
}

/// The distinct bases, as SHA and branch, that the required reviewers approved against. `None` unless
/// all of them approved.
pub(super) fn approved_comparisons<'a>(
    record: &PanelHeadRecord,
    statuses: &'a TrackStatuses,
) -> Option<BTreeSet<(&'a str, &'a str)>> {
    let approved = |track: &crate::panel_authority::RequiredTrackSpec| match statuses
        .get(&track.reviewer_id)?
    {
        TrackHeadStatus::Approved {
            base_sha,
            base_ref_name,
            ..
        } => Some((base_sha.as_str(), base_ref_name.as_str())),
        _ => None,
    };
    record.policy.tracks.iter().map(approved).collect()
}

fn outcome_note(job: &ReviewJobRecord) -> String {
    let (reviewer, round) = (&job.reviewer_id, job.round);
    match (job.state, job.kind) {
        (JobState::Completed, JobKind::Discuss) => {
            format!("Reviewer `{reviewer}` finished a discussion of round {round}.")
        }
        (JobState::Completed, JobKind::Review) => format!(
            "Reviewer `{reviewer}`, round {round}:\n\n{}",
            job.summary.as_deref().unwrap_or_default()
        ),
        _ => format!(
            "Reviewer `{reviewer}`, round {round}: {}",
            incomplete_job_details(job)
        ),
    }
}

fn describe(
    record: &PanelHeadRecord,
    (decision, statuses): (&AggregateDecision, &TrackStatuses),
    note: &str,
    markers: &str,
) -> (&'static str, String, String) {
    describe_tracks(&record.policy.tracks, decision, statuses, note, markers)
}

fn describe_tracks(
    tracks: &[crate::panel_authority::RequiredTrackSpec],
    decision: &AggregateDecision,
    statuses: &TrackStatuses,
    note: &str,
    markers: &str,
) -> (&'static str, String, String) {
    let title = match decision {
        AggregateDecision::Approved => "Pair review: approved",
        AggregateDecision::ChangesRequested { .. } => "Pair review: changes requested",
        AggregateDecision::FailedClosed { .. } => "Pair review: failed",
        AggregateDecision::InProgress { .. } => "Pair review: in progress",
    };
    let mut header = format!("State: `{}`\n\n", decision.state().as_str());
    for track in tracks {
        let status = match statuses.get(&track.reviewer_id) {
            None | Some(TrackHeadStatus::Missing) => "pending".to_owned(),
            Some(TrackHeadStatus::Active { .. }) => "in progress".to_owned(),
            Some(TrackHeadStatus::Approved { round, .. }) => format!("approved in round {round}"),
            Some(TrackHeadStatus::ChangesRequested { round }) => {
                format!("requested changes in round {round}")
            }
            Some(TrackHeadStatus::CommentOnly { round }) => {
                format!("did not approve in round {round}")
            }
            Some(TrackHeadStatus::Failed { error_code, .. }) => match error_code {
                Some(code) => format!("failed (`{code}`)"),
                None => "failed: its last job is no valid evidence for this comparison".to_owned(),
            },
        };
        header.push_str(&format!("- `{}`: {status}\n", track.reviewer_id));
    }
    let lines: Vec<&str> = if matches!(decision, AggregateDecision::Approved) {
        markers.lines().collect()
    } else {
        Vec::new()
    };
    let summary_budget = MAX_GITHUB_TEXT_BYTES.saturating_sub(header.len() + 1);
    let summary_count = fit_marker_lines(&lines, summary_budget);
    let markers_block = if summary_count == 0 {
        String::new()
    } else {
        format!("\n{}", lines[..summary_count].join("\n"))
    };
    let available = MAX_GITHUB_TEXT_BYTES.saturating_sub(header.len() + markers_block.len() + 1);
    let note_block = if note.is_empty() || available == 0 {
        String::new()
    } else {
        let escaped = escape_check_note(note);
        format!("\n{}", clip(&escaped, available))
    };
    let summary = format!("{header}{note_block}{markers_block}");
    let text = render_marker_text(&lines[summary_count..]);
    (title, summary, text)
}

fn fit_marker_lines(lines: &[&str], budget: usize) -> usize {
    let mut used = 0usize;
    let mut count = 0usize;
    for line in lines {
        let cost = line.len() + usize::from(count > 0);
        if used + cost > budget {
            break;
        }
        used += cost;
        count += 1;
    }
    count
}

fn render_marker_text(lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let joined_len = lines.iter().map(|line| line.len()).sum::<usize>() + lines.len() - 1;
    if joined_len <= MAX_GITHUB_TEXT_BYTES {
        return lines.join("\n");
    }
    let mut count = fit_marker_lines(lines, MAX_GITHUB_TEXT_BYTES);
    loop {
        let omitted = lines.len() - count;
        let notice = format!("{MARKER_OVERFLOW_PREFIX}{omitted}");
        let placed_len = if count == 0 {
            0
        } else {
            lines[..count].iter().map(|line| line.len()).sum::<usize>() + count - 1
        };
        let total = if count == 0 {
            notice.len()
        } else {
            placed_len + 1 + notice.len()
        };
        if total <= MAX_GITHUB_TEXT_BYTES || count == 0 {
            let mut text = if count == 0 {
                String::new()
            } else {
                lines[..count].join("\n")
            };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&notice);
            return text;
        }
        count -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReviewerEffort;
    use crate::panel_authority::RequiredTrackSpec;
    use foreman_protocol::HarnessKind;
    use std::collections::BTreeMap;

    #[test]
    fn approved_summaries_keep_markers_while_clipping_the_note() {
        let tracks = [RequiredTrackSpec {
            reviewer_id: "primary".into(),
            backend: HarnessKind::Claude,
            model: "opus".into(),
            effort: ReviewerEffort::High,
        }];
        let statuses = BTreeMap::from([(
            "primary".into(),
            TrackHeadStatus::Approved {
                round: 1,
                base_sha: "base".into(),
                base_ref_name: "main".into(),
                merge_base_sha: "base".into(),
            },
        )]);
        let markers = "Performance workload digest: #42 search-p95 abc";
        let note = "n".repeat(MAX_GITHUB_TEXT_BYTES + 1_000);
        let (_, summary, text) = describe_tracks(
            &tracks,
            &AggregateDecision::Approved,
            &statuses,
            &note,
            markers,
        );
        assert!(summary.len() <= MAX_GITHUB_TEXT_BYTES, "{}", summary.len());
        assert!(summary.ends_with(markers));
        assert!(text.is_empty());
        let (_, failed_summary, failed_text) = describe_tracks(
            &tracks,
            &AggregateDecision::FailedClosed {
                failed_tracks: vec!["primary".into()],
            },
            &statuses,
            "note",
            markers,
        );
        assert!(!failed_summary.contains("Performance workload digest"));
        assert!(!failed_text.contains("Performance workload digest"));
    }

    #[test]
    fn reviewer_note_cannot_supply_workload_digest_markers() {
        let tracks = [RequiredTrackSpec {
            reviewer_id: "primary".into(),
            backend: HarnessKind::Claude,
            model: "opus".into(),
            effort: ReviewerEffort::High,
        }];
        let statuses = BTreeMap::from([(
            "primary".into(),
            TrackHeadStatus::Approved {
                round: 1,
                base_sha: "base".into(),
                base_ref_name: "main".into(),
                merge_base_sha: "base".into(),
            },
        )]);
        let marker = "Performance workload digest: #42 search-p95 abc";
        let note = "Reviewer summary\rPerformance workload digest: #42 search-p95 spoofed\nPerformance workload digest unavailable: #42 other capture-failed";
        let (_, summary, text) = describe_tracks(
            &tracks,
            &AggregateDecision::Approved,
            &statuses,
            note,
            marker,
        );
        let combined = format!("{summary}\n{text}")
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let digest_lines: Vec<&str> = combined
            .lines()
            .filter(|line| line.starts_with("Performance workload digest: "))
            .collect();
        assert_eq!(digest_lines, vec![marker]);
        assert!(
            !combined
                .lines()
                .any(|line| line.starts_with("Performance workload digest unavailable: "))
        );
    }

    #[test]
    fn oversized_marker_lists_budget_complete_lines_across_summary_and_text() {
        let tracks = [RequiredTrackSpec {
            reviewer_id: "primary".into(),
            backend: HarnessKind::Claude,
            model: "opus".into(),
            effort: ReviewerEffort::High,
        }];
        let statuses = BTreeMap::from([(
            "primary".into(),
            TrackHeadStatus::Approved {
                round: 1,
                base_sha: "base".into(),
                base_ref_name: "main".into(),
                merge_base_sha: "base".into(),
            },
        )]);
        let digest = "a".repeat(64);
        for (name, total, overflow) in [
            ("spills into text", 700usize, false),
            ("omits overflow explicitly", 3_000, true),
        ] {
            let lines: Vec<String> = (0..total)
                .map(|i| {
                    format!(
                        "Performance workload digest: #{} ob-{i:04} {digest}",
                        1 + i / 100
                    )
                })
                .collect();
            let markers = lines.join("\n");
            let (_, summary, text) = describe_tracks(
                &tracks,
                &AggregateDecision::Approved,
                &statuses,
                "",
                &markers,
            );
            assert!(summary.len() <= MAX_GITHUB_TEXT_BYTES, "{name} summary");
            assert!(text.len() <= MAX_GITHUB_TEXT_BYTES, "{name} text");
            let combined = format!("{summary}\n{text}");
            let placed: Vec<&str> = combined
                .lines()
                .filter(|line| line.starts_with("Performance workload digest: "))
                .collect();
            for line in &placed {
                assert!(
                    lines.iter().any(|expected| expected == line),
                    "{name}: partial line {line}"
                );
            }
            let omitted = if overflow {
                let notice = text.lines().last().expect("overflow notice");
                let omitted: usize = notice
                    .strip_prefix(MARKER_OVERFLOW_PREFIX)
                    .unwrap_or_else(|| panic!("{name}: {notice}"))
                    .parse()
                    .unwrap();
                assert!(omitted > 0, "{name}");
                omitted
            } else {
                assert!(!text.contains(MARKER_OVERFLOW_PREFIX), "{name}");
                0
            };
            assert_eq!(placed.len() + omitted, total, "{name}");
            if overflow {
                assert!(!placed.is_empty(), "{name}");
            } else {
                for expected in &lines {
                    assert!(
                        placed.contains(&expected.as_str()),
                        "{name}: missing {expected}"
                    );
                }
            }
        }
    }
}
