use std::future::{Future, pending, poll_fn};
use std::mem;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_protocol::{LaneState, MergeableLocal, PressureLevel, WatchEvent};
use foreman_runtime::{BoxFuture, StaticPressureProbe};
use foreman_store::test_support::{make_issue, make_pull, make_repo, starting_lane};
use foreman_store::{IssueRecord, IssueRelation, LaneRecord, PullRecord, Store};
use foreman_test_support::{AtomicClock, HANG_GUARD};
use foremand::test_support::{MockTrackerClient, RecordedCall, WhClient, test_daemon_config};
use foremand::{
    DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder, ForemandDaemon, ForemandError,
    ForemandResult, HydratedRelations, InMemoryBrokerClient, SidecarEndpoints, TrackerDeltaClient,
    TrackerWriteClient, WriteMethod,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::{task, time};
use uuid::Uuid;

pub(super) const NOW: i64 = 1_700_000_000;
const NEXT_UTC_DATE: &str = "2023-11-15";
const NEXT_UTC_DATE_STARTS: i64 = 6_400;
pub(super) const REPO: &str = "acme/app";
pub(super) const WEBHOOK_SECRET: &str = "timed-alerts";
const HALF_THE_RUN_LIMIT: Duration = Duration::from_secs(150);
const CONFIG: &str = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  disarmed_alert_minutes: 10\n  review_stalled_minutes: 7\n";

pub(super) type Seen = (i64, u64, &'static str);

/// Returns each change to one sync only.
#[derive(Default)]
pub(super) struct QuietGitHub {
    pub(super) reachable: bool,
    pub(super) issues: Mutex<Vec<DeltaIssue>>,
    pub(super) pulls: Mutex<Vec<DeltaPull>>,
    pub(super) relations: Vec<IssueRelation>,
}

fn take_delta<T>(changes: &Mutex<Vec<T>>) -> DeltaFetchOutcome<Vec<T>> {
    let items = mem::take(&mut *changes.lock().unwrap());
    if items.is_empty() {
        return DeltaFetchOutcome::NotModified;
    }
    DeltaFetchOutcome::Modified { items, etag: None }
}

impl TrackerDeltaClient for QuietGitHub {
    fn fetch_issues_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async {
            if self.reachable {
                Ok(take_delta(&self.issues))
            } else {
                Err(ForemandError::Plan("GitHub is unreachable".into()))
            }
        })
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        Box::pin(async { Ok(take_delta(&self.pulls)) })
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
        Box::pin(async { Ok(HydratedRelations::complete(self.relations.clone())) })
    }
}

struct SlowComparisons {
    started: mpsc::UnboundedSender<()>,
    answers: watch::Sender<bool>,
}

impl SlowComparisons {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
        let (started, comparisons) = mpsc::unbounded_channel();
        let answers = watch::Sender::new(false);
        (Arc::new(Self { started, answers }), comparisons)
    }
}

impl TrackerWriteClient for SlowComparisons {
    fn rest_get<'a>(&'a self, _: &'a str, path: &'a str) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(async move {
            if path.contains("/rules/branches/") {
                return Ok(json!([]));
            }
            self.started.send(()).unwrap();
            let mut answers = self.answers.subscribe();
            answers.wait_for(|answers| *answers).await.unwrap();
            Ok(json!({"status": "ahead", "files": [], "total_commits": 1}))
        })
    }

    fn rest_json<'a>(
        &'a self,
        _: &'a str,
        _: WriteMethod,
        _: &'a str,
        _: Option<Value>,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(pending())
    }

    fn graphql_query<'a>(
        &'a self,
        _: &'a str,
        query: &'a str,
        _: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        if query.contains("autoMergeAllowed") {
            return Box::pin(async {
                Ok(json!({ "repository": {
                    "defaultBranchRef": { "name": "main" },
                    "autoMergeAllowed": true,
                    "squashMergeAllowed": true,
                    "mergeCommitAllowed": false,
                    "rebaseMergeAllowed": false,
                    "pinnedIssues": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "issueTypes": { "nodes": [{"name":"Task"},{"name":"Bug"},{"name":"Feature"},{"name":"Epic"}], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "labels": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "milestones": { "nodes": [{"number":1,"title":"v1","state":"OPEN"},{"number":2,"title":"v2","state":"OPEN"}], "pageInfo": { "hasNextPage": false, "endCursor": null } }
                } }))
            });
        }
        Box::pin(pending())
    }

    fn graphql_mutation<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(pending())
    }
}

pub(super) struct Rig {
    pub(super) tmp: TempDir,
    pub(super) clock: Arc<AtomicClock>,
    pub(super) tracker: Arc<MockTrackerClient>,
}

impl Rig {
    pub(super) fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
            clock: AtomicClock::arc(NOW),
            tracker: Arc::new(MockTrackerClient::new(1)),
        }
    }

    pub(super) fn without_github(&self) -> ForemandBuilder {
        let absent = self.tmp.path().join("absent.sock");
        ForemandBuilder::new(test_daemon_config(self.tmp.path(), Some(WEBHOOK_SECRET)))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(SidecarEndpoints {
                broker: absent.clone(),
                relay: absent.clone(),
                reviewer: absent.clone(),
                qa_lane: absent.clone(),
                qa_founder: absent.clone(),
                diag: absent,
            })
            .with_clock(self.clock.clone())
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Critical,
            )))
    }

    async fn start_with_tracker(&self, tracker: Arc<dyn TrackerWriteClient>) -> ForemandDaemon {
        self.without_github()
            .with_delta_client(Arc::new(QuietGitHub {
                reachable: true,
                ..QuietGitHub::default()
            }))
            .with_tracker_write(tracker)
            .start()
            .await
            .unwrap()
    }

    pub(super) async fn start(&self, reachable: bool) -> ForemandDaemon {
        self.without_github()
            .with_delta_client(Arc::new(QuietGitHub {
                reachable,
                ..QuietGitHub::default()
            }))
            .with_tracker_write(self.tracker.clone())
            .start()
            .await
            .unwrap()
    }

    async fn tick_at(&self, daemon: &ForemandDaemon, offset: i64) -> Vec<Seen> {
        self.clock.set(NOW + offset);
        daemon.trigger_watch_tick().await.unwrap();
        seen(daemon).await
    }
}

pub(super) async fn seen(daemon: &ForemandDaemon) -> Vec<Seen> {
    let rows = daemon.core().store.query_events_since(None, 0, 100);
    rows.await
        .unwrap()
        .into_iter()
        .filter_map(
            |row| match serde_json::from_str(&row.payload_json).unwrap() {
                WatchEvent::PrAttentionChanged {
                    pr_number,
                    reason,
                    ts_unix,
                    ..
                } => Some((
                    ts_unix - NOW,
                    pr_number,
                    reason.map_or("cleared", |r| r.as_str()),
                )),
                WatchEvent::BecameReady { issue, ts_unix, .. } => {
                    Some((ts_unix - NOW, issue, "became_ready"))
                }
                _ => None,
            },
        )
        .collect()
}

pub(super) fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

pub(super) fn ready_issue(number: u64, base: &str, block: &str) -> IssueRecord {
    IssueRecord {
        body: format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n## Out of scope\nNone\n\n## Choices made\nDirect\n\n## Foreman\n```yaml\n{block}lane:\n  base: {base}\n  refreshed_at: 2023-11-14T00:00:00Z\n  touches: [src/{number}.rs]\n```\n"
        ),
        issue_type: Some("Task".into()),
        labels: ["area: core", "priority: p1", "spec: ready"]
            .map(str::to_owned)
            .into(),
        ..make_issue(REPO, number, "open")
    }
}

pub(super) fn pull(number: u64) -> PullRecord {
    PullRecord {
        closing_issues: vec![number + 100],
        auto_merge: true,
        ..make_pull(REPO, number, &sha('c'), &sha('a'))
    }
}

fn disarmed(number: u64, opened: i64) -> PullRecord {
    PullRecord {
        auto_merge: false,
        updated_at: opened,
        ..pull(number)
    }
}

pub(super) fn lane(pr: u64, state: LaneState, ended_at: Option<i64>) -> LaneRecord {
    LaneRecord {
        state,
        ended_at,
        capability_id: None,
        workspace_path: None,
        port_base: None,
        ..starting_lane(&Uuid::new_v4().to_string(), REPO, pr + 100, 1)
    }
}

pub(super) async fn register(daemon: &ForemandDaemon) {
    let mut repo = make_repo(REPO);
    repo.config_yaml = Some(CONFIG.into());
    repo.default_sha = Some(sha('a'));
    daemon.core().store.upsert_repo(repo).await.unwrap();
}

pub(super) async fn sync(daemon: &ForemandDaemon) {
    let ctx = daemon.sync_context().unwrap();
    let syncer = daemon.delta_syncer().unwrap();
    syncer.sync_repo(ctx, REPO).await.unwrap();
}

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

async fn queue_writer_hold(store: &Store) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (started, holding) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let hold = pin!(store.write_tx(move |_| {
        let _ = started.send(());
        let _ = released.blocking_recv();
        Ok(())
    }));
    assert!(poll_once(hold).await.is_pending());
    (holding, release)
}

async fn deliver_webhook(daemon: &ForemandDaemon) {
    let client = WhClient::new(daemon.webhook_addr().unwrap(), Some(WEBHOOK_SECRET));
    let issue = json!({"number": 99, "state": "open", "title": "Unrelated"});
    let body = json!({"action": "opened", "repository": {"full_name": REPO}, "issue": issue});
    let delivery = Uuid::new_v4().to_string();
    client.ok("issues", &delivery, body).await;
}

#[tokio::test]
async fn alerts_and_dates_fire_at_their_threshold_with_no_other_activity() {
    let rig = Rig::new();
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;

    let mut clean = pull(2);
    clean.mergeable_local = MergeableLocal::Clean;
    clean.checks_json = json!([{"name": "CI", "state": "SUCCESS"}]).to_string();
    let armed = vec![clean.clone()];
    store.observe_open_pulls(REPO, armed, NOW).await.unwrap();
    clean.auto_merge = false;
    let mut stalled = pull(3);
    let review = json!([{"id": 1, "state": "changes_requested", "submitted_at": NOW}]);
    stalled.reviews_json = review.to_string();
    for row in [disarmed(1, NOW), clean, stalled, pull(4)] {
        store.upsert_pull(row).await.unwrap();
    }
    for row in [
        lane(2, LaneState::Exited, Some(NOW)),
        lane(3, LaneState::Starting, None),
        lane(4, LaneState::Exited, Some(NOW - 60)),
    ] {
        store.insert_lane(row).await.unwrap();
    }
    let dated = format!("not_before: {NEXT_UTC_DATE}\n");
    let mut undecided = ready_issue(6, &sha('a'), &dated);
    undecided.labels.push("needs: decision".into());
    let issues = vec![ready_issue(5, &sha('a'), &dated), undecided];
    store.upsert_issues(issues).await.unwrap();
    sync(&daemon).await;

    let mut expected = Vec::new();
    for (due, fired) in [
        (240, &[(4, "required-check-missing")][..]),
        (300, &[(2, "clean-disarmed")]),
        (420, &[(3, "review-stalled")]),
        (600, &[(1, "disarmed"), (2, "disarmed")]),
        (NEXT_UTC_DATE_STARTS, &[(5, "became_ready")]),
    ] {
        assert_eq!(
            rig.tick_at(&daemon, due - 1).await,
            expected,
            "before {due}"
        );
        expected.extend(fired.iter().map(|&(number, event)| (due, number, event)));
        assert_eq!(rig.tick_at(&daemon, due).await, expected, "at {due}");
    }
    assert_eq!(rig.tick_at(&daemon, 90 * 86_400).await, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_alert_due_during_a_branch_comparison_follows_when_it_ends() {
    let rig = Rig::new();
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    for row in [disarmed(1, NOW), disarmed(2, NOW + 60)] {
        store.upsert_pull(row).await.unwrap();
    }
    rig.clock.set(NOW + 60);
    sync(&daemon).await;

    let issue = ready_issue(7, &sha('b'), "");
    store.upsert_issue(issue).await.unwrap();
    let clock = rig.clock.clone();
    rig.tracker.override_response(Arc::new(move |_, _, call| {
        if matches!(call, RecordedCall::RestGet(path) if path.contains("/compare/")) {
            clock.set(NOW + 700);
        }
        None
    }));
    let alerts = rig.tick_at(&daemon, 600).await;
    let alerts: Vec<_> = alerts
        .iter()
        .filter(|event| event.2 == "disarmed")
        .collect();
    assert_eq!(alerts, [&(700, 1, "disarmed"), &(700, 2, "disarmed")]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_without_github_keeps_alerts_on_time_and_readiness_unchanged() {
    let rig = Rig::new();
    let stale_base = sha('b');
    let changed = json!({"status": "ahead", "total_commits": 1,
        "files": [{"filename": "src/8.rs", "status": "modified"}]});
    let range = format!("{stale_base}...{}", sha('a'));
    rig.tracker.state().compare_responses.insert(range, changed);
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    for row in [disarmed(1, NOW - 60), disarmed(2, NOW)] {
        store.upsert_pull(row).await.unwrap();
    }
    let dated = format!("not_before: {NEXT_UTC_DATE}\n");
    let issues = vec![
        ready_issue(5, &sha('a'), &dated),
        ready_issue(8, &stale_base, ""),
    ];
    store.upsert_issues(issues).await.unwrap();
    sync(&daemon).await;
    let unsynced = PullRecord {
        repo: "acme/new".into(),
        ..disarmed(3, NOW - 3_600)
    };
    let mut repo = make_repo(&unsynced.repo);
    repo.config_yaml = Some(CONFIG.into());
    store.upsert_repo(repo).await.unwrap();
    store.upsert_pull(unsynced).await.unwrap();
    assert!(seen(&daemon).await.is_empty());
    daemon.shutdown().await.unwrap();

    rig.tracker.fail_when(|_| true);
    rig.clock.set(NOW + 570);
    let daemon = rig.start(false).await;
    let mut expected = vec![(570, 1, "disarmed")];
    assert_eq!(rig.tick_at(&daemon, 570).await, expected);
    assert_eq!(rig.tick_at(&daemon, 599).await, expected);
    expected.push((600, 2, "disarmed"));
    assert_eq!(rig.tick_at(&daemon, 600).await, expected);
    assert_eq!(rig.tick_at(&daemon, NEXT_UTC_DATE_STARTS).await, expected);

    rig.tracker.clear_faults();
    let retried = NEXT_UTC_DATE_STARTS + 300;
    expected.push((retried, 5, "became_ready"));
    assert_eq!(rig.tick_at(&daemon, retried).await, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn alerts_resume_after_a_restart_that_finds_no_github_client() {
    let rig = Rig::new();
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    store.upsert_pull(disarmed(1, NOW)).await.unwrap();
    sync(&daemon).await;
    daemon.shutdown().await.unwrap();

    rig.clock.set(NOW + 599);
    let daemon = rig.without_github().start().await.unwrap();
    assert!(daemon.delta_syncer().is_none());
    assert_eq!(rig.tick_at(&daemon, 599).await, []);
    assert_eq!(rig.tick_at(&daemon, 600).await, [(600, 1, "disarmed")]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn alerts_do_not_wait_for_a_comparison_that_never_answers() {
    let rig = Rig::new();
    let (github, mut comparisons) = SlowComparisons::new();
    let daemon = rig.start_with_tracker(github.clone()).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    rig.clock.set(NOW + 10);
    for row in [disarmed(1, NOW), disarmed(2, NOW + 10)] {
        store.upsert_pull(row).await.unwrap();
    }
    sync(&daemon).await;
    let issue = ready_issue(7, &sha('b'), "");
    store.upsert_issue(issue).await.unwrap();

    let mut expected = Vec::new();
    for (due, pr) in [(600, 1), (610, 2)] {
        let mut tick = pin!(rig.tick_at(&daemon, due));
        tokio::select! {
            _ = &mut tick => panic!("nothing was compared at {due}"),
            started = comparisons.recv() => started.unwrap(),
        }
        time::pause();
        time::advance(HALF_THE_RUN_LIMIT).await;
        time::resume();
        expected.push((due, pr, "disarmed"));
        let seen = time::timeout(HANG_GUARD, tick).await;
        assert_eq!(seen.expect("the comparison held the alert"), expected);
    }

    github.answers.send_replace(true);
    assert_eq!(rig.tick_at(&daemon, 639).await, expected);
    expected.push((640, 7, "became_ready"));
    assert_eq!(rig.tick_at(&daemon, 640).await, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_scheduled_run_holds_back_a_repository_that_has_never_synced() {
    for (case, sync_fails) in [("webhooks only", false), ("first sync fails", true)] {
        let rig = Rig::new();
        let mut daemon = rig.without_github().start().await.unwrap();
        register(&daemon).await;
        let pull = disarmed(1, NOW);
        daemon.core().store.upsert_pull(pull).await.unwrap();
        deliver_webhook(&daemon).await;
        if sync_fails {
            daemon.shutdown().await.unwrap();
            daemon = rig.start(false).await;
            deliver_webhook(&daemon).await;
        }
        let store = &daemon.core().store;
        let repo = store.get_repo(REPO).await.unwrap().unwrap();
        assert_eq!(repo.last_sync_at, None, "{case}");
        assert!(store.has_repo_watch_state(REPO).await.unwrap(), "{case}");

        assert_eq!(rig.tick_at(&daemon, 600).await, [], "{case}");
        deliver_webhook(&daemon).await;
        assert_eq!(seen(&daemon).await, [(600, 1, "disarmed")], "{case}");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn thresholds_that_pass_before_the_first_sync_is_recorded_are_not_lost() {
    let rig = Rig::new();
    let (github, mut comparisons) = SlowComparisons::new();
    let daemon = rig.start_with_tracker(github.clone()).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    rig.clock.set(NOW + 100);
    for row in [disarmed(1, NOW), disarmed(2, NOW + 100)] {
        store.upsert_pull(row).await.unwrap();
    }
    let issue = ready_issue(7, &sha('b'), "");
    store.upsert_issue(issue).await.unwrap();

    let mut syncing = Box::pin(sync(&daemon));
    tokio::select! {
        () = &mut syncing => panic!("the sync compared nothing"),
        started = comparisons.recv() => started.unwrap(),
    }
    let (holding, release_baseline) = queue_writer_hold(store).await;
    holding.await.unwrap();
    github.answers.send_replace(true);
    assert!(poll_once(syncing.as_mut()).await.is_pending());
    let (holding, release_cursor) = queue_writer_hold(store).await;
    release_baseline.send(()).unwrap();
    holding.await.unwrap();
    assert!(poll_once(syncing.as_mut()).await.is_pending());
    let repo = store.get_repo(REPO).await.unwrap().unwrap();
    assert_eq!(repo.last_sync_at, None);
    assert!(store.has_repo_watch_state(REPO).await.unwrap());

    let sync_lock = daemon.core().repo_sync_lock(REPO);
    let holders = Arc::strong_count(&sync_lock);
    let mut tick = Box::pin(rig.tick_at(&daemon, 600));
    tokio::select! {
        biased;
        seen = &mut tick => panic!("the run did not wait for the sync: {seen:?}"),
        () = async {
            while Arc::strong_count(&sync_lock) == holders {
                task::yield_now().await;
            }
        } => {}
    }
    release_cursor.send(()).unwrap();
    syncing.await;
    let mut expected = vec![(600, 1, "disarmed")];
    assert_eq!(tick.await, expected);
    expected.push((700, 2, "disarmed"));
    assert_eq!(rig.tick_at(&daemon, 699).await, expected[..1]);
    assert_eq!(rig.tick_at(&daemon, 700).await, expected);
    daemon.shutdown().await.unwrap();
}
