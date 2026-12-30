use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_git::{ConflictCandidate, ConflictCheck, ConflictOracle, RepoSlug};
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_runtime::BoxFuture;
use foreman_store::RepoRecord;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tracing::{debug, warn};

use crate::core::wakes::{WakeKey, WakeRun};
use crate::core::{DaemonCore, WeakLockMap};
use crate::error::{ForemandError, ForemandResult};
use crate::lifecycle::LaneLifecycle;
use crate::sidecar::SidecarEndpoints;

use super::engine::{ConflictOutcome, DecidedArms, TrackerStateEngine, UnrecordedArms};
use super::merge_plan::{MergePlanEvaluator, UnixSidecarMergePlanner};
use super::pr_check::PrCheckJobs;
use super::visual_qa::{
    AssessmentJobs, JobKey, VisualQaTrigger, wake_default_visual_qa, wake_pull_visual_qa,
};
use super::wake::{QuotaPause, RecoveryLedger};
use super::watch::{MergeCommits, WatchSource};
use super::{DeltaSyncer, is_zero_sha, sync_sha, valid_candidate};

/// Timeout for best-effort conflict cancellation RPCs to sidecars (`reviewerd`, `qad`, `diagd`).
pub const CONFLICT_CANCEL_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Best-effort sidecar cancellation hook invoked when `ConflictOracle` marks an open PR conflicting.
pub trait ConflictCanceller: Send + Sync {
    fn cancel_by_pr<'a>(&'a self, repo: &'a str, pr_number: u64) -> BoxFuture<'a, ()>;
}

/// Default sidecar canceller dispatching bounded-timeout (`5s`) `reviewer.cancel`, `qa.cancel`,
/// and `diag.cancel` RPCs over `foreman_ipc::UnixRpcPool`.
pub struct UnixSidecarConflictCanceller {
    reviewer: UnixRpcPool,
    qa_founder: Option<UnixRpcPool>,
    diag: UnixRpcPool,
}

impl UnixSidecarConflictCanceller {
    /// Calls `foreman-qad` only with `visual_qa`.
    pub fn new(endpoints: &SidecarEndpoints, visual_qa: bool) -> Self {
        let cfg = UnixRpcPoolConfig {
            max_idle: 2,
            timeout: CONFLICT_CANCEL_RPC_TIMEOUT,
            ..UnixRpcPoolConfig::default()
        };
        Self {
            reviewer: UnixRpcPool::new(endpoints.reviewer.clone(), cfg),
            qa_founder: visual_qa.then(|| UnixRpcPool::new(endpoints.qa_founder.clone(), cfg)),
            diag: UnixRpcPool::new(endpoints.diag.clone(), cfg),
        }
    }
}

async fn cancel_sidecar_pr(
    pool: &UnixRpcPool,
    sidecar: (&'static str, &'static str),
    repo: &str,
    pr_number: u64,
    params: Value,
) {
    let (name, op) = sidecar;
    if let Err(err) = pool
        .call_with_timeout(op, params, CONFLICT_CANCEL_RPC_TIMEOUT)
        .await
    {
        warn!(
            sidecar = name,
            op,
            repo,
            pr = pr_number,
            error = %err,
            "best-effort merge_conflict cancel RPC failed"
        );
    }
}

impl ConflictCanceller for UnixSidecarConflictCanceller {
    fn cancel_by_pr<'a>(&'a self, repo: &'a str, pr_number: u64) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let params = json!({
                "repo": repo,
                "pr": pr_number,
                "reason": "merge_conflict",
            });
            tokio::join!(
                cancel_sidecar_pr(
                    &self.reviewer,
                    ("reviewerd", "reviewer.cancel"),
                    repo,
                    pr_number,
                    params.clone(),
                ),
                async {
                    if let Some(qa) = &self.qa_founder {
                        let sidecar = ("qad", "qa.cancel");
                        cancel_sidecar_pr(qa, sidecar, repo, pr_number, params.clone()).await;
                    }
                },
                cancel_sidecar_pr(
                    &self.diag,
                    ("diagd", "diag.cancel"),
                    repo,
                    pr_number,
                    params.clone()
                ),
            );
        })
    }
}

/// Shared execution context for `DeltaSyncer`, `ConflictOracle`, and `WebhookServer`.
pub struct SyncContext {
    pub core: Arc<DaemonCore>,
    pub lifecycle: Arc<LaneLifecycle>,
    pub oracle: Arc<ConflictOracle>,
    pub delta_syncer: Option<Arc<DeltaSyncer>>,
    pub conflict_canceller: Arc<dyn ConflictCanceller>,
    pub(super) merge_planner: Arc<dyn MergePlanEvaluator>,
    pub(super) base_refs: Arc<PullBaseRefs>,
    pub(super) pending_merges: Mutex<HashMap<String, MergeCommits>>,
    pub(super) decided_arms: DecidedArms,
    pub(super) unrecorded_arms: UnrecordedArms,
    pub(super) visual_qa_locks: WeakLockMap<JobKey>,
    pub(super) qa_gate_pool: OnceCell<UnixRpcPool>,
    pub(super) diagnostic: Arc<super::diagnostic::DiagnosticSidecar>,
    pub(super) visual_qa_jobs: Arc<AssessmentJobs>,
    pub(super) pr_check_jobs: Arc<PrCheckJobs>,
    pub(crate) recovery: RecoveryLedger,
    pub(crate) quota_pause: QuotaPause,
}

pub(super) type PullBaseRefs = Mutex<HashMap<String, HashMap<u64, String>>>;

impl SyncContext {
    pub fn new(
        core: Arc<DaemonCore>,
        lifecycle: Arc<LaneLifecycle>,
        delta_syncer: Option<Arc<DeltaSyncer>>,
    ) -> Self {
        Self::with_oracle(
            core,
            lifecycle,
            Arc::new(ConflictOracle::new()),
            delta_syncer,
        )
    }

    pub fn with_oracle(
        core: Arc<DaemonCore>,
        lifecycle: Arc<LaneLifecycle>,
        oracle: Arc<ConflictOracle>,
        delta_syncer: Option<Arc<DeltaSyncer>>,
    ) -> Self {
        let conflict_canceller: Arc<dyn ConflictCanceller> =
            Arc::new(UnixSidecarConflictCanceller::new(
                core.sidecar_endpoints(),
                !core.config.visual_qa.is_disabled(),
            ));
        let merge_planner = Arc::new(UnixSidecarMergePlanner::new(
            core.sidecar_endpoints().reviewer.clone(),
        ));
        let visual_qa_jobs = Arc::new(AssessmentJobs::new(core.clock.clone(), core.wakes.clone()));
        let diagnostic = Arc::new(super::diagnostic::DiagnosticSidecar::new(
            core.sidecar_endpoints().diag.clone(),
        ));
        let base_refs = Arc::new(PullBaseRefs::default());
        let pr_check_jobs = Arc::new(PrCheckJobs::new(
            core.clone(),
            lifecycle.clone(),
            base_refs.clone(),
            diagnostic.clone(),
        ));
        Self {
            core,
            lifecycle,
            oracle,
            delta_syncer,
            conflict_canceller,
            merge_planner,
            base_refs,
            pending_merges: Mutex::default(),
            decided_arms: DecidedArms::default(),
            unrecorded_arms: UnrecordedArms::default(),
            visual_qa_locks: WeakLockMap::new(256),
            qa_gate_pool: OnceCell::new(),
            diagnostic,
            visual_qa_jobs,
            pr_check_jobs,
            recovery: RecoveryLedger::default(),
            quota_pause: QuotaPause::default(),
        }
    }

    /// Requires a full sync of `repo` that starts after this call.
    pub(crate) fn owe_recovery(&self, repo: &str) {
        self.recovery.owe(repo, self.core.clock.now_unix());
    }

    /// For a step whose failure must not stop the work around it: logs the error and owes a
    /// recovery.
    pub(super) fn or_recover_later<T>(
        &self,
        repo: &str,
        step: impl Display,
        result: Result<T, impl Display>,
    ) -> Option<T> {
        result
            .inspect_err(|error| {
                warn!(repo, %error, "{step} failed; a recovery sync will repeat it");
                self.owe_recovery(repo);
            })
            .ok()
    }

    /// Runs before `sha` is stored as the default head, because a reader of the stored head checks
    /// it out from the mirror.
    pub(super) async fn mirror_default_head(&self, repo: &RepoRecord, sha: &str) {
        let mirrored = self.lifecycle.mirror_default_head(repo, sha).await;
        self.or_recover_later(&repo.repo, "mirroring the default branch", mirrored);
    }

    pub(super) fn tracker(&self) -> TrackerStateEngine<'_> {
        TrackerStateEngine::new(self)
    }

    pub(crate) fn launched_visual_qa(&self, id: &str) -> bool {
        self.visual_qa_jobs.launched(id)
    }

    pub(crate) async fn run_wake(self: Arc<Self>, key: WakeKey) -> ForemandResult<WakeRun> {
        match key {
            WakeKey::VisualQaPass { repo, pr } => {
                wake_pull_visual_qa(self, repo, pr, VisualQaTrigger::Backfill).await
            }
            WakeKey::VisualQaAttempt { repo, pr } => {
                wake_pull_visual_qa(self, repo, pr, VisualQaTrigger::RetryAttempt).await
            }
            WakeKey::DefaultQa { repo, sha } => wake_default_visual_qa(&self, &repo, &sha).await,
            WakeKey::Watch { repo } => {
                Box::pin(self.reconcile_repo_transitions(&repo, Vec::new(), WatchSource::Wake))
                    .await?;
                Ok(WakeRun::default())
            }
        }
    }

    pub(crate) fn stop_visual_qa(&self) {
        self.visual_qa_jobs.stop();
    }

    pub(crate) fn launched_pr_check(&self, id: &str) -> bool {
        self.pr_check_jobs.launched(id)
    }

    pub(crate) fn bind_pr_check_shutdown(&self, stop: tokio::sync::watch::Receiver<bool>) {
        self.pr_check_jobs.bind_shutdown(stop);
    }

    pub(crate) fn retry_pr_checks(&self) {
        for key in self.pr_check_jobs.due(self.core.clock.now_unix()) {
            self.pr_check_jobs.schedule(key);
        }
    }

    pub(crate) async fn shutdown_pr_checks(&self) {
        self.pr_check_jobs.shutdown().await;
    }

    pub(crate) fn abort_pr_checks(&self) {
        self.pr_check_jobs.abort_all();
    }

    pub fn with_conflict_canceller(mut self, canceller: Arc<dyn ConflictCanceller>) -> Self {
        self.conflict_canceller = canceller;
        self
    }

    pub fn with_merge_planner(mut self, planner: Arc<dyn MergePlanEvaluator>) -> Self {
        self.merge_planner = planner;
        self
    }

    /// Fetches the authenticated bare mirror and runs parallel `git merge-tree --write-tree`
    /// conflict checks for open PRs targeting the default branch.
    pub async fn run_conflict_check_for_repo(
        &self,
        repo: &str,
        base_sha: &str,
    ) -> ForemandResult<Vec<ConflictCheck>> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let Some(repo_rec) = self.core.store.get_repo(slug.as_str()).await? else {
            return Ok(Vec::new());
        };
        let open_pulls = self
            .core
            .store
            .list_pulls(slug.as_str(), Some("open"))
            .await?;
        let candidates = open_pulls
            .into_iter()
            .filter(|pr| self.tracker().targets_default_branch(&repo_rec, pr.number))
            .filter_map(|pr| valid_candidate(pr.number, &pr.head_sha))
            .collect();
        self.run_conflict_check_for_candidates(slug.as_str(), base_sha, candidates)
            .await
    }

    /// Fetches the authenticated bare mirror via [`LaneLifecycle::ensure_and_fetch_mirror`]
    /// and evaluates `candidates` in parallel, persisting verified results and returning ONLY
    /// those [`ConflictCheck`] entries that were actually applied (filtering stale results).
    /// Owes a recovery if results went stale because the default branch moved meanwhile.
    pub async fn run_conflict_check_for_candidates(
        &self,
        repo: &str,
        base_sha: &str,
        candidates: Vec<ConflictCandidate>,
    ) -> ForemandResult<Vec<ConflictCheck>> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let validated_base = sync_sha(base_sha, "conflict base")?;
        if is_zero_sha(&validated_base) {
            return Ok(Vec::new());
        }
        let valid: Vec<ConflictCandidate> = candidates
            .into_iter()
            .filter_map(|c| valid_candidate(c.pr_number, &c.head_sha))
            .collect();
        let Some(repo_rec) = self.core.store.get_repo(slug.as_str()).await? else {
            return Ok(Vec::new());
        };
        let valid = self.targeting_default_branch(&repo_rec, valid).await?;
        if valid.is_empty() {
            return Ok(Vec::new());
        }
        let Some(mirror_path) = self
            .lifecycle
            .ensure_and_fetch_mirror(&slug, repo_rec.checkout_path.as_deref())
            .await?
        else {
            return Ok(Vec::new());
        };
        if !self.mirror_holds(&slug, &validated_base).await {
            return Ok(Vec::new());
        }

        let present = self.present_candidates(&slug, valid).await;
        if present.is_empty() {
            return Ok(Vec::new());
        }

        let oracle = Arc::clone(&self.oracle);
        let base_for_task = validated_base.clone();
        let checks = tokio::task::spawn_blocking(move || {
            oracle.check_batch(&mirror_path, &base_for_task, &present)
        })
        .await
        .map_err(|e| ForemandError::TaskJoin(e.to_string()))??;

        let applied: HashSet<u64> = self
            .apply_conflict_checks(slug.as_str(), &validated_base, &checks)
            .await?
            .into_iter()
            .collect();
        if applied.len() < checks.len() {
            let stored = self.core.store.get_repo(slug.as_str()).await?;
            let current = stored.and_then(|repo| repo.default_sha);
            if current.is_some_and(|sha| !sha.eq_ignore_ascii_case(&validated_base)) {
                self.owe_recovery(slug.as_str());
            }
        }
        Ok(checks
            .into_iter()
            .filter(|c| applied.contains(&c.pr_number))
            .collect())
    }

    /// Reads stored base branches that this daemon has not observed since it started.
    async fn targeting_default_branch(
        &self,
        repo: &RepoRecord,
        mut candidates: Vec<ConflictCandidate>,
    ) -> ForemandResult<Vec<ConflictCandidate>> {
        let name = &repo.repo;
        let known = || self.base_refs.lock().unwrap_or_else(|e| e.into_inner());
        for pr in candidates.iter().map(|candidate| candidate.pr_number) {
            if known().get(name).is_some_and(|refs| refs.contains_key(&pr)) {
                continue;
            }
            if let Some(base_ref) = self.core.store.pull_base_ref(name, pr).await? {
                let mut refs = known();
                let refs = refs.entry(name.clone()).or_default();
                refs.entry(pr).or_insert(base_ref);
            }
        }
        let tracker = self.tracker();
        candidates.retain(|candidate| tracker.targets_default_branch(repo, candidate.pr_number));
        Ok(candidates)
    }

    async fn present_candidates(
        &self,
        slug: &RepoSlug,
        candidates: Vec<ConflictCandidate>,
    ) -> Vec<ConflictCandidate> {
        let mut present = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            if self.mirror_holds(slug, &candidate.head_sha).await {
                present.push(candidate);
            }
        }
        present
    }

    /// Owes a recovery when the fetched mirror lacks `sha`, because its conflict check is skipped.
    async fn mirror_holds(&self, slug: &RepoSlug, sha: &str) -> bool {
        let found = self.lifecycle.has_mirror_commit(slug, sha).await;
        if matches!(found, Ok(true)) {
            return true;
        }
        debug!(repo = slug.as_str(), sha, error = ?found.err(), "commit absent in mirror");
        self.owe_recovery(slug.as_str());
        false
    }

    /// Publishes `ConflictCheck` results only when BOTH `repos.default_sha == base_sha` and
    /// `pulls.head_sha == check.head_sha` (and PR is still open), persisting `merge_base_sha`.
    pub async fn apply_conflict_checks(
        &self,
        repo: &str,
        base_sha: &str,
        checks: &[ConflictCheck],
    ) -> ForemandResult<Vec<u64>> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let name = slug.as_str();
        let validated_base = sync_sha(base_sha, "conflict base")?;
        let now = self.core.clock.now_unix();
        let tracker = self.tracker();
        let mut applied = Vec::new();
        let mut conflicting = Vec::new();
        for check in checks {
            match tracker
                .apply_conflict_check(name, &validated_base, check, now)
                .await?
            {
                ConflictOutcome::Stale => continue,
                ConflictOutcome::Applied => {}
                ConflictOutcome::BecameConflicting => conflicting.push(check.pr_number),
            }
            applied.push(check.pr_number);
        }
        self.cancel_conflicting(name, conflicting).await;
        Ok(applied)
    }

    async fn cancel_conflicting(&self, repo: &str, prs: Vec<u64>) {
        const MAX_CONCURRENT_CANCELS: usize = 8;
        let mut join_set = tokio::task::JoinSet::new();
        for pr_number in prs {
            while join_set.len() >= MAX_CONCURRENT_CANCELS {
                let _ = join_set.join_next().await;
            }
            let canceller = Arc::clone(&self.conflict_canceller);
            let name = repo.to_owned();
            join_set.spawn(async move {
                canceller.cancel_by_pr(&name, pr_number).await;
            });
        }
        while join_set.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use foreman_store::test_support::make_repo;

    use super::*;
    use crate::MirrorAuthProvider;
    use crate::lifecycle::mirror_tests::{
        advance_main, github_auth, github_remote_fixture, lifecycle_for, test_core,
    };

    fn context(root: &Path, auth: Option<Arc<dyn MirrorAuthProvider>>) -> SyncContext {
        let core = test_core(root);
        let lifecycle = Arc::new(lifecycle_for(core.clone(), auth));
        SyncContext::new(core, lifecycle, None)
    }

    #[tokio::test]
    async fn default_head_without_a_checkout_needs_an_explicit_provider() {
        let Some(remote) = github_remote_fixture(
            "ingress::context::tests::default_head_without_a_checkout_needs_an_explicit_provider",
        ) else {
            return;
        };
        let dir = remote.parent().unwrap();
        let repo = make_repo("acme/app");
        assert_eq!(repo.checkout_path, None);
        let slug = RepoSlug::parse(&repo.repo).unwrap();

        for (case, root, auth, mirrored, owed) in [
            ("no provider, no mirror", "empty", None, false, false),
            (
                "provider, no mirror",
                "mirrored",
                github_auth(),
                true,
                false,
            ),
            ("no provider, stale mirror", "mirrored", None, false, true),
            (
                "provider, stale mirror",
                "mirrored",
                github_auth(),
                true,
                false,
            ),
        ] {
            let head = advance_main(&remote, case);
            let ctx = context(&dir.join(root), auth);
            ctx.mirror_default_head(&repo, &head).await;
            let held = ctx.lifecycle.has_mirror_commit(&slug, &head).await;
            assert_eq!(held.unwrap_or(false), mirrored, "{case}");
            let owes = ctx.recovery.retry_times().contains_key(&repo.repo);
            assert_eq!(owes, owed, "{case}");
        }
    }
}
