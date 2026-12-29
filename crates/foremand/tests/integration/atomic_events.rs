use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use foreman_git::{ConflictCheck, RepoSlug};
use foreman_github::GitHubError;
use foreman_protocol::{LaneExitOutcome, LaneState, MergeableLocal, PressureLevel, WatchEvent};
use foreman_runtime::{
    BoxFuture, LaneRuntime, LocalPosixRuntime, PortAllocator, PortPoolConfig, ProcessIdentity,
    RuntimeError, SignalAuthority, SpawnSpec, SpawnedLane, StaticPressureProbe, StopAction,
};
use foreman_store::sidecar::PullFollowUp;
use foreman_store::test_support::{make_issue, make_pull, make_repo, starting_lane};
use foreman_store::tracker::PullEffects;
use foreman_store::{
    LaneRecord, LaneTransition, PrFilesUpdate, PullRecord, RepoRecord, format_rfc3339_utc,
};
use foreman_test_support::{AtomicClock, rpc_ok};
use foremand::test_support::{
    MockPull, MockTrackerClient, RecordedCall, WhClient, seed_repo_catalog, test_daemon_config,
};
use foremand::{
    BrokerClient, BrokerPingResult, DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder,
    ForemandDaemon, ForemandError, ForemandResult, HydratedRelations, InMemoryBrokerClient,
    MergePlanDecision, MergePlanEvaluator, MergePlanRequest, MintLaneCapRequest,
    MintedLaneCapability, TimeSource, TrackerDeltaClient, WakeHandlingMode,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::harness::ApproveMergePlan;

const REPO: &str = "acme/app";
const SECRET: &str = "atomic-events";
const NOW: i64 = 1_797_166_800;

fn sha(letter: char) -> String {
    letter.to_string().repeat(40)
}

#[derive(Default)]
struct RemotePulls(Mutex<Vec<DeltaPull>>);

impl TrackerDeltaClient for RemotePulls {
    fn fetch_issues_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        let items = self.0.lock().unwrap().clone();
        Box::pin(async { Ok(DeltaFetchOutcome::Modified { items, etag: None }) })
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(async { Ok(HydratedRelations::complete(Vec::new())) })
    }
}

#[derive(Default)]
struct HeldBroker {
    broker: InMemoryBrokerClient,
    revokes: Arc<tokio::sync::Mutex<()>>,
}

impl BrokerClient for HeldBroker {
    fn mint_capability(
        &self,
        request: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>> {
        self.broker.mint_capability(request)
    }

    fn revoke_capability(
        &self,
        cap_id: Uuid,
        exp_unix: Option<i64>,
    ) -> BoxFuture<'_, ForemandResult<bool>> {
        Box::pin(async move {
            drop(self.revokes.lock().await);
            self.broker.revoke_capability(cap_id, exp_unix).await
        })
    }

    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>> {
        self.broker.ping()
    }

    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<Value>> {
        self.broker.rate_limit_snapshot()
    }
}

struct SurvivingLanes {
    ports: PortAllocator,
    exits: Mutex<HashMap<ProcessIdentity, oneshot::Sender<LaneExitOutcome>>>,
}

impl LaneRuntime for SurvivingLanes {
    fn spawn(&self, _: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
        panic!("queued wakes and parking must not spawn a lane")
    }

    fn stop(
        &self,
        identity: ProcessIdentity,
        _: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
        self.exits.lock().unwrap().remove(&identity);
        Box::pin(async { Ok(LaneExitOutcome::Unknown) })
    }

    fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>> {
        let (exit, exited) = oneshot::channel();
        self.exits.lock().unwrap().insert(identity, exit);
        Box::pin(async { Ok(exited) })
    }

    fn register_signal_authority(
        &self,
        _: ProcessIdentity,
        _: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn port_allocator(&self) -> &PortAllocator {
        &self.ports
    }
}

struct HostTime(AtomicI64);

impl TimeSource for HostTime {
    fn monotonic_secs(&self) -> u64 {
        0
    }

    fn wall_unix(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Planner {
    unavailable: AtomicBool,
}

impl MergePlanEvaluator for Planner {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(ForemandError::BrokerUnavailable("planner is down".into()))
            });
        }
        ApproveMergePlan.evaluate(request)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Head,
    Base,
    Conflict,
    CheckFailed,
    ChecksPassed,
    ReviewChangesRequested,
}
use Change::{Base, CheckFailed, ChecksPassed, Conflict, Head, ReviewChangesRequested};

const CHANGES: [Change; 6] = [
    Base,
    Conflict,
    CheckFailed,
    ChecksPassed,
    ReviewChangesRequested,
    Head,
];

impl Change {
    const fn event(self) -> &'static str {
        match self {
            Head => "pr_head_changed",
            Base => "pr_base_changed",
            Conflict => "pr_conflict_detected",
            CheckFailed => "check_failed",
            ChecksPassed => "checks_passed",
            ReviewChangesRequested => "review_changes_requested",
        }
    }

    fn webhook(self, pr: u64) -> (&'static str, Value) {
        let check = |conclusion: &str| {
            json!({ "action": "completed", "check_run": {
                "id": 1, "name": "CI", "head_sha": sha('a'), "status": "completed",
                "conclusion": conclusion, "pull_requests": [{ "number": pr }]
            }})
        };
        let pull = |head: char, base: char, base_ref: &str| {
            json!({
                "number": pr, "state": "open", "body": format!("Closes #{pr}"),
                "updated_at": format_rfc3339_utc(NOW + 10),
                "head": { "sha": sha(head), "ref": format!("fix/{pr}-example") },
                "base": { "sha": sha(base), "ref": base_ref }
            })
        };
        let (event, mut body) = match self {
            Head => (
                "pull_request",
                json!({ "action": "synchronize", "before": sha('a'), "after": sha('c'),
                    "pull_request": pull('c', 'b', "main") }),
            ),
            Base => (
                "pull_request",
                json!({ "action": "edited", "changes": { "base": { "ref": { "from": "main" } } },
                    "pull_request": pull('a', 'd', "release") }),
            ),
            CheckFailed => ("check_run", check("failure")),
            ChecksPassed => ("check_run", check("success")),
            ReviewChangesRequested => (
                "pull_request_review",
                json!({ "action": "submitted", "pull_request": { "number": pr }, "review": {
                    "id": 1, "state": "changes_requested", "user": { "login": "alice" }
                }}),
            ),
            Conflict => unreachable!("conflicts come from the local oracle"),
        };
        body["repository"] = json!({ "full_name": REPO });
        (event, body)
    }
}

struct Host {
    dir: TempDir,
    wake_handling: WakeHandlingMode,
    remote: Arc<RemotePulls>,
    github: Arc<MockTrackerClient>,
    planner: Arc<Planner>,
    time: Arc<HostTime>,
    broker: Arc<HeldBroker>,
}

impl Host {
    async fn boot(&self) -> ForemandDaemon {
        let mut config = test_daemon_config(self.dir.path(), Some(SECRET));
        config.wake_handling = self.wake_handling;
        let spawns_lanes = self.wake_handling == WakeHandlingMode::AutoSpawn;
        config.stop_running_lanes_on_shutdown = spawns_lanes;
        let ports = PortPoolConfig {
            base_port: 50_000,
            stride: 16,
            max_slots: 32,
        };
        let runtime: Arc<dyn LaneRuntime> = if spawns_lanes {
            Arc::new(LocalPosixRuntime::new(ports).unwrap())
        } else {
            Arc::new(SurvivingLanes {
                ports: PortAllocator::new(ports).unwrap(),
                exits: Mutex::default(),
            })
        };
        let daemon = ForemandBuilder::new(config)
            .with_broker(self.broker.clone())
            .with_runtime(runtime)
            .with_clock(AtomicClock::arc(NOW + 60))
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Normal,
            )))
            .with_delta_client(self.remote.clone())
            .with_tracker_write(self.github.clone())
            .with_merge_planner(self.planner.clone())
            .with_time_source(self.time.clone())
            .start()
            .await
            .unwrap();
        seed_repo_catalog(
            daemon.core(),
            REPO,
            "main",
            Some(
                "contract: 2\nareas: [core]\nmerge:\n  auto: true\n  required_checks: [CI]\nlanes:\n  max_parallel: 8\n  max_running: 8\n",
            ),
        );
        daemon
    }
}

fn catalog_read(call: &RecordedCall) -> bool {
    matches!(
        call,
        RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed")
    ) || matches!(
        call,
        RecordedCall::RestGet(path) if path.contains("/rules/branches/")
    )
}

const SETTLING: &str = "UPDATE ON repo_watch_state WHEN NEW.state_json LIKE '%\"follow_ups\":[]%'";

#[derive(Clone, Copy, Debug)]
enum Recovery {
    Restart,
    CatchUp,
}

struct Rig {
    host: Host,
    daemon: ForemandDaemon,
    deliveries: AtomicU32,
}

impl Rig {
    async fn start(last_sync_at: Option<i64>) -> Self {
        Self::start_with(last_sync_at, WakeHandlingMode::QueueForResume).await
    }

    async fn start_with(last_sync_at: Option<i64>, wake_handling: WakeHandlingMode) -> Self {
        let host = Host {
            dir: TempDir::new().unwrap(),
            wake_handling,
            remote: Arc::default(),
            github: Arc::new(MockTrackerClient::new(1)),
            planner: Arc::default(),
            time: Arc::new(HostTime(AtomicI64::new(NOW))),
            broker: Arc::default(),
        };
        let daemon = host.boot().await;
        let repo = RepoRecord {
            default_sha: Some(sha('b')),
            config_yaml: Some(
                "contract: 2\nareas: [core]\nmerge:\n  auto: true\n  required_checks: [CI]\nlanes:\n  max_parallel: 8\n  max_running: 8\n"
                    .into(),
            ),
            last_sync_at,
            ..make_repo(REPO)
        };
        daemon.core().store.upsert_repo(repo).await.unwrap();
        Self {
            host,
            daemon,
            deliveries: AtomicU32::new(0),
        }
    }

    async fn recover(self, recovery: Recovery) -> Self {
        if let Recovery::CatchUp = recovery {
            self.host.time.0.fetch_add(3_600, Ordering::SeqCst);
            let sweep = self.daemon.trigger_catchup_tick().await.unwrap().unwrap();
            assert_eq!(sweep.succeeded.len(), 1);
            return self;
        }
        self.daemon.shutdown().await.unwrap();
        let daemon = self.host.boot().await;
        rpc_ok(daemon.socket_path(), "bootstrap", json!({ "repo": REPO })).await;
        Self { daemon, ..self }
    }

    async fn execute(&self, sql: String) {
        let store = &self.daemon.core().store;
        store
            .write_tx(move |tx| {
                tx.execute(&sql, [])?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn refuse(&self, trigger: &str, write: &str) {
        self.execute(format!(
            "CREATE TRIGGER {trigger} BEFORE {write}
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END"
        ))
        .await;
    }

    async fn allow(&self, trigger: &str) {
        self.execute(format!("DROP TRIGGER {trigger}")).await;
    }

    async fn seed_files(&self, pr: u64, files: Vec<String>) {
        let update = PrFilesUpdate {
            repo: REPO,
            pr_number: pr,
            head_sha: &sha('a'),
            files,
            updated_at: NOW,
        };
        let store = &self.daemon.core().store;
        store.set_pr_files(update).await.unwrap();
    }

    async fn seed_issue(&self, number: u64) {
        let mut issue = make_issue(REPO, number, "open");
        issue.body = format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n## Out of scope\nNone\n\n## Choices made\nDirect\n\n## Foreman\n```yaml\nlane:\n  base: {}\n  refreshed_at: {}\n  touches: [src/{number}.rs]\n```\n",
            sha('b'),
            format_rfc3339_utc(NOW)
        );
        let store = &self.daemon.core().store;
        store.upsert_issue(issue).await.unwrap();
    }

    async fn seed_pull(&self, pr: u64, closes: &[u64]) {
        let branch = format!("fix/{pr}-example");
        let store = &self.daemon.core().store;
        let pull = PullRecord {
            branch: branch.clone(),
            closing_issues: closes.to_vec(),
            updated_at: NOW,
            ..make_pull(REPO, pr, &sha('a'), &sha('b'))
        };
        store.upsert_pull(pull).await.unwrap();
        self.seed_files(pr, vec![format!("src/{pr}.rs")]).await;
        for &issue in closes {
            self.seed_issue(issue).await;
        }
        let mut live = MockPull::open(&branch, &sha('a'), closes.to_vec());
        live.node["baseRefOid"] = json!(sha('b'));
        self.host.github.seed_pull(REPO, pr, live);
    }

    async fn seed_lane(&self, issue: u64, pr: u64, state: LaneState) -> String {
        let id = Uuid::new_v4().to_string();
        let running = state == LaneState::Running;
        let lane = LaneRecord {
            state,
            pr_number: Some(pr),
            pid: running.then(|| 50_000 + u32::try_from(pr).unwrap()),
            start_time_ns: running.then_some(100),
            workspace_path: None,
            port_base: None,
            capability_id: Some(Uuid::new_v4().to_string()),
            ..starting_lane(&id, REPO, issue, 1)
        };
        let store = &self.daemon.core().store;
        store.insert_lane(lane).await.unwrap();
        id
    }

    async fn pull(&self, pr: u64) -> PullRecord {
        let store = &self.daemon.core().store;
        store.get_pull(REPO, pr).await.unwrap().unwrap()
    }

    async fn report(&self, change: Change, pr: u64) -> bool {
        if change == Conflict {
            let check = ConflictCheck {
                pr_number: pr,
                base_sha: sha('b'),
                head_sha: sha('a'),
                merge_base_sha: Some(sha('e')),
                mergeable: MergeableLocal::Conflicting,
                tree_oid: None,
                conflicting_files: vec!["shared.txt".into()],
            };
            let ctx = self.daemon.sync_context().unwrap();
            return ctx
                .apply_conflict_checks(REPO, &sha('b'), &[check])
                .await
                .is_ok();
        }
        let (event, body) = change.webhook(pr);
        let number = self.deliveries.fetch_add(1, Ordering::SeqCst);
        let delivery = format!("delivery-{number}");
        let body = serde_json::to_vec(&body).unwrap();
        let webhooks = WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET));
        let (status, _) = webhooks
            .raw(Some(event), Some(&delivery), None, &body)
            .await;
        status == 200
    }

    async fn count(&self, kind: &str, pr: u64) -> usize {
        let store = &self.daemon.core().store;
        let events = store.query_events_since(Some(REPO), 0, 200).await.unwrap();
        events
            .iter()
            .filter(|event| event.event_type == kind && event.pr == Some(pr))
            .count()
    }

    async fn lane_state(&self, attempt_id: &str) -> LaneState {
        let store = &self.daemon.core().store;
        store.get_lane(attempt_id).await.unwrap().unwrap().state
    }

    async fn park(&self, attempt_id: &str, pr: u64) {
        self.host.github.arm_pull(REPO, pr);
        rpc_ok(
            self.daemon.socket_path(),
            "lane.park_armed",
            json!({ "attempt_id": attempt_id, "pr_number": pr }),
        )
        .await;
    }

    async fn resume_by_hand(&self, attempt_id: &str) {
        let store = &self.daemon.core().store;
        store.begin_lane_resume(attempt_id, None).await.unwrap();
        let running = LaneTransition::Running {
            pid: Some(60_000),
            start_time_ns: Some(200),
            thread_id: None,
        };
        store.transition_lane(attempt_id, running).await.unwrap();
    }

    async fn queued_resumes(&self, attempt_id: &str) -> usize {
        let store = &self.daemon.core().store;
        let events = store.query_events_since(Some(REPO), 0, 200).await.unwrap();
        events
            .iter()
            .map(|event| serde_json::from_str(&event.payload_json).unwrap())
            .filter(|event| {
                matches!(event, WatchEvent::NoticeEmitted { notice_id, .. }
                    if notice_id.contains(attempt_id))
            })
            .count()
    }
}

#[tokio::test]
async fn a_change_whose_event_cannot_be_stored_is_processed_again_and_announced_once() {
    for restart in [false, true] {
        let mut rig = Rig::start(Some(NOW)).await;
        let ctx = rig.daemon.sync_context().unwrap().clone();
        let syncer = rig.daemon.delta_syncer().unwrap().clone();
        syncer.sync_repo(&ctx, REPO).await.unwrap();
        drop((ctx, syncer));

        rig.refuse("events_down", "INSERT ON events").await;
        let mut changed_without_event = Vec::new();
        for (pr, change) in (1..).zip(CHANGES) {
            rig.seed_pull(pr, &[pr]).await;
            let before = rig.pull(pr).await;
            assert!(!rig.report(change, pr).await, "{change:?}");
            if rig.pull(pr).await != before {
                changed_without_event.push(change);
            }
        }
        rig.allow("events_down").await;
        if restart {
            rig = rig.recover(Recovery::Restart).await;
        }

        let mut announced = Vec::new();
        for (pr, change) in (1..).zip(CHANGES) {
            for _ in 0..2 {
                assert!(rig.report(change, pr).await, "{change:?}");
            }
            announced.push((change, rig.count(change.event(), pr).await));
        }
        assert_eq!(
            (changed_without_event, announced),
            (Vec::new(), CHANGES.map(|change| (change, 1)).to_vec()),
            "restarted: {restart}"
        );
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_repository_awaiting_its_first_sync_wakes_lanes_without_announcing_changes() {
    let rig = Rig::start(None).await;
    for (pr, change) in (1..).zip(CHANGES) {
        rig.seed_pull(pr, &[pr]).await;
        let lane = rig.seed_lane(pr, pr, LaneState::ParkedArmed).await;
        assert!(rig.report(change, pr).await, "{change:?}");
        let wakes = matches!(change, Conflict | CheckFailed | ReviewChangesRequested);
        let queued = rig.queued_resumes(&lane).await;
        let seen = (rig.count(change.event(), pr).await, queued);
        assert_eq!(seen, (0, usize::from(wakes)), "{change:?}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_base_change_seen_by_the_first_sync_after_a_restart_is_announced_once() {
    let mut rig = Rig::start(Some(NOW)).await;
    rig.seed_pull(1, &[1]).await;
    assert!(rig.report(CheckFailed, 1).await);
    let pull = |base_ref: &str, base: char, updated_at| DeltaPull {
        number: 1,
        head_sha: sha('a'),
        base_sha: sha(base),
        base_ref: base_ref.into(),
        branch: "fix/1-example".into(),
        state: "open".into(),
        draft: false,
        auto_merge: false,
        body: None,
        closing_issues: vec![1],
        merge_sha: None,
        updated_at,
    };
    let mut counts = Vec::new();
    for seen in [
        pull("main", 'b', NOW + 1),
        pull("main", 'c', NOW + 2),
        pull("release", 'd', NOW + 3),
        pull("release", 'e', NOW + 4),
    ] {
        *rig.host.remote.0.lock().unwrap() = vec![seen];
        rig = rig.recover(Recovery::Restart).await;
        counts.push(rig.count(Base.event(), 1).await);
    }
    assert_eq!(counts, [0, 0, 1, 1]);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_wake_that_could_not_be_queued_is_queued_once_unless_its_reason_is_gone() {
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start(Some(NOW)).await;
        let changes = [CheckFailed, ReviewChangesRequested, Conflict, CheckFailed];
        let closed = 4;
        rig.refuse("notices_down", "INSERT ON notices").await;
        let mut lanes = Vec::new();
        for (pr, change) in (1..).zip(changes) {
            rig.seed_pull(pr, &[pr]).await;
            lanes.push(rig.seed_lane(pr, pr, LaneState::ParkedArmed).await);
            assert!(rig.report(change, pr).await, "{change:?}");
            assert_eq!(rig.count(change.event(), pr).await, 1, "{change:?}");
        }
        rig.allow("notices_down").await;
        let pull = rig.pull(closed).await;
        *rig.host.remote.0.lock().unwrap() = vec![DeltaPull {
            number: closed,
            head_sha: pull.head_sha,
            base_sha: pull.base_sha,
            base_ref: "main".into(),
            branch: pull.branch,
            state: "closed".into(),
            draft: false,
            auto_merge: false,
            body: None,
            closing_issues: vec![closed],
            merge_sha: None,
            updated_at: NOW + 40,
        }];
        for pass in 1..=2 {
            rig = rig.recover(recovery).await;
            for ((pr, change), lane) in (1..).zip(changes).zip(&lanes) {
                let queued = rig.queued_resumes(lane).await;
                let seen = (rig.count(change.event(), pr).await, queued);
                let expected = (1, usize::from(pr != closed));
                assert_eq!(seen, expected, "{recovery:?} {pass}, PR {pr}, {change:?}");
            }
        }
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_wake_interrupted_after_a_notice_queues_only_the_lanes_that_are_left() {
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start(Some(NOW)).await;
        rig.seed_pull(1, &[1, 2]).await;
        rig.seed_files(1, Vec::new()).await;
        let first = rig.seed_lane(1, 1, LaneState::ParkedArmed).await;
        let second = rig.seed_lane(2, 1, LaneState::ParkedArmed).await;
        rig.refuse(
            "second_notice_down",
            &format!("INSERT ON notices WHEN NEW.notice_id LIKE '%{second}%'"),
        )
        .await;
        rig.refuse("settling_down", SETTLING).await;
        assert!(rig.report(CheckFailed, 1).await);

        let store = rig.daemon.core().store.clone();
        let notices = store.list_notices(Some(REPO), false).await.unwrap();
        let [notice] = notices.try_into().unwrap();
        assert!(notice.notice_id.contains(&first));
        assert!(
            store
                .acknowledge_notice(&notice.notice_id, NOW)
                .await
                .unwrap()
        );
        drop(store);
        rig.allow("second_notice_down").await;
        for _ in 0..2 {
            rig = rig.recover(recovery).await;
        }
        rig.allow("settling_down").await;
        rig = rig.recover(recovery).await;

        for lane in [&first, &second] {
            assert_eq!(rig.queued_resumes(lane).await, 1, "{recovery:?}");
        }
        let store = rig.daemon.core().store.clone();
        let stored = store.get_notice(&notice.notice_id).await.unwrap().unwrap();
        assert!(stored.acknowledged, "{recovery:?}");
        drop(store);

        assert!(rig.report(ChecksPassed, 1).await);
        assert!(rig.report(CheckFailed, 1).await);
        for lane in [&first, &second] {
            assert_eq!(rig.queued_resumes(lane).await, 2, "{recovery:?}");
        }
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_lane_whose_resume_could_not_be_stored_is_resumed_without_waking_the_others_again() {
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start_with(Some(NOW), WakeHandlingMode::AutoSpawn).await;
        let declined_pr = 3;
        rig.seed_pull(declined_pr, &[declined_pr]).await;
        let declined = rig.seed_lane(3, declined_pr, LaneState::ParkedArmed).await;
        let store = rig.daemon.core().store.clone();
        store.delete_pr_files(REPO, declined_pr).await.unwrap();
        drop(store);
        assert!(rig.report(CheckFailed, declined_pr).await);
        rig.seed_files(declined_pr, Vec::new()).await;

        rig.seed_pull(1, &[1, 2]).await;
        rig.seed_files(1, Vec::new()).await;
        let resumed = rig.seed_lane(1, 1, LaneState::ParkedArmed).await;
        let failed = rig.seed_lane(2, 1, LaneState::ParkedArmed).await;
        rig.refuse(
            "resume_down",
            &format!(
                "UPDATE OF state ON lanes
                 WHEN NEW.state = 'resuming' AND NEW.attempt_id = '{failed}'"
            ),
        )
        .await;
        assert!(rig.report(CheckFailed, 1).await);
        assert_eq!(rig.lane_state(&resumed).await, LaneState::Running);
        assert_eq!(rig.lane_state(&failed).await, LaneState::ParkedArmed);
        rig.park(&resumed, 1).await;

        rig.allow("resume_down").await;
        rig = rig.recover(recovery).await;
        let mut states = Vec::new();
        for lane in [&failed, &resumed, &declined] {
            states.push(rig.lane_state(lane).await);
        }
        assert_eq!(
            states,
            [
                LaneState::Running,
                LaneState::ParkedArmed,
                LaneState::ParkedArmed
            ],
            "{recovery:?}"
        );
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_lane_resumed_before_its_wake_was_settled_is_not_resumed_again_once_parked() {
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start_with(Some(NOW), WakeHandlingMode::AutoSpawn).await;
        rig.seed_pull(1, &[1]).await;
        let lane = rig.seed_lane(1, 1, LaneState::ParkedArmed).await;
        rig.refuse("settling_down", SETTLING).await;
        assert!(rig.report(CheckFailed, 1).await);
        assert_eq!(rig.lane_state(&lane).await, LaneState::Running);
        rig.park(&lane, 1).await;
        for _ in 0..2 {
            rig = rig.recover(recovery).await;
            assert_eq!(rig.lane_state(&lane).await, LaneState::ParkedArmed);
        }
        rig.allow("settling_down").await;

        assert!(rig.report(ChecksPassed, 1).await);
        assert!(rig.report(CheckFailed, 1).await);
        assert_eq!(rig.lane_state(&lane).await, LaneState::Running);
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_lane_resumed_after_its_pull_was_armed_is_not_parked_again() {
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start(Some(NOW)).await;
        rig.seed_pull(1, &[1]).await;
        let lane = rig.seed_lane(1, 1, LaneState::Running).await;
        let parked = format!(
            "{SETTLING} AND EXISTS
             (SELECT 1 FROM lanes WHERE attempt_id = '{lane}' AND state = 'parked_armed')"
        );
        rig.refuse("settling_down", &parked).await;
        assert!(rig.report(ChecksPassed, 1).await);
        assert_eq!(rig.lane_state(&lane).await, LaneState::ParkedArmed);
        rig.allow("settling_down").await;

        rig.resume_by_hand(&lane).await;
        rig = rig.recover(recovery).await;
        assert_eq!(rig.lane_state(&lane).await, LaneState::Running);
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_lane_that_parks_itself_leaves_its_arm_owed_until_it_runs_again() {
    let mut rig = Rig::start(Some(NOW)).await;
    rig.seed_pull(1, &[1]).await;
    let lane = rig.seed_lane(1, 1, LaneState::Running).await;
    let fault = ArmFault::PlannerDown;
    fault.set(&rig.host);
    assert!(rig.report(ChecksPassed, 1).await);
    rig.park(&lane, 1).await;
    rig.host
        .github
        .update_pull(REPO, 1, |pull| pull["autoMergeRequest"] = Value::Null);
    fault.clear(&rig.host, 1);
    rig.resume_by_hand(&lane).await;
    rig = rig.recover(Recovery::CatchUp).await;
    assert_eq!(rig.lane_state(&lane).await, LaneState::ParkedArmed);
    assert_eq!(rig.host.github.write_count(), 1);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn finishing_an_arm_leaves_an_arm_that_became_owed_meanwhile() {
    for head in [sha('c'), sha('a')] {
        let mut rig = Rig::start(Some(NOW)).await;
        rig.seed_pull(1, &[1]).await;
        let lane = rig.seed_lane(1, 1, LaneState::Running).await;
        let mut events = rig.daemon.core().subscribe_events();
        let unfinished = rig.host.broker.revokes.clone().lock_owned().await;
        let owe_next = async {
            while !matches!(
                events.recv().await.unwrap().event,
                WatchEvent::LaneParkedArmed { .. }
            ) {}
            rig.resume_by_hand(&lane).await;
            let pull = PullRecord {
                head_sha: head.clone(),
                ..rig.pull(1).await
            };
            let effects = PullEffects {
                follow_ups: vec![PullFollowUp::Arm {
                    head_sha: head.clone(),
                }],
                ..PullEffects::default()
            };
            let store = &rig.daemon.core().store;
            let write = store.upsert_pull_with_effects(pull, effects, NOW + 60);
            write.await.unwrap();
            drop(unfinished);
        };
        let (delivered, ()) = tokio::join!(rig.report(ChecksPassed, 1), owe_next);
        assert!(delivered);

        rig.host.github.update_pull(REPO, 1, |pull| {
            pull["headRefOid"] = json!(head);
        });
        rig = rig.recover(Recovery::CatchUp).await;
        assert_eq!(rig.lane_state(&lane).await, LaneState::ParkedArmed);
        rig.daemon.shutdown().await.unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum ArmFault {
    PlannerDown,
    ReadFails,
    ReadForbidden,
    LookupForbidden,
    MutationFails,
    Refused,
    RefusedWithoutPath,
    RefusedThenReadFails,
    PlannerDownThenDisarmed,
}

impl ArmFault {
    fn set(self, host: &Host) {
        const ENABLE: Option<&str> = Some("enablePullRequestAutoMerge");
        let (kind, field) = match self {
            Self::PlannerDown | Self::PlannerDownThenDisarmed => {
                host.planner.unavailable.store(true, Ordering::SeqCst);
                return;
            }
            Self::ReadFails => ("INTERNAL", Some("repository")),
            Self::ReadForbidden | Self::LookupForbidden => ("FORBIDDEN", None),
            Self::MutationFails => ("INTERNAL", ENABLE),
            Self::Refused | Self::RefusedThenReadFails => ("UNPROCESSABLE", ENABLE),
            Self::RefusedWithoutPath => ("UNPROCESSABLE", None),
        };
        let failing_read = match self {
            Self::ReadFails | Self::ReadForbidden => Some("armingEvents"),
            Self::LookupForbidden => Some("pullRequest(number: $number) { id } "),
            _ => None,
        };
        let mutated = AtomicBool::new(false);
        host.github.override_response(Arc::new(move |_, _, call| {
            let (kind, field) = match call {
                RecordedCall::GraphqlQuery(query, _)
                    if failing_read.is_some_and(|read| query.contains(read)) =>
                {
                    (kind, field)
                }
                RecordedCall::GraphqlQuery(..)
                    if matches!(self, Self::RefusedThenReadFails)
                        && mutated.load(Ordering::SeqCst) =>
                {
                    ("INTERNAL", Some("repository"))
                }
                RecordedCall::GraphqlMutation { .. } if failing_read.is_none() => {
                    mutated.store(true, Ordering::SeqCst);
                    (kind, field)
                }
                _ => return None,
            };
            let mut error = json!({ "type": kind, "message": "injected" });
            if let Some(field) = field {
                error["path"] = json!([field]);
            }
            Some(Err(ForemandError::GitHub(GitHubError::GraphQl {
                errors: serde_json::from_value(json!([error])).unwrap(),
            })))
        }));
    }

    fn clear(self, host: &Host, pr: u64) {
        host.planner.unavailable.store(false, Ordering::SeqCst);
        host.github.clear_faults();
        if let Self::PlannerDownThenDisarmed = self {
            let person = json!({ "__typename": "User", "login": "founder" });
            let at = format_rfc3339_utc(NOW + 30);
            host.github.disarm_pull(REPO, pr, person, &at);
        }
    }
}

#[tokio::test]
async fn an_arm_that_failed_before_github_decided_is_done_once() {
    let faults = [
        (ArmFault::PlannerDown, true),
        (ArmFault::ReadFails, true),
        (ArmFault::ReadForbidden, true),
        (ArmFault::LookupForbidden, true),
        (ArmFault::MutationFails, true),
        (ArmFault::Refused, false),
        (ArmFault::RefusedWithoutPath, false),
        (ArmFault::RefusedThenReadFails, false),
        (ArmFault::PlannerDownThenDisarmed, false),
    ];
    for recovery in [Recovery::Restart, Recovery::CatchUp] {
        let mut rig = Rig::start(Some(NOW)).await;
        let mut lanes = Vec::new();
        for (pr, (fault, _)) in (1..).zip(faults) {
            rig.seed_pull(pr, &[pr]).await;
            let lane = rig.seed_lane(pr, pr, LaneState::Running).await;
            fault.set(&rig.host);
            assert!(rig.report(ChecksPassed, pr).await, "{fault:?}");
            fault.clear(&rig.host, pr);
            assert_eq!(rig.lane_state(&lane).await, LaneState::Running, "{fault:?}");
            lanes.push(lane);
        }
        rig.host.github.clear();
        for pass in 1..=2 {
            rig = rig.recover(recovery).await;
            for ((fault, arms), lane) in faults.iter().zip(&lanes) {
                let expected = if *arms {
                    LaneState::ParkedArmed
                } else {
                    LaneState::Running
                };
                assert_eq!(rig.lane_state(lane).await, expected, "{fault:?}");
            }
            let github = &rig.host.github;
            let writes = if pass == 1 { 5 } else { 0 };
            assert_eq!(github.write_count(), writes, "{recovery:?} {pass}");
            let non_catalog: Vec<_> = github
                .calls()
                .into_iter()
                .filter(|call| !catalog_read(call))
                .collect();
            assert!(
                non_catalog.is_empty() == (pass == 2),
                "{recovery:?} {pass}: {non_catalog:?}"
            );
            github.clear();
        }
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_owed_arm_survives_missing_catalog_until_the_next_sync_reads_it() {
    let mut rig = Rig::start(Some(NOW)).await;
    rig.seed_pull(1, &[1]).await;
    let lane = rig.seed_lane(1, 1, LaneState::Running).await;
    rig.daemon.core().set_repo_catalog(REPO, None);

    assert!(rig.report(ChecksPassed, 1).await);
    assert_eq!(rig.lane_state(&lane).await, LaneState::Running);
    assert_eq!(rig.host.github.write_count(), 0);
    let owed = rig.daemon.core().store.owed_follow_ups(REPO).await.unwrap();
    assert!(
        owed.iter()
            .any(|owed| matches!(owed.action, PullFollowUp::Arm { .. })),
        "{owed:?}"
    );

    rig = rig.recover(Recovery::CatchUp).await;
    assert_eq!(rig.lane_state(&lane).await, LaneState::ParkedArmed);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn pressure_changes_are_announced_in_order_once_their_events_can_be_stored() {
    use PressureLevel::{Critical, Normal, Warn};
    let dir = TempDir::new().unwrap();
    let probe = Arc::new(StaticPressureProbe::with_level(Normal));
    let clock = AtomicClock::arc(NOW);
    let config = test_daemon_config(dir.path(), None);
    let daemon = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock.clone())
        .with_pressure_probe(probe.clone())
        .without_lifecycle()
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let execute = |sql: &'static str| {
        core.store.write_tx(move |tx| {
            tx.execute(sql, [])?;
            Ok(())
        })
    };
    let poll = async |level: PressureLevel| {
        clock.advance(10);
        probe.set_level(level);
        core.governor.poll_pressure(core).await.unwrap();
        assert_eq!(core.governor.pressure_level(), level);
    };
    execute(
        "CREATE TRIGGER events_down BEFORE INSERT ON events
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END",
    )
    .await
    .unwrap();
    let outage: Vec<_> = [Critical, Critical, Normal].repeat(20);
    for &level in &outage {
        poll(level).await;
    }
    execute("DROP TRIGGER events_down").await.unwrap();
    for level in [Warn, Warn, Normal, Normal] {
        poll(level).await;
    }
    let events = core.store.query_events_since(None, 0, 100).await.unwrap();
    let announced: Vec<_> = events
        .iter()
        .map(|event| serde_json::from_str(&event.payload_json).unwrap())
        .map(|event| match event {
            WatchEvent::HostPressureChanged { level, ts_unix, .. } => (level, ts_unix - NOW),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let mut expected: Vec<_> = (0..20)
        .flat_map(|round| [(Critical, 30 * round + 10), (Normal, 30 * round + 30)])
        .collect();
    expected.extend([(Warn, 610), (Normal, 630)]);
    assert_eq!(announced, expected);
    daemon.shutdown().await.unwrap();
}
