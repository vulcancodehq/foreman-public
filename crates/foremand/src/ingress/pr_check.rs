mod policy;
mod publication;
mod state;
mod tasks;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use foreman_ipc::{IpcError, UnixRpcPool};
use foreman_protocol::{ERR_CONCURRENCY_LIMIT, ERR_JOB_CONFLICT, ERR_SHUTTING_DOWN};
use foreman_store::{PullRecord, RepoRecord};
use serde_json::json;
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::AbortHandle;
use tracing::warn;
use uuid::Uuid;

use crate::core::{DaemonCore, WeakLockMap};
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;
use crate::lifecycle::LaneLifecycle;

use self::policy::{PinnedPolicy, Policies, Proof, Revision, configured_policy};
use self::publication::{CheckPublication, Delivery, Publisher, Report, RunResponse};
use self::state::{Availability, Claim, MIN_RETRY_SECS, PullHistory};
use self::tasks::Tasks;
use super::SyncContext;
use super::context::PullBaseRefs;
use super::diagnostic::{
    DiagnosticSidecar, FaultKind, Sidecar, SidecarFault, diagnostic_error, handoff_mirror,
};
use super::watch::{HeldCheck, PullHold, hold_pulls};

const MAX_DISPATCHES: usize = 16;
const RECENT_LAUNCHES: usize = 256;
const EXECUTION_OVERHEAD_SECS: u64 = 120;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct PullKey {
    repo: String,
    pr: u64,
}

enum ObservedPull {
    Eligible(Revision),
    Ineligible,
    Closed,
}

impl ObservedPull {
    fn revision(&self) -> Option<&Revision> {
        match self {
            Self::Eligible(revision) => Some(revision),
            _ => None,
        }
    }
}

struct PreparedCheck {
    slot: OwnedSemaphorePermit,
    pool: UnixRpcPool,
    pinned: Arc<PinnedPolicy>,
}

enum Preparation {
    Ready(PreparedCheck),
    Ineligible,
    Deferred,
}

#[derive(Default)]
struct Jobs {
    active: BTreeMap<PullKey, ActiveJob>,
    retry_at: BTreeMap<PullKey, i64>,
    launched: VecDeque<String>,
}

struct ActiveJob {
    id: String,
    task: AbortHandle,
}

pub(super) struct PrCheckJobs {
    core: Arc<DaemonCore>,
    lifecycle: Arc<LaneLifecycle>,
    base_refs: Arc<PullBaseRefs>,
    jobs: Mutex<Jobs>,
    tasks: Tasks,
    policies: Policies,
    locks: WeakLockMap<PullKey>,
    slots: Arc<Semaphore>,
    diagnostic: Arc<DiagnosticSidecar>,
    stop: OnceCell<watch::Receiver<bool>>,
}

pub(super) fn schedule_pr_check(ctx: &SyncContext, repo: &str, pr: u64) {
    if ctx.core.config.pr_check.is_disabled() {
        return;
    }
    ctx.pr_check_jobs.schedule(PullKey {
        repo: repo.to_owned(),
        pr,
    });
}

pub(super) fn sync_pr_checks(ctx: &SyncContext, repo: &str, open: &[PullRecord]) {
    if ctx.core.config.pr_check.is_disabled() {
        return;
    }
    for pr in open {
        schedule_pr_check(ctx, repo, pr.number);
    }
}

impl PrCheckJobs {
    pub(super) fn new(
        core: Arc<DaemonCore>,
        lifecycle: Arc<LaneLifecycle>,
        base_refs: Arc<PullBaseRefs>,
        diagnostic: Arc<DiagnosticSidecar>,
    ) -> Self {
        Self {
            core,
            lifecycle,
            base_refs,
            jobs: Mutex::default(),
            tasks: Tasks::default(),
            policies: Policies::default(),
            locks: WeakLockMap::new(256),
            slots: Arc::new(Semaphore::new(MAX_DISPATCHES)),
            diagnostic,
            stop: OnceCell::new(),
        }
    }

    pub(super) fn bind_shutdown(&self, stop: watch::Receiver<bool>) {
        let _ = self.stop.set(stop);
    }

    pub(super) async fn shutdown(&self) {
        self.tasks.shutdown().await;
    }

    pub(super) fn abort_all(&self) {
        self.tasks.abort_all();
    }

    fn stopping(&self) -> bool {
        self.stop.get().is_some_and(|stop| *stop.borrow())
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn launched(&self, id: &str) -> bool {
        self.jobs().launched.iter().any(|known| known == id)
    }

    pub(super) fn due(&self, now: i64) -> Vec<PullKey> {
        if self.core.config.pr_check.is_disabled() {
            self.jobs().retry_at.clear();
            return Vec::new();
        }
        let mut due = Vec::new();
        self.jobs().retry_at.retain(|key, at| {
            if now < *at {
                return true;
            }
            due.push(key.clone());
            false
        });
        due
    }

    fn defer(&self, key: &PullKey, at: i64) {
        if self.core.config.pr_check.is_disabled() {
            return;
        }
        self.jobs()
            .retry_at
            .entry(key.clone())
            .and_modify(|known| *known = (*known).min(at))
            .or_insert(at);
    }

    pub(super) fn schedule(self: &Arc<Self>, key: PullKey) {
        if self.core.config.pr_check.is_disabled() || self.stopping() {
            return;
        }
        let jobs = Arc::downgrade(self);
        let _ = self.tasks.spawn(async move {
            if let Some(jobs) = jobs.upgrade() {
                jobs.reconcile_trigger(key).await;
            }
        });
    }

    async fn reconcile_trigger(self: &Arc<Self>, key: PullKey) {
        if self.core.config.pr_check.is_disabled() {
            return;
        }
        let _guard = self.locks.get(key.clone()).lock_owned().await;
        if !self.stopping()
            && let Err(error) = self.reconcile(&key).await
        {
            warn!(repo = %key.repo, pr = key.pr, %error, "could not reconcile configured PR check");
            self.defer(
                &key,
                self.core.clock.now_unix().saturating_add(MIN_RETRY_SECS),
            );
        }
    }

    async fn reconcile(self: &Arc<Self>, key: &PullKey) -> ForemandResult<()> {
        if self.core.config.pr_check.is_disabled() {
            return Ok(());
        }
        let Some((repo, observation)) = self.observe_pull(key).await? else {
            return Ok(());
        };
        self.policies.invalidate(key, observation.revision());
        let Some(history) = self.reconcile_claim(key, &observation).await? else {
            return Ok(());
        };
        let history = self.publish_pending(key, history).await?;
        if matches!(observation, ObservedPull::Closed) {
            if !history.has_pending_publications() {
                self.jobs().retry_at.remove(key);
                self.tasks.blocking(move || history.remove()).await?;
            }
            return Ok(());
        }
        let ObservedPull::Eligible(revision) = observation else {
            return Ok(());
        };
        if history
            .publication(&revision.head)
            .is_some_and(CheckPublication::pending)
        {
            return Ok(());
        }
        match history.availability(&revision.head, self.core.clock.now_unix()) {
            Availability::Deferred(at) => self.defer(key, at),
            Availability::Finished => self.policies.invalidate(key, None),
            Availability::Ready => self.attempt(key, &repo, &revision, history).await?,
        }
        Ok(())
    }

    async fn observe_pull(
        &self,
        key: &PullKey,
    ) -> ForemandResult<Option<(RepoRecord, ObservedPull)>> {
        let _guard = self.core.pr_lock(&key.repo, key.pr).lock_owned().await;
        let Some(repo) = self.core.store.get_repo(&key.repo).await? else {
            return Ok(None);
        };
        let Some(pull) = self.core.store.get_pull(&key.repo, key.pr).await? else {
            return Ok(None);
        };
        let observation = if !pull.state.eq_ignore_ascii_case("open") {
            ObservedPull::Closed
        } else {
            self.eligible_revision(&repo, &pull)
                .map_or(ObservedPull::Ineligible, ObservedPull::Eligible)
        };
        Ok(Some((repo, observation)))
    }

    fn eligible_revision(&self, repo: &RepoRecord, pull: &PullRecord) -> Option<Revision> {
        configured_policy(repo.config_yaml.as_deref())?;
        if self.targets_default_branch(repo, pull.number)
            && GitHubGateway::for_repo(&self.core, &repo.repo)
                .and_then(|github| github.foreman_app_id())
                .is_ok()
        {
            Revision::open(repo, pull)
        } else {
            None
        }
    }

    fn targets_default_branch(&self, repo: &RepoRecord, pr: u64) -> bool {
        self.base_refs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&repo.repo)
            .and_then(|refs| refs.get(&pr))
            .is_none_or(|name| name == &repo.default_branch)
    }

    async fn reconcile_claim(
        &self,
        key: &PullKey,
        observation: &ObservedPull,
    ) -> ForemandResult<Option<PullHistory>> {
        let mut history = self.load_history(key).await?;
        if let Some(claim) = history.claim().cloned() {
            let head = observation
                .revision()
                .map(|revision| revision.head.as_str());
            if self.keep_running(key, &claim, head, self.core.clock.now_unix()) {
                return Ok(None);
            }
            if let Err(error) = self.cancel(key, &claim).await {
                if let Some(head) = head {
                    self.hold(key, head, SidecarFault::find(&error)).await;
                }
                return Err(error);
            }
            history.set_claim(None);
            if history
                .publication(&claim.head)
                .is_some_and(|check| matches!(check.delivery, Delivery::InProgress))
            {
                let reason = if head == Some(&claim.head) {
                    "diagnostic execution interrupted"
                } else {
                    "PR head, base, or ownership changed"
                };
                history.record_publication(&claim.head, Report::held(reason));
            }
            history = self.persist(history).await?;
        }
        Ok(Some(history))
    }

    async fn load_history(&self, key: &PullKey) -> ForemandResult<PullHistory> {
        let path = self.core.config.db_path.clone();
        let key = key.clone();
        self.tasks
            .blocking(move || PullHistory::load(&path, &key))
            .await
    }

    async fn persist(&self, history: PullHistory) -> ForemandResult<PullHistory> {
        self.tasks.blocking(move || history.save()).await
    }

    async fn attempt(
        self: &Arc<Self>,
        key: &PullKey,
        repo: &RepoRecord,
        revision: &Revision,
        history: PullHistory,
    ) -> ForemandResult<()> {
        match self.prepare(key, revision).await {
            Ok(Preparation::Ready(prepared)) => {
                self.dispatch(key, (repo, revision), history, prepared)
                    .await
            }
            Ok(Preparation::Ineligible) => Ok(()),
            Ok(Preparation::Deferred) => self.defer_preparation(key, revision, history).await,
            Err(error) => {
                warn!(repo = %key.repo, pr = key.pr, %error, "could not prepare configured PR check");
                self.hold(key, &revision.head, SidecarFault::find(&error))
                    .await;
                self.defer_preparation(key, revision, history).await
            }
        }
    }

    async fn prepare(&self, key: &PullKey, revision: &Revision) -> ForemandResult<Preparation> {
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return Ok(Preparation::Deferred);
        };
        let pinned = match self.policies.resolve(&self.core, key, revision).await? {
            Proof::Eligible(pinned) => pinned,
            Proof::Ineligible => return Ok(Preparation::Ineligible),
            Proof::Deferred => return Ok(Preparation::Deferred),
        };
        Ok(Preparation::Ready(PreparedCheck {
            slot,
            pool: self.pool().await?.clone(),
            pinned,
        }))
    }

    async fn defer_preparation(
        &self,
        key: &PullKey,
        revision: &Revision,
        mut history: PullHistory,
    ) -> ForemandResult<()> {
        let at = history.deferred(revision.head.clone(), self.core.clock.now_unix());
        self.defer(key, at);
        self.persist(history).await?;
        Ok(())
    }

    async fn dispatch(
        self: &Arc<Self>,
        key: &PullKey,
        (repo, revision): (&RepoRecord, &Revision),
        history: PullHistory,
        prepared: PreparedCheck,
    ) -> ForemandResult<()> {
        if !self.still_current(key, revision).await? {
            return Ok(());
        }
        let Some(mut history) = self
            .start_publication(key, revision, &prepared.pinned, history)
            .await?
        else {
            return Ok(());
        };
        let head = &revision.head;
        if let Err(error) = handoff_mirror(&self.lifecycle, repo, &[head], &prepared.pool).await {
            warn!(repo = %key.repo, pr = key.pr, %error, "could not hand off configured PR check mirror");
            self.hold(key, head, SidecarFault::find(&error)).await;
            history.record_publication(head, Report::held("diagnostic mirror unavailable"));
            let at = history.deferred(head.clone(), self.core.clock.now_unix());
            self.defer(key, at);
            let history = self.persist(history).await?;
            self.publish_pending(key, history).await?;
            return Ok(());
        }

        self.launch_current(key, revision, history, prepared).await
    }

    async fn launch_current(
        self: &Arc<Self>,
        key: &PullKey,
        revision: &Revision,
        mut history: PullHistory,
        prepared: PreparedCheck,
    ) -> ForemandResult<()> {
        let timeout_secs = prepared.pinned.policy.budget_minutes * 60 + EXECUTION_OVERHEAD_SECS;
        let claim = Claim {
            head: revision.head.clone(),
            id: format!("foremand-pr-check-{}", Uuid::new_v4().simple()),
            expires_at: self
                .core
                .clock
                .now_unix()
                .saturating_add(i64::try_from(timeout_secs).unwrap_or(i64::MAX)),
        };
        history.set_claim(Some(claim.clone()));
        let mut history = self.persist(history).await?;
        let guard = self.core.pr_lock(&key.repo, key.pr).lock_owned().await;
        let current = self.still_current(key, revision).await;
        if matches!(current, Ok(true)) {
            self.launch(key, claim, prepared);
            return Ok(());
        }
        drop(guard);
        history.set_claim(None);
        history.record_publication(
            &revision.head,
            Report::held("PR dispatch interrupted during preparation"),
        );
        let history = self.persist(history).await?;
        self.publish_pending(key, history).await?;
        current.map(drop)
    }

    async fn start_publication(
        &self,
        key: &PullKey,
        revision: &Revision,
        pinned: &PinnedPolicy,
        mut history: PullHistory,
    ) -> ForemandResult<Option<PullHistory>> {
        let head = &revision.head;
        let result = async {
            let github = GitHubGateway::for_repo(&self.core, &key.repo)?;
            let app_id = github.foreman_app_id()?;
            let previous = history.publication(head);
            let same_check =
                previous.filter(|check| check.name == pinned.policy.name && check.app_id == app_id);
            let mut check = CheckPublication {
                name: pinned.policy.name.clone(),
                app_id,
                config_commit: pinned.config_commit.clone(),
                default_branch: revision.default_branch.clone(),
                round: previous.map_or(1, |check| {
                    check.round.saturating_add(u64::from(same_check.is_none()))
                }),
                attempt: previous.map_or(1, |check| check.attempt.saturating_add(1)),
                check_run_id: same_check.and_then(|check| check.check_run_id),
                delivery: Delivery::InProgress,
                retry: None,
            };
            let publisher = Publisher::read(&github, key, head, &check).await?;
            check.check_run_id = publisher.publish(&Report::held("running")).await?;
            Ok::<_, crate::error::ForemandError>(check)
        }
        .await;
        match result {
            Ok(check) if check.check_run_id.is_some() => {
                history.set_publication(head.clone(), check);
                self.persist(history).await.map(Some)
            }
            Ok(_) => {
                history.evaluated(head.clone());
                self.persist(history).await?;
                Ok(None)
            }
            Err(error) => {
                warn!(repo = %key.repo, pr = key.pr, %error, "could not start configured PR check publication");
                self.defer_preparation(key, revision, history).await?;
                Ok(None)
            }
        }
    }

    async fn still_current(&self, key: &PullKey, revision: &Revision) -> ForemandResult<bool> {
        if self.stopping() {
            return Ok(false);
        }
        let current = self.matches_current(key, revision).await?;
        if !current {
            self.defer(key, self.core.clock.now_unix());
        }
        Ok(current)
    }

    async fn matches_current(&self, key: &PullKey, revision: &Revision) -> ForemandResult<bool> {
        let Some(repo) = self.core.store.get_repo(&key.repo).await? else {
            return Ok(false);
        };
        let pull = self.core.store.get_pull(&key.repo, key.pr).await?;
        Ok(pull
            .as_ref()
            .and_then(|pull| self.eligible_revision(&repo, pull))
            .as_ref()
            == Some(revision))
    }

    fn launch(self: &Arc<Self>, key: &PullKey, claim: Claim, prepared: PreparedCheck) {
        let PreparedCheck { slot, pool, pinned } = prepared;
        let timeout =
            Duration::from_secs(pinned.policy.budget_minutes * 60 + EXECUTION_OVERHEAD_SECS);
        let request = json!({
            "repo": key.repo, "pr": key.pr, "commit_sha": claim.head, "job_id": claim.id,
            "configured": { "config_commit": pinned.config_commit, "commands": pinned.policy.commands,
                "setup": pinned.policy.setup, "budget_minutes": pinned.policy.budget_minutes },
        });
        let jobs = Arc::downgrade(self);
        let worker_key = key.clone();
        let worker_claim = claim.clone();
        let mut state = self.jobs();
        let Some(task) = self.tasks.spawn(async move {
            let result = pool
                .call_typed_with_timeout::<RunResponse>("diag.pr_check", request, timeout)
                .await;
            drop(slot);
            if let Some(jobs) = jobs.upgrade() {
                jobs.finished(&worker_key, worker_claim, result).await;
            }
        }) else {
            return;
        };
        state.launched.push_back(claim.id.clone());
        if state.launched.len() > RECENT_LAUNCHES {
            state.launched.pop_front();
        }
        state
            .active
            .insert(key.clone(), ActiveJob { id: claim.id, task });
    }

    fn keep_running(&self, key: &PullKey, claim: &Claim, head: Option<&str>, now: i64) -> bool {
        if head != Some(claim.head.as_str()) {
            return false;
        }
        if self.jobs().active.contains_key(key) {
            return true;
        }
        if now < claim.expires_at {
            self.defer(key, claim.expires_at);
            return true;
        }
        false
    }

    async fn cancel(&self, key: &PullKey, claim: &Claim) -> ForemandResult<()> {
        let active = self.jobs().active.remove(key);
        if let Some(active) = active {
            active.task.abort();
        }
        self.pool()
            .await?
            .call_idempotent(
                "diag.cancel",
                json!({
                    "job_id": claim.id, "reason": "configured PR check superseded or interrupted",
                }),
            )
            .await
            .map_err(diagnostic_error)?;
        Ok(())
    }

    /// Announces once that this head waits for a sidecar whose answers cannot be used.
    async fn hold(&self, key: &PullKey, head: &str, fault: Option<&SidecarFault>) {
        let Some(fault) = fault else {
            return;
        };
        let hold = PullHold {
            check: HeldCheck::PrCheck,
            pr: key.pr,
            head: head.to_owned(),
            reason: fault.reason().to_owned(),
        };
        if let Err(error) = hold_pulls(&self.core, &key.repo, vec![hold], None).await {
            warn!(repo = %key.repo, pr = key.pr, %error, "could not announce a held PR check");
        }
    }

    async fn pool(&self) -> ForemandResult<&UnixRpcPool> {
        self.diagnostic.pool().await
    }

    async fn finished(&self, key: &PullKey, claim: Claim, result: Result<RunResponse, IpcError>) {
        let _guard = self.locks.get(key.clone()).lock_owned().await;
        if self.stopping() || !self.remove_active(key, &claim.id) {
            return;
        }
        let outcome = DispatchOutcome::observe(key, &claim.id, &result);
        let report = outcome.report(&claim.id, &result);
        let fault = dispatch_fault(&claim.id, &result);
        self.hold(key, &claim.head, fault.as_ref()).await;
        if let Err(error) = self.record_result(key, claim, outcome, report).await {
            warn!(repo = %key.repo, pr = key.pr, %error, "could not record configured PR check outcome");
            self.defer(
                key,
                self.core.clock.now_unix().saturating_add(MIN_RETRY_SECS),
            );
        }
    }

    fn remove_active(&self, key: &PullKey, id: &str) -> bool {
        let mut jobs = self.jobs();
        if jobs.active.get(key).is_none_or(|active| active.id != id) {
            return false;
        }
        jobs.active.remove(key);
        true
    }

    async fn record_result(
        &self,
        key: &PullKey,
        claim: Claim,
        outcome: DispatchOutcome,
        report: Report,
    ) -> ForemandResult<()> {
        let mut history = self.load_history(key).await?;
        if history.claim().is_none_or(|active| active.id != claim.id) {
            return Ok(());
        }
        history.set_claim(None);
        history.record_publication(&claim.head, report);
        let retry = outcome.record(&mut history, claim, self.core.clock.now_unix());
        if let Some(at) = retry {
            self.defer(key, at);
        }
        let history = self.persist(history).await?;
        if retry.is_none() {
            self.policies.invalidate(key, None);
        }
        self.publish_pending(key, history).await?;
        Ok(())
    }

    async fn publish_pending(
        &self,
        key: &PullKey,
        mut history: PullHistory,
    ) -> ForemandResult<PullHistory> {
        if self.core.config.pr_check.is_disabled() {
            return Ok(history);
        }
        let Ok(github) = GitHubGateway::for_repo(&self.core, &key.repo) else {
            return Ok(history);
        };
        let Ok(app_id) = github.foreman_app_id() else {
            return Ok(history);
        };
        let now = self.core.clock.now_unix();
        for (head, mut check, report) in history.pending_publications() {
            if check.app_id != app_id {
                history.reopen_evaluated(&head);
                check.delivery = Delivery::Retired;
                check.retry = None;
                history.set_publication(head, check);
                history = self.persist(history).await?;
                self.defer(key, now);
            } else if let Some(retry) = check.retry.filter(|retry| now < retry.at) {
                self.defer(key, retry.at);
            } else {
                history = self
                    .publish_result(key, &github, history, (head, check, report))
                    .await?;
            }
        }
        Ok(history)
    }

    async fn publish_result(
        &self,
        key: &PullKey,
        github: &GitHubGateway<'_>,
        mut history: PullHistory,
        (head, mut check, mut report): (String, CheckPublication, Report),
    ) -> ForemandResult<PullHistory> {
        report.refresh_conclusion();
        let published = match Publisher::read(github, key, &head, &check).await {
            Ok(publisher) => match publisher.target_is_current(&report).await {
                Ok(true) => publisher.publish(&report).await,
                Ok(false) => {
                    report = Report::held("PR head, base, or ownership changed");
                    history.reopen_evaluated(&head);
                    history.record_publication(&head, report.clone());
                    history = self.persist(history).await?;
                    self.policies.invalidate(key, None);
                    publisher.publish(&report).await
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        let retry = self.record_delivery(key, &mut check, published, report);
        history.set_publication(head, check);
        let history = self.persist(history).await?;
        if let Some(at) = retry {
            self.defer(key, at);
        }
        Ok(history)
    }

    fn record_delivery(
        &self,
        key: &PullKey,
        check: &mut CheckPublication,
        published: ForemandResult<Option<u64>>,
        report: Report,
    ) -> Option<i64> {
        match published {
            Ok(id) => {
                check.check_run_id = id.or(check.check_run_id);
                check.delivery = report
                    .conclusion()
                    .filter(|_| id.is_some())
                    .map_or(Delivery::InProgress, Delivery::PublishedConclusion);
                check.retry = None;
                None
            }
            Err(error) => {
                warn!(repo = %key.repo, pr = key.pr, %error, "could not publish configured PR check result");
                check.delivery = Delivery::PendingPublication(report);
                Some(
                    check
                        .retry
                        .get_or_insert_default()
                        .defer(self.core.clock.now_unix()),
                )
            }
        }
    }
}

fn dispatch_fault(id: &str, result: &Result<RunResponse, IpcError>) -> Option<SidecarFault> {
    match result {
        Ok(response)
            if response.job_id == id
                && response.verification.is_some()
                && !response.is_contradictory() =>
        {
            None
        }
        Ok(_) => Some(SidecarFault::new(
            Sidecar::Diagnostic,
            FaultKind::UnknownAnswer,
            "unexpected job result",
        )),
        Err(error) => SidecarFault::of_job(Sidecar::Diagnostic, error),
    }
}

#[derive(PartialEq, Eq)]
enum DispatchOutcome {
    Evaluated,
    Deferred,
    Rejected,
    Uncertain,
}

impl DispatchOutcome {
    fn classify(id: &str, result: &Result<RunResponse, IpcError>) -> Self {
        let deferrable = |code| {
            matches!(
                code,
                ERR_CONCURRENCY_LIMIT | "cancelled" | ERR_JOB_CONFLICT | ERR_SHUTTING_DOWN
            )
        };
        match result {
            Ok(response) if response.job_id == id => {
                if response.verified().is_some() {
                    Self::Evaluated
                } else if response.error_code().is_some_and(deferrable) {
                    Self::Deferred
                } else {
                    Self::Rejected
                }
            }
            Err(IpcError::Connect { .. }) => Self::Deferred,
            Err(IpcError::Remote { code, .. }) if deferrable(code) => Self::Deferred,
            Err(IpcError::Remote { .. } | IpcError::PeerUidMismatch { .. }) => Self::Rejected,
            _ => Self::Uncertain,
        }
    }

    fn report(&self, id: &str, result: &Result<RunResponse, IpcError>) -> Report {
        if let Ok(response) = result
            && response.job_id == id
        {
            if let Some(verified) = response.verified() {
                return Report::Verified(verified);
            }
            if let Some(facts) = &response.verification {
                if facts.error_code.as_deref() == Some("cancelled") {
                    return Report::held("diagnostic execution cancelled");
                }
                if facts.clean_before == Some(false) {
                    return Report::held("checkout was dirty before setup");
                }
                if facts.clean_after.is_some() && !facts.cleanup_ok {
                    return Report::held("workspace cleanup failed");
                }
            }
        }
        Report::held(match self {
            Self::Deferred => match result {
                Err(IpcError::Remote { code, .. }) if code == "cancelled" => {
                    "diagnostic execution cancelled"
                }
                _ => "diagnostic execution deferred",
            },
            Self::Uncertain => "diagnostic transport interrupted",
            _ => "diagnostic setup, isolation, or cleanliness could not be verified",
        })
    }

    fn observe(key: &PullKey, id: &str, result: &Result<RunResponse, IpcError>) -> Self {
        let outcome = Self::classify(id, result);
        if matches!(outcome, Self::Rejected | Self::Uncertain) {
            warn!(repo = %key.repo, pr = key.pr, ?result, "configured PR check dispatch failed");
        }
        outcome
    }

    fn record(self, history: &mut PullHistory, mut claim: Claim, now: i64) -> Option<i64> {
        match self {
            Self::Evaluated => {
                history.evaluated(claim.head);
                None
            }
            Self::Deferred => Some(history.deferred(claim.head, now)),
            Self::Rejected => history.failed(claim.head, now),
            Self::Uncertain => {
                let retry = history.failed(claim.head.clone(), now);
                claim.expires_at = now;
                history.set_claim(Some(claim));
                retry.or(Some(now.saturating_add(MIN_RETRY_SECS)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use foreman_store::test_support::{make_pull, make_repo};
    use foreman_test_support::AtomicClock;

    use super::*;
    use crate::test_support::{MockTrackerClient, test_daemon_config};
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    #[test]
    fn an_unusable_verified_result_holds_the_head_and_still_counts_as_a_failure() {
        let answer = |changed: serde_json::Value| {
            let mut facts = json!({
                "verified": true, "conclusion": "success", "cleanup_ok": true, "clean_before": true,
                "clean_after": true, "finished_at": "2026-12-25T00:00:00Z", "reasons": [],
            });
            let changed = changed.as_object().unwrap().clone();
            facts.as_object_mut().unwrap().extend(changed);
            let answer =
                json!({"job_id": "job", "exit_code": 0, "timed_out": false, "verification": facts});
            Ok(serde_json::from_value::<RunResponse>(answer).unwrap())
        };
        for (changed, held, evaluated) in [
            (json!({}), false, true),
            (json!({"conclusion": "failure"}), true, false),
            (json!({"conclusion": null}), true, false),
            (json!({"finished_at": null}), true, false),
            (json!({"cleanup_ok": false}), false, false),
            (
                json!({"verified": false, "error_code": "workspace_error"}),
                false,
                false,
            ),
        ] {
            let result = answer(changed.clone());
            let fault = dispatch_fault("job", &result).map(|fault| fault.reason());
            let unknown = "foreman-diagd answered with a state that foremand does not know";
            assert_eq!(fault, held.then_some(unknown), "{changed}");
            let expected = if evaluated {
                DispatchOutcome::Evaluated
            } else {
                DispatchOutcome::Rejected
            };
            assert!(
                DispatchOutcome::classify("job", &result) == expected,
                "{changed}"
            );
        }
    }

    #[tokio::test]
    async fn default_branch_revision_drift_defers_dispatch_for_a_fresh_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = AtomicClock::arc(100);
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
            .with_clock(clock.clone())
            .start()
            .await
            .unwrap();
        let key = PullKey {
            repo: "acme/app".into(),
            pr: 1,
        };
        let head = "a".repeat(40);
        let default_head = "b".repeat(40);
        let mut repo = make_repo(&key.repo);
        repo.default_sha = Some(default_head.clone());
        repo.config_yaml = Some(
            "contract: 2\nareas: [core]\nmerge: {required_checks: [check]}\npr_check:\n  commands: [[validate]]\n".into(),
        );
        let pull = make_pull(&key.repo, key.pr, &head, &default_head);
        let jobs = &daemon.sync_context().unwrap().pr_check_jobs;
        let revision = jobs.eligible_revision(&repo, &pull).unwrap();
        daemon.core().store.upsert_repo(repo).await.unwrap();
        daemon.core().store.upsert_pull(pull).await.unwrap();
        assert!(jobs.still_current(&key, &revision).await.unwrap());
        daemon
            .core()
            .store
            .update_repo_default_sha(&key.repo, &"c".repeat(40))
            .await
            .unwrap();
        assert!(!jobs.still_current(&key, &revision).await.unwrap());
        assert!(jobs.due(clock.get() - 1).is_empty());
        assert!(matches!(jobs.due(clock.get()).as_slice(), [due] if due == &key));
        daemon.shutdown().await.unwrap();
    }
}
