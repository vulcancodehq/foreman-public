use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard};

use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use foreman_protocol::{NotifyParams, WatchEvent};
use foreman_store::{
    EventPruneStats, GLOBAL_EVENT_REPO, NewEvent, NoticeRecord, PullRecord, Store, StoreResult,
    WatchCommit,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as TokioMutex, Notify, broadcast};
use tracing::info;
use uuid::Uuid;

use crate::broker::BrokerClient;
use crate::config::DaemonConfig;
use crate::error::{ForemandError, ForemandResult};
use crate::peer::Clock;
use crate::scheduler::ResourceGovernor;
use crate::sidecar::{
    DEFAULT_SIDECAR_PROBE_TIMEOUT, SidecarEndpoints, SidecarProbe, probe_all_sidecars,
};
use crate::snapshot_builder::RelationCompleteness;
use crate::tracker_write::TrackerWriteClient;

mod auth;
mod base_comparisons;
mod planning;
pub(crate) mod pr_only;
pub(crate) mod reconcile_guide;
mod repositories;
mod review_provenance;
pub(crate) mod wakes;
pub(crate) mod workflow;

pub use auth::PendingRevocation;
pub(crate) use auth::{
    ParkArmedAuthorization, lane_matches_capability, spawn_revocation_retry_loop,
};
pub(crate) use foreman_runtime::WeakLockMap;
pub(crate) use planning::{AdmissionTrigger, LoadedRepoState, RefinementProgress};
pub(crate) use pr_only::SidecarCallError;
pub(crate) use repositories::validate_checkout_path;
pub use review_provenance::ReviewerProvenance;
use review_provenance::UnixSidecarReviewerProvenance;

use auth::LaneAuth;
use base_comparisons::BaseComparisonCache;
use wakes::{Raised, Schedule, Wake, WakeCause, WakeKey};

const LAUNCH_ROLLBACK_NOTICE: &str = "notice-launch-";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedWatchEvent {
    pub seq: i64,
    pub repo: String,
    pub event: WatchEvent,
}

#[derive(Debug, Default)]
pub struct WebhookStats {
    deliveries_total: AtomicU64,
    duplicates_total: AtomicU64,
    last_delivery_unix: AtomicI64,
    last_webhook_at_by_repo: std::sync::Mutex<HashMap<String, i64>>,
}

impl WebhookStats {
    pub fn record_delivery(&self, now_unix: i64) {
        self.deliveries_total.fetch_add(1, Ordering::Relaxed);
        self.last_delivery_unix.store(now_unix, Ordering::Release);
    }
    /// Records a processed webhook delivery for a registered repository, updating ONLY that
    /// repository's canonical silence timestamp without affecting any other repository.
    pub fn record_repo_delivery(&self, repo: &str, now_unix: i64) {
        self.deliveries_total.fetch_add(1, Ordering::Relaxed);
        self.last_delivery_unix.store(now_unix, Ordering::Release);
        let key = canonical_repo_key(repo);
        let mut guard = self
            .last_webhook_at_by_repo
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .entry(key)
            .and_modify(|ts| *ts = (*ts).max(now_unix))
            .or_insert(now_unix);
    }
    pub fn record_duplicate(&self) {
        self.duplicates_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn last_delivery_unix(&self) -> Option<i64> {
        let ts = self.last_delivery_unix.load(Ordering::Acquire);
        (ts > 0).then_some(ts)
    }
    pub fn last_delivery_unix_for_repo(&self, repo: &str) -> Option<i64> {
        let key = canonical_repo_key(repo);
        self.last_webhook_at_by_repo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
    }
    pub fn last_delivery_by_repo(&self) -> HashMap<String, i64> {
        self.last_webhook_at_by_repo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn snapshot(&self) -> WebhookStatsSnapshot {
        WebhookStatsSnapshot {
            deliveries_total: self.deliveries_total.load(Ordering::Relaxed),
            duplicates_total: self.duplicates_total.load(Ordering::Relaxed),
            last_delivery_unix: self.last_delivery_unix(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookStatsSnapshot {
    pub deliveries_total: u64,
    pub duplicates_total: u64,
    pub last_delivery_unix: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyResult {
    pub dry_run: bool,
    pub notice: NoticeRecord,
}

pub use foreman_protocol::{
    ReconcileAction, ReconcileActionEntry, ReconcileResult, RegisterRepoParams as RegisterRepoInput,
};

/// The daemon's wake schedule. Raising a wake never blocks.
#[derive(Default)]
pub(crate) struct Wakes {
    schedule: std::sync::Mutex<Schedule>,
    moved: Notify,
}

impl Wakes {
    pub(crate) fn schedule(&self) -> MutexGuard<'_, Schedule> {
        self.schedule.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Completes once a due time has moved forward since the last call.
    pub(crate) async fn moved(&self) {
        self.moved.notified().await;
    }

    pub(crate) fn raise(&self, key: &WakeKey, wake: Wake) {
        let Wake { at: due, cause } = wake;
        let (change, replaced_due) = match self.schedule().raise(key, wake) {
            Raised::Scheduled => ("scheduled", None),
            Raised::Replaced(later) => ("replaced", Some(later.at)),
            Raised::Kept => return,
        };
        info!(%key, ?cause, due, replaced_due, "wake {change}");
        self.moved.notify_one();
    }

    /// Retries a failed run when GitHub's quota resets, or on the key's backoff.
    pub(crate) fn raise_after_failure(&self, key: &WakeKey, now: i64, error: &ForemandError) {
        let backoff = self.schedule().back_off(key, now);
        let at = quota_reset(error).filter(|reset| *reset > now);
        self.raise(
            key,
            Wake {
                at: at.unwrap_or(backoff),
                cause: WakeCause::PassFailed,
            },
        );
    }

    pub(crate) fn recovered(&self, key: &WakeKey) {
        self.schedule().recovered(key);
    }
}

/// Repositories whose stored default head moved and whose base is not pre-warmed yet, oldest move
/// first. Each is listed once, so later moves collapse into the first.
#[derive(Default)]
pub(crate) struct MovedDefaultHeads {
    repos: std::sync::Mutex<VecDeque<String>>,
    added: Notify,
}

impl MovedDefaultHeads {
    fn repos(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.repos.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, repo: String) {
        let mut repos = self.repos();
        if !repos.contains(&repo) {
            repos.push_back(repo);
        }
        drop(repos);
        self.added.notify_one();
    }

    pub(crate) async fn next(&self) -> String {
        loop {
            let next = self.repos().pop_front();
            match next {
                Some(repo) => return repo,
                None => self.added.notified().await,
            }
        }
    }
}

pub(crate) fn quota_reset(error: &ForemandError) -> Option<i64> {
    let error = match error {
        ForemandError::GitHub(error) => error,
        ForemandError::ConcurrencyLimit { retry_at, .. } => return *retry_at,
        _ => return None,
    };
    match error.root_cause() {
        GitHubError::RateLimited { retry_at, .. }
        | GitHubError::SecondaryRateLimited { retry_at, .. } => {
            Some(retry_at.timestamp() + i64::from(retry_at.timestamp_subsec_nanos() > 0))
        }
        _ => None,
    }
}

/// Shared control-plane state for founder and lane RPCs.
pub struct DaemonCore {
    pub config: DaemonConfig,
    pub store: Store,
    pub broker: Arc<dyn BrokerClient>,
    pub clock: Arc<dyn Clock>,
    pub governor: Arc<ResourceGovernor>,
    tracker_write: Option<Arc<dyn TrackerWriteClient>>,
    reviewer_provenance: Arc<dyn ReviewerProvenance>,
    github_sync_configured: bool,
    sidecar_endpoints: SidecarEndpoints,
    #[cfg(any(test, feature = "test-support"))]
    no_workflow_changes: bool,
    auth: LaneAuth,
    relation_completeness: std::sync::Mutex<HashMap<String, RelationCompleteness>>,
    repo_catalog: std::sync::Mutex<planning::RepoCatalogCache>,
    base_comparisons: BaseComparisonCache,
    admission_sessions: std::sync::Mutex<planning::AdmissionSessions>,
    head_observed_at: std::sync::Mutex<HashMap<(String, u64), i64>>,
    check_generations: std::sync::Mutex<HashMap<(String, u64), u64>>,
    pr_locks: WeakLockMap<(String, u64)>,
    repo_sync_locks: WeakLockMap<String>,
    watch_reconcile_locks: WeakLockMap<String>,
    pub(crate) wakes: Arc<Wakes>,
    pub(crate) moved_default_heads: MovedDefaultHeads,
    event_publish_lock: TokioMutex<()>,
    event_tx: broadcast::Sender<PersistedWatchEvent>,
    pub webhook_stats: WebhookStats,
    pub started_at_unix: i64,
}

/// Which check updates of a pull request had been applied at one moment.
#[derive(PartialEq, Eq)]
pub(crate) struct CheckFence {
    generation: u64,
    checks_json: Option<String>,
}

pub(crate) struct CoreServices {
    pub broker: Arc<dyn BrokerClient>,
    pub clock: Arc<dyn Clock>,
    pub sidecar_endpoints: SidecarEndpoints,
    pub pressure_probe: Arc<dyn foreman_runtime::HostPressureProbe>,
}

impl DaemonCore {
    pub fn new(
        config: DaemonConfig,
        store: Store,
        broker: Arc<dyn BrokerClient>,
        clock: Arc<dyn Clock>,
        sidecar_endpoints: SidecarEndpoints,
    ) -> ForemandResult<Self> {
        Self::with_services(
            config,
            store,
            CoreServices {
                broker,
                clock,
                sidecar_endpoints,
                pressure_probe: Arc::new(foreman_runtime::NativePressureProbe),
            },
        )
    }

    pub(crate) fn with_services(
        config: DaemonConfig,
        store: Store,
        services: CoreServices,
    ) -> ForemandResult<Self> {
        let CoreServices {
            broker,
            clock,
            sidecar_endpoints,
            pressure_probe,
        } = services;
        let (event_tx, _) = broadcast::channel(config.event_broadcast_capacity.max(1));
        let auth = LaneAuth::new(&config.lane_identity);
        let started_at_unix = clock.now_unix();
        let governor = Arc::new(ResourceGovernor::new(
            config.governor.clone(),
            store.clone(),
            Arc::clone(&clock),
            pressure_probe,
        ));
        let reviewer_provenance: Arc<dyn ReviewerProvenance> = Arc::new(
            UnixSidecarReviewerProvenance::new(sidecar_endpoints.reviewer.clone()),
        );
        Ok(Self {
            config,
            store,
            broker,
            clock,
            governor,
            tracker_write: None,
            reviewer_provenance,
            github_sync_configured: false,
            sidecar_endpoints,
            #[cfg(any(test, feature = "test-support"))]
            no_workflow_changes: false,
            auth,
            relation_completeness: std::sync::Mutex::new(HashMap::new()),
            repo_catalog: std::sync::Mutex::new(planning::RepoCatalogCache::default()),
            base_comparisons: BaseComparisonCache::default(),
            admission_sessions: std::sync::Mutex::default(),
            head_observed_at: std::sync::Mutex::default(),
            check_generations: std::sync::Mutex::default(),
            pr_locks: WeakLockMap::new(256),
            repo_sync_locks: WeakLockMap::new(128),
            watch_reconcile_locks: WeakLockMap::new(128),
            wakes: Arc::default(),
            moved_default_heads: MovedDefaultHeads::default(),
            event_publish_lock: TokioMutex::new(()),
            event_tx,
            webhook_stats: WebhookStats::default(),
            started_at_unix,
        })
    }

    pub(crate) fn with_github_sync_configured(mut self, configured: bool) -> Self {
        self.github_sync_configured = configured;
        self
    }

    pub(crate) fn github_sync_configured(&self) -> bool {
        self.github_sync_configured
    }

    pub fn with_tracker_write(mut self, client: Arc<dyn TrackerWriteClient>) -> Self {
        self.tracker_write = Some(client);
        self
    }

    /// Classifies every pull request as free of workflow changes, for tests that run no relay.
    #[cfg(any(test, feature = "test-support"))]
    pub fn assume_no_workflow_changes(mut self) -> Self {
        self.no_workflow_changes = true;
        self
    }

    pub fn tracker_write(&self) -> Option<&Arc<dyn TrackerWriteClient>> {
        self.tracker_write.as_ref()
    }

    pub(crate) fn reviewer_app_id(&self) -> Option<u64> {
        let writer = self.tracker_write()?;
        writer.reviewer_app_id().filter(|&id| id != 0)
    }

    pub fn with_reviewer_provenance(mut self, provenance: Arc<dyn ReviewerProvenance>) -> Self {
        self.reviewer_provenance = provenance;
        self
    }

    pub fn reviewer_provenance(&self) -> &Arc<dyn ReviewerProvenance> {
        &self.reviewer_provenance
    }

    pub(crate) async fn review_corroborates_attempt(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        attempt_id: &str,
    ) -> ForemandResult<bool> {
        Ok(self
            .reviewer_provenance
            .origin_attempt_ids(repo, pr, head_sha)
            .await?
            .contains(attempt_id))
    }

    pub fn with_pressure_probe(
        mut self,
        probe: Arc<dyn foreman_runtime::HostPressureProbe>,
    ) -> Self {
        self.governor = Arc::new(ResourceGovernor::new(
            self.config.governor.clone(),
            self.store.clone(),
            Arc::clone(&self.clock),
            probe,
        ));
        self
    }

    pub fn sidecar_endpoints(&self) -> &SidecarEndpoints {
        &self.sidecar_endpoints
    }

    pub fn uptime_secs(&self) -> u64 {
        self.clock
            .now_unix()
            .saturating_sub(self.started_at_unix)
            .max(0) as u64
    }

    pub async fn probe_sidecars(&self) -> Vec<SidecarProbe> {
        probe_all_sidecars(
            &self.sidecar_endpoints,
            DEFAULT_SIDECAR_PROBE_TIMEOUT,
            !self.config.visual_qa.is_disabled(),
        )
        .await
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<PersistedWatchEvent> {
        self.event_tx.subscribe()
    }

    pub fn event_subscriber_count(&self) -> usize {
        self.event_tx.receiver_count()
    }

    /// Returns a per-PR async mutex serializing read-modify-write mutations for `(repo, pr_number)`.
    pub fn pr_lock(&self, repo: &str, pr_number: u64) -> Arc<TokioMutex<()>> {
        self.pr_locks.get((canonical_repo_key(repo), pr_number))
    }

    /// Take this before fetching a PR's checks. The fetched list is stale once the fence no longer
    /// equals a new one taken under [`Self::pr_lock`].
    pub(crate) async fn check_fence(&self, repo: &str, pr: u64) -> ForemandResult<CheckFence> {
        let lock = self.pr_lock(repo, pr);
        let _guard = lock.lock().await;
        let stored = self.store.get_pull(repo, pr).await?;
        Ok(self.check_fence_of(repo, pr, stored.as_ref()))
    }

    /// The caller holds [`Self::pr_lock`] and read `stored` under it.
    pub(crate) fn check_fence_of(
        &self,
        repo: &str,
        pr: u64,
        stored: Option<&PullRecord>,
    ) -> CheckFence {
        let generations = self.check_generations();
        let generation = generations.get(&(canonical_repo_key(repo), pr));
        CheckFence {
            generation: generation.copied().unwrap_or_default(),
            checks_json: stored.map(|pull| pull.checks_json.clone()),
        }
    }

    /// The caller holds [`Self::pr_lock`].
    pub(crate) fn record_checks_observed(&self, repo: &str, pr: u64) {
        let mut generations = self.check_generations();
        *generations
            .entry((canonical_repo_key(repo), pr))
            .or_default() += 1;
    }

    fn check_generations(&self) -> std::sync::MutexGuard<'_, HashMap<(String, u64), u64>> {
        self.check_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// GitHub's latest time at which an open PR's stored head was known to be current. Nothing
    /// older may move that head. Read and write it under [`Self::pr_lock`].
    pub(crate) fn head_observed_at(&self, repo: &str, pr: u64) -> Option<i64> {
        self.head_times()
            .get(&(canonical_repo_key(repo), pr))
            .copied()
    }

    /// Ignores a time of 0, which means GitHub sent none.
    pub(crate) fn record_head_observed(&self, repo: &str, pr: u64, updated_at: i64) {
        if updated_at > 0 {
            let mut times = self.head_times();
            let latest = times
                .entry((canonical_repo_key(repo), pr))
                .or_insert(updated_at);
            *latest = (*latest).max(updated_at);
        }
    }

    pub(crate) fn forget_head_observed(&self, repo: &str, pr: u64) {
        self.head_times().remove(&(canonical_repo_key(repo), pr));
    }

    /// Records the head GitHub returned for a stored PR, unless a push has moved it since. With no
    /// earlier observation, the head is current at least up to the row's own time.
    pub(crate) fn confirm_head(&self, stored: &PullRecord, head_sha: &str, updated_at: i64) {
        if !stored.state.eq_ignore_ascii_case("open") {
            self.forget_head_observed(&stored.repo, stored.number);
        } else if stored.head_sha.eq_ignore_ascii_case(head_sha) {
            let floor = match self.head_observed_at(&stored.repo, stored.number) {
                Some(known) => known,
                None => stored.updated_at,
            };
            self.record_head_observed(&stored.repo, stored.number, updated_at.max(floor));
        }
    }

    fn head_times(&self) -> std::sync::MutexGuard<'_, HashMap<(String, u64), i64>> {
        self.head_observed_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns a per-repository async mutex serializing `sync_repo` operations for `repo`.
    pub fn repo_sync_lock(&self, repo: &str) -> Arc<TokioMutex<()>> {
        self.repo_sync_locks.get(canonical_repo_key(repo))
    }

    pub(crate) fn watch_reconcile_lock(&self, repo: &str) -> Arc<TokioMutex<()>> {
        self.watch_reconcile_locks.get(canonical_repo_key(repo))
    }

    pub async fn emit_event(&self, event: WatchEvent) -> ForemandResult<PersistedWatchEvent> {
        let (_, persisted) = self
            .commit_event(event, |row, now| async move {
                let (seq, stats) = self.store.append_event_and_prune(row, now).await?;
                Ok(((), seq, stats))
            })
            .await?;
        Ok(persisted)
    }

    pub(crate) async fn commit_event<T, F, Fut>(
        &self,
        event: WatchEvent,
        commit: F,
    ) -> ForemandResult<(T, PersistedWatchEvent)>
    where
        F: FnOnce(NewEvent, i64) -> Fut,
        Fut: Future<Output = StoreResult<(T, i64, EventPruneStats)>>,
    {
        let new_ev = build_new_event(&event)?;
        let repo = new_ev.repo.clone();
        let _revocation_wake =
            matches!(event, WatchEvent::LaneParkedArmed { .. }).then(|| self.revocation_wake());
        let _guard = self.event_publish_lock.lock().await;
        let (value, seq, _) = commit(new_ev, self.clock.now_unix()).await?;
        if changes_lanes(&event) {
            self.wake_watch(&repo, WakeCause::LaneChanged);
        }
        let persisted = PersistedWatchEvent { seq, repo, event };
        let _ = self.event_tx.send(persisted.clone());
        Ok((value, persisted))
    }

    pub(crate) async fn commit_optional_event<F, Fut>(
        &self,
        event: WatchEvent,
        commit: F,
    ) -> ForemandResult<Option<PersistedWatchEvent>>
    where
        F: FnOnce(NewEvent, i64) -> Fut,
        Fut: Future<Output = StoreResult<Option<(i64, EventPruneStats)>>>,
    {
        let new_ev = build_new_event(&event)?;
        let repo = new_ev.repo.clone();
        let _guard = self.event_publish_lock.lock().await;
        let Some((seq, _)) = commit(new_ev, self.clock.now_unix()).await? else {
            return Ok(None);
        };
        if changes_lanes(&event) {
            self.wake_watch(&repo, WakeCause::LaneChanged);
        }
        let persisted = PersistedWatchEvent { seq, repo, event };
        let _ = self.event_tx.send(persisted.clone());
        Ok(Some(persisted))
    }

    pub(crate) async fn commit_derived_events<T, F, Fut>(
        &self,
        commit: F,
    ) -> ForemandResult<(T, Vec<PersistedWatchEvent>)>
    where
        F: FnOnce(i64) -> Fut,
        Fut: Future<Output = StoreResult<(T, Vec<(i64, WatchEvent)>, EventPruneStats)>>,
    {
        let _guard = self.event_publish_lock.lock().await;
        let (value, committed, _) = commit(self.clock.now_unix()).await?;
        let mut persisted = Vec::with_capacity(committed.len());
        let mut wake_repos = HashSet::new();
        for (seq, event) in committed {
            let repo = build_new_event(&event)?.repo;
            if changes_lanes(&event) {
                wake_repos.insert(repo.clone());
            }
            let item = PersistedWatchEvent { seq, repo, event };
            let _ = self.event_tx.send(item.clone());
            persisted.push(item);
        }
        for repo in wake_repos {
            self.wake_watch(&repo, WakeCause::LaneChanged);
        }
        Ok((value, persisted))
    }

    /// Projects the repository again now. The change must already be stored.
    pub(crate) fn wake_watch(&self, repo: &str, cause: WakeCause) {
        let repo = canonical_repo_key(repo);
        let at = self.clock.now_unix();
        self.wakes
            .raise(&WakeKey::Watch { repo }, Wake { at, cause });
    }

    pub(crate) async fn commit_watch_state<S, C, F>(
        &self,
        repo: &str,
        now: i64,
        compute: F,
    ) -> ForemandResult<()>
    where
        S: serde::de::DeserializeOwned + serde::Serialize,
        C: Into<WatchCommit<S>>,
        F: FnOnce(Option<S>) -> C + Send + 'static,
    {
        let repo = canonical_repo_key(repo);
        let _guard = self.event_publish_lock.lock().await;
        let committed = self
            .store
            .reconcile_watch_state_with_events(&repo, now, compute)
            .await?;
        for (seq, event) in committed {
            let _ = self.event_tx.send(PersistedWatchEvent {
                seq,
                repo: repo.clone(),
                event,
            });
        }
        Ok(())
    }

    pub(crate) async fn persist_notice(&self, notice: NoticeRecord) -> ForemandResult<()> {
        self.commit_event(notice_event(&notice), |row, now| {
            self.store.upsert_notice_with_event(notice, row, now)
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn persist_notice_if_absent(
        &self,
        notice: NoticeRecord,
    ) -> ForemandResult<bool> {
        Ok(self
            .commit_optional_event(notice_event(&notice), |row, now| {
                self.store
                    .insert_notice_if_absent_with_event(notice, row, now)
            })
            .await?
            .is_some())
    }

    pub async fn latest_event_cursor(&self) -> ForemandResult<i64> {
        self.latest_event_cursor_for_repo(None).await
    }

    pub async fn latest_event_cursor_for_repo(&self, repo: Option<&str>) -> ForemandResult<i64> {
        Ok(self.store.latest_event_cursor_for_repo(repo).await?)
    }

    pub async fn emit_notice(&self, params: NotifyParams) -> ForemandResult<NotifyResult> {
        let NotifyParams {
            repo,
            kind,
            message,
            issue,
            pr,
            dry_run,
        } = params;
        let slug = RepoSlug::parse(&repo)?.canonical();
        let name = slug.as_str();
        if message.trim().is_empty() {
            return Err(ForemandError::InvalidParams(
                "notice message must not be empty".to_owned(),
            ));
        }
        if issue == Some(0) {
            return Err(ForemandError::InvalidParams(
                "notice issue must be positive".to_owned(),
            ));
        }
        if pr == Some(0) {
            return Err(ForemandError::InvalidParams(
                "notice pr must be positive".to_owned(),
            ));
        }
        self.store
            .get_repo(name)
            .await?
            .ok_or_else(|| ForemandError::NotFound {
                entity: "repo",
                key: name.to_owned(),
            })?;
        let now = self.clock.now_unix();
        let notice = NoticeRecord {
            notice_id: format!("notice-{}", Uuid::new_v4()),
            repo: name.to_owned(),
            kind,
            message,
            issue,
            pr,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        };
        if !dry_run {
            self.persist_notice(notice.clone()).await?;
        }
        Ok(NotifyResult { dry_run, notice })
    }

    pub async fn shutdown(&self) -> ForemandResult<()> {
        self.store.shutdown().await?;
        Ok(())
    }
}

/// The projection's own events are not listed: they would make it run again.
fn changes_lanes(event: &WatchEvent) -> bool {
    match event {
        WatchEvent::LaneStarted { .. }
        | WatchEvent::LaneParkedArmed { .. }
        | WatchEvent::LaneResumed { .. }
        | WatchEvent::LaneExited { .. } => true,
        WatchEvent::NoticeEmitted { notice_id, .. } => {
            notice_id.starts_with(LAUNCH_ROLLBACK_NOTICE)
        }
        _ => false,
    }
}

pub(crate) fn notice_event(notice: &NoticeRecord) -> WatchEvent {
    WatchEvent::NoticeEmitted {
        repo: notice.repo.clone(),
        notice_id: notice.notice_id.clone(),
        kind: notice.kind,
        message: notice.message.clone(),
        ts_unix: notice.created_at,
    }
}

pub(crate) fn build_new_event(event: &WatchEvent) -> StoreResult<NewEvent> {
    let mut new_ev = NewEvent::from_watch_event(event)?;
    if new_ev.repo != GLOBAL_EVENT_REPO {
        new_ev.repo = canonical_repo_key(&new_ev.repo);
    }
    Ok(new_ev)
}

fn canonical_repo_key(repo: &str) -> String {
    RepoSlug::parse(repo)
        .map(|s| s.canonical().as_str().to_owned())
        .unwrap_or_else(|_| repo.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_repository_that_keeps_moving_does_not_starve_the_others() {
        let heads = MovedDefaultHeads::default();
        for repo in ["a/a", "a/a", "b/b", "a/a"] {
            heads.add(repo.to_owned());
        }
        for expected in ["a/a", "b/b", "a/a", "a/a"] {
            assert_eq!(heads.next().await, expected);
            heads.add("a/a".to_owned());
            heads.add("a/a".to_owned());
        }
        assert_eq!(heads.next().await, "a/a");
        assert!(heads.repos().is_empty());
    }
}
