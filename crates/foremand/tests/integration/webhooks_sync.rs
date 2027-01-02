use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use foreman_contract::health::WorkflowFile;
use foreman_contract::schema::validate_command_result;
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_git::{ConflictCandidate, GitHttpAuth, MirrorManager, RepoSlug};
use foreman_github::{
    AuthScope, GitHubClient, GitHubError, Priority, RateLimitBucket, RateLimitReason,
};
use foreman_protocol::events::{DiffGrowth, LaneExitDetails, ReviewLoopMetadata};
use foreman_protocol::gates::{GateState, GateStatus, VerificationGate};
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, AuthorityGrantParams, AuthorityRole, AuthorityRoleSetParams,
    DisarmAction, DisarmParams, ERR_CONCURRENCY_LIMIT, FrameReader, IssueRelationKind,
    IssueWriteAction, IssueWriteOp, IssueWriteParams, LaneAccount, LaneExitOutcome,
    LaneResumeReason, LaneState, MAX_CONTROL_FRAME_BYTES, MergeableLocal, NoticeKind,
    PrAttentionReason, PrCloseAction, PrCloseParams, PrReadyAction, PrReadyParams, PressureLevel,
    RUN_DIR, RearmAction, RearmEntry, RearmParams, RpcError, RpcRequest, RpcResponse,
    SocketEndpoint, WatchEvent, write_json_frame,
};
use foreman_runtime::{
    BoxFuture, LaneRuntime, LocalPosixRuntime, PortAllocator, PortPoolConfig, ProcessIdentity,
    RuntimeError, SignalAuthority, SpawnSpec, SpawnedLane, StaticPressureProbe, StopAction,
};
use foreman_store::test_support::{make_issue, make_pull, make_relation, make_repo, starting_lane};
use foreman_store::{
    IssueRecord, LaneRecord, LaneRetirement, LaneTransition, PrFilesUpdate, PullRecord,
    SchemaProfile, Store, StoreConfig,
};
use foreman_test_support::{
    AtomicClock, HANG_GUARD, MockUnixRpcServer, TestGitRepo, rpc_err, rpc_ok, wait_until_async,
};
use foremand::admin::{handle_authority_grant, handle_authority_role_set};
use foremand::test_support::{
    InMemoryReviewerProvenance, MockIssue, MockPull, MockTrackerClient, RecordedCall, WhClient,
    seed_repo_catalog, test_daemon_config as test_config,
};
use foremand::tracker_ops::{
    handle_disarm, handle_issue_write, handle_pr_close, handle_pr_ready, handle_rearm,
};
use foremand::{
    CatchupReason, Clock, DaemonCore, DeltaCheckRun, DeltaFetchOutcome, DeltaIssue, DeltaPull,
    DeltaPullMergeState, DeltaReview, ForemandBuilder, ForemandDaemon, ForemandError,
    ForemandResult, GitHubDeltaClient, HydratedRelations, InMemoryBrokerClient, MirrorAuthProvider,
    RegisterRepoInput, RelationCompleteness, RepoConfigRead, SidecarEndpoints, SleepWakeDetector,
    TimeSource, TrackerDeltaClient, TrackerWriteClient, WakeHandlingMode, WebhookServer,
    WriteMethod,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::harness::{
    ApproveMergePlan, BOOT_NOW, MockGh, TEST_CFG_YAML, dated, ingress_events, pr_ev,
    sync_watch_repo, workflow_entry,
};

struct FakeTimeSource(AtomicU64, AtomicI64);
impl FakeTimeSource {
    fn new(mono: u64, wall: i64) -> Self {
        Self(AtomicU64::new(mono), AtomicI64::new(wall))
    }
    fn advance(&self, dm: u64, dw: i64) {
        self.0.fetch_add(dm, Ordering::AcqRel);
        self.1.fetch_add(dw, Ordering::AcqRel);
    }
}
impl TimeSource for FakeTimeSource {
    fn monotonic_secs(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    fn wall_unix(&self) -> i64 {
        self.1.load(Ordering::Acquire)
    }
}

struct RecordingMirrorAuth {
    calls: AtomicUsize,
    fail_next: AtomicBool,
}
impl RecordingMirrorAuth {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
        }
    }
}
impl MirrorAuthProvider for RecordingMirrorAuth {
    fn http_auth_for(
        &self,
        _: &RepoSlug,
        _: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(ForemandError::BrokerUnavailable(
                    "transient auth outage".into(),
                ));
            }
            Ok(None)
        })
    }
}

struct IssueGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<ForemandResult<Vec<DeltaIssue>>>,
}

#[derive(Default)]
struct MockDeltaState {
    gates: HashMap<String, IssueGate>,
    pulls: Option<Vec<DeltaPull>>,
    pull_files: HashMap<(String, u64), Vec<String>>,
    pull_checks: HashMap<String, Vec<DeltaCheckRun>>,
    checks_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    pull_reviews: HashMap<u64, Vec<DeltaReview>>,
    main_commits: Option<Vec<MainCommit>>,
    merge_state_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    pulls_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    relations_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// The next answer about relations. Without one, GitHub has none.
    relations: Option<HydratedRelations>,
    follow_up_relations: VecDeque<HydratedRelations>,
    relation_requests: Vec<Vec<u64>>,
    sync_calls: Vec<String>,
    on_sync: Option<Arc<dyn Fn() + Send + Sync>>,
    failing_read: Option<&'static str>,
    /// Makes the failing read exhaust the quota instead.
    quota_error: Option<fn() -> GitHubError>,
    reads: Vec<String>,
    main_head: Option<String>,
    /// The file and its blob on GitHub, or `Some(None)` when GitHub has no such file.
    config: Option<Option<(&'static str, String)>>,
    /// Reads the workflows instead of this mock.
    workflows: Option<GitHubDeltaClient>,
}
struct MockDeltaClient(Mutex<MockDeltaState>);
impl MockDeltaClient {
    fn new() -> Self {
        Self(Mutex::new(MockDeltaState::default()))
    }
    fn gate(
        &self,
        repo: &str,
    ) -> (
        oneshot::Receiver<()>,
        oneshot::Sender<ForemandResult<Vec<DeltaIssue>>>,
    ) {
        let (entered, started) = oneshot::channel();
        let (finish, release) = oneshot::channel();
        self.0
            .lock()
            .unwrap()
            .gates
            .insert(repo.into(), IssueGate { entered, release });
        (started, finish)
    }
    /// Holds the next read of a pull request's checks after GitHub has answered it.
    fn gate_checks(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, started) = oneshot::channel();
        let (finish, release) = oneshot::channel();
        self.0.lock().unwrap().checks_gate = Some((entered, release));
        (started, finish)
    }
    fn set_files(&self, repo: &str, pr: u64, files: &[&str]) {
        let v = files.iter().map(|s| (*s).to_owned()).collect();
        self.0
            .lock()
            .unwrap()
            .pull_files
            .insert((repo.to_ascii_lowercase(), pr), v);
    }
    fn set_on_sync(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.0.lock().unwrap().on_sync = cb;
    }
    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap().sync_calls)
    }
    fn fail_read(&self, read: Option<&'static str>) {
        self.0.lock().unwrap().failing_read = read;
    }
    fn check_read(&self, read: &str) -> ForemandResult<()> {
        let (failing, quota_error) = {
            let mut state = self.0.lock().unwrap();
            state.reads.push(read.to_owned());
            (state.failing_read, state.quota_error)
        };
        assert_ne!((failing, read), (Some("files panic"), "files"));
        if failing == Some(read) {
            if let Some(quota_error) = quota_error {
                return Err(quota_error().into());
            }
            return Err(ForemandError::BrokerUnavailable(format!("{read} refused")));
        }
        Ok(())
    }
}
impl TrackerDeltaClient for MockDeltaClient {
    fn fetch_pull_merge_states<'a>(
        &'a self,
        _: &'a RepoSlug,
    ) -> BoxFuture<'a, ForemandResult<Vec<DeltaPullMergeState>>> {
        Box::pin(async {
            let gate = self.0.lock().unwrap().merge_state_gate.take();
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            self.check_read("merge states")?;
            Ok(Vec::new())
        })
    }

    fn fetch_issues_delta<'a>(
        &'a self,
        slug: &'a RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async move {
            let (cb, gate) = {
                let mut g = self.0.lock().unwrap();
                g.sync_calls.push(slug.canonical().as_str().to_owned());
                (g.on_sync.clone(), g.gates.remove(slug.as_str()))
            };
            if let Some(f) = cb {
                f();
            }
            if let Some(gate) = gate {
                gate.entered.send(()).unwrap();
                return Ok(DeltaFetchOutcome::Modified {
                    items: gate.release.await.expect("simulated delta fetch panic")?,
                    etag: None,
                });
            }
            self.check_read("issues")?;
            Ok(DeltaFetchOutcome::NotModified)
        })
    }
    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        Box::pin(async {
            let gate = self.0.lock().unwrap().pulls_gate.take();
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            self.check_read("pulls")?;
            Ok(match self.0.lock().unwrap().pulls.take() {
                Some(items) => DeltaFetchOutcome::Modified { items, etag: None },
                None => DeltaFetchOutcome::NotModified,
            })
        })
    }
    fn fetch_default_branch_sha<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
        Box::pin(async {
            self.check_read("default branch")?;
            Ok(self.0.lock().unwrap().main_head.clone())
        })
    }
    fn fetch_workflow_files<'a>(
        &'a self,
        slug: &'a RepoSlug,
        commit: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<WorkflowFile>>>> {
        Box::pin(async move {
            self.check_read("workflows")?;
            let client = self.0.lock().unwrap().workflows.clone();
            match client {
                Some(client) => client.fetch_workflow_files(slug, commit).await,
                None => Ok(None),
            }
        })
    }
    fn fetch_repo_config<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        stored: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<RepoConfigRead>> {
        Box::pin(async move {
            self.check_read("config")?;
            Ok(match self.0.lock().unwrap().config.clone() {
                None => RepoConfigRead::Unchanged,
                Some(None) => RepoConfigRead::Deleted,
                Some(Some((_, sha))) if stored == Some(&sha) => RepoConfigRead::Unchanged,
                Some(Some((yaml, sha))) => RepoConfigRead::Updated {
                    yaml: yaml.into(),
                    sha,
                },
            })
        })
    }
    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a RepoSlug,
        issues: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(async {
            let gate = {
                let mut state = self.0.lock().unwrap();
                state.relation_requests.push(issues.to_vec());
                state.relations_gate.take()
            };
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            self.check_read("relations")?;
            let mut state = self.0.lock().unwrap();
            let answer = state.relations.take();
            let answer = answer.or_else(|| state.follow_up_relations.pop_front());
            Ok(answer.unwrap_or_else(|| HydratedRelations::complete(Vec::new())))
        })
    }
    fn fetch_pull_files<'a>(
        &'a self,
        slug: &'a RepoSlug,
        pr: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async move {
            self.check_read("files")?;
            let k = (slug.canonical().as_str().to_owned(), pr);
            Ok(self.0.lock().unwrap().pull_files.get(&k).cloned())
        })
    }

    fn fetch_pull_checks<'a>(
        &'a self,
        _: &'a RepoSlug,
        head: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaCheckRun>>>> {
        Box::pin(async move {
            self.check_read("checks")?;
            let (checks, gate) = {
                let mut state = self.0.lock().unwrap();
                let checks = state.pull_checks.get(head).cloned();
                (checks, state.checks_gate.take())
            };
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            Ok(checks)
        })
    }

    fn fetch_pull_reviews<'a>(
        &'a self,
        _: &'a RepoSlug,
        pr: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaReview>>>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().pull_reviews.get(&pr).cloned()) })
    }

    fn fetch_default_branch_commits<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<MainCommit>>>> {
        Box::pin(async {
            self.check_read("main health")?;
            Ok(self.0.lock().unwrap().main_commits.take())
        })
    }
}

fn test_runtime() -> Arc<LocalPosixRuntime> {
    let pool = PortPoolConfig {
        base_port: 50_000,
        stride: 16,
        max_slots: 32,
    };
    Arc::new(LocalPosixRuntime::new(pool).unwrap())
}

struct TestGitRemote {
    repo: TestGitRepo,
    base_sha: String,
    clean_head: String,
    conflict_head: String,
    new_main_sha: String,
}
impl TestGitRemote {
    fn create() -> Self {
        let repo = TestGitRepo::empty();
        let base_sha = repo.commit_file("shared.txt", b"line1\nbase\nline3\n", "base");
        repo.push_ref("main");
        repo.checkout_new_branch("pr-clean", Some(&base_sha));
        let clean_head = repo.commit_file("clean.txt", b"clean-only\n", "clean");
        repo.push_ref("pr-clean");
        repo.checkout_new_branch("pr-conflict", Some(&base_sha));
        let conflict_head = repo.commit_file("shared.txt", b"line1\npr-side\nline3\n", "pr");
        repo.push_ref("pr-conflict");
        let new_main_sha =
            repo.commit_on_branch("main", "shared.txt", b"line1\nmain-side\nline3\n", "main");
        Self {
            repo,
            base_sha,
            clean_head,
            conflict_head,
            new_main_sha,
        }
    }

    fn push_conflict(&self, branch: &str, from: &str, txt: &str) -> String {
        self.repo.git(&["checkout", "-B", branch, from]);
        let sha = self
            .repo
            .commit_file("shared.txt", txt.as_bytes(), "update");
        self.repo.git(&["push", "--force", "origin", branch]);
        sha
    }

    fn push_main(&self, file: &str, txt: &str) -> String {
        self.repo
            .commit_on_branch("main", file, txt.as_bytes(), "main-update")
    }
}

async fn register_acme(d: &ForemandDaemon, remote: &TestGitRemote, sha: &str, cfg: Option<&str>) {
    let inp = RegisterRepoInput {
        repo: "Acme/App".into(),
        checkout_path: Some(remote.repo.origin_url().to_owned()),
        default_branch: Some("main".into()),
        default_sha: Some(sha.into()),
        config_yaml: cfg.map(ToOwned::to_owned),
        config_sha: None,
    };
    d.core().register_repo(inp).await.unwrap();
}

async fn get_pull(d: &ForemandDaemon, n: u64) -> PullRecord {
    d.core()
        .store
        .get_pull("acme/app", n)
        .await
        .unwrap()
        .unwrap()
}

async fn lane_state(d: &ForemandDaemon, id: &str) -> LaneState {
    d.core().store.get_lane(id).await.unwrap().unwrap().state
}

async fn seed_open_pull(d: &ForemandDaemon, num: u64, head: &str, base: &str, file: Option<&str>) {
    if let Some(f) = file {
        d.core()
            .store
            .set_pr_files(PrFilesUpdate {
                repo: "acme/app",
                pr_number: num,
                head_sha: head,
                files: vec![f.into()],
                updated_at: 1_000,
            })
            .await
            .unwrap();
    }
    let rec = PullRecord {
        branch: format!("pr-{num}"),
        auto_merge: true,
        closing_issues: vec![num],
        updated_at: 1_900,
        ..make_pull("acme/app", num, head, base)
    };
    d.core().store.upsert_pull(rec).await.unwrap();
}

async fn seed_parked_lane(
    d: &ForemandDaemon,
    repo: &str,
    issue: u64,
    pr: u64,
) -> (String, PathBuf) {
    let id = Uuid::new_v4().to_string();
    let ws = d
        .try_lifecycle()
        .unwrap()
        .workspaces_root()
        .join(format!("ws-{issue}"));
    fs::create_dir_all(&ws).unwrap();
    let rec = LaneRecord {
        route: "default".into(),
        pr_number: Some(pr),
        workspace_path: Some(ws.to_string_lossy().into_owned()),
        port_base: None,
        capability_id: Some(Uuid::new_v4().to_string()),
        started_at: 1_000,
        ..starting_lane(&id, repo, issue, 1)
    };
    let s = &d.core().store;
    s.insert_lane(rec).await.unwrap();
    let run = LaneTransition::Running {
        pid: Some(55_000),
        start_time_ns: Some(100),
        thread_id: None,
    };
    s.transition_lane(&id, run).await.unwrap();
    s.transition_lane(
        &id,
        LaneTransition::ParkedArmed {
            pr_number: Some(pr),
        },
    )
    .await
    .unwrap();
    (id, ws)
}

#[tokio::test]
async fn webhook_security_validation_dedup_and_retry_rollback() {
    let tmp = TempDir::new().unwrap();
    let secret = "webhook-hmac-secret-value";

    let d0_dir = TempDir::new().unwrap();
    let d0 = ForemandBuilder::new(test_config(d0_dir.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_webhook_enabled(true)
        .start()
        .await
        .unwrap();
    let wh0 = WhClient::new(d0.webhook_addr().unwrap(), None);
    assert_eq!(wh0.raw(Some("ping"), Some("d0"), None, b"{}").await.0, 503);
    d0.shutdown().await.unwrap();

    let mut cfg = test_config(tmp.path(), Some(secret));
    cfg.webhook.max_body_bytes = 256;
    let auth = Arc::new(RecordingMirrorAuth::new());
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_clock(Arc::new(AtomicClock::new(2_000)))
        .with_mirror_auth(Arc::clone(&auth) as Arc<dyn MirrorAuthProvider>)
        .start()
        .await
        .unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(secret));

    let valid = serde_json::to_vec(&json!({ "repository": { "full_name": "acme/app" } })).unwrap();
    let big = vec![b'a'; 512];
    let bad_sig = "sha256=0000000000000000000000000000000000000000000000000000000000000000";
    for (lbl, ev, del, sig, body, want) in [
        (
            "no sig",
            Some("ping"),
            Some("d1"),
            Some(""),
            valid.as_slice(),
            401u16,
        ),
        (
            "bad sig",
            Some("ping"),
            Some("d2"),
            Some(bad_sig),
            valid.as_slice(),
            401,
        ),
        ("no event", None, Some("d3"), None, valid.as_slice(), 400),
        ("no deliv", Some("ping"), None, None, valid.as_slice(), 400),
        (
            "bad json",
            Some("ping"),
            Some("d4"),
            None,
            b"{bad".as_slice(),
            400,
        ),
        (
            "too big",
            Some("ping"),
            Some("d5"),
            None,
            big.as_slice(),
            413,
        ),
    ] {
        assert_eq!(wh.raw(ev, del, sig, body).await.0, want, "case {lbl}");
    }

    let ign = wh
        .ok(
            "ping",
            "del-untracked",
            json!({ "repository": { "full_name": "acme/app" } }),
        )
        .await;
    assert_eq!(ign["status"], "ignored");
    assert!(
        daemon
            .core()
            .webhook_stats
            .last_delivery_by_repo()
            .is_empty()
    );
    assert_eq!(daemon.core().webhook_stats.last_delivery_unix(), None);

    let remote = TestGitRemote::create();
    register_acme(&daemon, &remote, &remote.base_sha, Some(TEST_CFG_YAML)).await;
    for (number, invalid_ref) in [(2, " "), (3, "bad ref")] {
        wh.ok(
            "pull_request",
            &format!("invalid-head-ref-{number}"),
            json!({
                "action": "opened", "repository": { "full_name": "acme/app" },
                "pull_request": { "number": number, "head": { "ref": invalid_ref } }
            }),
        )
        .await;
        assert!(
            daemon
                .core()
                .store
                .get_pull("acme/app", number)
                .await
                .unwrap()
                .is_none()
        );
    }
    seed_open_pull(&daemon, 1, &remote.clean_head, &remote.base_sha, None).await;
    let push = serde_json::to_vec(&json!({
        "repository": { "full_name": "Acme/App" }, "ref": "refs/heads/main", "after": remote.new_main_sha
    }))
    .unwrap();

    auth.fail_next.store(true, Ordering::Release);
    assert_eq!(
        wh.raw(Some("push"), Some("del-r1"), None, &push).await.0,
        503
    );

    let (st, val) = wh.raw(Some("push"), Some("del-r1"), None, &push).await;
    assert_eq!((st, val["status"].as_str()), (200, Some("processed")));
    assert_eq!(
        daemon
            .core()
            .webhook_stats
            .last_delivery_unix_for_repo("acme/app"),
        Some(2_000)
    );

    let (st_d, val_d) = wh.raw(Some("push"), Some("del-r1"), None, &push).await;
    assert_eq!((st_d, val_d["status"].as_str()), (200, Some("duplicate")));
    assert_eq!(daemon.core().webhook_stats.snapshot().duplicates_total, 1);

    let next_main_sha = remote.push_main("extra.txt", "v2\n");
    let push2 = serde_json::to_vec(&json!({
        "repository": { "full_name": "Acme/App" }, "ref": "refs/heads/main", "after": next_main_sha
    }))
    .unwrap();
    auth.fail_next.store(true, Ordering::Release);
    assert_eq!(
        wh.raw(Some("push"), Some("del-r2"), None, &push2).await.0,
        503
    );
    let (st2, val2) = wh.raw(Some("push"), Some("del-r2"), None, &push2).await;
    assert_eq!((st2, val2["status"].as_str()), (200, Some("processed")));
    daemon.shutdown().await.unwrap();
}

fn test_sidecars(tmp: &TempDir) -> SidecarEndpoints {
    let socket = |name: &str| tmp.path().join(name);
    SidecarEndpoints {
        broker: socket("broker.sock"),
        relay: socket("relay.sock"),
        reviewer: socket("reviewer.sock"),
        qa_lane: socket("qa-lane.sock"),
        qa_founder: socket("qa-founder.sock"),
        diag: socket("diag.sock"),
    }
}

async fn restart_with_delta(
    tmp: &TempDir,
    repos: &[&str],
    delta: Arc<MockDeltaClient>,
) -> ForemandDaemon {
    let mut cfg = test_config(tmp.path(), Some("boot-secret"));
    cfg.lane_socket_path = Some(tmp.path().join("run/lane.sock"));
    let builder = || {
        ForemandBuilder::new(cfg.clone())
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(test_sidecars(tmp))
            .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Normal,
            )))
    };
    let seed = builder().without_lifecycle().start().await.unwrap();
    for repo in repos {
        let mut record = make_repo(repo);
        record.config_yaml = Some(TEST_CFG_YAML.into());
        record.default_sha = Some("a".repeat(40));
        seed.core().store.upsert_repo(record).await.unwrap();
    }
    seed.shutdown().await.unwrap();
    builder().with_delta_client(delta).start().await.unwrap()
}

#[tokio::test]
async fn boot_sync_serves_sockets_and_releases_admission_per_repo() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    delta.set_files("acme/alpha", 91, &["docs/91.md"]);
    delta.set_files("acme/alpha", 92, &["docs/92.md"]);
    let (mut entered, alpha) = delta.gate("acme/alpha");
    let (beta_entered, beta) = delta.gate("acme/beta");
    let daemon = tokio::select! {
        biased;
        d = restart_with_delta(&tmp, &["acme/alpha", "acme/beta"], delta.clone()) => d,
        _ = &mut entered => panic!("startup is waiting for GitHub before serving sockets"),
    };
    entered.await.unwrap();
    beta_entered.await.unwrap();
    let sock = &daemon.socket_path().to_owned();
    rpc_ok(sock, "ping", json!({})).await;
    rpc_ok(daemon.lane_socket_path().unwrap(), "ping", json!({})).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("boot-secret"));
    wh.ok(
        "ping",
        "boot",
        json!({"repository":{"full_name":"acme/alpha"}}),
    )
    .await;
    let head = "b".repeat(40);
    let base = "a".repeat(40);
    let mut during_boot = pr_ev("opened", 91, (&head, &base), "feat/91-synthetic", false);
    during_boot["repository"]["full_name"] = json!("acme/alpha");
    during_boot["pull_request"]["base"]["ref"] = json!("release/1");
    wh.ok("pull_request", "arrived-during-boot", during_boot)
        .await;
    let store = &daemon.core().store;
    assert!(store.get_pull("acme/alpha", 91).await.unwrap().is_some());
    assert!(!store.has_repo_watch_state("acme/alpha").await.unwrap());

    let launch = rpc_ok(
        sock,
        "launch",
        json!({"repo":"Acme/Alpha", "issues":[7], "dry_run":true}),
    );
    let first = rpc_ok(sock, "bootstrap", json!({"repo":"ACME/ALPHA"}));
    let startup = rpc_ok(sock, "bootstrap.startup", json!({"repo":"ACME/ALPHA"}));
    let second = rpc_ok(sock, "bootstrap", json!({"repo":"acme/beta"}));
    let all = rpc_err(sock, "bootstrap", json!({}));
    tokio::pin!(launch, first, startup, second, all);
    tokio::select! {
        biased;
        _ = &mut launch => panic!("launch ran before sync"),
        _ = &mut first => panic!("alpha bootstrap ran before sync"),
        _ = &mut startup => panic!("alpha startup digest ran before sync"),
        _ = &mut second => panic!("beta bootstrap ran before sync"),
        _ = &mut all => panic!("unscoped bootstrap ran before sync"),
        () = async {
            let status = rpc_ok(sock, "status", json!({})).await;
            assert_eq!(status["repos"].as_array().unwrap().len(), 2);
            rpc_ok(sock, "plan", json!({"repo":"acme/alpha"})).await;
            rpc_ok(sock, "repo.register", json!({"repo":"acme/late", "config_yaml":TEST_CFG_YAML})).await;
            rpc_ok(sock, "bootstrap", json!({"repo":"acme/late"})).await;
        } => {}
    }

    beta.send(Err(ForemandError::BrokerUnavailable("offline".into())))
        .unwrap();
    tokio::select! {
        biased;
        _ = &mut launch => panic!("launch ran before alpha finished"),
        _ = &mut first => panic!("alpha bootstrap ran before its sync finished"),
        _ = &mut startup => panic!("alpha startup digest ran before its sync finished"),
        _ = &mut all => panic!("unscoped bootstrap ran before alpha finished"),
        plan = second => assert!(plan["repo"]["last_sync_at"].is_null()),
    }

    let refreshed = chrono::DateTime::from_timestamp(BOOT_NOW, 0)
        .unwrap()
        .to_rfc3339();
    let issue = DeltaIssue {
        number: 7,
        state: "open".into(),
        title: "Boot issue".into(),
        body: format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n\
             ## Out of scope\nNone\n\n## Choices made\nDirect\n\n## Foreman\n```yaml\n\
             lane:\n  base: {}\n  refreshed_at: {refreshed}\n  touches: [src/a.rs]\n```\n",
            "a".repeat(40)
        ),
        labels: vec![
            "area: core".into(),
            "priority: p1".into(),
            "spec: ready".into(),
        ],
        milestone: Some("v1".into()),
        issue_type: Some("Task".into()),
        updated_at: BOOT_NOW,
    };
    delta.0.lock().unwrap().pulls = Some(vec![watch_delta_pull(92, "open", &head, vec![92])]);
    alpha.send(Ok(vec![issue])).unwrap();
    let (plan, digest, batch) = tokio::join!(first, startup, launch);
    assert!(plan["repo"]["last_sync_at"].is_number());
    assert_eq!(digest["repo"]["last_sync_at"], plan["repo"]["last_sync_at"]);
    assert_eq!(batch["launched"][0]["issue"], 7);
    assert!(store.has_repo_watch_state("acme/alpha").await.unwrap());
    assert!(store.get_pull("acme/alpha", 92).await.unwrap().is_some());
    assert!(
        store
            .query_events_since(Some("acme/alpha"), 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(all.await.code, foreman_protocol::ERR_INVALID_PARAMS);
    wh.ok(
        "issues",
        "arrived-after-failed-boot",
        json!({
            "repository": { "full_name": "acme/beta" },
            "issue": { "number": 93, "state": "open", "title": "Synthetic issue" }
        }),
    )
    .await;
    assert!(store.get_issue("acme/beta", 93).await.unwrap().is_some());
    assert!(!store.has_repo_watch_state("acme/beta").await.unwrap());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn boot_sync_limits_concurrent_repos_and_completes_each_once() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let repos = [
        "acme/alpha",
        "acme/beta",
        "acme/delta",
        "acme/echo",
        "acme/foxtrot",
        "acme/golf",
    ];
    let mut started = JoinSet::new();
    for repo in repos {
        let (entered, release) = delta.gate(repo);
        started.spawn(async move {
            entered.await.unwrap();
            release
        });
    }
    let daemon = restart_with_delta(&tmp, &repos, delta.clone()).await;
    let mut active = Vec::new();
    for _ in 0..4 {
        active.push(started.join_next().await.unwrap().unwrap());
    }
    while !started.is_empty() {
        assert_still_pending(&daemon, started.join_next()).await;
        active.pop().unwrap().send(Ok(Vec::new())).unwrap();
        active.push(started.join_next().await.unwrap().unwrap());
    }
    for release in active {
        release.send(Ok(Vec::new())).unwrap();
    }
    for repo in repos {
        let boot = rpc_ok(daemon.socket_path(), "bootstrap", json!({"repo": repo})).await;
        assert!(boot["repo"]["last_sync_at"].is_number(), "{repo}");
    }
    let mut calls = delta.take_calls();
    calls.sort_unstable();
    assert_eq!(calls, repos);
    daemon.shutdown().await.unwrap();
}

async fn assert_still_pending(daemon: &ForemandDaemon, response: impl Future) {
    tokio::time::pause();
    let frame_timeout = daemon.core().config.rpc_read_timeout;
    assert!(
        tokio::time::timeout(frame_timeout * 2, response)
            .await
            .is_err()
    );
    tokio::time::resume();
}

#[tokio::test]
async fn lint_waits_for_boot_sync_and_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let repos = ["acme/synced", "acme/failed", "acme/limited", "acme/paused"];
    let [synced, failed, limited, paused] = repos.map(|repo| delta.gate(repo));
    let daemon = restart_with_delta(&tmp, &repos, delta).await;
    for repo in repos {
        seed_repo_catalog(daemon.core(), repo, "main", Some(TEST_CFG_YAML));
    }
    for entered in [synced.0, failed.0, limited.0, paused.0] {
        entered.await.unwrap();
    }
    let sock = &daemon.socket_path().to_owned();
    let synced_lint = rpc_ok(sock, "lint", json!({"repo":"ACME/Synced"}));
    let failed_lint = rpc_err(sock, "lint", json!({"repo":"acme/failed"}));
    let limited_lint = rpc_err(sock, "lint", json!({"repo":"acme/limited"}));
    let paused_lint = rpc_err(sock, "lint", json!({"repo":"acme/paused"}));
    tokio::pin!(synced_lint, failed_lint, limited_lint, paused_lint);
    assert_still_pending(&daemon, async {
        tokio::select! {
            _ = &mut synced_lint => {}
            _ = &mut failed_lint => {}
            _ = &mut limited_lint => {}
            _ = &mut paused_lint => {}
        }
    })
    .await;

    synced.1.send(Ok(vec![])).unwrap();
    assert_eq!(synced_lint.await["repo"], "acme/synced");

    let offline = ForemandError::BrokerUnavailable("offline".into());
    failed.1.send(Err(offline)).unwrap();
    let refused = failed_lint.await;
    assert_eq!(refused.code, foreman_protocol::ERR_INTERNAL, "{refused:?}");
    rpc_ok(sock, "bootstrap", json!({"repo":"acme/failed"})).await;

    let exhausted = GitHubError::RateLimited {
        bucket: RateLimitBucket::Core,
        priority: Priority::Background,
        retry_at: DateTime::<Utc>::MAX_UTC,
        reason: RateLimitReason::PrimaryExhausted,
    };
    limited.1.send(Err(exhausted.into())).unwrap();
    for refused in [limited_lint.await, paused_lint.await] {
        assert_eq!(refused.code, foreman_protocol::ERR_INTERNAL, "{refused:?}");
    }
    assert!(!paused.1.is_closed(), "the paused sync ended");
    rpc_ok(sock, "bootstrap", json!({"repo":"acme/paused"})).await;
    rpc_ok(sock, "lint", json!({"repo":"acme/synced"})).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn goal_scoped_reads_wait_for_boot_sync_and_then_know_the_relations() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let repos = ["acme/app", "acme/failed"];
    let [app, failed] = repos.map(|repo| delta.gate(repo));
    let daemon = restart_with_delta(&tmp, &repos, delta).await;
    for entered in [app.0, failed.0] {
        entered.await.unwrap();
    }
    for repo in repos {
        let issue = make_issue(repo, 7, "open");
        daemon.core().store.upsert_issue(issue).await.unwrap();
    }
    let sock = daemon.socket_path().to_owned();
    let goal = json!({"version": 1, "select": {"issue": 7}});
    let mut reads = JoinSet::new();
    for op in [
        "plan",
        "reconcile",
        "refine.next",
        "refine.brief",
        "handover.generate",
    ] {
        let mut params = json!({"repo": "ACME/App", "goal": goal});
        if op == "refine.brief" {
            params["issue"] = json!(7);
        }
        let sock = sock.clone();
        reads.spawn(async move { rpc_ok(&sock, op, params).await });
    }
    let failed_plan = rpc_err(&sock, "plan", json!({"repo": "acme/failed", "goal": goal}));
    tokio::pin!(failed_plan);
    for params in [
        json!({"repo": "acme/app"}),
        json!({"repo": "acme/app", "goal": null}),
    ] {
        rpc_ok(&sock, "plan", params).await;
    }
    assert_still_pending(&daemon, async {
        tokio::select! {
            _ = reads.join_next() => {}
            _ = &mut failed_plan => {}
        }
    })
    .await;

    let offline = ForemandError::BrokerUnavailable("offline".into());
    failed.1.send(Err(offline)).unwrap();
    let refused = failed_plan.await;
    assert_eq!(
        refused.code,
        foreman_protocol::ERR_INVALID_PARAMS,
        "{refused:?}"
    );
    assert_still_pending(&daemon, reads.join_next()).await;

    app.1.send(Ok(vec![changed_issue(7, BOOT_NOW)])).unwrap();
    while let Some(read) = reads.join_next().await {
        read.unwrap();
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn goal_scoped_reads_wait_for_the_first_sync_of_a_repository_registered_after_startup() {
    for (op, registration) in [
        ("repo.register", json!({"repo": "ACME/Late"})),
        (
            "repo.init",
            json!({"repo": "ACME/Late", "areas": ["core"], "dry_run": false}),
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let delta = Arc::new(MockDeltaClient::new());
        let (entered, release) = delta.gate("acme/late");
        let daemon = ForemandBuilder::new(test_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(test_sidecars(&tmp))
            .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
            .with_delta_client(delta.clone())
            .with_tracker_write(Arc::new(MockTrackerClient::new(100)))
            .start()
            .await
            .unwrap();
        let sock = &daemon.socket_path().to_owned();
        let store = &daemon.core().store;
        let mut record = make_repo("acme/late");
        record.config_yaml = Some(TEST_CFG_YAML.into());
        store.upsert_repo(record).await.unwrap();
        let issue = make_issue("acme/late", 7, "open");
        store.upsert_issue(issue).await.unwrap();
        rpc_ok(sock, op, registration.clone()).await;
        let scoped = json!({"repo": "acme/late", "goal": {"version": 1, "select": {"issue": 7}}});
        let plan = rpc_ok(sock, "plan", scoped.clone());
        tokio::pin!(plan);
        tokio::select! {
            biased;
            _ = &mut plan => panic!("{op}: the plan ran before the first sync"),
            _ = rpc_ok(sock, "plan", json!({"repo": "acme/late"})) => {}
        }
        assert_still_pending(&daemon, &mut plan).await;

        tokio::time::timeout(HANG_GUARD, entered)
            .await
            .unwrap_or_else(|_| panic!("{op} started no sync"))
            .unwrap();
        release.send(Ok(vec![changed_issue(7, BOOT_NOW)])).unwrap();
        plan.await;

        rpc_ok(sock, op, registration).await;
        rpc_ok(sock, "plan", scoped).await;
        assert_eq!(delta.take_calls(), ["acme/late"], "{op}: one first sync");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn boot_sync_preserves_pipelined_frames_after_client_half_close() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let (entered, release) = delta.gate("acme/app");
    let daemon = restart_with_delta(&tmp, &["acme/app"], delta).await;
    entered.await.unwrap();
    let mut stream = UnixStream::connect(daemon.socket_path()).await.unwrap();
    let requests = [
        RpcRequest::new("bootstrap", json!({"repo":"acme/app"})),
        RpcRequest::new("ping", json!({})),
    ];
    for request in &requests {
        write_json_frame(&mut stream, request, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
    }
    stream.shutdown().await.unwrap();
    let mut reader = FrameReader::new();
    assert_still_pending(
        &daemon,
        reader.read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES),
    )
    .await;
    release.send(Ok(vec![])).unwrap();

    for request in requests {
        let response: RpcResponse = reader
            .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.id, request.id);
        assert!(response.is_ok(), "{response:?}");
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn boot_sync_isolates_a_panicking_repo_and_keeps_periodic_catchup_alive() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let (entered, alpha) = delta.gate("acme/alpha");
    let (beta_entered, beta) = delta.gate("acme/beta");
    let daemon = restart_with_delta(&tmp, &["acme/alpha", "acme/beta"], delta.clone()).await;
    entered.await.unwrap();
    let sock = &daemon.socket_path().to_owned();
    let waiting = rpc_ok(sock, "bootstrap", json!({"repo":"acme/beta"}));
    tokio::pin!(waiting);
    assert_still_pending(&daemon, &mut waiting).await;

    drop(alpha);
    tokio::select! {
        biased;
        _ = &mut waiting => panic!("Beta admitted without a boot sync"),
        result = beta_entered => result.unwrap(),
    }
    let failed = rpc_ok(sock, "bootstrap", json!({"repo":"acme/alpha"})).await;
    assert!(failed["repo"]["last_sync_at"].is_null());
    assert_still_pending(&daemon, &mut waiting).await;
    beta.send(Ok(vec![])).unwrap();
    assert!(waiting.await["repo"]["last_sync_at"].is_number());

    let (retried, retry) = delta.gate("acme/alpha");
    tokio::time::pause();
    tokio::time::advance(daemon.core().config.sync_tick_interval).await;
    tokio::time::resume();
    retried.await.unwrap();
    retry.send(Ok(vec![])).unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_cancels_boot_sync_and_waiting_admission() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let (entered, release) = delta.gate("acme/app");
    let daemon = restart_with_delta(&tmp, &["acme/app"], delta).await;
    entered.await.unwrap();
    let mut stream = UnixStream::connect(daemon.socket_path()).await.unwrap();
    let ping = RpcRequest::new("ping", json!({}));
    let bootstrap = RpcRequest::new("bootstrap", json!({"repo":"acme/app"}));
    let mut requests = Vec::new();
    for request in [&ping, &bootstrap] {
        write_json_frame(&mut requests, request, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
    }
    stream.write_all(&requests).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut reader = FrameReader::new();
    let ready: RpcResponse = reader
        .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.id, ping.id);
    assert!(ready.is_ok(), "{ready:?}");

    let mut waiting = std::pin::pin!(
        reader.read_json_frame::<RpcResponse, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
    );
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    let (shutdown, response) = tokio::join!(daemon.shutdown(), waiting);
    shutdown.unwrap();
    assert!(release.is_closed());
    let response = response.unwrap().unwrap();
    assert_eq!(response.id, bootstrap.id);
    assert_eq!(
        response.error().unwrap().code,
        foreman_protocol::ERR_SHUTTING_DOWN
    );
}

#[tokio::test]
async fn status_reports_github_sync_with_and_without_a_repo_filter() {
    for (client, lifecycle, configured) in [
        (false, true, false),
        (true, true, true),
        (true, false, false),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(tmp.path(), None);
        cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
        let mut builder = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(test_sidecars(&tmp));
        if client {
            builder = builder.with_delta_client(Arc::new(MockDeltaClient::new()));
        }
        if !lifecycle {
            builder = builder.without_lifecycle();
        }
        let daemon = builder.start().await.unwrap();
        assert_eq!(daemon.try_lifecycle().is_some(), lifecycle);
        assert_eq!(daemon.sync_context().is_some(), lifecycle);
        daemon
            .core()
            .store
            .upsert_repo(make_repo("acme/app"))
            .await
            .unwrap();
        for params in [json!({}), json!({"repo": "acme/app"})] {
            let status = rpc_ok(daemon.socket_path(), "status", params).await;
            assert_eq!(status["github_sync_configured"], configured);
            validate_command_result("v2-status", &status).unwrap();
        }
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn webhook_events_conflict_oracle_wake_merge_verify_and_per_pr_locking() {
    let tmp = TempDir::new().unwrap();
    let remote = TestGitRemote::create();
    let mut cfg = test_config(tmp.path(), Some("events-secret"));
    cfg.wake_handling = WakeHandlingMode::AutoSpawn;
    let auth = Arc::new(RecordingMirrorAuth::new());
    let delta = Arc::new(MockDeltaClient::new());
    delta.set_files("acme/app", 10, &["shared.txt"]);
    delta.set_files("acme/app", 11, &["clean.txt"]);

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_clock(Arc::new(AtomicClock::new(5_000)))
        .with_mirror_auth(Arc::clone(&auth) as Arc<dyn MirrorAuthProvider>)
        .with_delta_client(Arc::clone(&delta) as Arc<dyn TrackerDeltaClient>)
        .start()
        .await
        .unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("events-secret"));
    register_acme(&daemon, &remote, &remote.base_sha, Some(TEST_CFG_YAML)).await;
    sync_watch_repo(&daemon).await;

    let (lane10, ws10) = seed_parked_lane(&daemon, "acme/app", 10, 10).await;
    let (lane11, _) = seed_parked_lane(&daemon, "acme/app", 11, 11).await;

    for (n, head, br) in [
        (10, &remote.conflict_head, "pr-conflict"),
        (11, &remote.clean_head, "pr-clean"),
    ] {
        let ev = pr_ev("opened", n, (head, &remote.base_sha), br, false);
        let ev = dated(ev, daemon.core().clock.now_unix());
        let v = wh.ok("pull_request", &format!("open-{n}"), ev).await;
        assert_eq!(v["detail"]["conflict_checked"], true);
    }
    assert_eq!(
        get_pull(&daemon, 10).await.mergeable_local,
        MergeableLocal::Clean
    );
    assert_eq!(
        daemon
            .core()
            .store
            .list_pr_files_for_repo("acme/app")
            .await
            .unwrap()[&10]
            .files,
        vec!["shared.txt"]
    );
    assert!(auth.calls.load(Ordering::Acquire) > 0);

    let push_v = json!({ "repository": { "full_name": "acme/app" }, "ref": "refs/heads/main", "after": remote.new_main_sha });
    assert_eq!(
        wh.ok("push", "push-1", push_v).await["detail"]["conflicting_pulls"],
        json!([10])
    );
    let pr10 = get_pull(&daemon, 10).await;
    assert_eq!(pr10.mergeable_local, MergeableLocal::Conflicting);
    assert_eq!(pr10.conflicting_files, Some(vec!["shared.txt".into()]));
    assert!(pr10.merge_base_sha.is_some());
    let pr11 = get_pull(&daemon, 11).await;
    assert_eq!(
        pr11.merge_base_sha.as_deref(),
        Some(remote.base_sha.as_str())
    );
    assert_ne!(
        pr11.merge_base_sha.as_deref(),
        Some(remote.new_main_sha.as_str())
    );
    assert!(
        !ingress_events(&daemon)
            .await
            .iter()
            .any(|e| matches!(e, WatchEvent::PrBehind { .. }))
    );
    assert_eq!(pr11.mergeable_local, MergeableLocal::Clean);
    assert_eq!(
        (
            lane_state(&daemon, &lane10).await,
            lane_state(&daemon, &lane11).await
        ),
        (LaneState::Running, LaneState::ParkedArmed)
    );

    let stale_push = json!({
        "repository": { "full_name": "acme/app" },
        "ref": "refs/heads/main",
        "after": remote.base_sha,
        "forced": false
    });
    assert!(wh.ok("push", "push-stale", stale_push).await["detail"]["skipped"].is_string());
    assert_eq!(
        daemon
            .core()
            .store
            .get_repo("acme/app")
            .await
            .unwrap()
            .unwrap()
            .default_sha
            .as_deref(),
        Some(remote.new_main_sha.as_str())
    );

    let new_pr11 = remote.push_conflict(
        "pr-clean",
        &remote.base_sha,
        "line1\npr11-conflict\nline3\n",
    );
    let edited_at = daemon.core().clock.now_unix() + 2;
    let mut edit11 = pr_ev(
        "edited",
        11,
        (&new_pr11, &remote.base_sha),
        "pr-clean",
        false,
    );
    edit11["pull_request"]["updated_at"] = json!(foreman_store::format_rfc3339_utc(edited_at));
    wh.ok("pull_request", "edit-11", edit11).await;
    assert_eq!(get_pull(&daemon, 11).await.head_sha, remote.clean_head);

    let mut sync11 = pr_ev(
        "synchronize",
        11,
        (&new_pr11, &remote.base_sha),
        "pr-clean",
        false,
    );
    sync11["before"] = json!(remote.clean_head);
    sync11["after"] = json!(new_pr11);
    sync11["pull_request"]["updated_at"] = json!(foreman_store::format_rfc3339_utc(edited_at - 1));
    sync11["pull_request"]["body"] = json!("Closes #99");
    sync11["pull_request"]["auto_merge"] = Value::Null;
    sync11["pull_request"]["draft"] = json!(true);
    let response = wh.ok("pull_request", "sync-11", sync11).await;
    assert_eq!(response["detail"]["conflict_checked"], true, "{response}");
    let pr11 = get_pull(&daemon, 11).await;
    assert_eq!(pr11.head_sha, new_pr11);
    assert_eq!(pr11.updated_at, edited_at);
    assert_eq!(pr11.closing_issues, [11]);
    assert!(pr11.auto_merge);
    assert!(!pr11.draft);
    assert_eq!(pr11.mergeable_local, MergeableLocal::Conflicting);
    let files = daemon
        .core()
        .store
        .list_pr_files_for_repo("acme/app")
        .await
        .unwrap();
    assert_eq!(files[&11].head_sha, new_pr11);
    assert_eq!(files[&11].files, ["clean.txt"]);
    assert!(
        ingress_events(&daemon)
            .await
            .into_iter()
            .any(|event| matches!(
                event,
                WatchEvent::PrHeadChanged { pr_number: 11, previous_head_sha, head_sha, .. }
                    if previous_head_sha == remote.clean_head && head_sha == new_pr11
            ))
    );
    assert_eq!(lane_state(&daemon, &lane11).await, LaneState::Running);

    let (lane12, _) = seed_parked_lane(&daemon, "acme/app", 12, 12).await;
    seed_open_pull(
        &daemon,
        12,
        &remote.clean_head,
        &remote.new_main_sha,
        Some("p12.txt"),
    )
    .await;
    let chk = |name: &str, concl: &str| {
        json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_run": { "name": name, "head_sha": remote.clean_head, "status": "completed", "conclusion": concl, "pull_requests": [null, "bad", { "number": 12 }] }
        })
    };
    let opt_resp = wh
        .ok("check_run", "chk-opt", chk("optional-lint", "failure"))
        .await;
    assert_eq!(opt_resp["detail"]["pr_numbers"], json!([12]));
    assert_eq!(lane_state(&daemon, &lane12).await, LaneState::ParkedArmed);
    let _ = tokio::join!(
        wh.ok("check_run", "chk-ci", chk("CI", "failure")),
        wh.ok("check_run", "chk-ok", chk("extra-pass", "success")),
    );
    let checks12: Vec<Value> =
        serde_json::from_str(&get_pull(&daemon, 12).await.checks_json).unwrap();
    assert_eq!(
        (checks12.len(), lane_state(&daemon, &lane12).await),
        (3, LaneState::Running)
    );

    let suite_ev = json!({
        "action": "completed", "repository": { "full_name": "acme/app" },
        "check_suite": {
            "head_sha": remote.clean_head, "status": "completed", "conclusion": "failure",
            "app": { "name": "GitHub Actions" }, "pull_requests": [{ "number": 12 }]
        }
    });
    wh.ok("check_suite", "cs-12", suite_ev).await;
    let checks12_after: Vec<Value> =
        serde_json::from_str(&get_pull(&daemon, 12).await.checks_json).unwrap();
    assert_eq!(checks12_after.len(), 3);

    let (lane14, _) = seed_parked_lane(&daemon, "acme/app", 14, 14).await;
    seed_open_pull(
        &daemon,
        14,
        &remote.clean_head,
        &remote.new_main_sha,
        Some("p14.txt"),
    )
    .await;
    let status_ev = json!({
        "repository": { "full_name": "acme/app" },
        "sha": remote.clean_head,
        "context": "CI",
        "state": "failure",
        "creator": { "login": "bot" }
    });
    wh.ok("status", "st-14", status_ev).await;
    assert_eq!(lane_state(&daemon, &lane14).await, LaneState::Running);

    let (lane13, _) = seed_parked_lane(&daemon, "acme/app", 13, 13).await;
    seed_open_pull(
        &daemon,
        13,
        &remote.clean_head,
        &remote.new_main_sha,
        Some("p13.txt"),
    )
    .await;
    let rev = json!({
        "action": "submitted", "repository": { "full_name": "acme/app" },
        "pull_request": { "number": 13 },
        "review": {
            "id": 701, "state": "changes_requested", "user": { "login": "alice" },
            "submitted_at": "2026-01-02T03:04:05Z"
        }
    });
    wh.ok("pull_request_review", "rev-13", rev).await;
    assert_eq!(lane_state(&daemon, &lane13).await, LaneState::Running);
    let revs13: Vec<Value> =
        serde_json::from_str(&get_pull(&daemon, 13).await.reviews_json).unwrap();
    assert_eq!(revs13[0]["submitted_at"], 1_767_323_045);

    for (pr_number, review_id) in [(15, None), (16, Some(702))] {
        let (lane, _) = seed_parked_lane(&daemon, "acme/app", pr_number, pr_number).await;
        seed_open_pull(
            &daemon,
            pr_number,
            &remote.clean_head,
            &remote.new_main_sha,
            None,
        )
        .await;
        let mut edited = json!({
            "action": "edited", "repository": { "full_name": "acme/app" },
            "pull_request": { "number": pr_number },
            "review": { "state": "changes_requested", "user": { "login": "alice" } }
        });
        if let Some(id) = review_id {
            edited["review"]["id"] = json!(id);
        }
        let response = wh
            .ok(
                "pull_request_review",
                &format!("edit-review-{pr_number}"),
                edited,
            )
            .await;
        assert_eq!(response["detail"]["woken_lanes"], json!([]));
        assert_eq!(lane_state(&daemon, &lane).await, LaneState::ParkedArmed);
        assert!(!ingress_events(&daemon).await.into_iter().any(|event| matches!(
            event, WatchEvent::ReviewChangesRequested { pr_number: number, .. } if number == pr_number
        )));
    }

    let stale_pr13 = json!({
        "action": "edited", "repository": { "full_name": "acme/app" },
        "pull_request": {
            "number": 13, "state": "open", "merged": false, "draft": true,
            "updated_at": "1970-01-01T00:10:00Z",
            "head": { "sha": remote.base_sha, "ref": "pr-13" },
            "base": { "sha": remote.new_main_sha, "ref": "main" }
        }
    });
    assert!(
        wh.ok("pull_request", "stale-pr-13", stale_pr13).await["detail"]["skipped"].is_string()
    );
    assert_eq!(get_pull(&daemon, 13).await.head_sha, remote.clean_head);

    let retarget_pr13 = json!({
        "action": "edited", "repository": { "full_name": "acme/app" },
        "pull_request": {
            "number": 13, "state": "open", "merged": false, "draft": false,
            "updated_at": "2026-02-01T00:00:00Z",
            "head": { "sha": remote.clean_head, "ref": "pr-13" },
            "base": { "sha": remote.base_sha, "ref": "main" }
        }
    });
    let rt = wh.ok("pull_request", "retarget-13", retarget_pr13).await;
    assert_eq!(rt["detail"]["conflict_checked"], true);

    for (ev, del, body) in [
        (
            "issues",
            "i1",
            json!({ "action": "opened", "repository": { "full_name": "acme/app" }, "issue": { "number": 50, "state": "open", "title": "Epic", "body": "d", "labels": [{"name": "area:core"}], "updated_at": "2026-02-01T00:00:00Z" } }),
        ),
        (
            "issue_comment",
            "ic1",
            json!({ "action": "created", "repository": { "full_name": "acme/app" }, "issue": { "number": 50, "state": "open", "title": "Epic updated", "body": null, "labels": [{"name": "area:core"}, null, 123, {"name": "priority:p1"}], "updated_at": "2026-02-01T00:00:01Z" } }),
        ),
        (
            "sub_issues",
            "s1",
            json!({ "action": "sub_issue_added", "repository": { "full_name": "acme/app" }, "parent_issue": { "number": 50 }, "sub_issue": { "number": 51 } }),
        ),
        (
            "sub_issues",
            "s-xrepo",
            json!({
                "action": "sub_issue_added", "repository": { "full_name": "acme/app" },
                "parent_issue": { "number": 50, "repository_url": "https://api.github.com/repos/other/repo" },
                "sub_issue": { "number": 52 }
            }),
        ),
    ] {
        wh.ok(ev, del, body).await;
    }
    let store = &daemon.core().store;
    let iss50 = store.get_issue("acme/app", 50).await.unwrap().unwrap();
    assert_eq!(
        (iss50.title.as_str(), iss50.body.as_str()),
        ("Epic updated", "")
    );
    assert_eq!(iss50.labels, vec!["area:core", "priority:p1"]);
    let rels = store
        .list_issue_relations("acme/app", Some(IssueRelationKind::SubIssue))
        .await
        .unwrap();
    assert_eq!(
        rels,
        vec![make_relation(50, 51, IssueRelationKind::SubIssue)]
    );
    wh.ok(
        "sub_issues",
        "s-rem",
        json!({ "action": "sub_issue_removed", "repository": { "full_name": "acme/app" }, "parent_issue": { "number": 50 }, "sub_issue": { "number": 51 } }),
    )
    .await;
    assert!(
        store
            .list_issue_relations("acme/app", Some(IssueRelationKind::SubIssue))
            .await
            .unwrap()
            .is_empty()
    );
    wh.ok(
        "issues",
        "i-del",
        json!({ "action": "deleted", "repository": { "full_name": "acme/app" }, "issue": { "number": 50, "state": "open", "title": "Epic updated", "body": "" } }),
    )
    .await;
    assert_eq!(
        store
            .get_issue("acme/app", 50)
            .await
            .unwrap()
            .unwrap()
            .state,
        "closed"
    );

    let merge = pr_ev(
        "closed",
        10,
        (&remote.conflict_head, &remote.new_main_sha),
        "pr-conflict",
        true,
    );
    assert_eq!(
        wh.ok("pull_request", "merge-10", merge).await["detail"]["merged"],
        true
    );
    assert_eq!(lane_state(&daemon, &lane10).await, LaneState::Merged);
    assert!(
        !ws10.exists()
            && !daemon
                .core()
                .store
                .list_pr_files_for_repo("acme/app")
                .await
                .unwrap()
                .contains_key(&10)
    );
    let post_merge_edit = pr_ev(
        "edited",
        10,
        (&remote.conflict_head, &remote.new_main_sha),
        "pr-conflict",
        false,
    );
    assert!(
        wh.ok("pull_request", "post-merge-10", post_merge_edit)
            .await["detail"]["skipped"]
            .is_string()
    );
    assert_eq!(get_pull(&daemon, 10).await.state, "merged");
    let rev_closed = json!({
        "action": "submitted", "repository": { "full_name": "acme/app" },
        "pull_request": { "number": 10 },
        "review": { "id": 702, "state": "changes_requested", "user": { "login": "bob" } }
    });
    assert!(
        wh.ok("pull_request_review", "rev-closed-10", rev_closed)
            .await["detail"]["skipped"]
            .is_string()
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn delta_sync_catches_up_past_newer_webhook_rows() {
    let repo = "acme/app";
    let gh = MockGh::start().await;
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let t0 = 1_700_000_000;
    let t2 = t0 + 300;
    for (number, timestamp) in [(1, t2), (2, t0 + 120), (3, t0 + 60)] {
        let updated_at = chrono::DateTime::from_timestamp(timestamp, 0)
            .unwrap()
            .to_rfc3339();
        let page = number.to_string();
        gh.paged(
            "/repos/acme/app/issues",
            &page,
            json!([{"number": number, "state": "closed", "title": "Issue", "updated_at": updated_at}]),
        )
        .await;
        gh.paged(
            "/repos/acme/app/pulls",
            &page,
            json!([{
                "number": 10 + number, "state": if number == 1 { "open" } else { "closed" },
                "updated_at": updated_at, "head": {"sha": head, "ref": "feature"},
                "base": {"sha": base, "ref": "release"}
            }]),
        )
        .await;
    }
    gh.paged("/repos/acme/app/issues", "4", json!([])).await;
    gh.paged("/repos/acme/app/pulls", "4", json!([])).await;
    gh.get("/repos/acme/app/pulls/11/files", json!([])).await;
    let marker = loop_metadata().marker().unwrap();
    let review = json!({
        "id": 1, "state": "CHANGES_REQUESTED", "user": { "login": "pair-reviewer[bot]" },
        "submitted_at": "2026-01-01T00:00:00Z", "commit_id": head, "body": marker
    });
    let reviews = "/repos/acme/app/pulls/11/reviews";
    gh.paged(reviews, "1", json!([review])).await;
    gh.paged(reviews, "2", json!([])).await;
    let tracker = Arc::new(MockTrackerClient::new(1));
    tracker.seed_pair_review(&head, "failure", "");
    gh.get(
        &format!("/repos/acme/app/commits/{head}/check-runs"),
        json!({"check_runs": []}),
    )
    .await;
    gh.get(
        "/repos/acme/app/git/ref/heads/main",
        json!({"object": {"sha": base}}),
    )
    .await;
    gh.get("/repos/acme/app/commits", json!([])).await;

    let http = GitHubClient::builder()
        .api_base_url(gh.0.uri())
        .build()
        .unwrap();
    let delta = Arc::new(
        GitHubDeltaClient::new(Arc::new(http), SecretString::from("ghp_test")).with_page_size(1),
    );
    let mut results = Vec::new();
    for last_sync_at in [Some(t0), None] {
        let tmp = TempDir::new().unwrap();
        let daemon = ForemandBuilder::new(test_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_runtime(test_runtime())
            .with_clock(Arc::new(AtomicClock::new(t2 + 60)))
            .with_delta_client(delta.clone())
            .with_tracker_write(tracker.clone())
            .start()
            .await
            .unwrap();
        let store = &daemon.core().store;
        let mut record = make_repo(repo);
        record.last_sync_at = last_sync_at;
        store.upsert_repo(record).await.unwrap();
        let issue = IssueRecord {
            title: "Issue".into(),
            body: String::new(),
            labels: Vec::new(),
            milestone: None,
            issue_type: None,
            updated_at: t2,
            ..make_issue(repo, 1, "closed")
        };
        store.upsert_issue(issue).await.unwrap();
        let mut pull = make_pull(repo, 11, &head, &base);
        pull.updated_at = t2;
        store.upsert_pull(pull).await.unwrap();

        daemon
            .delta_syncer()
            .unwrap()
            .sync_repo(daemon.sync_context().unwrap(), repo)
            .await
            .unwrap();
        let issues = store.list_issues(repo, None).await.unwrap();
        let pulls = store.list_pulls(repo, None).await.unwrap();
        let unreviewed = make_pull(repo, 11, &head, &base);
        store.upsert_pull(unreviewed).await.unwrap();
        sync_watch_repo(&daemon).await;
        let metadata = requested_changes(&daemon).await;
        assert_eq!(metadata.last(), Some(&loop_metadata()));
        results.push((
            last_sync_at,
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            pulls.iter().map(|p| p.number).collect::<Vec<_>>(),
        ));
        daemon.shutdown().await.unwrap();
    }
    assert_eq!(
        results,
        [Some(t0), None].map(|sync| (sync, vec![1, 2, 3], vec![11, 12, 13]))
    );
}

#[tokio::test]
async fn delta_syncer_etag_pagination_hydration_and_conflict_recheck_on_pr_head_change() {
    let tmp = TempDir::new().unwrap();
    let remote = TestGitRemote::create();
    let gh = MockGh::start().await;
    let cfg_sha = "1111111111111111111111111111111111111111";
    let bad_cfg_sha = "2222222222222222222222222222222222222222";

    let iss_q = [
        ("state", "all"),
        ("sort", "updated"),
        ("direction", "desc"),
        ("per_page", "1"),
    ];
    let iss = json!([{
        "number": 20, "state": "open", "title": "Feat", "body": "b",
        "labels": [{"name": "area:core"}], "updated_at": "2026-01-01T00:01:00Z"
    }]);
    gh.etag_once("/repos/acme/app/issues", &iss_q, ("\"iss-1\"", None), iss)
        .await;
    gh.paged("/repos/acme/app/issues", "2", json!([])).await;
    gh.not_modified("/repos/acme/app/issues", &iss_q, "\"iss-1\"")
        .await;

    let raw_b64 = base64::engine::general_purpose::STANDARD.encode(TEST_CFG_YAML);
    let multiline_b64 = raw_b64
        .as_bytes()
        .chunks(40)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    gh.get_once(
        "/repos/acme/app/contents/.github/foreman.yml",
        json!({ "sha": cfg_sha, "encoding": "base64", "content": multiline_b64 }),
    )
    .await;
    gh.get(
        "/repos/acme/app/contents/.github/foreman.yml",
        json!({ "sha": bad_cfg_sha, "encoding": "none", "content": "" }),
    )
    .await;
    gh.paged("/repos/acme/app/issues/20/sub_issues", "1", json!([]))
        .await;
    gh.paged(
        "/repos/acme/app/issues/20/dependencies/blocked_by",
        "1",
        json!([{ "number": 19 }]),
    )
    .await;
    gh.paged(
        "/repos/acme/app/issues/20/dependencies/blocked_by",
        "2",
        json!([]),
    )
    .await;
    gh.get(
        "/repos/acme/app/git/ref/heads/main",
        json!({ "object": { "sha": remote.new_main_sha } }),
    )
    .await;
    gh.get(
        "/repos/acme/app/commits",
        json!([{ "sha": remote.new_main_sha }]),
    )
    .await;
    let main_chk = format!("/repos/acme/app/commits/{}/check-runs", remote.new_main_sha);
    gh.paged(
        &main_chk,
        "1",
        json!({ "check_runs": [{ "name": "CI", "status": "completed", "conclusion": "success" }] }),
    )
    .await;
    gh.paged(&main_chk, "2", json!({ "check_runs": [] })).await;

    let pr_row = |head: &str, state: &str, merged_at: Option<&str>| {
        json!([{
            "number": 20, "state": state, "draft": false,
            "merged_at": merged_at,
            "auto_merge": { "merge_method": "squash" },
            "body": "Closes #20", "updated_at": "2026-01-01T00:05:00Z",
            "head": { "sha": head, "ref": "pr-clean" },
            "base": { "sha": remote.base_sha, "ref": "main" }
        }])
    };
    let pulls_open_q = [
        ("state", "open"),
        ("sort", "updated"),
        ("direction", "desc"),
        ("per_page", "1"),
    ];
    let pulls_all_q = [
        ("state", "all"),
        ("sort", "updated"),
        ("direction", "desc"),
        ("per_page", "1"),
    ];
    gh.etag_once(
        "/repos/acme/app/pulls",
        &pulls_open_q,
        ("\"pr-open-1\"", None),
        pr_row(&remote.clean_head, "open", None),
    )
    .await;
    gh.paged("/repos/acme/app/pulls", "2", json!([])).await;
    gh.paged(
        "/repos/acme/app/pulls/20/files",
        "1",
        json!([{ "filename": "clean.txt" }]),
    )
    .await;
    gh.paged("/repos/acme/app/pulls/20/files", "2", json!([]))
        .await;
    gh.paged(
        &format!("/repos/acme/app/commits/{}/check-runs", remote.clean_head),
        "1",
        json!({ "check_runs": [] }),
    )
    .await;
    gh.get(
        &format!("/repos/acme/app/commits/{}/status", remote.clean_head),
        json!({ "statuses": [{ "context": "legacy-ci", "state": "success", "creator": { "login": "bot" } }] }),
    )
    .await;
    gh.paged("/repos/acme/app/pulls/20/reviews", "1", json!([]))
        .await;

    let http = Arc::new(
        GitHubClient::builder()
            .api_base_url(gh.0.uri())
            .build()
            .unwrap(),
    );
    let delta =
        Arc::new(GitHubDeltaClient::new(http, SecretString::from("ghp_test")).with_page_size(1));
    let auth = Arc::new(RecordingMirrorAuth::new());
    let mut cfg = test_config(tmp.path(), None);
    cfg.wake_handling = WakeHandlingMode::QueueForResume;
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_clock(Arc::new(AtomicClock::new(10_000)))
        .with_mirror_auth(Arc::clone(&auth) as Arc<dyn MirrorAuthProvider>)
        .with_delta_client(delta)
        .start()
        .await
        .unwrap();

    register_acme(&daemon, &remote, &remote.new_main_sha, None).await;
    daemon
        .core()
        .store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 99,
            head_sha: &remote.base_sha,
            files: vec!["old.txt".into()],
            updated_at: 10_000,
        })
        .await
        .unwrap();
    let (lane20, _) = seed_parked_lane(&daemon, "acme/app", 20, 20).await;

    let syncer = daemon.delta_syncer().unwrap();
    let rep1 = syncer
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();
    assert!(!rep1.issues_not_modified && rep1.issues_upserted == 1 && rep1.relations_hydrated);
    assert_eq!(rep1.relation_completeness, RelationCompleteness::complete());
    assert_eq!(rep1.conflict_checked_prs, Some(vec![20]));
    let pr20_1 = get_pull(&daemon, 20).await;
    assert_eq!(pr20_1.mergeable_local, MergeableLocal::Clean);
    assert!(pr20_1.merge_base_sha.is_some());
    assert!(pr20_1.checks_json.contains("legacy-ci"));
    let files = daemon
        .core()
        .store
        .list_pr_files_for_repo("acme/app")
        .await
        .unwrap();
    assert!(!files.contains_key(&99) && files[&20].files == vec!["clean.txt"]);
    assert!(
        daemon
            .core()
            .store
            .list_main_health_commits("acme/app")
            .await
            .unwrap()
            .is_some()
    );
    let stored_repo = daemon
        .core()
        .store
        .get_repo("acme/app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_repo.config_sha.as_deref(), Some(cfg_sha));
    assert_eq!(stored_repo.config_yaml.as_deref(), Some(TEST_CFG_YAML));

    let bad_head = remote.push_conflict(
        "pr-clean",
        &remote.base_sha,
        "line1\npr20-conflict\nline3\n",
    );
    gh.etag_once(
        "/repos/acme/app/pulls",
        &pulls_all_q,
        ("\"pr-all-2\"", None),
        pr_row(&bad_head, "open", None),
    )
    .await;
    gh.paged(
        &format!("/repos/acme/app/commits/{bad_head}/check-runs"),
        "1",
        json!({ "check_runs": [] }),
    )
    .await;

    let auth_before = auth.calls.load(Ordering::Acquire);
    let rep2 = syncer
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();
    assert!(rep2.issues_not_modified && !rep2.pulls_not_modified);
    assert_eq!(rep2.conflict_checked_prs, Some(vec![20]));
    assert!(auth.calls.load(Ordering::Acquire) > auth_before);
    let stored_repo2 = daemon
        .core()
        .store
        .get_repo("acme/app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_repo2.config_yaml.as_deref(), Some(TEST_CFG_YAML));

    let pr20 = get_pull(&daemon, 20).await;
    assert_eq!(pr20.mergeable_local, MergeableLocal::Conflicting);
    assert_eq!(pr20.conflicting_files, Some(vec!["shared.txt".into()]));
    assert!(pr20.merge_base_sha.is_some());
    assert_eq!(lane_state(&daemon, &lane20).await, LaneState::ParkedArmed);
    let notices = daemon
        .core()
        .store
        .list_notices(Some("acme/app"), false)
        .await
        .unwrap();
    assert!(notices.iter().any(|n| n.kind == NoticeKind::ActionRequired));
    let evs = daemon
        .core()
        .store
        .query_events_since(Some("acme/app"), 0, 50)
        .await
        .unwrap();
    assert!(evs.iter().any(|r| matches!(
        serde_json::from_str::<WatchEvent>(&r.payload_json),
        Ok(WatchEvent::PrConflictDetected { pr_number: 20, .. })
    )));
    assert!(evs.iter().any(|r| matches!(
        serde_json::from_str::<WatchEvent>(&r.payload_json),
        Ok(WatchEvent::NoticeEmitted { .. })
    )));

    gh.etag_once(
        "/repos/acme/app/pulls",
        &pulls_all_q,
        ("\"pr-all-3\"", Some("\"pr-all-2\"")),
        pr_row(&bad_head, "closed", Some("2026-01-01T00:06:00Z")),
    )
    .await;
    let rep3 = syncer
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();
    assert!(rep3.issues_not_modified && !rep3.pulls_not_modified);
    assert_eq!(get_pull(&daemon, 20).await.state, "merged");
    assert_eq!(lane_state(&daemon, &lane20).await, LaneState::Merged);
    assert!(
        !daemon
            .core()
            .store
            .list_pr_files_for_repo("acme/app")
            .await
            .unwrap()
            .contains_key(&20)
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn issue_and_pr_closure_webhooks_acknowledge_only_matching_notices() -> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let addr = daemon
        .webhook_addr()
        .ok_or_else(|| std::io::Error::other("missing webhook listener"))?;
    let wh = WhClient::new(addr, Some("ingress-secret"));
    let store = &daemon.core().store;
    let repo = "acme/app";
    for (id, repo, issue) in [
        ("closed-issue", repo, Some(11)),
        ("merged-pr", repo, Some(12)),
        ("closed-pr", repo, Some(13)),
        ("other-issue", repo, Some(14)),
        ("repo-notice", repo, None),
        ("other-repo", "acme/other", Some(11)),
    ] {
        store
            .upsert_notice(foreman_store::NoticeRecord {
                notice_id: id.to_owned(),
                repo: repo.to_owned(),
                issue,
                pr: None,
                kind: NoticeKind::Warning,
                message: "fixture warning".to_owned(),
                acknowledged: false,
                created_at: BOOT_NOW,
                updated_at: BOOT_NOW,
            })
            .await?;
    }
    wh.ok(
        "issues",
        "closed-issue",
        json!({
            "action": "closed", "repository": {"full_name": repo},
            "issue": {"number": 11, "state": "closed"}
        }),
    )
    .await;
    let base = "a".repeat(40);
    for (number, merged, delivery) in [(12, true, "merged-pr"), (13, false, "closed-pr")] {
        let mut event = pr_ev("closed", number, (&base, &base), "test-branch", merged);
        event["pull_request"]["state"] = json!("closed");
        event["pull_request"]["merge_commit_sha"] = Value::Null;
        wh.ok("pull_request", delivery, event).await;
    }
    let open = store
        .list_notices(None, false)
        .await?
        .into_iter()
        .map(|notice| notice.notice_id)
        .collect::<Vec<_>>();
    assert_eq!(open, ["other-issue", "other-repo", "repo-notice"]);
    daemon.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn synchronize_webhooks_require_a_causal_head_move_when_stale() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    sync_watch_repo(&daemon).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let old = "a".repeat(40);
    let next = "b".repeat(40);
    let base = "c".repeat(40);
    let new_base = "d".repeat(40);
    let tip = "e".repeat(40);
    let now = daemon.core().clock.now_unix();
    let event = |action, pr, head: &str, updated_at| {
        let mut event = pr_ev(action, pr, (head, &base), "pr-head", false);
        event["pull_request"]["updated_at"] = json!(foreman_store::format_rfc3339_utc(updated_at));
        event
    };

    for pr in [1, 2] {
        wh.ok(
            "pull_request",
            &format!("opened-{pr}"),
            event("opened", pr, &old, now),
        )
        .await;
        let mut edit = event("edited", pr, &next, now + 1);
        edit["pull_request"]["base"] = json!({"sha": new_base, "ref": "release"});
        wh.ok("pull_request", &format!("retargeted-{pr}"), edit)
            .await;
    }

    let mut sync = event("synchronize", 1, &next, now);
    sync["before"] = json!(old);
    sync["after"] = json!(next);
    for (name, field, value) in [
        ("unrelated-before", "before", json!(tip)),
        ("malformed-before", "before", json!("bad")),
        ("empty-before", "before", json!("")),
        ("zero-before", "before", json!("0".repeat(40))),
        ("null-before", "before", Value::Null),
        ("mismatched-after", "after", json!(tip)),
        ("malformed-after", "after", json!(123)),
        ("stale-edit", "action", json!("edited")),
    ] {
        let mut stale = sync.clone();
        stale[field] = value;
        assert_eq!(
            wh.ok("pull_request", name, stale).await["detail"]["skipped"],
            "stale_out_of_order_pr_event",
            "{name}"
        );
        assert_eq!(get_pull(&daemon, 1).await.head_sha, old, "{name}");
    }

    let mut no_head_move = sync.clone();
    no_head_move["pull_request"]["head"]["sha"] = json!(old);
    no_head_move["after"] = json!(old);
    assert_eq!(
        wh.ok("pull_request", "no-head-move", no_head_move).await["detail"]["skipped"],
        "stale_out_of_order_pr_event"
    );

    sync["before"] = json!(old.to_ascii_uppercase());
    sync["pull_request"]["mergeable_state"] = json!("behind");
    let mut from_after = sync.clone();
    from_after["pull_request"]["number"] = json!(2);
    from_after["pull_request"]["head"]
        .as_object_mut()
        .unwrap()
        .remove("sha");
    sync.as_object_mut().unwrap().remove("after");
    for (pr, name, update) in [(1, "without-after", sync), (2, "from-after", from_after)] {
        let response = wh.ok("pull_request", name, update).await;
        assert_eq!(response["detail"]["state"], "open", "{response}");
        let pull = get_pull(&daemon, pr).await;
        assert_eq!(pull.head_sha, next);
        assert_eq!(pull.base_sha, new_base);
        assert_eq!(pull.updated_at, now + 1);
    }
    let events = ingress_events(&daemon).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WatchEvent::PrBehind { .. }))
    );
    let bases: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::PrBaseChanged {
                pr_number: 1,
                base_ref,
                ..
            } => Some(base_ref),
            _ => None,
        })
        .collect();
    assert_eq!(bases, ["release"]);

    wh.ok(
        "pull_request",
        "third-head",
        event("synchronize", 1, &tip, now + 2),
    )
    .await;
    wh.ok(
        "pull_request",
        "same-second-edit",
        event("edited", 1, &next, now + 2),
    )
    .await;
    assert_eq!(get_pull(&daemon, 1).await.head_sha, tip);

    let mut closed = event("closed", 1, &tip, now + 3);
    closed["pull_request"]["state"] = json!("closed");
    wh.ok("pull_request", "closed", closed).await;
    let mut late = event("synchronize", 1, &next, now + 2);
    late["before"] = json!(tip);
    late["after"] = json!(next);
    assert_eq!(
        wh.ok("pull_request", "sync-after-close", late).await["detail"]["skipped"],
        "stale_out_of_order_pr_event"
    );
    let pull = get_pull(&daemon, 1).await;
    assert_eq!(pull.state, "closed");
    assert_eq!(pull.head_sha, tip);
    assert_eq!(pull.updated_at, now + 3);

    for (pr, head) in [(3, old.as_str()), (4, old.as_str()), (5, "")] {
        wh.ok(
            "pull_request",
            &format!("opened-{pr}"),
            event("opened", pr, head, now - 1),
        )
        .await;
    }
    let mut restored = event("synchronize", 3, &old, now + 1);
    restored["before"] = json!(next);
    restored["after"] = json!(old);
    wh.ok("pull_request", "restored-old-head", restored).await;

    let mut snapshot = watch_delta_pull(4, "open", &old, Vec::new());
    snapshot.updated_at = now + 1;
    delta.0.lock().unwrap().pulls = Some(vec![snapshot]);
    sync_watch_repo(&daemon).await;

    wh.ok(
        "pull_request",
        "metadata-fills-head",
        event("edited", 5, &old, now + 1),
    )
    .await;
    for (pr, name) in [(3, "force-push"), (4, "catch-up"), (5, "metadata-fill")] {
        let mut earlier = event("synchronize", pr, &next, now);
        earlier["before"] = json!(old);
        earlier["after"] = json!(next);
        assert_eq!(
            wh.ok("pull_request", name, earlier).await["detail"]["skipped"],
            "stale_out_of_order_pr_event",
            "{name}"
        );
        assert_eq!(get_pull(&daemon, pr).await.head_sha, old, "{name}");
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn delta_sync_detects_branch_retargets_independently_of_base_sha() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let syncer = daemon.delta_syncer().unwrap();
    let store = &daemon.core().store;
    let head = "a".repeat(40);
    let initial_base = "b".repeat(40);
    let advanced_base = "c".repeat(40);
    let previous_base = "d".repeat(40);
    store
        .upsert_pull(PullRecord {
            mergeable_local: MergeableLocal::Conflicting,
            conflicting_files: Some(vec!["old-conflict.txt".into()]),
            merge_base_sha: Some(previous_base.clone()),
            updated_at: BOOT_NOW,
            ..make_pull("acme/app", 1, &head, &previous_base)
        })
        .await
        .unwrap();
    for (base, base_ref, mergeable) in [
        (&initial_base, "main", MergeableLocal::Unknown),
        (&advanced_base, "main", MergeableLocal::Clean),
        (&advanced_base, "release/v2", MergeableLocal::Unknown),
    ] {
        delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
            number: 1,
            head_sha: head.clone(),
            base_sha: base.clone(),
            base_ref: base_ref.into(),
            branch: "pr-1".into(),
            state: "open".into(),
            draft: false,
            auto_merge: false,
            body: None,
            closing_issues: Vec::new(),
            merge_sha: None,
            updated_at: BOOT_NOW,
        }]);
        syncer
            .sync_repo(daemon.sync_context().unwrap(), "acme/app")
            .await
            .unwrap();
        let mut pr = get_pull(&daemon, 1).await;
        assert_eq!(&pr.base_sha, base);
        assert_eq!(pr.mergeable_local, mergeable, "base branch {base_ref}");
        if base == &initial_base {
            assert_eq!(pr.merge_base_sha, None);
            assert_eq!(pr.conflicting_files, None);
            pr.mergeable_local = MergeableLocal::Clean;
            pr.merge_base_sha = Some(initial_base.clone());
            store.upsert_pull(pr).await.unwrap();
        }
    }
    assert_eq!(get_pull(&daemon, 1).await.merge_base_sha, None);

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let mut edited = pr_ev("edited", 1, (&head, &advanced_base), "pr-1", false);
    edited["pull_request"]["base"]["ref"] = json!("release/v2");
    edited["changes"] = json!({"base": {"ref": {"from": "main"}}});
    wh.ok("pull_request", "retarget", dated(edited, BOOT_NOW))
        .await;

    let changes: Vec<_> = ingress_events(&daemon)
        .await
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::PrBaseChanged {
                pr_number: 1,
                base_ref,
                ..
            } => Some(base_ref),
            _ => None,
        })
        .collect();
    assert_eq!(changes, ["release/v2"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn required_checks_pass_once_across_ingress_sources_even_with_optional_failure() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    sync_watch_repo(&daemon).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let syncer = daemon.delta_syncer().unwrap();
    let head = "a".repeat(40);
    let next_head = "b".repeat(40);
    let base = "c".repeat(40);
    let checks =
        [("CI", "success"), ("optional-lint", "failure")].map(|(name, state)| DeltaCheckRun {
            name: name.into(),
            state: state.into(),
            issuer: Some("actions".into()),
            id: None,
            app_id: None,
        });
    for sha in [&head, &next_head] {
        delta
            .0
            .lock()
            .unwrap()
            .pull_checks
            .insert(sha.clone(), checks.to_vec());
    }
    let check = |sha: &str| {
        json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_run": { "name": "CI", "head_sha": sha, "status": "completed",
                "conclusion": "success", "app": { "slug": "actions" }, "pull_requests": [{ "number": 1 }] }
        })
    };
    wh.ok(
        "pull_request",
        "open",
        pr_ev("opened", 1, (&head, &base), "pr-1", false),
    )
    .await;
    syncer
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();
    wh.ok("check_run", "repeat-head", check(&head)).await;
    wh.ok(
        "pull_request",
        "move-head",
        pr_ev("synchronize", 1, (&next_head, &base), "pr-1", false),
    )
    .await;
    wh.ok("check_run", "stale-head", check(&head)).await;
    wh.ok("check_run", "pass-next-head", check(&next_head))
        .await;
    syncer
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();

    let gate = |name: &str, head: &str, state| GateStatus {
        gate: VerificationGate {
            gate_id: format!("check:{name}"),
            check_name: name.to_owned(),
        },
        head_sha: Some(head.to_owned()),
        state,
        lacks: Vec::new(),
        artifacts_url: None,
    };
    let events = ingress_events(&daemon).await;
    assert!(events.iter().any(|event| matches!(event,
        WatchEvent::CheckFailed { pr_number: Some(1), check_name, head_sha, gates, .. }
            if check_name == "optional-lint" && head_sha == &head
                && gates == &[
                    gate("CI", &head, GateState::Passed),
                    gate("optional-lint", &head, GateState::Failed),
                ]
    )));
    let passed: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::ChecksPassed {
                pr_number: 1,
                head_sha,
                gates,
                ..
            } => Some((head_sha, gates)),
            _ => None,
        })
        .collect();
    assert_eq!(
        passed,
        [head, next_head].map(|head| {
            let gates = vec![gate("CI", &head, GateState::Passed)];
            (head, gates)
        })
    );
    daemon.shutdown().await.unwrap();
}

#[test]
fn review_parking_arms_the_current_head_and_respects_merge_gates() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Case {
        Webhook,
        SnapshotPair,
        SnapshotRequired,
        SnapshotFailure,
        CachedFailure,
        CachedChangesRequested,
        ReviewAfterChecks(ReviewClearance),
        AlreadyArmed,
        RefusedPlan,
        UnreadableSpec,
        SecondaryWithoutSpec,
        SecondaryBullet,
        StalePlan,
        StalePull,
        Draft,
        Gated(&'static str),
        Conflict,
        Duplicate,
        Design,
        MissingBase,
        NoLane,
        Paused,
    }
    use Case::*;

    let cases = [
        Webhook,
        SnapshotPair,
        SnapshotRequired,
        SnapshotFailure,
        CachedFailure,
        CachedChangesRequested,
        ReviewAfterChecks(ReviewClearance::Approved),
        ReviewAfterChecks(ReviewClearance::Dismissed),
        ReviewAfterChecks(ReviewClearance::LateSynchronize),
        ReviewAfterChecks(ReviewClearance::MissingPairReview),
        ReviewAfterChecks(ReviewClearance::OtherChangesRequested),
        ReviewAfterChecks(ReviewClearance::RequiredCheckFailed),
        ReviewAfterChecks(ReviewClearance::StalePairReview),
        AlreadyArmed,
        RefusedPlan,
        UnreadableSpec,
        SecondaryWithoutSpec,
        SecondaryBullet,
        StalePlan,
        StalePull,
        Draft,
        Gated("needs: approval"),
        Gated("needs: decision"),
        Gated("needs: human"),
        Gated("foreman: hold"),
        Conflict,
        Duplicate,
        Design,
        MissingBase,
        NoLane,
        Paused,
    ];
    let arms_after_review = |case| {
        matches!(
            case,
            ReviewAfterChecks(
                ReviewClearance::Approved
                    | ReviewClearance::Dismissed
                    | ReviewClearance::LateSynchronize
            )
        )
    };
    let reviewer = MockUnixRpcServer::start("reviewer.sock", move |op, params| {
        if op == "reviewer.watch_events" {
            return Ok(json!([]));
        }
        assert_eq!(op, "reviewer.merge_plan");
        let index = params["pr"].as_u64().unwrap() as usize - 1;
        let case = cases[index];
        let performance_blocked = matches!(case, RefusedPlan | UnreadableSpec | SecondaryBullet)
            || (case == SecondaryWithoutSpec && params["issues"] != json!([]));
        Ok(json!({
            "repo": "acme/app",
            "pr": params["pr"],
            "head_sha": if case == StalePlan { json!("f".repeat(40)) } else { params["head_sha"].clone() },
            "arm": !performance_blocked,
            "reasons": if performance_blocked { vec!["performance:missing-decision"] } else { Vec::new() },
        }))
    });

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let tmp = TempDir::new().unwrap();
            let delta = Arc::new(MockDeltaClient::new());
            let github = Arc::new(MockTrackerClient::new(1));
            let endpoints = SidecarEndpoints {
                reviewer: reviewer.socket_path.clone(),
                ..test_sidecars(&tmp)
            };
            let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
                .with_sidecar_endpoints(endpoints)
                .assume_no_workflow_changes()
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
                .with_delta_client(delta.clone())
                .with_tracker_write(github.clone())
                .start()
                .await
                .unwrap();
            let store = &daemon.core().store;
            let name = "acme/app";
            let cfg = TEST_CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n  method: rebase\n");
            let mut repo = make_repo(name);
            repo.config_yaml = Some(format!("{cfg}control_issue: 99\n"));
            let config_yaml = repo.config_yaml.clone();
            store.upsert_repo(repo).await.unwrap();
            seed_repo_catalog(daemon.core(), name, "main", config_yaml.as_deref());
            let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
            let base = "b".repeat(40);
            let mut observed = Vec::new();
            for (index, case) in cases.into_iter().enumerate() {
                let pr = (index + 1) as u64;
                let branch = format!("feat/{pr}-example");
                let head = format!("{pr:040x}");
                let mut issue = make_issue(name, pr, "open");
                issue.body = watch_issue_body(&base, true);
                if matches!(case, RefusedPlan | UnreadableSpec) {
                    issue.body = issue.body.replace("Direct", "- Evidence plan (performance): startup");
                }
                if case == RefusedPlan {
                    let end = issue.body.rfind("```").unwrap();
                    issue.body.insert_str(end, r#"  performance:
    - id: startup
      workload: startup
      input_class: cold
      purpose: guard
      baseline:
        value: 10
        bound: exact
        environment: isolated
        at: "2025-01-01"
        source: bench
      environment: isolated
      pre_arm: measured
"#);
                }
                if case == UnreadableSpec {
                    issue.body = issue.body.replace("lane:", "lane: [");
                }
                if let Gated(label) = case {
                    issue.labels.push(label.into());
                }
                if case == Design {
                    issue.body = issue.body.replace("lane:", "design:\n  for: 999\nlane:");
                }
                store.upsert_issue(issue).await.unwrap();
                if case == Paused {
                    let mut control = make_issue(name, 99, "open");
                    control.labels.push("foreman: paused".into());
                    store.upsert_issue(control).await.unwrap();
                }
                let id = Uuid::new_v4().to_string();
                if case != NoLane {
                    let lane = LaneRecord {
                        state: LaneState::Running,
                        pr_number: Some(pr),
                        ..starting_lane(&id, name, pr, 1)
                    };
                    store.insert_lane(lane).await.unwrap();
                }
                let mut closing_issues = vec![pr];
                if matches!(case, SecondaryWithoutSpec | SecondaryBullet) {
                    let mut secondary = make_issue(name, pr + 1_000, "open");
                    secondary.body = watch_issue_body(&base, false);
                    if case == SecondaryBullet {
                        secondary.body = secondary.body.replace("Direct", "- Evidence plan (performance): startup");
                    }
                    closing_issues.push(secondary.number);
                    store.upsert_issue(secondary).await.unwrap();
                }
                let mut pull = if matches!(case, ReviewAfterChecks(_)) {
                    PullRecord {
                        updated_at: BOOT_NOW - 60,
                        ..make_pull(name, pr, &format!("{:040x}", pr + 1_000), &base)
                    }
                } else {
                    make_pull(name, pr, &head, "")
                };
                pull.closing_issues.clone_from(&closing_issues);
                pull.branch = branch.clone();
                if case == Conflict {
                    pull.mergeable_local = MergeableLocal::Conflicting;
                }
                if case == CachedFailure {
                    pull.checks_json = json!([{"name":"CI","state":"FAILURE"}]).to_string();
                }
                if case == CachedChangesRequested {
                    pull.reviews_json = json!([{"id":7,"author":"human","state":"changes_requested"}]).to_string();
                }
                store.upsert_pull(pull).await.unwrap();
                if case == Duplicate {
                    let mut duplicate = make_pull(name, 100, &head, &base);
                    duplicate.closing_issues = vec![pr];
                    store.upsert_pull(duplicate).await.unwrap();
                }
                let mut live = MockPull::open(&branch, &head, closing_issues);
                if case != MissingBase {
                    live.node["baseRefOid"] = json!(base);
                }
                if case == Draft {
                    live.node["isDraft"] = json!(true);
                }
                if case == AlreadyArmed {
                    live.node["autoMergeRequest"] = json!({"mergeMethod":"REBASE"});
                }
                if case == StalePull {
                    live.node["headRefOid"] = json!("f".repeat(40));
                }
                github.seed_pull(name, pr, live);
                github.clear();

                let check = || json!({
                    "action": "completed", "repository": { "full_name": name },
                    "check_run": { "name": "Pair review", "status": "completed", "conclusion": "success",
                        "head_sha": head, "app": { "id": QA_REVIEWER_APP, "slug": "pair" }, "pull_requests": [{ "number": pr }] },
                });
                match case {
                    SnapshotPair | SnapshotRequired | SnapshotFailure => {
                        let inputs = match case {
                            SnapshotFailure => &[("Pair review", "success"), ("CI", "failure")][..],
                            SnapshotPair => &[("Pair review", "success")],
                            _ => &[("CI", "success")],
                        };
                        let checks = inputs.iter().map(|(name, state)| DeltaCheckRun {
                            name: (*name).into(),
                            state: (*state).into(),
                            issuer: None,
                            id: None,
                            app_id: Some(QA_REVIEWER_APP),
                        }).collect();
                        delta.0.lock().unwrap().pull_checks.insert(head.clone(), checks);
                        wh.ok("check_suite", &format!("suite-{pr}"), json!({
                            "action": "completed", "repository": { "full_name": name },
                            "check_suite": { "head_sha": head, "pull_requests": [{ "number": pr }] },
                        })).await;
                    }
                    Webhook => {
                        tokio::join!(
                            wh.ok("check_run", "first-review", check()),
                            wh.ok("check_run", "repeated-review", check()),
                        );
                    }
                    ReviewAfterChecks(clearance) => {
                        let review = check_before_review(&daemon, &wh, pr, &head, clearance).await;
                        assert_eq!(lane_state(&daemon, &id).await, LaneState::Running, "{case:?}");
                        wh.ok("pull_request_review", &format!("round-two-{pr}"), review).await;
                        let reviews = foremand::summarize_reviews(&get_pull(&daemon, pr).await.reviews_json);
                        assert_eq!(
                            reviews.has_active_changes_requested,
                            clearance == ReviewClearance::OtherChangesRequested,
                            "{case:?}"
                        );
                        if !arms_after_review(case) {
                            assert_eq!(lane_state(&daemon, &id).await, LaneState::Running, "{case:?}");
                        }
                    }
                    _ => {
                        wh.ok("check_run", &format!("review-{pr}"), check()).await;
                    }
                }
                let mutations: Vec<_> = github.calls().into_iter().filter_map(|call| match call {
                    RecordedCall::GraphqlMutation { variables, .. } => Some(variables),
                    _ => None,
                }).collect();
                for mutation in &mutations {
                    assert_eq!(mutation["expectedHeadOid"], head);
                    assert_eq!(mutation["mergeMethod"], "REBASE");
                }
                let parked = store.get_lane(&id).await.unwrap()
                    .is_some_and(|lane| lane.state == LaneState::ParkedArmed);
                let armed = get_pull(&daemon, pr).await.auto_merge;
                observed.push((case, armed, parked, mutations.len()));
            }

            let expected = cases.map(|case| {
                let parked = arms_after_review(case)
                    || matches!(case, Webhook | SnapshotPair | SnapshotRequired | AlreadyArmed | SecondaryWithoutSpec);
                (case, parked, parked, usize::from(parked && case != AlreadyArmed))
            });
            assert_eq!(observed, expected);
            daemon.shutdown().await.unwrap();
        });
    for (index, case) in cases.into_iter().enumerate() {
        let pr = index + 1;
        let calls = reviewer.captured.lock().unwrap();
        let request = calls.iter().find_map(|(op, params)| {
            (op == "reviewer.merge_plan" && params["pr"] == pr).then_some(params)
        });
        if !arms_after_review(case)
            && !matches!(
                case,
                Webhook
                    | SnapshotPair
                    | SnapshotRequired
                    | AlreadyArmed
                    | RefusedPlan
                    | UnreadableSpec
                    | SecondaryWithoutSpec
                    | SecondaryBullet
                    | StalePlan
            )
        {
            assert!(request.is_none(), "{case:?} sent an ineligible merge plan");
            continue;
        }
        let request = request.unwrap_or_else(|| panic!("{case:?} did not evaluate a merge plan"));
        assert_eq!(request["base_sha"], "b".repeat(40));
        assert_eq!(request["base_ref_name"], "main");
        assert_eq!(request["default_branch"], "main");
        if matches!(case, RefusedPlan | UnreadableSpec | SecondaryBullet) {
            let issue = &request["issues"][0];
            assert_eq!(
                issue["number"],
                if case == SecondaryBullet {
                    pr + 1_000
                } else {
                    pr
                }
            );
            assert_eq!(issue["has_bullet"], true);
            assert_eq!(issue["block_unreadable"], case == UnreadableSpec);
            assert_eq!(
                issue["block_digest"].as_str().map(str::len),
                (case == RefusedPlan).then_some(64)
            );
        } else {
            assert_eq!(request["issues"], json!([]));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewClearance {
    Approved,
    Dismissed,
    LateSynchronize,
    MissingPairReview,
    OtherChangesRequested,
    RequiredCheckFailed,
    StalePairReview,
}

async fn check_before_review(
    daemon: &ForemandDaemon,
    wh: &WhClient,
    pr: u64,
    head: &str,
    case: ReviewClearance,
) -> Value {
    let review = |action, id, author, state| {
        json!({
            "action": action, "repository": { "full_name": "acme/app" }, "pull_request": { "number": pr },
            "review": { "id": id, "state": state, "user": { "login": author } },
        })
    };
    let check = |sha: &str, name, conclusion| {
        json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_run": { "name": name, "status": "completed", "conclusion": conclusion,
                "head_sha": sha, "app": { "id": QA_REVIEWER_APP, "slug": "pair" }, "pull_requests": [{ "number": pr }] },
        })
    };
    wh.ok(
        "pull_request_review",
        &format!("round-one-{pr}"),
        review("submitted", 7, "alice", "changes_requested"),
    )
    .await;
    if case == ReviewClearance::OtherChangesRequested {
        wh.ok(
            "pull_request_review",
            &format!("other-reviewer-{pr}"),
            review("submitted", 8, "bob", "changes_requested"),
        )
        .await;
    }

    let previous = get_pull(daemon, pr).await;
    if case == ReviewClearance::StalePairReview {
        wh.ok(
            "check_run",
            &format!("old-check-{pr}"),
            check(&previous.head_sha, "Pair review", "success"),
        )
        .await;
    }
    let mut push = pr_ev(
        "synchronize",
        pr,
        (head, &previous.base_sha),
        &previous.branch,
        false,
    );
    push["pull_request"]["auto_merge"] = Value::Null;
    let now = daemon.core().clock.now_unix();
    push = dated(push, now);
    if case == ReviewClearance::LateSynchronize {
        let mut opened = pr_ev(
            "opened",
            pr,
            (&previous.head_sha, &previous.base_sha),
            &previous.branch,
            false,
        );
        opened["pull_request"]["auto_merge"] = Value::Null;
        wh.ok(
            "pull_request",
            &format!("opened-{pr}"),
            dated(opened, now - 2),
        )
        .await;
        let mut edit = pr_ev(
            "edited",
            pr,
            (head, &previous.base_sha),
            &previous.branch,
            false,
        );
        edit["pull_request"]["auto_merge"] = Value::Null;
        wh.ok(
            "pull_request",
            &format!("edit-before-sync-{pr}"),
            dated(edit, now),
        )
        .await;
        push["before"] = json!(previous.head_sha);
        push["after"] = json!(head);
        push = dated(push, now - 1);
        push["pull_request"]["body"] = json!("Previous round");
    }
    wh.ok("pull_request", &format!("new-head-{pr}"), push).await;

    let failed_check = match case {
        ReviewClearance::Dismissed => Some("optional-lint"),
        ReviewClearance::RequiredCheckFailed => Some("CI"),
        _ => None,
    };
    if let Some(name) = failed_check {
        wh.ok(
            "check_run",
            &format!("failed-check-{pr}"),
            check(head, name, "failure"),
        )
        .await;
    }
    let (check_head, name) = match case {
        ReviewClearance::MissingPairReview => (head, "CI"),
        ReviewClearance::StalePairReview => (previous.head_sha.as_str(), "Pair review"),
        _ => (head, "Pair review"),
    };
    wh.ok(
        "check_run",
        &format!("completed-check-{pr}"),
        check(check_head, name, "success"),
    )
    .await;

    let pull = get_pull(daemon, pr).await;
    assert_eq!(pull.head_sha, head);
    assert!(!pull.auto_merge, "{case:?}");
    assert!(foremand::summarize_reviews(&pull.reviews_json).has_active_changes_requested);

    if case == ReviewClearance::Dismissed {
        review("dismissed", 7, "alice", "dismissed")
    } else {
        review("submitted", 9, "alice", "approved")
    }
}

#[derive(Clone, Copy)]
enum ReviewMergeObservation {
    Webhook,
    Catchup,
}

#[tokio::test]
async fn review_parking_finishes_on_github_merge_webhook_or_catchup() {
    let tmp = TempDir::new().unwrap();
    let clock = AtomicClock::arc(BOOT_NOW);
    let github = Arc::new(MockTrackerClient::new(1));
    let delta = Arc::new(MockDeltaClient::new());
    let runtime = Arc::new(ApprovalRuntime {
        ports: PortAllocator::new(PortPoolConfig::default()).unwrap(),
        stops: Mutex::default(),
    });
    let mut cfg = test_config(tmp.path(), Some("ingress-secret"));
    cfg.stop_running_lanes_on_shutdown = false;
    let grace = cfg.default_stop_grace;
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(runtime.clone())
        .with_clock(clock.clone())
        .with_tracker_write(github.clone())
        .with_merge_planner(Arc::new(ApproveMergePlan))
        .with_delta_client(delta.clone())
        .start()
        .await
        .unwrap();
    let mut repo = make_repo("acme/app");
    repo.config_yaml =
        Some(TEST_CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n  method: rebase\n"));
    daemon.core().store.upsert_repo(repo).await.unwrap();
    sync_watch_repo(&daemon).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let base = "b".repeat(40);
    let mut expected_stops = Vec::new();
    let cases = [
        (1, Some(ReviewMergeObservation::Webhook)),
        (2, Some(ReviewMergeObservation::Catchup)),
        (3, None),
    ];
    for (pr, observation) in cases {
        let head = format!("{pr:040x}");
        let (id, process) = seed_approval_pr(daemon.core(), &github, pr, &head, &base).await;
        github.state().check_runs.push(json!({
            "name": "CI",
            "head_sha": &head,
            "status": "completed",
            "conclusion": "success",
        }));
        github.clear();
        let check_at = clock.get();
        let merged_at = check_at + 1;
        let stored_at = get_pull(&daemon, pr).await.updated_at;
        github.state().pull_write_time = Some(foreman_store::format_rfc3339_utc(merged_at));
        refuse_approval_enable(&github, clock.clone(), observation.is_some());
        wh.ok("check_run", &format!("review-{pr}"), json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_run": { "name": "Pair review", "status": "completed", "conclusion": "success",
                "head_sha": head, "app": { "id": QA_REVIEWER_APP, "slug": "pair" }, "pull_requests": [{ "number": pr }] },
        })).await;

        let pull = get_pull(&daemon, pr).await;
        assert!(merge_events(&daemon, pr).await.is_empty());
        assert_eq!(pull.state, "open");
        let recorded_at = observation.map_or(stored_at, |_| merged_at);
        assert_eq!(pull.updated_at, recorded_at);
        assert!(!pull.auto_merge);
        let merges: Vec<_> = github
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                RecordedCall::GraphqlMutation { query, variables }
                    if query.contains("mergePullRequest") =>
                {
                    Some(variables)
                }
                _ => None,
            })
            .collect();
        let Some(observation) = observation else {
            assert!(merges.is_empty());
            assert_eq!(github.write_count(), 1);
            assert_eq!(lane_state(&daemon, &id).await, LaneState::Running);
            continue;
        };
        assert_eq!(
            merges,
            [
                json!({"pullRequestId": format!("PR_acme/app#{pr}"), "expectedHeadOid": head, "mergeMethod": "REBASE"})
            ]
        );
        assert_eq!(lane_state(&daemon, &id).await, LaneState::ParkedArmed);
        expected_stops.push((process, StopAction::TermThenKill { grace }));
        assert!(merged_at < clock.get());
        let merge_sha = match observation {
            ReviewMergeObservation::Webhook => {
                deliver_merge_webhooks(&wh, pr, (&head, &base), merged_at).await;
                base.clone()
            }
            ReviewMergeObservation::Catchup => {
                let merge_sha = "c".repeat(40);
                delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
                    base_ref: "main".into(),
                    branch: format!("feat/{pr}-example"),
                    merge_sha: Some(merge_sha.clone()),
                    updated_at: merged_at,
                    ..watch_delta_pull(pr, "merged", &head, vec![pr])
                }]);
                sync_watch_repo(&daemon).await;
                merge_sha
            }
        };
        assert_eq!(lane_state(&daemon, &id).await, LaneState::Merged);
        let pull = get_pull(&daemon, pr).await;
        assert_eq!(pull.state, "merged");
        assert_eq!(pull.updated_at, merged_at);
        assert!(!pull.auto_merge);
        assert_eq!(
            merge_events(&daemon, pr).await,
            [(Some(pr), Some(merge_sha))]
        );
    }
    daemon.shutdown().await.unwrap();
    let mut stops = runtime.stops.lock().unwrap();
    stops.sort_by_key(|(identity, _)| identity.pid);
    assert_eq!(*stops, expected_stops);
}

const DISARMED_AT: i64 = BOOT_NOW + 100;

#[derive(Clone, Copy)]
enum DisarmedBy {
    Person,
    FounderCommand,
    LanesApp,
}

#[derive(Clone, Copy)]
enum LaneStep {
    Exited(&'static str),
    Crashed(&'static str),
    /// Exited with this code before foremand saw the disarm, after reporting this outcome.
    ExitedUnseen(i32, Option<&'static str>),
    Resumed,
    Parked,
}

impl LaneStep {
    fn event(self, attempt_id: Uuid, pr: u64, ts_unix: i64) -> WatchEvent {
        let repo = "acme/app".to_owned();
        let exited = |code, outcome: &str, disagreement: Option<String>| WatchEvent::LaneExited {
            repo: repo.clone(),
            issue: pr,
            attempt_id,
            exit: LaneExitOutcome::Exited { code },
            outcome: Some(outcome.into()),
            pr: Some(pr),
            details: Box::new(LaneExitDetails {
                disagreements: disagreement.map(|reason| vec![reason]),
                ..LaneExitDetails::default()
            }),
            ts_unix,
        };
        match self {
            Self::Exited(outcome) => exited(0, outcome, None),
            Self::Crashed(outcome) => exited(1, outcome, None),
            Self::ExitedUnseen(code, reported) => {
                let disagreement = reported.map(|outcome| {
                    format!("lane reported outcome {outcome}, resolved exited_with_pr")
                });
                exited(code, "exited_with_pr", disagreement)
            }
            Self::Resumed => WatchEvent::LaneResumed {
                repo,
                issue: pr,
                attempt_id,
                reason: LaneResumeReason::Manual,
                ts_unix,
            },
            Self::Parked => WatchEvent::LaneParkedArmed {
                repo,
                issue: pr,
                attempt_id,
                pr_number: pr,
                ts_unix,
            },
        }
    }
}

fn lane_started(attempt_id: Uuid, pr: u64, ts_unix: i64) -> WatchEvent {
    WatchEvent::LaneStarted {
        repo: "acme/app".into(),
        issue: pr,
        attempt_id,
        account: LaneAccount::Primary,
        ts_unix,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArmingReplies {
    Accepted,
    AlreadyClean,
    HistoryFails,
}

struct DisarmCase {
    name: &'static str,
    by: DisarmedBy,
    edit: fn(&mut Value),
    lane_steps: &'static [(i64, LaneStep)],
    replies: ArmingReplies,
    arms: bool,
}

const PERSON: DisarmCase = DisarmCase {
    name: "a person",
    by: DisarmedBy::Person,
    edit: |_| {},
    lane_steps: &[],
    replies: ArmingReplies::Accepted,
    arms: false,
};
const OWN_LANE: DisarmCase = DisarmCase {
    name: "the lane, which is still running",
    by: DisarmedBy::LanesApp,
    ..PERSON
};

const fn handed_back(name: &'static str, lane_steps: &'static [(i64, LaneStep)]) -> DisarmCase {
    DisarmCase {
        name,
        lane_steps,
        arms: true,
        ..OWN_LANE
    }
}

fn github_time(at: i64) -> Value {
    json!(foreman_store::format_rfc3339_utc(at))
}

fn head_committed(pull: &mut Value, at: i64) {
    pull["commits"]["nodes"][0]["commit"]["committedDate"] = github_time(at);
}

fn force_pushed(pull: &mut Value, head: Value, at: i64) {
    pull["forcePushes"]["nodes"] =
        json!([{ "createdAt": github_time(at), "afterCommit": { "oid": head } }]);
}

const DISARM_CASES: &[DisarmCase] = &[
    PERSON,
    DisarmCase {
        name: "a person, on a PR that is ready to merge",
        replies: ArmingReplies::AlreadyClean,
        ..PERSON
    },
    DisarmCase {
        name: "a founder command",
        by: DisarmedBy::FounderCommand,
        ..PERSON
    },
    DisarmCase {
        name: "a person, before the head was committed",
        edit: |pull| head_committed(pull, DISARMED_AT + 1),
        arms: true,
        ..PERSON
    },
    DisarmCase {
        name: "a person, in the second the head was committed",
        edit: |pull| head_committed(pull, DISARMED_AT),
        ..PERSON
    },
    DisarmCase {
        name: "a person, before an unrelated commit",
        edit: |pull| {
            head_committed(pull, DISARMED_AT + 1);
            pull["commits"]["nodes"][0]["commit"]["oid"] = json!("f".repeat(40));
        },
        ..PERSON
    },
    DisarmCase {
        name: "a person, before the head was force-pushed",
        edit: |pull| force_pushed(pull, pull["headRefOid"].clone(), DISARMED_AT + 1),
        arms: true,
        ..PERSON
    },
    DisarmCase {
        name: "a person, after the head was force-pushed",
        edit: |pull| force_pushed(pull, pull["headRefOid"].clone(), DISARMED_AT - 1),
        ..PERSON
    },
    DisarmCase {
        name: "a person, before a force-push of another head",
        edit: |pull| force_pushed(pull, json!("f".repeat(40)), DISARMED_AT + 1),
        ..PERSON
    },
    OWN_LANE,
    handed_back(
        "the lane, which then handed back",
        &[
            (DISARMED_AT + 5, LaneStep::Exited("hand_back")),
            (DISARMED_AT + 60, LaneStep::Resumed),
        ],
    ),
    handed_back(
        "the lane, which then asked the user",
        &[(DISARMED_AT + 5, LaneStep::Exited("ask_user"))],
    ),
    handed_back(
        "the lane, which handed back before foremand saw the disarm",
        &[(DISARMED_AT, LaneStep::ExitedUnseen(0, Some("hand_back")))],
    ),
    handed_back(
        "the lane, which asked the user before foremand saw the disarm",
        &[(DISARMED_AT + 5, LaneStep::ExitedUnseen(0, Some("ask_user")))],
    ),
    handed_back(
        "the lane, in the second it resumed",
        &[
            (DISARMED_AT - 20, LaneStep::Exited("hand_back")),
            (DISARMED_AT, LaneStep::Resumed),
            (DISARMED_AT + 20, LaneStep::Exited("hand_back")),
            (DISARMED_AT + 60, LaneStep::Resumed),
        ],
    ),
    DisarmCase {
        name: "the lane, in the second it started",
        edit: |pull| {
            pull["armingEvents"]["nodes"][0]["createdAt"] = github_time(BOOT_NOW);
        },
        ..handed_back("", &[(DISARMED_AT + 5, LaneStep::Exited("hand_back"))])
    },
    handed_back(
        "the lane, whose next resume failed after the hand-back",
        &[
            (DISARMED_AT + 5, LaneStep::Exited("hand_back")),
            (DISARMED_AT + 20, LaneStep::ExitedUnseen(1, None)),
            (DISARMED_AT + 60, LaneStep::Resumed),
        ],
    ),
    DisarmCase {
        name: "the lane, which then crashed",
        lane_steps: &[(DISARMED_AT + 5, LaneStep::ExitedUnseen(1, None))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, which then crashed after reporting a hand-back",
        lane_steps: &[(
            DISARMED_AT + 5,
            LaneStep::ExitedUnseen(1, Some("hand_back")),
        )],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, which reported a hand-back and crashed once foremand saw the disarm",
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Crashed("hand_back"))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, which asked the user and crashed once foremand saw the disarm",
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Crashed("ask_user"))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, which then reported a merge",
        lane_steps: &[(DISARMED_AT + 5, LaneStep::ExitedUnseen(0, Some("merged")))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "another lane, while this one was leaving a parked PR",
        lane_steps: &[
            (DISARMED_AT - 5, LaneStep::Parked),
            (
                DISARMED_AT + 5,
                LaneStep::ExitedUnseen(0, Some("hand_back")),
            ),
        ],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, in the second it handed back and resumed",
        lane_steps: &[
            (DISARMED_AT, LaneStep::Exited("hand_back")),
            (DISARMED_AT, LaneStep::Resumed),
        ],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, in the second it failed and resumed",
        lane_steps: &[
            (DISARMED_AT, LaneStep::Exited("failed")),
            (DISARMED_AT, LaneStep::Resumed),
            (DISARMED_AT + 20, LaneStep::Exited("hand_back")),
        ],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the lane, which then failed",
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Exited("failed"))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "another lane, between two runs of this one",
        lane_steps: &[
            (DISARMED_AT - 5, LaneStep::Exited("hand_back")),
            (DISARMED_AT + 5, LaneStep::Resumed),
            (DISARMED_AT + 60, LaneStep::Exited("hand_back")),
        ],
        ..OWN_LANE
    },
    DisarmCase {
        name: "another lane, before this one started",
        edit: |pull| {
            pull["armingEvents"]["nodes"][0]["createdAt"] = github_time(BOOT_NOW - 1);
        },
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Exited("hand_back"))],
        ..OWN_LANE
    },
    DisarmCase {
        name: "the person who opened the PR, before a hand-back",
        edit: |pull| pull["author"] = pull["armingEvents"]["nodes"][0]["actor"].clone(),
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Exited("hand_back"))],
        ..PERSON
    },
    DisarmCase {
        name: "a founder command, before a hand-back",
        by: DisarmedBy::FounderCommand,
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Exited("hand_back"))],
        ..PERSON
    },
    DisarmCase {
        name: "a deleted account, before a hand-back",
        edit: |pull| {
            pull["author"] = Value::Null;
            pull["armingEvents"]["nodes"][0]["actor"] = Value::Null;
        },
        lane_steps: &[(DISARMED_AT + 5, LaneStep::Exited("hand_back"))],
        ..PERSON
    },
    DisarmCase {
        name: "someone, but the last event says it was armed",
        edit: |pull| {
            pull["armingEvents"]["nodes"] = json!([{ "__typename": "AutoMergeEnabledEvent" }]);
        },
        ..PERSON
    },
    DisarmCase {
        name: "someone, at an unreadable time",
        edit: |pull| pull["armingEvents"]["nodes"][0]["createdAt"] = json!("just now"),
        ..PERSON
    },
    DisarmCase {
        name: "someone, but the arming history is missing",
        edit: |pull| pull["armingEvents"] = Value::Null,
        ..PERSON
    },
    DisarmCase {
        name: "someone, but GitHub refuses to return the history",
        replies: ArmingReplies::HistoryFails,
        ..PERSON
    },
];

#[tokio::test]
async fn a_deliberate_disarm_holds_until_the_pr_is_armed_or_a_new_head_is_approved() {
    let tmp = TempDir::new().unwrap();
    let clock = AtomicClock::arc(BOOT_NOW + 1_000);
    let github = Arc::new(MockTrackerClient::new(1));
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock.clone())
        .with_tracker_write(github.clone())
        .with_merge_planner(Arc::new(ApproveMergePlan))
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let name = "acme/app";
    let mut repo = make_repo(name);
    repo.config_yaml = Some(TEST_CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n"));
    let config_yaml = repo.config_yaml.clone();
    core.store.upsert_repo(repo).await.unwrap();
    seed_repo_catalog(core, name, "main", config_yaml.as_deref());
    let blocker = LaneRecord {
        state: LaneState::Running,
        started_at: 1,
        ..starting_lane(&Uuid::new_v4().to_string(), name, LATE_BLOCKER, 1)
    };
    core.store.insert_lane(blocker).await.unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let base = "b".repeat(40);
    let mut armed_automatically = Vec::new();

    for (case, pr) in DISARM_CASES.iter().zip(1..) {
        let head = format!("{pr:040x}");
        let (id, _) = seed_approval_pr(daemon.core(), &github, pr, &head, &base).await;
        github.state().check_runs.push(json!({
            "name": "CI",
            "head_sha": &head,
            "status": "completed",
            "conclusion": "success",
        }));
        let at = foreman_store::format_rfc3339_utc(DISARMED_AT);
        let actor = |kind, login| json!({ "__typename": kind, "login": login });
        match case.by {
            DisarmedBy::Person => github.disarm_pull(name, pr, actor("User", "founder"), &at),
            DisarmedBy::LanesApp => {
                github.disarm_pull(name, pr, actor("Bot", "foreman-lanes"), &at);
            }
            DisarmedBy::FounderCommand => {
                github.update_pull(name, pr, |pull| {
                    pull["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" });
                });
                github.state().pull_write_time = Some(at);
                FounderChange::DisarmLateConflict.apply(&daemon, pr).await;
                github.state().pull_write_time = None;
                assert_eq!(get_pull(&daemon, pr).await.updated_at, DISARMED_AT);
            }
        }
        github.update_pull(name, pr, case.edit);
        let attempt_id = Uuid::parse_str(&id).unwrap();
        let started = lane_started(attempt_id, pr, BOOT_NOW);
        core.emit_event(started).await.unwrap();
        for &(at, step) in case.lane_steps {
            let event = step.event(attempt_id, pr, at);
            core.emit_event(event).await.unwrap();
        }
        match case.replies {
            ArmingReplies::Accepted => {}
            ArmingReplies::AlreadyClean => refuse_approval_enable(&github, clock.clone(), true),
            ArmingReplies::HistoryFails => github.fail_when(|call| {
                matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("armingEvents"))
            }),
        }
        github.clear();
        wh.ok("check_run", &format!("review-{pr}"), json!({
            "action": "completed", "repository": { "full_name": name },
            "check_run": { "name": "Pair review", "status": "completed", "conclusion": "success",
                "head_sha": head, "app": { "id": QA_REVIEWER_APP, "slug": "pair" }, "pull_requests": [{ "number": pr }] },
        }))
        .await;
        let armed = github.write_count() > 0;
        armed_automatically.push((case.name, armed));
        assert_eq!(
            lane_state(&daemon, &id).await,
            if armed {
                LaneState::ParkedArmed
            } else {
                LaneState::Running
            },
            "{}",
            case.name
        );
        if armed {
            github.clear_faults();
            continue;
        }

        let sweep = RearmParams {
            pr: None,
            ..FounderChange::rearm_params(pr)
        };
        let swept = handle_rearm(core, sweep).await.unwrap();
        let entry = swept.results.iter().find(|entry| entry.pr == pr).unwrap();
        assert_eq!(github.write_count(), 0, "{}: {entry:?}", case.name);
        if case.replies == ArmingReplies::HistoryFails {
            assert_eq!(entry.action, RearmAction::Refused, "{}", case.name);
        } else {
            assert_eq!(entry.action, RearmAction::Skipped, "{}", case.name);
            let command = format!("foreman rearm {name} --pr {pr}");
            assert!(entry.reason.contains(&command), "{}: {entry:?}", case.name);
        }
        FounderChange::Arm.apply(&daemon, pr).await;
        assert!(github.write_count() > 0, "{}", case.name);
        github.clear_faults();
    }

    let expected: Vec<_> = DISARM_CASES
        .iter()
        .map(|case| (case.name, case.arms))
        .collect();
    assert_eq!(armed_automatically, expected);
    daemon.shutdown().await.unwrap();
}

async fn sweep_core(
    dir: &TempDir,
    event_max_rows: usize,
    github: Option<&Arc<MockTrackerClient>>,
) -> DaemonCore {
    let config = test_config(dir.path(), None);
    let store = Store::open_with_config(
        &config.db_path,
        StoreConfig {
            event_max_rows,
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Foremand)
        },
    )
    .unwrap();
    let mut core = DaemonCore::new(
        config,
        store,
        Arc::new(InMemoryBrokerClient::new()),
        AtomicClock::arc(BOOT_NOW + 1_000),
        SidecarEndpoints::in_dir(dir.path()),
    )
    .unwrap()
    .assume_no_workflow_changes();
    if let Some(github) = github {
        core = core.with_tracker_write(github.clone());
    }
    let mut repo = make_repo("acme/app");
    repo.config_yaml = Some(TEST_CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n"));
    let config_yaml = repo.config_yaml.clone();
    core.store.upsert_repo(repo).await.unwrap();
    seed_repo_catalog(&core, "acme/app", "main", config_yaml.as_deref());
    core
}

async fn sweep(core: &DaemonCore, params: RearmParams) -> RearmEntry {
    let mut swept = handle_rearm(core, params).await.unwrap();
    assert_eq!(swept.results.len(), 1, "{swept:?}");
    swept.results.remove(0)
}

fn every_pr() -> RearmParams {
    RearmParams {
        pr: None,
        ..FounderChange::rearm_params(1)
    }
}

#[tokio::test]
async fn a_sweep_arms_a_head_newer_than_the_disarm_only_once_it_is_approved() {
    let run =
        |app: u64, state: &str| json!({ "name": "Pair review", "app_id": app, "state": state });
    let check = |state: &str| json!([run(QA_REVIEWER_APP, state)]).to_string();
    let changes = json!([{ "id": 7, "author": "human", "state": "changes_requested" }]).to_string();
    let none = || "[]".to_owned();
    for (case, stored_at_new_head, checks, reviews, expected) in [
        (
            "approval of the old head",
            false,
            check("SUCCESS"),
            none(),
            RearmAction::Skipped,
        ),
        ("no review", true, none(), none(), RearmAction::Skipped),
        (
            "a failed review",
            true,
            check("FAILURE"),
            none(),
            RearmAction::Skipped,
        ),
        (
            "approval by another App",
            true,
            json!([run(9, "SUCCESS")]).to_string(),
            none(),
            RearmAction::Skipped,
        ),
        (
            "approval without an App",
            true,
            json!([{ "name": "Pair review", "state": "SUCCESS" }]).to_string(),
            none(),
            RearmAction::Skipped,
        ),
        (
            "conflicting runs",
            true,
            json!([
                run(QA_REVIEWER_APP, "FAILURE"),
                run(QA_REVIEWER_APP, "SUCCESS")
            ])
            .to_string(),
            none(),
            RearmAction::Skipped,
        ),
        (
            "approval beside a failure by another App",
            true,
            json!([run(QA_REVIEWER_APP, "SUCCESS"), run(9, "FAILURE")]).to_string(),
            none(),
            RearmAction::Armed,
        ),
        (
            "changes requested",
            true,
            check("SUCCESS"),
            changes,
            RearmAction::Skipped,
        ),
        (
            "changes requested beside an unreadable review",
            true,
            check("SUCCESS"),
            r#"[{"id":7,"author":"human","state":"changes_requested"},{}]"#.to_owned(),
            RearmAction::Skipped,
        ),
        (
            "approval, with no reviews stored",
            true,
            check("SUCCESS"),
            String::new(),
            RearmAction::Armed,
        ),
        (
            "approval",
            true,
            check("SUCCESS"),
            none(),
            RearmAction::Armed,
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let github = Arc::new(MockTrackerClient::new(1));
        let core = sweep_core(&tmp, 100, Some(&github)).await;
        let (old, new, base) = ("a".repeat(40), "c".repeat(40), "b".repeat(40));
        seed_approval_pr(&core, &github, 1, &old, &base).await;
        let mut pull = core.store.get_pull("acme/app", 1).await.unwrap().unwrap();
        if stored_at_new_head {
            pull.head_sha.clone_from(&new);
        }
        (pull.checks_json, pull.reviews_json) = (checks, reviews);
        core.store.upsert_pull(pull).await.unwrap();
        let person = json!({ "__typename": "User", "login": "founder" });
        let at = foreman_store::format_rfc3339_utc(DISARMED_AT);
        github.disarm_pull("acme/app", 1, person, &at);
        github.update_pull("acme/app", 1, |live| {
            live["headRefOid"] = json!(new);
            live["commits"]["nodes"][0]["commit"]["oid"] = json!(new);
            head_committed(live, DISARMED_AT + 1);
        });

        let entry = sweep(&core, every_pr()).await;
        assert_eq!(entry.action, expected, "{case}: {entry:?}");
        assert_eq!(
            github.write_count() > 0,
            expected == RearmAction::Armed,
            "{case}"
        );
        if expected == RearmAction::Skipped {
            let entry = sweep(&core, FounderChange::rearm_params(1)).await;
            assert_eq!(entry.action, RearmAction::Armed, "{case}: {entry:?}");
        }
    }
}

#[tokio::test]
async fn pruned_lane_events_never_pass_for_a_hand_back() {
    let between_runs = &[
        (DISARMED_AT - 10, LaneStep::Exited("hand_back")),
        (DISARMED_AT + 10, LaneStep::Resumed),
        (DISARMED_AT + 20, LaneStep::Exited("hand_back")),
        (DISARMED_AT + 30, LaneStep::Resumed),
    ][..];
    let during_a_run = &[
        (DISARMED_AT - 20, LaneStep::Exited("failed")),
        (DISARMED_AT - 10, LaneStep::Resumed),
        (DISARMED_AT + 20, LaneStep::Exited("hand_back")),
        (DISARMED_AT + 30, LaneStep::Resumed),
    ][..];
    let after_a_failure_in_the_same_second = &[
        (DISARMED_AT, LaneStep::Exited("failed")),
        (DISARMED_AT, LaneStep::Resumed),
        (DISARMED_AT + 20, LaneStep::Exited("hand_back")),
        (DISARMED_AT + 30, LaneStep::Resumed),
    ][..];
    for (case, steps, event_max_rows, expected) in [
        ("nothing pruned", during_a_run, 100, RearmAction::Armed),
        (
            "the enclosing run is kept",
            during_a_run,
            3,
            RearmAction::Armed,
        ),
        ("its start is pruned", during_a_run, 2, RearmAction::Skipped),
        ("between runs", between_runs, 100, RearmAction::Skipped),
        ("between pruned runs", between_runs, 2, RearmAction::Skipped),
        (
            "the failure is pruned",
            after_a_failure_in_the_same_second,
            3,
            RearmAction::Skipped,
        ),
        ("no events are kept", during_a_run, 0, RearmAction::Skipped),
    ] {
        let tmp = TempDir::new().unwrap();
        let github = Arc::new(MockTrackerClient::new(1));
        let core = sweep_core(&tmp, event_max_rows, Some(&github)).await;
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let (id, _) = seed_approval_pr(&core, &github, 1, &head, &base).await;
        let attempt_id = Uuid::parse_str(&id).unwrap();
        let lanes_app = json!({ "__typename": "Bot", "login": "foreman-lanes" });
        let at = foreman_store::format_rfc3339_utc(DISARMED_AT);
        github.disarm_pull("acme/app", 1, lanes_app, &at);
        let started = lane_started(attempt_id, 1, BOOT_NOW);
        core.emit_event(started).await.unwrap();
        for &(at, step) in steps {
            let event = step.event(attempt_id, 1, at);
            core.emit_event(event).await.unwrap();
        }
        let entry = sweep(&core, every_pr()).await;
        assert_eq!(entry.action, expected, "{case}: {entry:?}");
        assert_eq!(
            github.write_count() > 0,
            expected == RearmAction::Armed,
            "{case}"
        );
    }
}

#[tokio::test]
async fn an_offline_sweep_preview_plans_nothing_it_could_not_check() {
    let tmp = TempDir::new().unwrap();
    let core = sweep_core(&tmp, 100, None).await;
    let unused = MockTrackerClient::new(1);
    seed_approval_pr(&core, &unused, 1, &"a".repeat(40), &"b".repeat(40)).await;
    for (params, action, planned) in [
        (every_pr(), RearmAction::Skipped, false),
        (FounderChange::rearm_params(1), RearmAction::Armed, true),
    ] {
        let preview = RearmParams {
            dry_run: true,
            ..params
        };
        let entry = sweep(&core, preview).await;
        assert_eq!(entry.action, action, "{entry:?}");
        assert_eq!(entry.planned_op.is_some(), planned, "{entry:?}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FounderChange {
    Close,
    Ready,
    Arm,
    DisarmApprovalGate,
    DisarmLateConflict,
}

impl FounderChange {
    fn before(self, pull: PullRecord) -> PullRecord {
        PullRecord {
            draft: self == Self::Ready,
            auto_merge: matches!(self, Self::DisarmApprovalGate | Self::DisarmLateConflict),
            ..pull
        }
    }

    fn after(self, pull: PullRecord) -> PullRecord {
        PullRecord {
            state: if self == Self::Close {
                "closed"
            } else {
                "open"
            }
            .into(),
            draft: false,
            auto_merge: self == Self::Arm,
            ..pull
        }
    }

    fn rearm_params(pr: u64) -> RearmParams {
        RearmParams {
            repo: "acme/app".into(),
            pr: Some(pr),
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: false.into(),
            dry_run: false,
        }
    }

    fn disarm_params(self, pr: u64) -> DisarmParams {
        DisarmParams {
            repo: "acme/app".into(),
            pr: Some(pr),
            late_conflict: (self == Self::DisarmLateConflict).then_some(LATE_BLOCKER),
            dry_run: false,
        }
    }

    async fn apply(self, daemon: &ForemandDaemon, pr: u64) {
        let core = daemon.core();
        let repo = "acme/app".to_owned();
        match self {
            Self::Close => {
                let params = PrCloseParams {
                    repo,
                    pr,
                    basis: AuthorityBasis::Founder,
                    dry_run: false,
                };
                let closed = handle_pr_close(core, params).await.unwrap();
                assert_eq!(closed.action, PrCloseAction::Closed, "{closed:?}");
            }
            Self::Ready => {
                let params = PrReadyParams {
                    repo,
                    pr,
                    dry_run: false,
                };
                let ready = handle_pr_ready(core, params).await.unwrap();
                assert_eq!(ready.action, PrReadyAction::Ready, "{ready:?}");
            }
            Self::Arm => {
                let armed = handle_rearm(core, Self::rearm_params(pr)).await.unwrap();
                assert_eq!(armed.results[0].action, RearmAction::Armed, "{armed:?}");
            }
            Self::DisarmApprovalGate | Self::DisarmLateConflict => {
                let disarmed = handle_disarm(core, self.disarm_params(pr)).await.unwrap();
                assert_eq!(
                    disarmed.results[0].action,
                    DisarmAction::Disarmed,
                    "{disarmed:?}"
                );
            }
        }
    }
}

const LATE_BLOCKER: u64 = 900;

struct PullOrderingRig {
    daemon: ForemandDaemon,
    github: Arc<MockTrackerClient>,
    delta: Arc<MockDeltaClient>,
    clock: Arc<AtomicClock>,
    wh: WhClient,
    _tmp: TempDir,
}

impl PullOrderingRig {
    async fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let clock = AtomicClock::arc(BOOT_NOW);
        let github = Arc::new(MockTrackerClient::new(1));
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(clock.clone())
            .with_tracker_write(github.clone())
            .with_delta_client(delta.clone())
            .start()
            .await
            .unwrap();
        let mut repo = make_repo("acme/app");
        repo.config_yaml = Some(TEST_CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n"));
        daemon.core().store.upsert_repo(repo).await.unwrap();
        let blocker = LaneRecord {
            state: LaneState::Running,
            started_at: 1,
            ..starting_lane(&Uuid::new_v4().to_string(), "acme/app", LATE_BLOCKER, 1)
        };
        daemon.core().store.insert_lane(blocker).await.unwrap();
        sync_watch_repo(&daemon).await;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        Self {
            daemon,
            github,
            delta,
            clock,
            wh,
            _tmp: tmp,
        }
    }

    async fn seed(&self, pr: u64, change: FounderChange, updated_at: i64) -> (String, PullRecord) {
        let store = &self.daemon.core().store;
        let mut issue = make_issue("acme/app", pr, "open");
        issue.body = watch_issue_body(&"b".repeat(40), true);
        if change == FounderChange::DisarmApprovalGate {
            issue.labels.push("needs: approval".into());
        }
        store.upsert_issue(issue).await.unwrap();
        let id = Uuid::new_v4().to_string();
        let lane = LaneRecord {
            state: if change == FounderChange::DisarmLateConflict {
                LaneState::Running
            } else {
                LaneState::ParkedArmed
            },
            pr_number: Some(pr),
            workspace_path: None,
            port_base: None,
            capability_id: None,
            ..starting_lane(&id, "acme/app", pr, 1)
        };
        store.insert_lane(lane).await.unwrap();
        let pull = change.before(PullRecord {
            branch: format!("feat/{pr}-example"),
            closing_issues: vec![pr],
            checks_json:
                json!([{ "name": "Pair review", "state": "SUCCESS", "app_id": QA_REVIEWER_APP }])
                    .to_string(),
            updated_at,
            ..make_pull("acme/app", pr, &format!("{pr:040x}"), &"b".repeat(40))
        });
        store.upsert_pull(pull.clone()).await.unwrap();
        self.seed_live(&pull, updated_at);
        (id, pull)
    }

    fn seed_live(&self, pull: &PullRecord, updated_at: i64) {
        let closes = pull.closing_issues.clone();
        let mut live = MockPull::open(&pull.branch, &pull.head_sha, closes);
        live.node["baseRefOid"] = json!(pull.base_sha);
        live.node["isDraft"] = json!(pull.draft);
        live.node["updatedAt"] = json!(foreman_store::format_rfc3339_utc(updated_at));
        if pull.auto_merge {
            live.node["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" });
        }
        self.github.seed_pull("acme/app", pull.number, live);
    }

    async fn change(&self, pr: u64, change: FounderChange, github_time: i64) {
        self.github.state().pull_write_time = Some(foreman_store::format_rfc3339_utc(github_time));
        change.apply(&self.daemon, pr).await;
    }

    async fn event(&self, action: &str, pull: &PullRecord, updated_at: i64) -> Value {
        self.deliver(dated(Self::undated(action, pull), updated_at))
            .await
    }

    async fn push(&self, pull: &PullRecord, head_sha: &str, updated_at: i64) -> Value {
        let pushed = PullRecord {
            head_sha: head_sha.into(),
            ..pull.clone()
        };
        let mut event = dated(Self::undated("synchronize", &pushed), updated_at);
        event["before"] = json!(pull.head_sha);
        event["after"] = json!(head_sha);
        self.deliver(event).await
    }

    async fn deliver(&self, event: Value) -> Value {
        let delivery = Uuid::new_v4().to_string();
        self.wh.ok("pull_request", &delivery, event).await["detail"].take()
    }

    fn undated(action: &str, pull: &PullRecord) -> Value {
        let merged = pull.state == "merged";
        let mut event = pr_ev(
            action,
            pull.number,
            (&pull.head_sha, &pull.base_sha),
            &pull.branch,
            merged,
        );
        event["pull_request"]["draft"] = json!(pull.draft);
        if !merged {
            event["pull_request"]["state"] = json!(pull.state);
        }
        if !pull.auto_merge {
            event["pull_request"]["auto_merge"] = Value::Null;
        }
        event
    }
}

#[tokio::test]
async fn merge_events_settle_lanes_whatever_foremand_recorded_after_the_merge() {
    #[derive(Clone, Copy, Debug)]
    enum Recorded {
        Check,
        Review,
        ArmingChange,
        LocalStampFromAnOlderVersion,
    }

    let rig = PullOrderingRig::start().await;
    let merged_at = BOOT_NOW + 100;
    let recorded_at = merged_at + 1;
    rig.clock.set(recorded_at);
    for (index, recorded) in [
        Recorded::Check,
        Recorded::Review,
        Recorded::ArmingChange,
        Recorded::LocalStampFromAnOlderVersion,
    ]
    .into_iter()
    .enumerate()
    {
        let pr = index as u64 + 1;
        let (lane, mut pull) = rig
            .seed(pr, FounderChange::DisarmApprovalGate, BOOT_NOW)
            .await;
        let target = json!({ "number": pr });
        match recorded {
            Recorded::Check => {
                let check = json!({
                    "action": "completed", "repository": { "full_name": "acme/app" },
                    "check_run": { "name": "CI", "status": "completed", "conclusion": "success",
                        "head_sha": pull.head_sha, "app": { "slug": "ci" }, "pull_requests": [target] },
                });
                rig.wh.ok("check_run", "late-check", check).await;
                let checks = get_pull(&rig.daemon, pr).await.checks_json;
                assert_ne!(checks, pull.checks_json);
            }
            Recorded::Review => {
                let review = json!({
                    "action": "submitted", "repository": { "full_name": "acme/app" },
                    "pull_request": target,
                    "review": { "id": 7, "state": "commented", "user": { "login": "alice" } },
                });
                rig.wh
                    .ok("pull_request_review", "late-review", review)
                    .await;
                let reviews = get_pull(&rig.daemon, pr).await.reviews_json;
                assert_ne!(reviews, pull.reviews_json);
            }
            Recorded::ArmingChange => {
                rig.change(pr, FounderChange::DisarmApprovalGate, recorded_at)
                    .await;
            }
            Recorded::LocalStampFromAnOlderVersion => {
                pull.updated_at = recorded_at;
                pull.closing_issues.push(LATE_BLOCKER);
                let store = &rig.daemon.core().store;
                store.upsert_pull(pull.clone()).await.unwrap();
            }
        }

        let stored_at = get_pull(&rig.daemon, pr).await.updated_at;
        pull.state = "merged".into();
        let detail = rig.event("closed", &pull, merged_at).await;
        assert_eq!(detail["verified_lanes"], 1, "{recorded:?}: {detail}");
        assert_eq!(
            lane_state(&rig.daemon, &lane).await,
            LaneState::Merged,
            "{recorded:?}"
        );
        assert_eq!(
            merge_events(&rig.daemon, pr).await,
            [(Some(pr), Some(pull.base_sha.clone()))],
            "{recorded:?}"
        );
        let merged = get_pull(&rig.daemon, pr).await;
        assert_eq!(
            (merged.closing_issues, merged.updated_at),
            (pull.closing_issues, stored_at.max(merged_at)),
            "{recorded:?}"
        );
        let disarmed = matches!(recorded, Recorded::ArmingChange);
        assert_eq!(merged.auto_merge, !disarmed, "{recorded:?}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unbound_lanes_settle_whether_the_merge_or_the_issue_closure_arrives_first() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let store = &daemon.core().store;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let (head, base) = ("a".repeat(40), "b".repeat(40));
    let merged_at = BOOT_NOW + 10;
    let event = |action: &str, pr: u64, base_ref: &str, body: &str, at: i64| {
        let merged = action == "closed";
        let branch = format!("fix/{pr}-synthetic");
        let mut event = dated(pr_ev(action, pr, (&head, &base), &branch, merged), at);
        event["pull_request"]["base"]["ref"] = json!(base_ref);
        event["pull_request"]["body"] = json!(body);
        event
    };
    let (running, exited) = (LaneState::Running, LaneState::Exited);
    let (merged, retired) = (LaneState::Merged, LaneState::Retired);
    let early = BOOT_NOW;
    let late = merged_at + 5;
    let mut lanes = Vec::new();
    for (issue, state, opened, base_ref, verb, started_at, after_merge, after_closure) in [
        (60, running, true, "main", "Closes", late, running, None),
        (61, running, true, "main", "Closes", early, merged, None),
        (62, exited, true, "main", "Closes", early, merged, None),
        (
            63,
            running,
            true,
            "release/1",
            "Closes",
            early,
            running,
            None,
        ),
        (64, exited, true, "release/1", "Closes", early, exited, None),
        (65, running, true, "main", "Refs", early, running, None),
        (
            66,
            running,
            false,
            "main",
            "Closes",
            early,
            running,
            Some(merged),
        ),
        (
            67,
            exited,
            false,
            "main",
            "Refs",
            early,
            exited,
            Some(merged),
        ),
        (68, exited, true, "", "", early, exited, Some(retired)),
    ] {
        store
            .upsert_issue(make_issue("acme/app", issue, "open"))
            .await
            .unwrap();
        let body = format!("{verb} #{issue}");
        let has_pull = !base_ref.is_empty();
        if has_pull && opened {
            let opened = event("opened", issue, base_ref, &body, BOOT_NOW + 1);
            wh.ok("pull_request", &format!("opened-{issue}"), opened)
                .await;
        }
        let id = Uuid::new_v4().to_string();
        let lane = LaneRecord {
            state,
            started_at,
            ..starting_lane(&id, "acme/app", issue, 1)
        };
        store.insert_lane(lane).await.unwrap();
        if has_pull {
            for (delivery, at) in [("merged", merged_at), ("edited-later", late + 5)] {
                let closed = event("closed", issue, base_ref, &body, at);
                wh.ok("pull_request", &format!("{delivery}-{issue}"), closed)
                    .await;
            }
        }
        lanes.push((issue, id, after_merge, after_closure));
    }
    for (issue, id, expected, _) in &lanes {
        assert_eq!(lane_state(&daemon, id).await, *expected, "issue {issue}");
    }

    for (issue, id, _, expected) in lanes {
        let Some(expected) = expected else { continue };
        let closed = IssueRecord {
            updated_at: BOOT_NOW + 100,
            ..make_issue("acme/app", issue, "closed")
        };
        let closed = issue_event("closed", &closed);
        wh.ok("issues", &format!("closed-{issue}"), closed).await;
        assert_eq!(lane_state(&daemon, &id).await, expected, "issue {issue}");
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn closed_events_retire_lanes_after_foremand_closes_the_pull() {
    let rig = PullOrderingRig::start().await;
    let closed_at = BOOT_NOW + 100;
    rig.clock.set(closed_at + 5);
    for (pr, later_event) in [(1, false), (2, true)] {
        let (lane, pull) = rig.seed(pr, FounderChange::Close, BOOT_NOW).await;
        rig.change(pr, FounderChange::Close, closed_at).await;
        assert_eq!(get_pull(&rig.daemon, pr).await.state, "closed");
        let closed = FounderChange::Close.after(pull);
        if later_event {
            rig.event("labeled", &closed, closed_at + 1).await;
        }
        let detail = rig.event("closed", &closed, closed_at).await;
        assert_eq!(detail["retired_lanes"], 1, "{detail}");
        assert_eq!(lane_state(&rig.daemon, &lane).await, LaneState::Retired);
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn older_pull_updates_never_undo_a_change_foremand_made() {
    let rig = PullOrderingRig::start().await;
    let changed_at = BOOT_NOW + 100;
    rig.clock.set(changed_at + 50);
    for (index, (change, stored_at)) in [
        (FounderChange::Close, BOOT_NOW),
        (FounderChange::Ready, BOOT_NOW),
        (FounderChange::Arm, BOOT_NOW),
        (FounderChange::DisarmApprovalGate, BOOT_NOW),
        (FounderChange::DisarmLateConflict, BOOT_NOW),
        (FounderChange::DisarmApprovalGate, changed_at + 20),
    ]
    .into_iter()
    .enumerate()
    {
        let pr = index as u64 + 1;
        let (_, before) = rig.seed(pr, change, stored_at).await;
        let lock = rig.daemon.core().pr_lock("acme/app", pr);
        let unlocked_writes = Arc::new(AtomicUsize::new(0));
        let counter = unlocked_writes.clone();
        rig.github.override_response(Arc::new(move |_, _, call| {
            let writes = matches!(
                call,
                RecordedCall::Rest { .. } | RecordedCall::GraphqlMutation { .. }
            );
            if writes && lock.try_lock().is_ok() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            None
        }));
        rig.change(pr, change, changed_at).await;
        rig.github.clear_faults();
        assert_eq!(unlocked_writes.load(Ordering::SeqCst), 0, "{change:?}");

        let latest = changed_at.max(stored_at);
        let expected = change.after(PullRecord {
            updated_at: latest,
            ..before.clone()
        });
        assert_eq!(get_pull(&rig.daemon, pr).await, expected, "{change:?}");

        let detail = rig.event("edited", &before, latest - 1).await;
        assert_eq!(
            detail["skipped"], "stale_out_of_order_pr_event",
            "{change:?}"
        );
        rig.delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
            branch: before.branch.clone(),
            draft: before.draft,
            auto_merge: before.auto_merge,
            updated_at: latest - 1,
            ..watch_delta_pull(pr, "open", &before.head_sha, vec![pr])
        }]);
        sync_watch_repo(&rig.daemon).await;
        assert_eq!(get_pull(&rig.daemon, pr).await, expected, "{change:?}");

        rig.event("edited", &before, latest + 1).await;
        let reverted = get_pull(&rig.daemon, pr).await;
        assert_eq!(
            (reverted.state, reverted.draft, reverted.auto_merge),
            (before.state, before.draft, before.auto_merge),
            "{change:?}"
        );
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn delayed_synchronize_never_replaces_a_head_read_after_the_last_observed_push() {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Event(&'static str, i64),
        Ready(i64),
        ReadyWhilePushed(i64),
        UnchangedByDisarm(i64),
        UnchangedByRearm(i64),
    }
    use Step::*;

    let rig = PullOrderingRig::start().await;
    rig.clock.set(BOOT_NOW + 60);
    let opened = Event("opened", 0);
    let cases: [(&str, i64, &[Step], i64, bool); 14] = [
        ("restart", 20, &[], 10, false),
        ("restart, edit", 25, &[Event("edited", 40)], 10, false),
        ("restart, edit", 25, &[Event("edited", 40)], 30, true),
        ("restart, ready", 20, &[Ready(25)], 10, false),
        (
            "restart, older read",
            25,
            &[UnchangedByDisarm(5)],
            10,
            false,
        ),
        ("ready", 0, &[opened, Ready(25)], 10, false),
        (
            "ready, its own event",
            0,
            &[opened, Ready(25), Event("ready_for_review", 25)],
            10,
            false,
        ),
        (
            "label and ready in one second",
            0,
            &[opened, Event("labeled", 25), Ready(25)],
            10,
            false,
        ),
        (
            "ready, edit",
            0,
            &[opened, Ready(25), Event("edited", 40)],
            10,
            false,
        ),
        (
            "ready, edit",
            0,
            &[opened, Ready(25), Event("edited", 40)],
            30,
            true,
        ),
        (
            "push during ready",
            0,
            &[opened, ReadyWhilePushed(25)],
            20,
            true,
        ),
        (
            "restart, push during ready",
            0,
            &[ReadyWhilePushed(25)],
            20,
            true,
        ),
        (
            "disarm without a change",
            0,
            &[opened, UnchangedByDisarm(25)],
            10,
            false,
        ),
        (
            "rearm without a change",
            0,
            &[opened, UnchangedByRearm(25)],
            10,
            false,
        ),
    ];
    for (index, (name, stored, steps, pushed, applies)) in cases.into_iter().enumerate() {
        let pr = index as u64 + 1;
        let case = format!("{name}, push at {pushed}");
        let (_, draft) = rig.seed(pr, FounderChange::Ready, BOOT_NOW + stored).await;
        let next = PullRecord {
            head_sha: "f".repeat(40),
            ..draft.clone()
        };
        for &step in steps {
            let current = get_pull(&rig.daemon, pr).await;
            match step {
                Event(action, at) => {
                    let detail = rig.event(action, &current, BOOT_NOW + at).await;
                    assert!(detail["skipped"].is_null(), "{case}: {detail}");
                }
                Ready(at) => {
                    rig.change(pr, FounderChange::Ready, BOOT_NOW + at).await;
                }
                ReadyWhilePushed(at) => {
                    let reply = json!({ "markPullRequestReadyForReview": { "pullRequest": {
                        "id": format!("PR_acme/app#{pr}"), "headRefOid": next.head_sha,
                        "updatedAt": foreman_store::format_rfc3339_utc(BOOT_NOW + at),
                    } } });
                    rig.github.override_response(Arc::new(move |_, _, call| {
                        matches!(call, RecordedCall::GraphqlMutation { .. })
                            .then(|| Ok(reply.clone()))
                    }));
                    rig.change(pr, FounderChange::Ready, BOOT_NOW + at).await;
                    rig.github.clear_faults();
                }
                UnchangedByDisarm(at) => {
                    rig.seed_live(&current, BOOT_NOW + at);
                    let params = FounderChange::DisarmApprovalGate.disarm_params(pr);
                    let result = handle_disarm(rig.daemon.core(), params).await.unwrap();
                    assert_eq!(result.results[0].action, DisarmAction::Skipped, "{case}");
                }
                UnchangedByRearm(at) => {
                    rig.seed_live(&current, BOOT_NOW + at);
                    let params = FounderChange::rearm_params(pr);
                    let result = handle_rearm(rig.daemon.core(), params).await.unwrap();
                    assert_eq!(result.results[0].action, RearmAction::Refused, "{case}");
                }
            }
        }

        let before = get_pull(&rig.daemon, pr).await;
        assert_eq!(before.head_sha, draft.head_sha, "{case}");
        assert_eq!(before.checks_json, draft.checks_json, "{case}");
        let detail = rig.push(&before, &next.head_sha, BOOT_NOW + pushed).await;
        assert_eq!(detail["skipped"].is_null(), applies, "{case}: {detail}");
        let expected = if applies {
            PullRecord {
                head_sha: next.head_sha,
                checks_json: "[]".into(),
                ..before
            }
        } else {
            before
        };
        assert_eq!(get_pull(&rig.daemon, pr).await, expected, "{case}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn pushes_before_and_during_a_command_are_ordered_by_the_head_it_read() {
    let rig = PullOrderingRig::start().await;
    rig.clock.set(BOOT_NOW + 60);
    let changes = [
        FounderChange::DisarmApprovalGate,
        FounderChange::DisarmLateConflict,
        FounderChange::Arm,
    ];
    let cases = changes
        .into_iter()
        .flat_map(|change| [(change, true), (change, false)]);
    for (index, (change, observed)) in cases.enumerate() {
        let pr = index as u64 + 1;
        let case = format!("{change:?}, stored head observed: {observed}");
        let (_, stored) = rig.seed(pr, change, BOOT_NOW).await;
        if observed {
            rig.event("opened", &stored, BOOT_NOW).await;
        }
        let read = PullRecord {
            head_sha: "e".repeat(40),
            checks_json: "[]".into(),
            ..stored.clone()
        };
        rig.seed_live(&read, BOOT_NOW + 20);
        let latest = "f".repeat(40);
        let reply = json!({ "pullRequest": {
            "id": format!("PR_acme/app#{pr}"), "headRefOid": latest,
            "updatedAt": foreman_store::format_rfc3339_utc(BOOT_NOW + 25),
        } });
        rig.github.override_response(Arc::new(move |_, _, call| {
            matches!(call, RecordedCall::GraphqlMutation { .. }).then(|| {
                Ok(json!({
                    "disablePullRequestAutoMerge": reply, "enablePullRequestAutoMerge": reply,
                }))
            })
        }));
        change.apply(&rig.daemon, pr).await;
        rig.github.clear_faults();
        let changed = change.after(PullRecord {
            updated_at: BOOT_NOW + 25,
            ..read
        });
        assert_eq!(get_pull(&rig.daemon, pr).await, changed, "{case}");

        let obsolete = rig.push(&changed, &stored.head_sha, BOOT_NOW + 10).await;
        assert!(obsolete["skipped"].is_string(), "{case}: {obsolete}");
        assert_eq!(get_pull(&rig.daemon, pr).await, changed, "{case}");

        let valid = rig.push(&changed, &latest, BOOT_NOW + 22).await;
        assert!(valid["skipped"].is_null(), "{case}: {valid}");
        let expected = PullRecord {
            head_sha: latest,
            ..changed
        };
        assert_eq!(get_pull(&rig.daemon, pr).await, expected, "{case}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn undated_pull_updates_never_replace_dated_state_or_store_the_local_clock() {
    let rig = PullOrderingRig::start().await;
    let github_time = BOOT_NOW + 100;
    rig.clock.set(github_time + 50);

    let opened = PullRecord {
        updated_at: 0,
        ..make_pull("acme/app", 9, &"9".repeat(40), &"b".repeat(40))
    };
    rig.deliver(PullOrderingRig::undated("opened", &opened))
        .await;
    assert_eq!(get_pull(&rig.daemon, 9).await.updated_at, 0);
    rig.event("closed", &FounderChange::Close.after(opened), github_time)
        .await;
    let closed = get_pull(&rig.daemon, 9).await;
    assert_eq!(
        (closed.state.as_str(), closed.updated_at),
        ("closed", github_time)
    );

    let (_, draft) = rig.seed(1, FounderChange::Ready, BOOT_NOW).await;
    rig.change(1, FounderChange::Ready, github_time).await;
    let ready = get_pull(&rig.daemon, 1).await;
    rig.deliver(PullOrderingRig::undated("edited", &draft))
        .await;
    assert_eq!(get_pull(&rig.daemon, 1).await, ready);
    rig.delta.0.lock().unwrap().pulls = Some(
        [1, 10]
            .into_iter()
            .map(|pr| DeltaPull {
                draft: true,
                auto_merge: false,
                updated_at: 0,
                ..watch_delta_pull(pr, "open", &draft.head_sha, vec![pr])
            })
            .collect(),
    );
    sync_watch_repo(&rig.daemon).await;
    assert_eq!(get_pull(&rig.daemon, 1).await, ready);
    assert_eq!(get_pull(&rig.daemon, 10).await.updated_at, 0);

    for (pr, state, settled) in [
        (2, "merged", LaneState::Merged),
        (3, "closed", LaneState::Retired),
    ] {
        let (lane, mut pull) = rig.seed(pr, FounderChange::Close, BOOT_NOW).await;
        if state == "closed" {
            rig.change(pr, FounderChange::Close, github_time).await;
        }
        let stored_at = get_pull(&rig.daemon, pr).await.updated_at;
        pull.state = state.into();
        rig.deliver(PullOrderingRig::undated("closed", &pull)).await;
        assert_eq!(lane_state(&rig.daemon, &lane).await, settled, "{state}");
        let pull = get_pull(&rig.daemon, pr).await;
        assert_eq!((pull.state.as_str(), pull.updated_at), (state, stored_at));
    }
    rig.daemon.shutdown().await.unwrap();
}

#[derive(Clone)]
struct LogCapture {
    message: &'static str,
    events: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl LogCapture {
    fn of(message: &'static str) -> Self {
        Self {
            message,
            events: Arc::default(),
        }
    }

    fn take(&self) -> HashMap<String, String> {
        let mut events = std::mem::take(&mut *self.events.lock().unwrap());
        assert_eq!(events.len(), 1, "{events:?}");
        events.remove(0)
    }
}

#[derive(Default)]
struct EventFields(HashMap<String, String>);

impl tracing::field::Visit for EventFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }
}

impl tracing::Subscriber for LogCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event()
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        if fields.0.remove("message").as_deref() == Some(self.message) {
            self.events.lock().unwrap().push(fields.0);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn pull_request_events_log_their_arrival_final_outcome_and_times() {
    let capture = LogCapture::of("pull request event");
    // With a single dispatcher, tracing caches a callsite's interest from whichever thread hits
    // it first, so a parallel test without a subscriber would switch the event off.
    let _second_dispatcher = tracing::Dispatch::new(capture.clone());
    let _scope = tracing::subscriber::set_default(capture.clone());
    let rig = PullOrderingRig::start().await;
    let arrived_at = BOOT_NOW + 500;
    rig.clock.set(arrived_at);
    let (_, pull) = rig.seed(1, FounderChange::Ready, BOOT_NOW + 100).await;
    let time = foreman_store::format_rfc3339_utc;
    let logged = |outcome: &str, event_at, stored_at| {
        HashMap::from([
            ("repo", "acme/app".to_owned()),
            ("pr", "1".into()),
            ("action", "edited".into()),
            ("arrived_at", time(arrived_at)),
            ("outcome", outcome.into()),
            ("event_updated_at", time(event_at)),
            ("stored_updated_at", time(stored_at)),
        ])
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect::<HashMap<_, _>>()
    };

    rig.event("edited", &pull, BOOT_NOW + 101).await;
    assert_eq!(
        capture.take(),
        logged("applied", BOOT_NOW + 101, BOOT_NOW + 100)
    );

    rig.event("edited", &pull, BOOT_NOW + 99).await;
    let mut stale = logged("skipped", BOOT_NOW + 99, BOOT_NOW + 101);
    stale.insert("reason".into(), "stale_out_of_order_pr_event".into());
    assert_eq!(capture.take(), stale);

    let closed = FounderChange::Close.after(pull);
    let store = &rig.daemon.core().store;
    for (index, setup) in [
        "CREATE TRIGGER refuse_watch_state BEFORE INSERT ON repo_watch_state
         BEGIN SELECT RAISE(ABORT, 'injected watch state failure'); END",
        "DELETE FROM repo_watch_state",
    ]
    .into_iter()
    .enumerate()
    {
        store
            .write_tx(move |tx| {
                tx.execute(setup, [])?;
                Ok(())
            })
            .await
            .unwrap();
        let event = dated(PullOrderingRig::undated("closed", &closed), BOOT_NOW + 102);
        let body = serde_json::to_vec(&event).unwrap();
        let delivery = format!("failed-{index}");
        let (status, _) = rig
            .wh
            .raw(Some("pull_request"), Some(&delivery), None, &body)
            .await;
        assert!(status >= 500, "{setup}: {status}");
        let failed = capture.take();
        assert_eq!(failed["outcome"], "failed", "{setup}");
        assert_eq!((&*failed["pr"], &*failed["action"]), ("1", "closed"));
        assert_eq!(failed["arrived_at"], time(arrived_at));
        assert!(!failed["reason"].is_empty());
    }
    rig.daemon.shutdown().await.unwrap();
}

fn issue_event(action: &str, issue: &IssueRecord) -> Value {
    let named = |name: &String| json!({ "name": name });
    json!({
        "action": action, "repository": { "full_name": issue.repo },
        "issue": {
            "number": issue.number, "state": issue.state, "title": issue.title, "body": issue.body,
            "labels": issue.labels.iter().map(named).collect::<Vec<_>>(),
            "milestone": issue.milestone.as_ref().map(|title| json!({ "title": title })),
            "type": issue.issue_type.as_ref().map(named),
            "updated_at": foreman_store::format_rfc3339_utc(issue.updated_at)
        }
    })
}

#[derive(Clone, Copy, Debug)]
enum IssueSource {
    Issues,
    Comment,
    Sync,
}

impl IssueSource {
    const ALL: [Self; 3] = [Self::Issues, Self::Comment, Self::Sync];
}

const CLOCK_AHEAD_OF_GITHUB: i64 = 3_600;

struct IssueOrderingRig {
    daemon: ForemandDaemon,
    github: Arc<MockTrackerClient>,
    delta: Arc<MockDeltaClient>,
    wh: WhClient,
    _tmp: TempDir,
}

impl IssueOrderingRig {
    async fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let github = Arc::new(MockTrackerClient::new(100));
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(BOOT_NOW + CLOCK_AHEAD_OF_GITHUB))
            .with_tracker_write(github.clone())
            .with_delta_client(delta.clone())
            .start()
            .await
            .unwrap();
        let mut repo = make_repo("acme/app");
        repo.config_yaml = Some(TEST_CFG_YAML.to_owned());
        daemon.core().store.upsert_repo(repo).await.unwrap();
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        Self {
            daemon,
            github,
            delta,
            wh,
            _tmp: tmp,
        }
    }

    fn issue(number: u64, state: &str, updated_at: i64) -> IssueRecord {
        IssueRecord {
            foreman_block_json: None,
            updated_at,
            ..make_issue("acme/app", number, state)
        }
    }

    async fn stored(&self, number: u64) -> IssueRecord {
        let store = &self.daemon.core().store;
        let issue = store.get_issue("acme/app", number).await.unwrap();
        IssueRecord {
            foreman_block_json: None,
            ..issue.unwrap()
        }
    }

    fn seed_github(&self, issue: &IssueRecord) {
        let mut live = MockIssue::new(
            &issue.title,
            &issue.body,
            issue.issue_type.as_deref(),
            issue.milestone.as_deref(),
            issue.labels.clone(),
        );
        live.node["state"] = json!(issue.state.to_ascii_uppercase());
        live.node["updatedAt"] = json!(foreman_store::format_rfc3339_utc(issue.updated_at));
        self.github.seed_issue("acme/app", issue.number, live);
    }

    fn remove_from_github(&self, number: u64) {
        let id = format!("I_acme/app#{number}");
        self.github.state().issues.remove(&id).unwrap();
    }

    fn edit(issue: u64, issue_type: Option<&str>, set_labels: Vec<String>) -> IssueWriteParams {
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue,
                body: None,
                expect_revision: None,
                add_label: None,
                remove_label: None,
                set_labels,
                issue_type: issue_type.map(Into::into),
                milestone: None,
                add_blocked_by: None,
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        }
    }

    fn github_reads(&self) -> usize {
        self.github
            .calls()
            .iter()
            .filter(|call| {
                matches!(
                    call,
                    RecordedCall::GraphqlQuery(query, _) if !query.contains("autoMergeAllowed")
                )
            })
            .count()
    }

    fn hold_next_issue_read(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (answered, was_answered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let hold = Mutex::new(Some((answered, released)));
        self.github.delay_answers(move |call| {
            let (answered, released) = hold.lock().unwrap().take_if(|_| call.reads_issue())?;
            Some(Box::pin(async move {
                answered.send(()).unwrap();
                released.await.unwrap();
            }))
        });
        (was_answered, release)
    }

    /// Sends `event`, and runs `meanwhile` after GitHub answered foremand's read for it but before
    /// foremand gets that answer.
    async fn send_with(
        &self,
        source: IssueSource,
        event: &IssueRecord,
        meanwhile: impl Future<Output = ()>,
    ) -> bool {
        let (answered, release) = self.hold_next_issue_read();
        let mut settling = std::pin::pin!(self.send(source, event));
        tokio::select! {
            _ = &mut settling => panic!("{source:?}: settled without reading GitHub"),
            read = answered => read.unwrap(),
        }
        meanwhile.await;
        release.send(()).unwrap();
        settling.await
    }

    async fn event(&self, event: &str, body: Value) -> (u16, Value) {
        let bytes = serde_json::to_vec(&body).unwrap();
        let delivery = Uuid::new_v4().to_string();
        self.wh
            .raw(Some(event), Some(&delivery), None, &bytes)
            .await
    }

    async fn send(&self, source: IssueSource, issue: &IssueRecord) -> bool {
        match source {
            IssueSource::Issues => {
                self.event("issues", issue_event("edited", issue)).await.0 == 200
            }
            IssueSource::Comment => {
                let event = issue_event("created", issue);
                self.event("issue_comment", event).await.0 == 200
            }
            IssueSource::Sync => {
                let (_started, answer) = self.delta.gate("acme/app");
                answer.send(Ok(vec![Self::fetched(issue)])).ok().unwrap();
                self.sync().await
            }
        }
    }

    fn fetched(issue: &IssueRecord) -> DeltaIssue {
        let issue = issue.clone();
        DeltaIssue {
            number: issue.number,
            state: issue.state,
            title: issue.title,
            body: issue.body,
            labels: issue.labels,
            milestone: issue.milestone,
            issue_type: issue.issue_type,
            updated_at: issue.updated_at,
        }
    }

    async fn sync(&self) -> bool {
        let context = self.daemon.sync_context().unwrap();
        let syncer = self.daemon.delta_syncer().unwrap();
        syncer.sync_repo(context, "acme/app").await.is_ok()
    }
}

#[tokio::test]
async fn an_older_issue_version_never_replaces_a_newer_one() {
    let rig = IssueOrderingRig::start().await;
    for (number, source) in (1..).zip(IssueSource::ALL) {
        let closed = IssueOrderingRig::issue(number, "closed", BOOT_NOW + 1);
        let reopened = IssueOrderingRig::issue(number, "open", BOOT_NOW + 2);
        assert!(rig.send(source, &reopened).await, "{source:?}");
        assert_eq!(rig.stored(number).await, reopened, "{source:?}");

        assert!(rig.send(source, &closed).await, "{source:?}");
        assert_eq!(rig.stored(number).await, reopened, "{source:?}");

        let mut undated = issue_event("closed", &closed);
        undated["issue"]["updated_at"] = Value::Null;
        assert_eq!(rig.event("issues", undated).await.0, 200);
        assert_eq!(rig.stored(number).await, reopened, "{source:?} undated");

        let closed_again = IssueOrderingRig::issue(number, "closed", BOOT_NOW + 3);
        assert!(rig.send(source, &closed_again).await, "{source:?}");
        assert_eq!(rig.stored(number).await, closed_again, "{source:?}");
    }
    assert_eq!(rig.github_reads(), 0);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn issue_versions_from_the_same_second_are_settled_by_reading_github() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    let mut number = 0;
    for source in IssueSource::ALL {
        for (case, answer, expected) in [
            ("stored is current", Some(("open", at)), Some("open")),
            ("event is current", Some(("closed", at)), Some("closed")),
            ("GitHub moved on", Some(("closed", at + 5)), Some("closed")),
            ("GitHub lags behind", Some(("closed", at - 1)), None),
            ("the read fails", None, None),
        ] {
            number += 1;
            let stored = IssueOrderingRig::issue(number, "open", at);
            assert!(rig.send(source, &stored).await);
            assert_eq!(rig.github_reads(), 0, "{source:?}: {case}");
            match answer {
                Some((state, updated_at)) => {
                    rig.seed_github(&IssueOrderingRig::issue(number, state, updated_at));
                }
                None => rig
                    .github
                    .fail_when(|call| matches!(call, RecordedCall::GraphqlQuery(..))),
            }
            let event = IssueOrderingRig::issue(number, "closed", at);
            let accepted = rig.send(source, &event).await;
            assert_eq!(accepted, expected.is_some(), "{source:?}: {case}");
            assert_eq!(rig.github_reads(), 1, "{source:?}: {case}");
            let mut want = stored;
            if let Some((state, (_, updated_at))) = expected.zip(answer) {
                want = IssueOrderingRig::issue(number, state, updated_at);
            }
            assert_eq!(rig.stored(number).await, want, "{source:?}: {case}");
            rig.github.clear_faults();
            rig.github.clear();
        }

        let mut same = rig.stored(number).await;
        same.labels.reverse();
        assert!(rig.send(source, &same).await, "{source:?}");
        assert_eq!(rig.github_reads(), 0, "{source:?}: only the label order");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sync_counts_only_the_issue_versions_it_stored() {
    let capture = LogCapture::of("catch-up sync findings");
    let _second_dispatcher = tracing::Dispatch::new(capture.clone());
    let _scope = tracing::subscriber::set_default(capture.clone());
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    let version = |title: &str, updated_at| IssueRecord {
        title: title.into(),
        ..IssueOrderingRig::issue(1, "open", updated_at)
    };
    let relabelled = |mut issue: IssueRecord| {
        issue.labels.reverse();
        issue
    };
    let webhook = version("Webhook", at);
    let sweep = version("Sweep", at);
    let same_content = relabelled(version("Webhook", at + 1));
    let later = version("Sweep", at + 1);
    let unseen = IssueOrderingRig::issue(2, "open", at);
    let changed = r#"{"issue_changed": 1}"#;
    for (case, fetched, on_github, kept, found) in [
        (
            "older, with an unseen issue",
            vec![version("Sweep", at - 1), unseen],
            None,
            &webhook,
            r#"{"issue_new": 1}"#,
        ),
        ("the same", vec![webhook.clone()], None, &webhook, "{}"),
        (
            "later with the same content",
            vec![same_content.clone()],
            None,
            &same_content,
            "{}",
        ),
        ("later", vec![later.clone()], None, &later, changed),
        (
            "same second, webhook is current",
            vec![sweep.clone()],
            Some(&webhook),
            &webhook,
            "{}",
        ),
        (
            "same second, sweep is current",
            vec![sweep.clone()],
            Some(&sweep),
            &sweep,
            changed,
        ),
    ] {
        let store = &rig.daemon.core().store;
        let before = version("Before", at - 5);
        store.upsert_issue(before).await.unwrap();
        if let Some(issue) = on_github {
            rig.seed_github(issue);
        }
        let (started, answer) = rig.delta.gate("acme/app");
        let mut sync = std::pin::pin!(rig.sync());
        tokio::select! {
            _ = &mut sync => panic!("{case}: the sync did not wait for GitHub"),
            started = started => started.unwrap(),
        }
        assert!(rig.send(IssueSource::Issues, &webhook).await, "{case}");
        let fetched = fetched.iter().map(IssueOrderingRig::fetched).collect();
        answer.send(Ok(fetched)).ok().unwrap();
        assert!(sync.await, "{case}");
        assert_eq!(&rig.stored(1).await, kept, "{case}");
        assert_eq!(capture.take()["changes"], found, "{case}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sync_stores_the_other_issues_when_one_cannot_be_settled() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    let stored = IssueOrderingRig::issue(1, "open", at);
    assert!(rig.send(IssueSource::Issues, &stored).await);
    rig.github
        .fail_when(|call| matches!(call, RecordedCall::GraphqlQuery(..)));
    let undecided = IssueOrderingRig::issue(1, "closed", at);
    let other = IssueOrderingRig::issue(2, "open", at);
    let (_started, answer) = rig.delta.gate("acme/app");
    let fetched = [&undecided, &other].map(IssueOrderingRig::fetched);
    answer.send(Ok(fetched.into())).ok().unwrap();
    assert!(!rig.sync().await);
    assert_eq!(rig.stored(1).await, stored);
    assert_eq!(rig.stored(2).await, other);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_incomplete_github_answer_fails_without_touching_the_stored_issue() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    let required = [
        "number",
        "repository",
        "state",
        "title",
        "body",
        "labels",
        "issueType",
        "milestone",
        "updatedAt",
    ];
    let cases = IssueSource::ALL
        .into_iter()
        .flat_map(|source| required.map(|field| (source, field)));
    for (number, (source, field)) in (1..).zip(cases) {
        let closed = IssueOrderingRig::issue(number, "closed", at);
        let open = IssueOrderingRig::issue(number, "open", at);
        assert!(rig.send(IssueSource::Issues, &closed).await);
        rig.seed_github(&open);
        for broken in [None, Some(json!(7.5))] {
            rig.github
                .override_response(Arc::new(move |state, _, call| {
                    if !call.reads_issue() {
                        return None;
                    }
                    let mut node = state.issues[&format!("I_acme/app#{number}")].node.clone();
                    match &broken {
                        Some(value) => node[field] = value.clone(),
                        None => drop(node.as_object_mut().unwrap().remove(field)),
                    }
                    Some(Ok(json!({ "repository": { "issue": node } })))
                }));
            assert!(!rig.send(source, &open).await, "{source:?}: {field}");
            assert_eq!(rig.stored(number).await, closed, "{source:?}: {field}");
        }
        rig.github.clear_faults();
        assert!(rig.send(source, &open).await, "{source:?}: {field}");
        assert_eq!(rig.stored(number).await, open, "{source:?}: {field}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_github_answer_is_dropped_when_the_issue_changed_during_the_read() {
    let rig = IssueOrderingRig::start().await;
    for (number, source) in (1..).zip(IssueSource::ALL) {
        let at = BOOT_NOW + 10;
        let stored = IssueOrderingRig::issue(number, "open", at);
        assert!(rig.send(IssueSource::Issues, &stored).await);
        let closed = IssueOrderingRig::issue(number, "closed", at);
        rig.seed_github(&closed);
        let newer = IssueOrderingRig::issue(number, "open", at + 1);
        let accepted = rig
            .send_with(source, &closed, async {
                assert!(rig.send(IssueSource::Issues, &newer).await);
            })
            .await;
        assert!(accepted, "{source:?}");
        assert_eq!(rig.stored(number).await, newer, "{source:?}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_delayed_github_answer_never_undoes_a_change_back_within_the_same_second() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    rig.github.state().issue_write_time = Some(foreman_store::format_rfc3339_utc(at));
    for (number, source) in (1..).zip(IssueSource::ALL) {
        let feature = IssueOrderingRig::issue(number, "open", at);
        let bug = IssueRecord {
            issue_type: Some("Bug".into()),
            ..feature.clone()
        };
        assert!(rig.send(IssueSource::Issues, &feature).await);
        rig.seed_github(&bug);
        let accepted = rig
            .send_with(source, &bug, async {
                assert!(rig.send(IssueSource::Comment, &bug).await);
                assert_eq!(rig.stored(number).await, bug, "{source:?}");
                let edit = IssueOrderingRig::edit(number, Some("Feature"), Vec::new());
                let edited = handle_issue_write(rig.daemon.core(), edit).await.unwrap();
                assert_eq!(edited.action, IssueWriteAction::Edited, "{edited:?}");
            })
            .await;
        assert!(accepted, "{source:?}");
        assert_eq!(
            rig.stored(number).await,
            feature,
            "{source:?}: founder edit"
        );

        rig.seed_github(&bug);
        let accepted = rig
            .send_with(source, &bug, async {
                rig.seed_github(&feature);
                assert!(rig.send(IssueSource::Comment, &feature).await);
            })
            .await;
        assert!(accepted, "{source:?}");
        assert_eq!(
            rig.stored(number).await,
            feature,
            "{source:?}: same webhook"
        );
    }

    for (number, action) in [(11, "deleted"), (12, "transferred")] {
        let closed = IssueOrderingRig::issue(number, "closed", at);
        let open = IssueOrderingRig::issue(number, "open", at);
        assert!(rig.send(IssueSource::Issues, &closed).await);
        rig.seed_github(&open);
        let accepted = rig
            .send_with(IssueSource::Issues, &open, async {
                rig.remove_from_github(number);
                let removed = rig.event("issues", issue_event(action, &closed)).await;
                assert_eq!(removed.0, 200, "{action}: {removed:?}");
            })
            .await;
        assert!(accepted, "{action}");
        assert_eq!(rig.stored(number).await, closed, "{action}");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn repeated_versions_during_a_github_read_cost_a_bounded_number_of_reads() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    for (number, source) in (1..).zip(IssueSource::ALL) {
        rig.github.clear();
        let stored = IssueOrderingRig::issue(number, "open", at);
        let closed = IssueOrderingRig::issue(number, "closed", at);
        let mut repeated = stored.clone();
        repeated.labels.reverse();
        assert!(rig.send(IssueSource::Issues, &stored).await);

        rig.seed_github(&stored);
        let accepted = rig
            .send_with(source, &closed, async {
                assert!(rig.send(IssueSource::Issues, &repeated).await);
            })
            .await;
        assert!(accepted, "{source:?}");
        assert_eq!(
            rig.stored(number).await,
            stored,
            "{source:?}: not rewritten"
        );
        assert_eq!(rig.github_reads(), 1, "{source:?}");

        rig.seed_github(&closed);
        rig.github.clear();
        let store = rig.daemon.core().store.clone();
        rig.github.delay_answers(move |call| {
            let (store, repeated) = (store.clone(), repeated.clone());
            call.reads_issue().then(|| -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    store.store_issue_versions(vec![repeated]).await.unwrap();
                })
            })
        });
        assert!(!rig.send(source, &closed).await, "{source:?}: contended");
        assert_eq!(rig.stored(number).await, stored, "{source:?}: contended");
        assert_eq!(rig.github_reads(), 3, "{source:?}: contended");

        rig.github.clear_faults();
        assert!(rig.send(source, &closed).await, "{source:?}: retried");
        assert_eq!(rig.stored(number).await, closed, "{source:?}: retried");
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_issue_that_left_the_repository_is_closed_whatever_its_event_time() {
    let rig = IssueOrderingRig::start().await;
    let at = BOOT_NOW + 10;
    let mut number = 0;
    for action in ["deleted", "transferred"] {
        for event_at in [at - 1, at, at + 1] {
            number += 1;
            let mut stored = IssueOrderingRig::issue(number, "open", at);
            stored.title = "Stored title".into();
            assert!(rig.send(IssueSource::Issues, &stored).await);
            let last = IssueOrderingRig::issue(number, "open", event_at);
            let removed = rig.event("issues", issue_event(action, &last)).await;
            assert_eq!(removed.0, 200, "{action} {event_at}: {removed:?}");
            let newest = if event_at < at { stored } else { last };
            let closed = IssueRecord {
                state: "closed".into(),
                ..newest
            };
            assert_eq!(rig.stored(number).await, closed, "{action} {event_at}");
            assert_eq!(rig.github_reads(), 0, "{action} {event_at}");

            for source in IssueSource::ALL {
                let late = IssueOrderingRig::issue(number, "open", closed.updated_at);
                assert!(rig.send(source, &late).await, "{action}: late {source:?}");
                assert_eq!(rig.stored(number).await, closed, "{action}: {source:?}");
            }
            rig.github.clear();
        }
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn events_for_a_founder_command_never_undo_it() {
    let rig = IssueOrderingRig::start().await;
    for (number, same_second) in [(1, false), (2, true)] {
        let mut before = IssueOrderingRig::issue(number, "open", BOOT_NOW);
        before.labels = vec!["area: core".into(), "priority: p1".into()];
        rig.daemon
            .core()
            .store
            .upsert_issue(before.clone())
            .await
            .unwrap();
        rig.seed_github(&before);

        let writes = Arc::new(AtomicI64::new(0));
        let counter = writes.clone();
        rig.github
            .override_response(Arc::new(move |state, _, call| {
                if matches!(call, RecordedCall::Rest { .. }) {
                    let earlier = counter.fetch_add(1, Ordering::AcqRel);
                    let at = BOOT_NOW + 10 + if same_second { 0 } else { earlier };
                    state.issue_write_time = Some(foreman_store::format_rfc3339_utc(at));
                }
                None
            }));
        let edit = IssueOrderingRig::edit(number, Some("Bug"), vec!["priority: p0".into()]);
        let edited = handle_issue_write(rig.daemon.core(), edit).await.unwrap();
        assert_eq!(edited.action, IssueWriteAction::Edited, "{edited:?}");
        rig.github.clear_faults();
        assert_eq!(writes.load(Ordering::Acquire), 3);

        let step = i64::from(!same_second);
        let patched = IssueRecord {
            issue_type: Some("Bug".into()),
            updated_at: BOOT_NOW + 10,
            ..before
        };
        let mut labelled = patched.clone();
        labelled.labels.push("priority: p0".into());
        labelled.updated_at += step;
        let mut done = labelled.clone();
        done.labels.retain(|label| label != "priority: p1");
        done.updated_at += step;
        assert_eq!(rig.stored(number).await, done, "same second: {same_second}");

        for version in [&patched, &labelled, &done, &patched] {
            assert!(rig.send(IssueSource::Issues, version).await);
            assert_eq!(rig.stored(number).await, done, "same second: {same_second}");
        }
        let mut later = done;
        later.labels.push("needs: decision".into());
        later.updated_at += 1;
        assert!(rig.send(IssueSource::Issues, &later).await);
        assert_eq!(
            rig.stored(number).await,
            later,
            "same second: {same_second}"
        );
    }
    rig.daemon.shutdown().await.unwrap();
}

async fn seed_approval_pr(
    core: &DaemonCore,
    github: &MockTrackerClient,
    pr: u64,
    head: &str,
    base: &str,
) -> (String, ProcessIdentity) {
    let branch = format!("feat/{pr}-example");
    let store = &core.store;
    let mut issue = make_issue("acme/app", pr, "open");
    issue.body = watch_issue_body(base, true);
    store.upsert_issue(issue).await.unwrap();
    let id = Uuid::new_v4().to_string();
    let pid = 50_000 + u32::try_from(pr).unwrap();
    let process = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: 100,
    };
    store
        .insert_lane(LaneRecord {
            state: LaneState::Running,
            pr_number: Some(pr),
            pid: Some(process.pid),
            start_time_ns: i64::try_from(process.start_time_ns).ok(),
            workspace_path: None,
            port_base: None,
            capability_id: None,
            ..starting_lane(&id, "acme/app", pr, 1)
        })
        .await
        .unwrap();
    store
        .upsert_pull(PullRecord {
            branch: branch.clone(),
            closing_issues: vec![pr],
            updated_at: BOOT_NOW - 60,
            ..make_pull("acme/app", pr, head, base)
        })
        .await
        .unwrap();
    let mut live = MockPull::open(&branch, head, vec![pr]);
    live.node["baseRefOid"] = json!(base);
    github.seed_pull("acme/app", pr, live);
    (id, process)
}

fn refuse_approval_enable(github: &MockTrackerClient, clock: Arc<AtomicClock>, clean: bool) {
    github.override_response(Arc::new(move |_, _, call| {
        let RecordedCall::GraphqlMutation { query, .. } = call else {
            return None;
        };
        query.contains("enablePullRequestAutoMerge").then(|| {
            let message = if clean {
                clock.advance(5);
                "Pull request Pull request is in clean status"
            } else {
                "Required checks have not passed"
            };
            let errors = serde_json::from_value(json!([{
                "type": "UNPROCESSABLE", "message": message, "path": ["enablePullRequestAutoMerge"],
            }]))
            .unwrap();
            Err(ForemandError::GitHub(GitHubError::GraphQl { errors }))
        })
    }));
}

async fn deliver_merge_webhooks(
    wh: &WhClient,
    pr: u64,
    (head, base): (&str, &str),
    merged_at: i64,
) {
    let mut merged = pr_ev(
        "closed",
        pr,
        (head, base),
        &format!("feat/{pr}-example"),
        true,
    );
    merged["pull_request"]["auto_merge"] = Value::Null;
    merged["pull_request"]["updated_at"] = json!(foreman_store::format_rfc3339_utc(merged_at));
    for (delivery, verified) in [("merged", 1), ("repeated-merge", 0)] {
        let response = wh.ok("pull_request", delivery, merged.clone()).await;
        assert_eq!(response["detail"]["verified_lanes"], verified, "{response}");
    }
}

async fn merge_events(d: &ForemandDaemon, pr: u64) -> Vec<(Option<u64>, Option<String>)> {
    ingress_events(d)
        .await
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::PrMerged {
                pr_number,
                issue,
                merge_sha,
                ..
            } if pr_number == pr => Some((issue, merge_sha)),
            _ => None,
        })
        .collect()
}

struct ApprovalRuntime {
    ports: PortAllocator,
    stops: Mutex<Vec<(ProcessIdentity, StopAction)>>,
}

impl LaneRuntime for ApprovalRuntime {
    fn spawn(&self, _spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
        panic!("review parking must not spawn a lane")
    }

    fn stop(
        &self,
        id: ProcessIdentity,
        action: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
        Box::pin(async move {
            self.stops.lock().unwrap().push((id, action));
            Ok(LaneExitOutcome::Unknown)
        })
    }

    fn watch_existing(
        &self,
        id: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>> {
        Box::pin(async move { Err(RuntimeError::ProcessNotFound { pid: id.pid }) })
    }

    fn register_signal_authority(
        &self,
        _id: ProcessIdentity,
        _auth: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn port_allocator(&self) -> &PortAllocator {
        &self.ports
    }
}

#[tokio::test]
async fn out_of_order_check_run_deliveries_preserve_the_latest_run() {
    let tmp = TempDir::new().unwrap();
    let gh = MockGh::start().await;
    let client = GitHubClient::builder()
        .api_base_url(gh.0.uri())
        .build()
        .unwrap();
    let delta = Arc::new(GitHubDeltaClient::new(
        Arc::new(client),
        SecretString::from("fixture"),
    ));
    let daemon = start_ingress_test(&tmp, delta).await;
    let store = &daemon.core().store;
    let mut repo = store.get_repo("acme/app").await.unwrap().unwrap();
    repo.config_yaml = Some(TEST_CFG_YAML.replace("[CI]", "[Pair review]"));
    repo.last_sync_at = Some(BOOT_NOW);
    store.upsert_repo(repo).await.unwrap();
    let number = 1770;
    let head = "b".repeat(40);
    seed_open_pull(&daemon, number, &head, &"a".repeat(40), None).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let run = |id, action, status, conclusion: Option<&str>| {
        json!({
            "action": action,
            "repository": { "full_name": "acme/app" },
            "check_run": {
                "id": id, "name": "Pair review", "head_sha": head, "status": status,
                "conclusion": conclusion, "app": { "id": QA_REVIEWER_APP, "slug": "pair" },
                "pull_requests": [{ "number": number }]
            }
        })
    };
    let suite = json!({
        "action": "completed", "repository": { "full_name": "acme/app" },
        "check_suite": { "head_sha": head, "pull_requests": [{ "number": number }] }
    });
    let checks_path = format!("/repos/acme/app/commits/{head}/check-runs");
    gh.get_once(
        &checks_path,
        json!({ "check_runs": [{
            "id": 100, "name": "Pair review", "status": "completed",
            "conclusion": "success", "app": { "id": QA_REVIEWER_APP, "slug": "pair" }
        }] }),
    )
    .await;
    wh.ok(
        "check_run",
        "completed-first",
        run(100, "completed", "completed", Some("success")),
    )
    .await;
    wh.ok(
        "check_run",
        "created-late",
        run(100, "created", "queued", None),
    )
    .await;
    let refreshed = wh
        .ok("check_suite", "refresh-after-created", suite.clone())
        .await;
    assert_eq!(refreshed["detail"]["refreshed_prs"], json!([number]));

    let passed: Vec<_> = ingress_events(&daemon)
        .await
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::ChecksPassed {
                pr_number,
                head_sha,
                ..
            } => Some((pr_number, head_sha)),
            _ => None,
        })
        .collect();
    assert_eq!(passed, [(number, head.clone())]);

    for (delivery, id, action, status, conclusion, expected_id, expected_state) in [
        (
            "older-created",
            90,
            "created",
            "queued",
            None,
            100,
            "SUCCESS",
        ),
        (
            "older-completed",
            90,
            "completed",
            "completed",
            Some("failure"),
            100,
            "SUCCESS",
        ),
        (
            "rerun-started",
            200,
            "created",
            "in_progress",
            None,
            200,
            "PENDING",
        ),
        (
            "older-while-pending",
            100,
            "completed",
            "completed",
            Some("success"),
            200,
            "PENDING",
        ),
        (
            "rerun-failed",
            200,
            "completed",
            "completed",
            Some("failure"),
            200,
            "FAILURE",
        ),
        (
            "rerequested",
            200,
            "rerequested",
            "completed",
            Some("failure"),
            200,
            "PENDING",
        ),
        (
            "rerequested-passed",
            200,
            "completed",
            "completed",
            Some("success"),
            200,
            "SUCCESS",
        ),
        (
            "created-without-conclusion",
            300,
            "created",
            "completed",
            None,
            300,
            "PENDING",
        ),
        (
            "created-completed",
            300,
            "created",
            "COMPLETED",
            Some("success"),
            300,
            "SUCCESS",
        ),
    ] {
        wh.ok("check_run", delivery, run(id, action, status, conclusion))
            .await;
        let stored: Value =
            serde_json::from_str(&get_pull(&daemon, number).await.checks_json).unwrap();
        assert_eq!(
            stored,
            json!([{ "id": expected_id, "name": "Pair review", "issuer": "pair", "app_id": QA_REVIEWER_APP, "state": expected_state }]),
            "{delivery}"
        );
    }

    gh.get(
        &checks_path,
        json!({ "check_runs": [{
            "id": 300, "name": "Pair review", "status": "queued", "app": { "id": QA_REVIEWER_APP, "slug": "pair" }
        }] }),
    )
    .await;
    wh.ok("check_suite", "authoritative-pending", suite).await;
    let stored: Value = serde_json::from_str(&get_pull(&daemon, number).await.checks_json).unwrap();
    assert_eq!(
        stored,
        json!([{ "id": 300, "name": "Pair review", "issuer": "pair", "app_id": QA_REVIEWER_APP, "state": "PENDING" }])
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_late_or_unnumbered_run_never_replaces_a_newer_review() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let run = |id: Option<u64>, app: Option<u64>, state: &str| {
        let mut run = json!({ "name": "Pair review", "issuer": "pair", "state": state });
        for (key, value) in [("id", id), ("app_id", app)] {
            if let Some(value) = value {
                run[key] = json!(value);
            }
        }
        run
    };
    let reviewer = Some(QA_REVIEWER_APP);
    let legacy = run(Some(200), None, "FAILURE");
    let failed = run(Some(200), reviewer, "FAILURE");
    let passed = |id| run(id, reviewer, "SUCCESS");
    let foreign = QA_REVIEWER_APP + 1;
    for (number, (case, stored, (id, app), expected)) in [
        (
            "late",
            vec![legacy.clone()],
            (Some(100), QA_REVIEWER_APP),
            vec![legacy.clone(), passed(Some(100))],
        ),
        (
            "late, stored beside the newer run",
            vec![run(Some(100), None, "FAILURE"), legacy.clone()],
            (Some(100), QA_REVIEWER_APP),
            vec![passed(Some(100)), legacy.clone()],
        ),
        (
            "same",
            vec![legacy.clone()],
            (Some(200), QA_REVIEWER_APP),
            vec![passed(Some(200))],
        ),
        (
            "newer",
            vec![legacy.clone()],
            (Some(300), QA_REVIEWER_APP),
            vec![legacy.clone(), passed(Some(300))],
        ),
        (
            "no ID, legacy",
            vec![legacy.clone()],
            (None, QA_REVIEWER_APP),
            vec![legacy.clone(), passed(None)],
        ),
        (
            "no ID",
            vec![failed.clone()],
            (None, QA_REVIEWER_APP),
            vec![failed.clone()],
        ),
        (
            "another App, legacy",
            vec![passed(Some(100)), legacy.clone()],
            (Some(300), foreign),
            vec![
                passed(Some(100)),
                legacy.clone(),
                run(Some(300), Some(foreign), "SUCCESS"),
            ],
        ),
        (
            "another App",
            vec![failed.clone()],
            (Some(300), foreign),
            vec![failed.clone(), run(Some(300), Some(foreign), "SUCCESS")],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let number = number as u64 + 1;
        let head = format!("{number:040x}");
        let mut pull = make_pull("acme/app", number, &head, &"a".repeat(40));
        pull.checks_json = json!(stored).to_string();
        daemon.core().store.upsert_pull(pull).await.unwrap();
        let delivery = json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_run": { "id": id, "name": "Pair review", "head_sha": head,
                "status": "completed", "conclusion": "success",
                "app": { "id": app, "slug": "pair" },
                "pull_requests": [{ "number": number }] }
        });
        wh.ok("check_run", case, delivery).await;
        let checks: Value =
            serde_json::from_str(&get_pull(&daemon, number).await.checks_json).unwrap();
        assert_eq!(checks, json!(expected), "{case}");
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fetched_check_list_applies_only_without_an_update_during_the_fetch() {
    const CHECK_FETCHES: usize = 3;
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let store = &daemon.core().store;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let run = |id: u64, name: &str, state: &str| json!({ "name": name, "state": state, "issuer": "pair", "id": id, "app_id": QA_REVIEWER_APP });
    let review = |state| run(200, "Pair review", state);
    let older = run(100, "Pair review", "FAILURE");
    let rerequested = (200, "Pair review", "rerequested");
    let completed = (200, "Pair review", "completed");
    let unrelated = (300, "CI", "completed");
    let approved = run(100, "Pair review", "SUCCESS");
    let passed_ci = run(300, "CI", "SUCCESS");
    let cases = [
        (
            "rerequested",
            vec![review("SUCCESS")],
            vec![review("SUCCESS"), older],
            (1, vec![rerequested]),
            vec![review("PENDING")],
            vec![review("PENDING")],
        ),
        (
            "passed and rerequested",
            vec![review("PENDING")],
            vec![review("SUCCESS")],
            (1, vec![completed, rerequested]),
            vec![review("PENDING")],
            vec![review("PENDING")],
        ),
        (
            "rerequested while pending",
            vec![review("PENDING")],
            vec![review("SUCCESS")],
            (CHECK_FETCHES, vec![rerequested]),
            vec![review("SUCCESS")],
            vec![review("PENDING")],
        ),
        (
            "another check completed",
            vec![approved.clone()],
            vec![review("FAILURE")],
            (1, vec![unrelated]),
            vec![review("FAILURE"), passed_ci.clone()],
            vec![review("FAILURE"), passed_ci.clone()],
        ),
        (
            "another check completed each time",
            vec![approved.clone()],
            vec![review("FAILURE")],
            (CHECK_FETCHES, vec![unrelated]),
            vec![review("FAILURE")],
            vec![approved, passed_ci],
        ),
        (
            "no update",
            vec![review("PENDING")],
            vec![review("SUCCESS")],
            (1, vec![]),
            vec![],
            vec![review("SUCCESS")],
        ),
        (
            "no update, renamed run",
            vec![run(200, "CI", "FAILURE")],
            vec![run(200, "Build", "FAILURE")],
            (1, vec![]),
            vec![],
            vec![run(200, "Build", "FAILURE")],
        ),
    ];
    let cases = [true, false]
        .into_iter()
        .flat_map(|sync| cases.iter().map(move |case| (sync, case)));
    let mut wrong = Vec::new();
    for (number, (sync, (case, stored, fetched, (fetches, during), later, expected))) in
        (1_u64..).zip(cases)
    {
        let case = format!("{case}, sync: {sync}");
        let head = format!("{number:040x}");
        let mut pull = make_pull("acme/app", number, &head, &"a".repeat(40));
        pull.checks_json = json!(stored).to_string();
        pull.reviews_json =
            json!([{ "id": 1, "author": "ann", "state": "changes_requested" }]).to_string();
        store.upsert_pull(pull).await.unwrap();
        let (mut entered, mut release) = delta.gate_checks();
        {
            let mut github = delta.0.lock().unwrap();
            let fetched = serde_json::from_value(json!(fetched)).unwrap();
            github.pull_checks.insert(head.clone(), fetched);
            let reviews = json!([{ "id": 1, "author": "ann", "state": "approved" }]);
            let reviews = serde_json::from_value(reviews).unwrap();
            github.pull_reviews.insert(number, reviews);
        }
        let refresh = async {
            if sync {
                sync_watch_repo(&daemon).await;
                None
            } else {
                let suite = json!({
                    "action": "completed", "repository": { "full_name": "acme/app" },
                    "check_suite": { "head_sha": head, "pull_requests": [{ "number": number }] }
                });
                let delivery = format!("suite-{number}");
                let answer = wh.ok("check_suite", &delivery, suite).await;
                Some(answer["detail"]["refreshed_prs"].clone())
            }
        };
        tokio::pin!(refresh);
        for fetch in 1..=*fetches {
            tokio::select! {
                _ = &mut refresh => panic!("{case}: fetch {fetch} did not start"),
                started = &mut entered => started.unwrap(),
            }
            for (id, name, action) in during {
                let delivery = json!({
                    "action": action, "repository": { "full_name": "acme/app" },
                    "check_run": { "id": id, "name": name, "head_sha": head,
                        "status": "completed", "conclusion": "success",
                        "app": { "id": QA_REVIEWER_APP, "slug": "pair" },
                        "pull_requests": [{ "number": number }] }
                });
                wh.ok("check_run", &format!("{action}-{number}-{fetch}"), delivery)
                    .await;
            }
            if !during.is_empty() {
                let later = serde_json::from_value(json!(later)).unwrap();
                let mut github = delta.0.lock().unwrap();
                github.pull_checks.insert(head.clone(), later);
            }
            let next = (fetch < *fetches).then(|| delta.gate_checks());
            release.send(()).unwrap();
            let Some(next) = next else { break };
            (entered, release) = next;
        }
        let contested = *fetches == CHECK_FETCHES;
        if let Some(refreshed) = refresh.await {
            let applied = if contested {
                json!([])
            } else {
                json!([number])
            };
            assert_eq!(refreshed, applied, "{case}");
        }
        let mut pull = get_pull(&daemon, number).await;
        let checks: Value = serde_json::from_str(&pull.checks_json).unwrap();
        if checks != json!(expected) {
            wrong.push(format!("{case}: {checks}"));
        }
        let cleared = pull.reviews_json.contains("approved");
        assert_eq!(cleared, sync && !contested, "{case}");
        pull.state = "closed".into();
        store.upsert_pull(pull).await.unwrap();
    }
    daemon.shutdown().await.unwrap();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn same_named_check_runs_update_independently_after_a_snapshot() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    sync_watch_repo(&daemon).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));

    for (number, ids) in [(1, [100, 200]), (2, [200, 100])] {
        let head = format!("{number:040x}");
        seed_open_pull(
            &daemon,
            number,
            &head,
            &"a".repeat(40),
            Some(&format!("src/pr-{number}.rs")),
        )
        .await;
        let (lane, _) = seed_parked_lane(&daemon, "acme/app", number, number).await;
        let snapshot = |state: &str| {
            let checks = ids.map(|id| DeltaCheckRun {
                name: "CI".into(),
                state: state.into(),
                issuer: Some("actions".into()),
                id: Some(id),
                app_id: None,
            });
            delta
                .0
                .lock()
                .unwrap()
                .pull_checks
                .insert(head.clone(), checks.to_vec());
        };
        let run = |id, action, status, conclusion: Option<&str>| {
            json!({
                "action": action, "repository": { "full_name": "acme/app" },
                "check_run": { "id": id, "name": "CI", "head_sha": head, "status": status,
                    "conclusion": conclusion, "app": { "slug": "actions" },
                    "pull_requests": [{ "number": number }] }
            })
        };
        let suite = json!({
            "action": "completed", "repository": { "full_name": "acme/app" },
            "check_suite": { "head_sha": head, "pull_requests": [{ "number": number }] }
        });

        snapshot("PENDING");
        wh.ok("check_suite", &format!("{number}-pending"), suite.clone())
            .await;
        for (id, conclusion, woken) in [
            (200, "success", json!([])),
            (150, "failure", json!([])),
            (100, "failure", json!([lane])),
        ] {
            let response = wh
                .ok(
                    "check_run",
                    &format!("{number}-completed-{id}"),
                    run(id, "completed", "completed", Some(conclusion)),
                )
                .await;
            assert_eq!(response["detail"]["woken_lanes"], woken, "run {id}");
        }
        let checks: Vec<DeltaCheckRun> =
            serde_json::from_str(&get_pull(&daemon, number).await.checks_json).unwrap();
        assert_eq!(
            checks
                .iter()
                .map(|run| (run.id, run.state.as_str()))
                .collect::<Vec<_>>(),
            ids.map(|id| (Some(id), if id == 100 { "FAILURE" } else { "SUCCESS" }))
        );

        snapshot("SUCCESS");
        wh.ok("check_suite", &format!("{number}-passing"), suite.clone())
            .await;
        let passing = get_pull(&daemon, number).await.checks_json;
        wh.ok(
            "check_run",
            &format!("{number}-created-late"),
            run(200, "created", "queued", None),
        )
        .await;
        assert_eq!(get_pull(&daemon, number).await.checks_json, passing);
        wh.ok("check_suite", &format!("{number}-refresh"), suite)
            .await;
    }

    let transitions: Vec<_> = ingress_events(&daemon)
        .await
        .into_iter()
        .filter_map(|event| match event {
            WatchEvent::CheckFailed {
                pr_number: Some(pr),
                check_name,
                ..
            } if check_name == "CI" => Some((pr, GateState::Failed)),
            WatchEvent::ChecksPassed { pr_number, .. } => Some((pr_number, GateState::Passed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        transitions,
        [
            (1, GateState::Failed),
            (1, GateState::Passed),
            (2, GateState::Failed),
            (2, GateState::Passed)
        ]
    );
    daemon.shutdown().await.unwrap();
}

async fn start_ingress_test(tmp: &TempDir, delta: Arc<dyn TrackerDeltaClient>) -> ForemandDaemon {
    start_ingress_test_with_provenance(tmp, delta, Arc::new(InMemoryReviewerProvenance::new()))
        .await
}

async fn start_ingress_test_with_provenance(
    tmp: &TempDir,
    delta: Arc<dyn TrackerDeltaClient>,
    provenance: Arc<InMemoryReviewerProvenance>,
) -> ForemandDaemon {
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_delta_client(delta)
        .with_reviewer_provenance(provenance)
        .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
        .start()
        .await
        .unwrap();
    if daemon
        .core()
        .store
        .get_repo("acme/app")
        .await
        .unwrap()
        .is_none()
    {
        let mut repo = make_repo("acme/app");
        repo.config_yaml = Some(TEST_CFG_YAML.into());
        daemon.core().store.upsert_repo(repo).await.unwrap();
    }
    daemon
}

fn loop_metadata() -> ReviewLoopMetadata {
    serde_json::from_value(json!({
        "changed_lines": 2_849,
        "diff_growth": DiffGrowth::between(2_170, 2_849),
        "oscillation_warning": {
            "consecutive_heads": 3, "granularity": "file", "finding_ids": ["3.1"],
            "paths": ["src/performance.rs"], "reason": "blocking findings hit the same file"
        }
    }))
    .unwrap()
}

async fn requested_changes(daemon: &ForemandDaemon) -> Vec<ReviewLoopMetadata> {
    let events = ingress_events(daemon).await.into_iter();
    events
        .filter(|event| matches!(event, WatchEvent::ReviewChangesRequested { .. }))
        .map(|event| serde_json::from_value(json!(event)).unwrap())
        .collect()
}

#[tokio::test]
async fn only_an_active_request_of_the_reviewer_app_on_the_current_head_has_loop_metadata() {
    let tmp = TempDir::new().unwrap();
    let remote = TestGitRemote::create();
    let github = Arc::new(MockTrackerClient::new(1));
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_clock(AtomicClock::arc(BOOT_NOW))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_tracker_write(github.clone())
        .with_delta_client(delta.clone())
        .start()
        .await
        .unwrap();
    let config = TEST_CFG_YAML.replace(": 8", ": 13");
    register_acme(&daemon, &remote, &remote.base_sha, Some(&config)).await;
    sync_watch_repo(&daemon).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let marker = loop_metadata().marker().unwrap();
    let genuine = format!("Pair review\n\n{marker}");
    let quoted = format!("The PR says:\n{marker}\n\nReviewed by Pair");
    let malformed = genuine.replace("2849", "-1");
    let reviewer = "pair-reviewer[bot]";
    let mut expected = Vec::new();
    for (pr, (author, body, twist, trusted)) in (21..).zip([
        (reviewer, &genuine, "", true),
        ("Pair-Reviewer[bot]", &genuine, "", true),
        ("alice", &genuine, "", false),
        ("pair-reviewer", &genuine, "", false),
        ("other-app[bot]", &genuine, "", false),
        ("other-app[bot]", &genuine, "its own check", false),
        (reviewer, &quoted, "", false),
        (reviewer, &malformed, "", false),
        (reviewer, &genuine, "no check", false),
        (reviewer, &genuine, "unreadable checks", false),
        (reviewer, &genuine, "check of another head", false),
        (reviewer, &genuine, "older commit", false),
        (reviewer, &genuine, "no commit", false),
    ]) {
        let head = format!("{pr:040x}");
        let file = format!("{pr}.rs");
        seed_open_pull(&daemon, pr, &head, &remote.base_sha, Some(&file)).await;
        let (lane, _) = seed_parked_lane(&daemon, "acme/app", pr, pr).await;
        github.seed_issue("acme/app", pr, MockIssue::task(pr, "", &[]));
        let older = "a".repeat(40);
        let app = match twist {
            "its own check" => json!({ "id": 4321, "slug": "other-app" }),
            _ => json!({ "id": github.state().reviewer_app_id, "slug": "pair-reviewer" }),
        };
        let [checked, commit] = match twist {
            "check of another head" => [json!(older), json!(head)],
            "older commit" => [json!(head), json!(older)],
            "no commit" => [json!(head), Value::Null],
            _ => [json!(head), json!(head)],
        };
        let run = json!({ "id": 9, "name": "Pair review", "head_sha": checked, "app": app });
        github.override_response(Arc::new(move |_, _, call| {
            matches!(call, RecordedCall::RestGet(path) if path.contains("check-runs")).then(|| {
                match twist {
                    "unreadable checks" => Err(ForemandError::Plan("unreadable".into())),
                    "no check" => Ok(json!({ "check_runs": [] })),
                    _ => Ok(json!({ "check_runs": [run] })),
                }
            })
        }));
        let review = json!({
            "action": "submitted", "repository": { "full_name": "acme/app" },
            "pull_request": { "number": pr },
            "review": {
                "id": pr, "state": "changes_requested", "user": { "login": author },
                "commit_id": commit, "body": body
            },
        });
        let answer = wh
            .ok("pull_request_review", &format!("review-{pr}"), review)
            .await;
        assert_eq!(answer["detail"]["woken_lanes"], json!([lane]), "PR {pr}");
        let stored = get_pull(&daemon, pr).await.reviews_json;
        assert!(!stored.contains("pair-review-loop"), "PR {pr}");
        expected.push(trusted.then(loop_metadata).unwrap_or_default());
        assert_eq!(requested_changes(&daemon).await, expected, "PR {pr}");
    }
    github.clear_faults();
    for (pr, commit, reviews, trusted) in [
        (41, 41, "1 bot asks", true),
        (42, 1, "1 bot asks", false),
        (43, 43, "1 alice asks, 2 bot asks", true),
        (44, 44, "1 bot asks, 2 alice asks", false),
        (45, 45, "1 alice asks, 2 bot asks, 3 bot approved", false),
        (46, 46, "1 alice asks, 2 bot asks, 2 bot dismissed", false),
        (47, 47, "1 alice asks, 2 Bot asks, 3 bot approved", false),
        (48, 48, "1 bot approved, 2 Bot asks, 3 bot commented", true),
    ] {
        let head = format!("{pr:040x}");
        seed_open_pull(&daemon, pr, &head, &remote.base_sha, None).await;
        github.seed_pair_review(&head, "failure", "");
        let commit = format!("{commit:040x}");
        let sent = reviews.split(", ").zip(1..).map(|(review, id)| {
            let words: Vec<_> = review.split(' ').collect();
            let author = words[1]
                .replace("bot", reviewer)
                .replace("Bot", "Pair-Reviewer[bot]");
            DeltaReview {
                id: Some(id),
                body: (author != "alice").then(|| genuine.clone()),
                author: Some(author),
                state: words[2].replace("asks", "CHANGES_REQUESTED"),
                submitted_at: words[0].parse().ok(),
                commit_id: Some(commit.clone()),
            }
        });
        let sent = sent.collect();
        delta.0.lock().unwrap().pull_reviews.insert(pr, sent);
        sync_watch_repo(&daemon).await;
        expected.push(trusted.then(loop_metadata).unwrap_or_default());
        assert_eq!(requested_changes(&daemon).await, expected, "PR {pr}");
    }
    daemon.shutdown().await.unwrap();
}

#[derive(Default)]
struct WatchFeed(Arc<Mutex<Vec<Value>>>);

impl WatchFeed {
    fn serve(&self, path: &Path, op: &'static str) -> JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        let rows = self.0.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut reader = FrameReader::new();
                while let Ok(Some(request)) = reader
                    .read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
                    .await
                {
                    assert_eq!(request.op(), Some(op));
                    let result = json!(*rows.lock().unwrap());
                    let response = RpcResponse::ok(request.id, result);
                    write_json_frame(&mut stream, &response, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .unwrap();
                }
            }
        })
    }

    fn push(&self, pr: u64, change: Value) {
        let mut row = json!({
            "id": Uuid::new_v4(), "repo": "acme/app", "pr": pr,
            "head_sha": "a".repeat(40), "ts_unix": BOOT_NOW,
        });
        row.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        self.0.lock().unwrap().push(row);
    }
}

struct DiagnosticRequest {
    request: RpcRequest,
    reply: oneshot::Sender<Result<Value, RpcError>>,
}

fn configured_diagnostic_socket(
    path: &Path,
    feed: &WatchFeed,
    mirror_root: PathBuf,
) -> (mpsc::UnboundedReceiver<DiagnosticRequest>, JoinHandle<()>) {
    let listener = UnixListener::bind(path).unwrap();
    let (send, receive) = mpsc::unbounded_channel();
    let feed = feed.0.clone();
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => (),
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.unwrap();
                    let (send, feed, mirror_root) = (send.clone(), feed.clone(), mirror_root.clone());
                    connections.spawn(async move {
                        let mut reader = FrameReader::new();
                        while let Ok(Some(request)) = reader.read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES).await {
                            let id = request.id;
                            let response = if request.op() == Some("diag.watch_events") {
                                RpcResponse::ok(id, json!(*feed.lock().unwrap()))
                            } else if request.op() == Some("diag.ping") {
                                RpcResponse::ok(id, json!({"status": "ok", "mirror_root": mirror_root}))
                            } else {
                                let (reply, result) = oneshot::channel();
                                send.send(DiagnosticRequest { request, reply }).unwrap();
                                let Ok(result) = result.await else { break; };
                                match result {
                                    Ok(result) => RpcResponse::ok(id, result),
                                    Err(error) => RpcResponse::err(id, error),
                                }
                            };
                            if write_json_frame(&mut stream, &response, MAX_CONTROL_FRAME_BYTES).await.is_err() { break; }
                        }
                    });
                }
            }
        }
    });
    (receive, task)
}

fn verified_check_reply(request: &RpcRequest, clock: &dyn Clock, exit_code: i32) -> Value {
    let conclusion = if exit_code == 0 { "success" } else { "failure" };
    json!({
        "job_id": request.params["job_id"], "exit_code": exit_code, "timed_out": false,
        "verification": {
            "verified": true, "conclusion": conclusion, "cleanup_ok": true,
            "clean_before": true, "clean_after": true,
            "finished_at": clock.now_utc().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "reasons": [],
        },
    })
}

fn configured_check_history(daemon: &ForemandDaemon, pr: u64) -> PathBuf {
    daemon
        .core()
        .config
        .db_path
        .with_file_name("pr-checks")
        .join("acme/app")
        .join(format!("{pr}.json"))
}

async fn wait_for_check_history(path: &Path, observed: impl Fn(&Value) -> bool) {
    let settled = wait_until_async(HANG_GUARD, || async {
        let history = match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(error) => panic!("{}: {error}", path.display()),
        };
        observed(&history).then_some(())
    });
    settled.await.unwrap_or_else(|_| {
        panic!(
            "configured PR check history did not settle at {}",
            path.display()
        )
    });
}

fn configured_check_reads(github: &MockTrackerClient) -> (Vec<Value>, usize) {
    let mut pulls = Vec::new();
    let mut configs = 0;
    for call in github.calls() {
        if let RecordedCall::GraphqlQuery(query, variables) = call {
            if query.contains("ConfiguredPrCheckPull") {
                pulls.push(variables);
            } else if variables["expr"]
                .as_str()
                .is_some_and(|expr| expr.ends_with(":.github/foreman.yml"))
            {
                configs += 1;
            }
        }
    }
    (pulls, configs)
}

#[tokio::test]
async fn configured_pr_check_retries_back_off_without_repeating_proof_reads() {
    tokio::time::timeout(HANG_GUARD, async {
        let tmp = TempDir::new().unwrap();
        let remote = TestGitRemote::create();
        let endpoints = test_sidecars(&tmp);
        let mirror_root = tmp.path().canonicalize().unwrap().join("git");
        let (mut requests, diag) = configured_diagnostic_socket(&endpoints.diag, &WatchFeed::default(), mirror_root);
        let github = Arc::new(MockTrackerClient::new(1));
        let config = format!("{TEST_CFG_YAML}pr_check:\n  setup: none\n  commands: [[validate]]\n");
        github.state().file_at_ref.insert(format!("{}:.github/foreman.yml", remote.base_sha), Some(config.clone()));
        let responses = AtomicUsize::new(0);
        let pin = remote.base_sha.clone();
        let head = remote.clean_head.clone();
        github.override_response(Arc::new(move |_, _, call| {
            if !matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("ConfiguredPrCheckPull")) { return None; }
            if responses.fetch_add(1, Ordering::Relaxed) < 3 {
                return Some(Err(ForemandError::Plan("transient fixture failure".into())));
            }
            Some(Ok(json!({"repository": {
                "defaultBranchRef": {"name": "main", "target": {"oid": pin}},
                "pullRequest": {"state": "OPEN", "headRefOid": head, "baseRefName": "main", "headRepository": {"nameWithOwner": "acme/app"}},
            }})))
        }));
        let clock = AtomicClock::arc(BOOT_NOW);
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints)
            .with_clock(clock.clone())
            .with_tracker_write(github.clone())
            .start().await.unwrap();
        register_acme(&daemon, &remote, &remote.base_sha, Some(&config)).await;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let head = remote.clean_head.as_str();
        wh.ok("pull_request", "configured-check-retry", pr_ev("opened", 42, (head, &remote.base_sha), "pr-clean", false)).await;
        let path = configured_check_history(&daemon, 42);
        let wait_for_retry = |delay| {
            let at = clock.get() + delay;
            wait_for_check_history(&path, move |row| row["claim"].is_null()
                && row["heads"][head]["Retry"]["failures"] == 0
                && row["heads"][head]["Retry"]["at"] == at)
        };
        for delay in [15, 30, 60] {
            wait_for_retry(delay).await;
            clock.advance(delay);
            daemon.trigger_watch_tick().await.unwrap();
        }
        for (code, delay) in [(ERR_CONCURRENCY_LIMIT, 120), ("cancelled", 240), (ERR_CONCURRENCY_LIMIT, 300), (ERR_CONCURRENCY_LIMIT, 300)] {
            let call = requests.recv().await.unwrap();
            assert_eq!(call.request.op(), Some("diag.pr_check"));
            assert_eq!(call.request.params["commit_sha"], head);
            call.reply.send(Err(RpcError::new(code, "fixture"))).unwrap();
            wait_for_retry(delay).await;
            let (proofs, configs) = configured_check_reads(&github);
            assert_eq!((proofs.len(), configs), (4, 1));
            clock.advance(delay);
            daemon.trigger_watch_tick().await.unwrap();
        }
        let completed = requests.recv().await.unwrap();
        completed.reply.send(Ok(verified_check_reply(&completed.request, clock.as_ref(), 0))).unwrap();
        wait_for_check_history(&path, |row| row["publications"][head]["delivery"]["published_conclusion"] == "success").await;
        let (proofs, configs) = configured_check_reads(&github);
        assert_eq!((proofs.len(), configs), (5, 1));
        daemon.shutdown().await.unwrap();
        diag.abort();
    }).await.unwrap();
}

#[tokio::test]
async fn a_pr_check_that_waits_for_foreman_diagd_is_held_once_per_reason() {
    tokio::time::timeout(HANG_GUARD, async {
        let tmp = TempDir::new().unwrap();
        let remote = TestGitRemote::create();
        let endpoints = test_sidecars(&tmp);
        let github = Arc::new(MockTrackerClient::new(1));
        let config = format!("{TEST_CFG_YAML}pr_check:\n  setup: none\n  commands: [[validate]]\n");
        github.state().file_at_ref.insert(format!("{}:.github/foreman.yml", remote.base_sha), Some(config.clone()));
        let (pin, head) = (remote.base_sha.clone(), remote.clean_head.clone());
        github.override_response(Arc::new(move |_, _, call| {
            let RecordedCall::GraphqlQuery(query, vars) = call else { return None; };
            query.contains("ConfiguredPrCheckPull").then(|| Ok(json!({"repository": {
                "defaultBranchRef": {"name": "main", "target": {"oid": pin}},
                "pullRequest": {"state": "OPEN", "headRefOid": head, "baseRefName": "main",
                    "headRepository": {"nameWithOwner": if vars["pr"] == 43 { "acme/fork" } else { "acme/app" }}},
            }})))
        }));
        let clock = AtomicClock::arc(BOOT_NOW);
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints.clone())
            .with_clock(clock.clone())
            .with_tracker_write(github.clone())
            .with_delta_client(Arc::new(MockDeltaClient::new()))
            .start().await.unwrap();
        register_acme(&daemon, &remote, &remote.base_sha, Some(&config)).await;
        sync_watch_repo(&daemon).await;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let head = remote.clean_head.as_str();
        for pr in [43, 42] {
            wh.ok("pull_request", &format!("held-{pr}"), pr_ev("opened", pr, (head, &remote.base_sha), "pr-clean", false)).await;
        }
        let path = configured_check_history(&daemon, 42);
        let holds = || async {
            ingress_events(&daemon).await.into_iter().filter_map(|event| match event {
                WatchEvent::PrCheckHeld { pr_number, reason, .. } => Some((pr_number, reason)),
                _ => None,
            }).collect::<Vec<_>>()
        };
        let mut expected = vec![(42, "foreman-diagd is unreachable".to_owned())];
        let mut diag = None;
        for (index, delay) in [15, 30, 60, 120, 240].into_iter().enumerate() {
            let at = clock.get() + delay;
            wait_for_check_history(&path, |row| row["heads"][head]["Retry"]["at"] == at).await;
            assert_eq!(holds().await, expected, "attempt {index}");
            if index == 2 {
                diag = Some(configured_diagnostic_socket(&endpoints.diag, &WatchFeed::default(), "relative".into()));
                expected.push((42, "foreman-diagd answered with a state that foremand does not know".to_owned()));
            }
            clock.advance(delay);
            daemon.trigger_watch_tick().await.unwrap();
        }
        daemon.shutdown().await.unwrap();
        diag.unwrap().1.abort();
    }).await.unwrap();
}

#[tokio::test]
async fn configured_pr_checks_follow_trusted_open_heads_across_webhook_sync_and_restart() {
    tokio::time::timeout(HANG_GUARD, async {
        let tmp = TempDir::new().unwrap();
        let remote = TestGitRemote::create();
        let endpoints = test_sidecars(&tmp);
        let feed = WatchFeed::default();
        let mirror_root = tmp.path().canonicalize().unwrap().join("git");
        let (mut requests, diag) = configured_diagnostic_socket(&endpoints.diag, &feed, mirror_root);
        let github = Arc::new(MockTrackerClient::new(1));
        let revision = Arc::new(Mutex::new(remote.clean_head.clone()));
        let pinned = remote.new_main_sha.clone();
        let config = format!("{TEST_CFG_YAML}pr_check:\n  setup: none\n  commands: [[true-check], [next-check, ok]]\n  budget_minutes: 60\n");
        github.state().file_at_ref.insert(format!("{pinned}:.github/foreman.yml"), Some(config.clone()));
        github.state().file_at_ref.insert(format!("{}:.github/foreman.yml", remote.clean_head), Some(config.replace("true-check", "pr-head-command")));
        github.override_response(Arc::new({
            let revision = revision.clone();
            let pinned = pinned.clone();
            move |_, repo, call| {
                let RecordedCall::GraphqlQuery(query, variables) = call else { return None; };
                if !query.contains("ConfiguredPrCheckPull") { return None; }
                let head_repo = match variables["pr"].as_u64().unwrap() {
                    43 => Some("acme/fork"),
                    44 => None,
                    _ => Some(repo),
                };
                Some(Ok(json!({"repository": {
                    "defaultBranchRef": {"name": "main", "target": {"oid": pinned}},
                    "pullRequest": {
                        "state": "OPEN", "headRefOid": *revision.lock().unwrap(), "baseRefName": "main",
                        "headRepository": head_repo.map(|name| json!({"nameWithOwner": name})),
                    },
                }})))
            }
        }));
        let delta = Arc::new(MockDeltaClient::new());
        let clock = AtomicClock::arc(BOOT_NOW);
        let start = || ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints.clone())
            .with_clock(clock.clone())
            .with_delta_client(delta.clone())
            .with_tracker_write(github.clone())
            .start();
        let daemon = start().await.unwrap();
        let cached = config.replace("true-check", "cached-command");
        register_acme(&daemon, &remote, &remote.base_sha, Some(&cached)).await;
        sync_watch_repo(&daemon).await;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let opened = dated(pr_ev("opened", 42, (&remote.clean_head, &remote.base_sha), "pr-clean", false), BOOT_NOW);
        wh.ok("pull_request", "configured-check-opened", opened.clone()).await;
        let first = requests.recv().await.unwrap();
        assert_eq!(first.request.op(), Some("diag.pr_check"));
        assert_eq!(first.request.params["commit_sha"], remote.clean_head);
        assert_eq!(first.request.params["configured"], json!({
            "setup": "none", "config_commit": pinned, "commands": [["true-check"], ["next-check", "ok"]], "budget_minutes": 60,
        }));
        let first_id = first.request.params["job_id"].clone();
        feed.push(99, json!({"state": "started", "pid": 999}));
        feed.push(42, json!({"state": "started", "pid": 901, "run_id": first_id, "head_sha": remote.clean_head}));
        daemon.trigger_watch_tick().await.unwrap();
        wh.ok("pull_request", "configured-check-repeated", opened).await;

        let observed_pull = |number, state, head: &str| DeltaPull {
            base_sha: remote.base_sha.clone(), base_ref: "main".into(), branch: "pr-clean".into(),
            ..watch_delta_pull(number, state, head, vec![])
        };
        delta.0.lock().unwrap().pulls = Some([42, 43, 44].into_iter().map(|pr| observed_pull(pr, "open", &remote.clean_head)).collect());
        sync_watch_repo(&daemon).await;
        let mut plain = make_repo("acme/plain");
        plain.config_yaml = Some(TEST_CFG_YAML.into());
        daemon.core().store.upsert_repo(plain).await.unwrap();
        daemon.delta_syncer().unwrap().sync_repo(daemon.sync_context().unwrap(), "acme/plain").await.unwrap();
        wait_until_async(HANG_GUARD, || async { (configured_check_reads(&github).0.len() >= 3).then_some(()) }).await.unwrap();
        let (proof_reads, _) = configured_check_reads(&github);
        assert_eq!(proof_reads.len(), 3);
        assert!(proof_reads.iter().all(|vars| vars["repo"] == "app"));

        let next_head = remote.new_main_sha.as_str();
        *revision.lock().unwrap() = next_head.into();
        delta.0.lock().unwrap().pulls = Some(vec![observed_pull(42, "open", next_head)]);
        sync_watch_repo(&daemon).await;
        let cancel = requests.recv().await.unwrap();
        assert_eq!(cancel.request.op(), Some("diag.cancel"));
        assert_eq!(cancel.request.params["job_id"], first_id);
        cancel.reply.send(Ok(json!({"state": "running"}))).unwrap();
        let second = requests.recv().await.unwrap();
        drop(first);
        assert_eq!(second.request.op(), Some("diag.pr_check"));
        assert_eq!(second.request.params["commit_sha"], next_head);
        let second_id = second.request.params["job_id"].clone();
        feed.push(42, json!({"state": "held", "reason": "concurrency_limit", "run_id": second_id, "head_sha": next_head}));
        daemon.trigger_watch_tick().await.unwrap();
        let mut retargeted = dated(pr_ev("edited", 42, (next_head, &remote.base_sha), "pr-clean", false), BOOT_NOW);
        retargeted["pull_request"]["base"]["ref"] = json!("release");
        wh.ok("pull_request", "configured-check-retargeted", retargeted.clone()).await;
        let cancel = requests.recv().await.unwrap();
        assert_eq!(cancel.request.op(), Some("diag.cancel"));
        assert_eq!(cancel.request.params["job_id"], second_id);
        cancel.reply.send(Ok(json!({"state": "running"}))).unwrap();
        drop(second);
        let prior_history = configured_check_history(&daemon, 42);
        wait_for_check_history(&prior_history, |row| row.is_object() && row["claim"].is_null()).await;
        retargeted["pull_request"]["base"]["ref"] = json!("main");
        wh.ok("pull_request", "configured-check-retargeted-back", retargeted).await;
        let third = requests.recv().await.unwrap();
        assert_eq!(third.request.op(), Some("diag.pr_check"));
        assert_eq!(third.request.params["commit_sha"], next_head);
        let third_id = third.request.params["job_id"].clone();
        let mut closed = dated(pr_ev("closed", 42, (next_head, &remote.base_sha), "pr-clean", false), BOOT_NOW);
        closed["pull_request"]["state"] = json!("closed");
        wh.ok("pull_request", "configured-check-closed", closed).await;
        let cancel = requests.recv().await.unwrap();
        assert_eq!(cancel.request.op(), Some("diag.cancel"));
        assert_eq!(cancel.request.params["job_id"], third_id);
        cancel.reply.send(Ok(json!({"state": "running"}))).unwrap();
        drop(third);
        wait_for_check_history(&prior_history, Value::is_null).await;

        delta.0.lock().unwrap().pulls = Some(vec![observed_pull(45, "open", next_head)]);
        sync_watch_repo(&daemon).await;
        let evaluated = requests.recv().await.unwrap();
        assert_eq!(evaluated.request.op(), Some("diag.pr_check"));
        assert_eq!(evaluated.request.params["pr"], 45);
        evaluated.reply.send(Ok(verified_check_reply(&evaluated.request, clock.as_ref(), 1))).unwrap();
        let evaluated_history = configured_check_history(&daemon, 45);
        wait_for_check_history(&evaluated_history, |row| row["publications"][next_head]["delivery"]["published_conclusion"] == "failure").await;
        sync_watch_repo(&daemon).await;
        for _ in 0..2 { daemon.trigger_watch_tick().await.unwrap(); }
        let events = |rows: Vec<WatchEvent>| rows.into_iter().filter(|event| matches!(event, WatchEvent::PrCheckStarted { .. } | WatchEvent::PrCheckHeld { .. })).collect::<Vec<_>>();
        let emitted = events(ingress_events(&daemon).await);
        assert!(matches!(emitted.as_slice(), [
            WatchEvent::PrCheckStarted { pr_number: 42, pid: 901, head_sha: old, .. },
            WatchEvent::PrCheckHeld { pr_number: 42, head_sha: new, reason, .. },
        ] if old == &remote.clean_head && new == next_head && reason == "concurrency_limit"), "{emitted:?}");
        let (proof_reads, _) = configured_check_reads(&github);
        assert_eq!(proof_reads.iter().filter(|vars| matches!(vars["pr"].as_u64(), Some(43 | 44))).count(), 2);
        assert!(proof_reads.iter().all(|vars| vars["repo"] == "app"));
        daemon.shutdown().await.unwrap();
        let before = github.calls().iter().filter(|call| matches!(call, RecordedCall::GraphqlQuery(query, vars) if query.contains("ConfiguredPrCheckPull") && vars["pr"] == 45)).count();
        assert_eq!(before, 2);
        let restarted = start().await.unwrap();
        clock.advance(4000);
        sync_watch_repo(&restarted).await;
        restarted.trigger_watch_tick().await.unwrap();
        let after = github.calls().iter().filter(|call| matches!(call, RecordedCall::GraphqlQuery(query, vars) if query.contains("ConfiguredPrCheckPull") && vars["pr"] == 45)).count();
        assert_eq!(after, before);
        assert_eq!(events(ingress_events(&restarted).await), emitted);
        restarted.shutdown().await.unwrap();
        diag.abort();
    }).await.unwrap();
}

#[tokio::test]
async fn configured_pr_check_publication_is_issuer_bound_and_retries_without_rerunning() {
    tokio::time::timeout(HANG_GUARD, async {
        let tmp = TempDir::new().unwrap();
        let remote = TestGitRemote::create();
        let endpoints = test_sidecars(&tmp);
        let root = tmp.path().canonicalize().unwrap();
        let diag_root = root.join("diagnostic");
        let (mut requests, diag) = configured_diagnostic_socket(&endpoints.diag, &WatchFeed::default(), diag_root);
        let github = Arc::new(MockTrackerClient::new(1));
        let issuer = github.foreman_app_id().unwrap();
        let config = format!("{TEST_CFG_YAML}pr_check:\n  name: Local validation\n  setup: none\n  commands: [[validate]]\n");
        let head = &remote.clean_head;
        let pin = &remote.base_sha;
        let check_id = |pr| format!("foreman-pr-check:v1:{pr}:{head}:1");
        let live_pull = json!({
            "state": "OPEN", "headRefOid": head, "baseRefName": "main",
            "headRepository": {"nameWithOwner": "acme/app"},
        });
        let live = Arc::new(Mutex::new(live_pull.clone()));
        let failed_patch = Arc::new(AtomicBool::new(false));
        github.state().file_at_ref.insert(format!("{pin}:.github/foreman.yml"), Some(config.clone()));
        let apps = [(898, json!({"slug": "unknown"})), (899, json!({"id": 0})), (900, json!({"id": issuer + 1})), (901, json!({"id": issuer}))];
        github.state().check_runs.extend(apps.map(|(id, app)| {
            let external_id = if id == 901 { "unrelated".into() } else { check_id(50) };
            json!({"id": id, "app": app, "name": "Local validation", "head_sha": head, "status": "in_progress", "external_id": external_id})
        }));
        github.override_response(Arc::new({
            let (live, pin, failed_patch, retry_id) = (live.clone(), pin.clone(), failed_patch.clone(), check_id(58));
            move |_, _, call| match call {
                RecordedCall::GraphqlQuery(query, _) if query.contains("ConfiguredPrCheckPull") => Some(Ok(json!({
                    "repository": {
                        "defaultBranchRef": {"name": "main", "target": {"oid": pin}},
                        "pullRequest": *live.lock().unwrap(),
                    }
                }))),
                RecordedCall::Rest { method: WriteMethod::Patch, body: Some(body), .. }
                    if body["external_id"] == retry_id && body["status"] == "completed"
                        && !failed_patch.swap(true, Ordering::SeqCst) =>
                {
                    Some(Err(ForemandError::Plan("fixture publication outage".into())))
                }
                _ => None,
            }
        }));
        let clock = AtomicClock::arc(BOOT_NOW);
        let start = || ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints.clone())
            .with_clock(clock.clone())
            .with_tracker_write(github.clone())
            .start();
        let daemon = start().await.unwrap();
        register_acme(&daemon, &remote, pin, Some(&config)).await;
        let open = |pr| pr_ev("opened", pr, (head, pin), "pr-clean", false);
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let check = |pr| {
            let state = github.state();
            let matching = state.check_runs.iter().filter(|run| run["external_id"] == check_id(pr) && run["app"]["id"] == issuer).collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            matching[0].clone()
        };
        for (pr, change, conclusion) in [
            (50, None, Some("success")),
            (51, None, Some("failure")),
            (52, None, None),
            (53, Some(("headRefOid", json!(remote.new_main_sha))), None),
            (54, Some(("state", json!("CLOSED"))), None),
            (55, Some(("baseRefName", json!("release"))), None),
            (56, Some(("headRepository", json!({"nameWithOwner": "acme/fork"}))), None),
            (57, None, None),
            (60, None, Some("failure")),
            (61, None, Some("timed_out")),
            (62, None, None),
            (63, None, None),
            (59, None, None),
            (58, None, Some("success")),
        ] {
            *live.lock().unwrap() = live_pull.clone();
            wh.ok("pull_request", &format!("pr-check-publication-{pr}"), open(pr)).await;
            let sync = requests.recv().await.unwrap();
            assert_eq!(sync.request.op(), Some("diag.sync_mirror"));
            assert_eq!(sync.request.params, json!({"repo": "acme/app", "commit_sha": head, "source_mirror_root": root.join("git")}));
            sync.reply.send(Ok(json!({"synced": true, "already_present": false}))).unwrap();
            let request = requests.recv().await.unwrap();
            assert_eq!(request.request.op(), Some("diag.pr_check"));
            assert_eq!(request.request.params["pr"], pr);
            let started = check(pr);
            assert_eq!(started["name"], "Local validation");
            assert_eq!(started["status"], "in_progress");
            assert_eq!(started["output"]["title"], "Not verified: running");
            let summary: Value = serde_json::from_str(started["output"]["summary"].as_str().unwrap()).unwrap();
            assert_eq!((summary["config_commit"].as_str(), summary["round"].as_u64(), summary["attempt"].as_u64()), (Some(pin.as_str()), Some(1), Some(1)));
            if pr == 50 {
                assert!(summary["reasons"].as_array().unwrap().iter().any(|reason| reason.as_str().unwrap().contains(&(issuer + 1).to_string())));
            }
            if let Some((field, value)) = change {
                live.lock().unwrap()[field] = value;
            }
            if pr == 59 {
                let mut state = github.state();
                let completed = state.check_runs.iter_mut().find(|run| run["id"] == started["id"]).unwrap();
                completed["status"] = json!("completed");
                completed["conclusion"] = json!("failure");
            }
            let mut reply = verified_check_reply(&request.request, clock.as_ref(), i32::from(pr == 51));
            if pr == 52 {
                reply["verification"]["verified"] = json!(false);
                reply["verification"]["conclusion"] = Value::Null;
                reply["verification"]["cleanup_ok"] = json!(false);
            }
            if pr == 60 {
                reply["exit_code"] = json!(-1);
                reply["verification"]["signal"] = json!(9);
                reply["verification"]["conclusion"] = json!("failure");
            }
            if matches!(pr, 61..=63) {
                reply["exit_code"] = json!(-1);
                reply["timed_out"] = json!(true);
                reply["verification"]["conclusion"] = json!(conclusion);
                if pr != 61 {
                    reply["verification"]["verified"] = json!(false);
                    reply["verification"]["clean_after"] = Value::Null;
                    reply["verification"]["error_code"] = json!("workspace_error");
                }
                if pr == 63 {
                    reply["verification"]["clean_before"] = Value::Null;
                }
            }
            if pr == 57 {
                request.reply.send(Err(RpcError::new("cancelled", "fixture interruption"))).unwrap();
            } else {
                request.reply.send(Ok(reply)).unwrap();
            }
            let history = configured_check_history(&daemon, pr);
            if pr == 58 {
                wait_for_check_history(&history, |row| row["publications"][head]["retry"]["at"] == BOOT_NOW + 15).await;
                assert_eq!(check(pr)["status"], "in_progress");
                break;
            }
            wait_for_check_history(&history, |row| {
                let delivery = &row["publications"][head]["delivery"];
                row["claim"].is_null() && match conclusion {
                    Some(expected) => delivery["published_conclusion"] == expected && row["heads"][head] == "Finished",
                    None => delivery == "in_progress",
                }
            }).await;
            let run = check(pr);
            assert_eq!(run["id"], started["id"]);
            if pr == 59 {
                assert_eq!((run["status"].as_str(), run["conclusion"].as_str()), (Some("completed"), Some("failure")));
                assert!(!github.calls().iter().any(|call| matches!(call, RecordedCall::Rest { method: WriteMethod::Patch, body: Some(body), .. } if body["external_id"] == check_id(pr))));
            } else if let Some(conclusion) = conclusion {
                assert_eq!(run["status"], "completed");
                assert_eq!(run["conclusion"], conclusion);
                assert_eq!(run["output"]["title"], format!("Local PR check: {conclusion}"));
                assert_eq!(run["completed_at"], clock.now_utc().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                if pr == 60 {
                    let summary: Value = serde_json::from_str(run["output"]["summary"].as_str().unwrap()).unwrap();
                    assert_eq!(summary["result"]["signal"], 9);
                    assert!(summary["reasons"].as_array().unwrap().iter().any(|reason| reason.as_str().is_some_and(|reason| reason.contains("signal 9"))));
                }
            } else {
                assert_eq!(run["status"], "in_progress");
                assert!(run["conclusion"].is_null());
                let title = run["output"]["title"].as_str().unwrap();
                assert!(title.starts_with("Not verified: ") && title != "Not verified: running");
            }
            if pr == 55 {
                *live.lock().unwrap() = live_pull.clone();
                wh.ok("pull_request", "configured-check-retarget-back", open(pr)).await;
                let sync = requests.recv().await.unwrap();
                assert_eq!(sync.request.op(), Some("diag.sync_mirror"));
                sync.reply.send(Ok(json!({"synced": false, "already_present": true}))).unwrap();
                let rerun = requests.recv().await.unwrap();
                assert_eq!(rerun.request.op(), Some("diag.pr_check"));
                assert_eq!(rerun.request.params["pr"], pr);
                assert_eq!(check(pr)["id"], run["id"]);
                rerun.reply.send(Ok(verified_check_reply(&rerun.request, clock.as_ref(), 0))).unwrap();
                wait_for_check_history(&history, |row| row["publications"][head]["delivery"]["published_conclusion"] == "success").await;
            }
        }
        assert!(github.state().check_runs.iter().filter(|run| matches!(run["id"].as_u64(), Some(898..=901))).all(|run| run["output"].is_null()));
        daemon.shutdown().await.unwrap();

        let restarted = start().await.unwrap();
        clock.advance(15);
        let wh = WhClient::new(restarted.webhook_addr().unwrap(), Some("ingress-secret"));
        wh.ok("pull_request", "pending-publication-restart", open(58)).await;
        let history = configured_check_history(&restarted, 58);
        wait_for_check_history(&history, |row| row["publications"][head]["delivery"]["published_conclusion"] == "success").await;
        assert_eq!(check(58)["status"], "completed");
        assert_eq!(check(58)["conclusion"], "success");
        restarted.shutdown().await.unwrap();
        assert!(requests.try_recv().is_err());
        diag.abort();
    }).await.unwrap();
}

#[tokio::test]
async fn configured_pr_check_publication_and_revalidation_failures_back_off() {
    tokio::time::timeout(HANG_GUARD, async {
        let remote = TestGitRemote::create();
        for fault in ["post", "patch", "revalidation"] {
            let tmp = TempDir::new().unwrap();
            let endpoints = test_sidecars(&tmp);
            let mirror_root = tmp.path().canonicalize().unwrap().join("git");
            let (mut requests, diag) = configured_diagnostic_socket(&endpoints.diag, &WatchFeed::default(), mirror_root);
            let github = Arc::new(MockTrackerClient::new(1));
            let issuer = github.foreman_app_id().unwrap();
            let config = format!("{TEST_CFG_YAML}pr_check:\n  setup: none\n  commands: [[validate]]\n");
            let (head, pin) = (&remote.clean_head, &remote.base_sha);
            github.state().file_at_ref.insert(format!("{pin}:.github/foreman.yml"), Some(config.clone()));
            let failures = Arc::new(AtomicUsize::new(0));
            let fail = Arc::new(AtomicBool::new(fault == "post"));
            github.override_response(Arc::new({
                let (failures, fail, head, pin) = (failures.clone(), fail.clone(), head.clone(), pin.clone());
                move |_, _, call| {
                    let read = matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("ConfiguredPrCheckPull"));
                    let write = match call {
                        RecordedCall::Rest { method: WriteMethod::Post, path, .. } => fault == "post" && path.ends_with("/check-runs"),
                        RecordedCall::Rest { method: WriteMethod::Patch, path, .. } => fault == "patch" && path.contains("/check-runs/"),
                        _ => false,
                    };
                    if fail.load(Ordering::SeqCst) && (write || read && fault == "revalidation") {
                        failures.fetch_add(1, Ordering::SeqCst);
                        return Some(Err(ForemandError::Plan("fixture publication outage".into())));
                    }
                    read.then(|| Ok(json!({"repository": {
                        "defaultBranchRef": {"name": "main", "target": {"oid": pin}},
                        "pullRequest": {"state": "OPEN", "headRefOid": head, "baseRefName": "main", "headRepository": {"nameWithOwner": "acme/app"}},
                    }})))
                }
            }));
            let clock = AtomicClock::arc(BOOT_NOW);
            let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .with_sidecar_endpoints(endpoints)
                .with_clock(clock.clone())
                .with_tracker_write(github.clone())
                .start().await.unwrap();
            register_acme(&daemon, &remote, pin, Some(&config)).await;
            let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
            let opened = pr_ev("opened", 42, (head, pin), "pr-clean", false);
            wh.ok("pull_request", "configured-publication-backoff", opened.clone()).await;
            if fault != "post" {
                let request = requests.recv().await.unwrap();
                assert_eq!(request.request.op(), Some("diag.pr_check"));
                fail.store(true, Ordering::SeqCst);
                request.reply.send(Ok(verified_check_reply(&request.request, clock.as_ref(), 0))).unwrap();
            }

            let history = configured_check_history(&daemon, 42);
            let delays = [15, 30, 60, 120, 240, 300, 300];
            for (index, delay) in delays.into_iter().enumerate() {
                let deadline = clock.get() + delay;
                wait_for_check_history(&history, |row| {
                    let retry = if fault == "post" {
                        &row["heads"][head]["Retry"]
                    } else {
                        &row["publications"][head]["retry"]
                    };
                    retry["at"] == deadline && retry["deferrals"] == index + 1
                }).await;
                assert_eq!(failures.load(Ordering::SeqCst), index + 1, "{fault}");
                if index + 1 == delays.len() {
                    break;
                }
                if delay > 15 {
                    clock.advance(15);
                    daemon.trigger_watch_tick().await.unwrap();
                    assert_eq!(failures.load(Ordering::SeqCst), index + 1, "{fault}");
                }
                let remaining = deadline - clock.get();
                if remaining > 1 {
                    clock.advance(remaining - 1);
                    daemon.trigger_watch_tick().await.unwrap();
                    assert_eq!(failures.load(Ordering::SeqCst), index + 1, "{fault}");
                }
                clock.advance(deadline - clock.get());
                daemon.trigger_watch_tick().await.unwrap();
            }
            assert!(requests.try_recv().is_err());
            if fault == "revalidation" {
                assert!(!github.calls().iter().any(|call| matches!(call, RecordedCall::Rest { method: WriteMethod::Patch, path, .. } if path.contains("/check-runs/"))));
            }
            if fault == "patch" {
                github.state().foreman_app_id = Some(issuer + 1);
                fail.store(false, Ordering::SeqCst);
                wh.ok("pull_request", "configured-publication-app-rotation", opened).await;
                let fresh = requests.recv().await.unwrap();
                assert_eq!(fresh.request.op(), Some("diag.pr_check"));
                let runs = github.state().check_runs.clone();
                assert_eq!(runs.len(), 2);
                assert_eq!(runs[0]["app"]["id"], issuer);
                assert_eq!(runs[0]["status"], "in_progress");
                assert_eq!(runs[1]["app"]["id"], issuer + 1);
                assert_eq!(runs[1]["external_id"], format!("foreman-pr-check:v1:42:{head}:2"));
                fresh.reply.send(Ok(verified_check_reply(&fresh.request, clock.as_ref(), 0))).unwrap();
                wait_for_check_history(&history, |row| row["publications"][head]["delivery"]["published_conclusion"] == "success").await;
            }
            daemon.shutdown().await.unwrap();
            assert!(requests.try_recv().is_err());
            diag.abort();
        }
    }).await.unwrap();
}

#[tokio::test]
async fn sidecar_watch_emits_new_observations_and_replays_none_after_restart() {
    let tmp = TempDir::new().unwrap();
    let endpoints = SidecarEndpoints {
        diag: tmp.path().join("d.sock"),
        qa_founder: tmp.path().join("q.sock"),
        ..SidecarEndpoints::in_dir(tmp.path())
    };
    let diagnostic = WatchFeed::default();
    let qa = WatchFeed::default();
    let tasks = [
        diagnostic.serve(&endpoints.diag, "diag.watch_events"),
        qa.serve(&endpoints.qa_founder, "qa.watch_events"),
    ];
    diagnostic.push(7, json!({"state": "started", "pid": 901}));
    qa.push(
        7,
        json!({"state": "result", "status": "passed", "reason": null}),
    );
    let start = || {
        ForemandBuilder::new(test_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(BOOT_NOW))
            .with_sidecar_endpoints(endpoints.clone())
            .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
            .start()
    };
    let daemon = start().await.unwrap();
    daemon
        .core()
        .store
        .upsert_repo(make_repo("acme/app"))
        .await
        .unwrap();
    for pr in 7..=12 {
        let mut pull = make_pull("acme/app", pr, &"a".repeat(40), "base");
        let review = if pr == 12 { "in_progress" } else { "failure" };
        pull.checks_json =
            json!([{"name": "Pair review", "state": review, "app_id": QA_REVIEWER_APP}])
                .to_string();
        daemon.core().store.upsert_pull(pull).await.unwrap();
    }
    daemon.trigger_watch_tick().await.unwrap();
    assert!(ingress_events(&daemon).await.is_empty());

    diagnostic.push(8, json!({"state": "started", "pid": 901}));
    diagnostic.push(8, json!({"state": "new_diagnostic_state"}));
    diagnostic.push(9, json!({"state": "held", "reason": "concurrency_limit"}));
    qa.push(8, json!({"state": "started", "pid": 902}));
    qa.push(
        8,
        json!({"state": "held", "reason": "slot", "status": "resource_waiting"}),
    );
    qa.push(
        8,
        json!({"state": "result", "status": "passed", "reason": null}),
    );
    qa.push(
        9,
        json!({"state": "gate", "conclusion": "failure", "reasons": ["qa_review_missing"]}),
    );
    qa.push(
        10,
        json!({"state": "gate", "conclusion": "success", "reasons": []}),
    );
    qa.push(
        11,
        json!({"state": "gate", "conclusion": "in_progress", "reasons": ["qa_review_missing"]}),
    );
    qa.push(
        12,
        json!({"state": "gate", "conclusion": "failure",
            "reasons": ["pair_review_in_progress", "qa_verdict_failed"]}),
    );
    let finding = json!({"severity": "high", "body": "The header is missing"});
    qa.push(
        13,
        json!({"state": "result", "status": "failed", "reason": null,
        "target": "default_branch", "run_id": "run-13", "scenarios": [{
            "scenario": "header", "review_id": "r", "run": "head", "verdict": "failed",
            "findings": vec![finding; 10],
        }]}),
    );
    for _ in 0..2 {
        daemon.trigger_watch_tick().await.unwrap();
    }
    let events = ingress_events(&daemon).await;
    assert!(
        matches!(events.as_slice(), [
        WatchEvent::PrCheckStarted { pr_number: 8, pid: 901, .. },
        WatchEvent::PrCheckHeld { pr_number: 8, reason: unknown, .. },
        WatchEvent::PrCheckHeld { pr_number: 9, reason: diagnostic_reason, .. },
        WatchEvent::VisualQaStarted { pr_number: 8, pid: 902, .. },
        WatchEvent::VisualQaHeld { pr_number: 8, reason: qa_reason, .. },
        WatchEvent::VisualQaResult { pr_number: 8, status, reason: None, .. },
        WatchEvent::VisualDefaultResult { pr: 13, scenarios, run_id, .. },
        WatchEvent::AcceptanceGateHeld { pr_number: 9, conclusion, reasons, .. },
    ] if unknown == "foreman-diagd answered with a state that foremand does not know"
        && diagnostic_reason == "concurrency_limit" && qa_reason == "slot" && status == "passed"
        && conclusion == "failure" && reasons == &["qa_review_missing"] && run_id == "run-13"
        && scenarios[0].findings.len() == 8 && scenarios[0].findings_omitted == 2),
        "{events:?}"
    );
    daemon.shutdown().await.unwrap();
    let restarted = start().await.unwrap();
    restarted.trigger_watch_tick().await.unwrap();
    assert_eq!(ingress_events(&restarted).await, events);
    restarted.shutdown().await.unwrap();
    for task in tasks {
        task.abort();
    }
}

#[tokio::test]
async fn builder_isolates_omitted_sidecar_endpoints() {
    let tmp = TempDir::new().unwrap();
    let daemon = ForemandBuilder::new(test_config(tmp.path(), None))
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .start()
        .await
        .unwrap();
    let ep = daemon.core().sidecar_endpoints().clone();
    daemon.shutdown().await.unwrap();
    for path in [
        ep.broker,
        ep.relay,
        ep.reviewer,
        ep.qa_lane,
        ep.qa_founder,
        ep.diag,
    ] {
        assert!(path.starts_with(tmp.path()), "{}", path.display());
    }
}

#[tokio::test]
async fn builder_refuses_system_sidecar_endpoints() {
    for index in 0..SocketEndpoint::SIDECARS.len() {
        let tmp = TempDir::new().unwrap();
        let mut paths = SocketEndpoint::SIDECARS.map(|endpoint| endpoint.path_in(tmp.path()));
        paths[index] = Path::new(RUN_DIR).join("absent/test.sock");
        let builder = || {
            ForemandBuilder::new(test_config(tmp.path(), None))
                .without_lifecycle()
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .with_sidecar_endpoints(endpoints_at(paths.clone()))
        };
        let endpoint = SocketEndpoint::SIDECARS[index];
        let refused = builder().start().await;
        assert!(
            matches!(refused, Err(ForemandError::InvalidConfig { .. })),
            "{endpoint:?}"
        );
        let allowed = builder().allow_system_sidecar_endpoints().start().await;
        allowed.unwrap().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn builder_requires_an_opt_in_for_a_broker_socket_it_cannot_isolate() {
    let tmp = TempDir::new().unwrap();
    let looped = tmp.path().join("loop.sock");
    std::os::unix::fs::symlink("loop.sock", &looped).unwrap();
    for broker_socket in [Path::new(RUN_DIR).join("absent/test.sock"), looped] {
        let mut cfg = test_config(tmp.path(), None);
        cfg.broker_socket_path = broker_socket.clone();
        let started = ForemandBuilder::new(cfg).without_lifecycle().start().await;
        assert!(
            matches!(started, Err(ForemandError::InvalidConfig { .. })),
            "{}",
            broker_socket.display()
        );
    }

    let mut cfg = test_config(tmp.path(), None);
    cfg.broker_socket_path = tmp.path().join("loop.sock");
    let daemon = ForemandBuilder::new(cfg.clone())
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .allow_system_sidecar_endpoints()
        .start()
        .await
        .unwrap();
    let broker = daemon.core().sidecar_endpoints().broker.clone();
    daemon.shutdown().await.unwrap();
    assert_eq!(broker.parent(), cfg.socket_path.parent());
}

fn endpoints_at(paths: [PathBuf; 6]) -> SidecarEndpoints {
    let [broker, relay, reviewer, qa_lane, qa_founder, diag] = paths;
    SidecarEndpoints {
        broker,
        relay,
        reviewer,
        qa_lane,
        qa_founder,
        diag,
    }
}

#[tokio::test]
async fn sidecar_watch_recovers_when_a_socket_becomes_available_after_start() {
    let tmp = TempDir::new().unwrap();
    let endpoints = SidecarEndpoints {
        diag: tmp.path().join("d.sock"),
        qa_founder: tmp.path().join("q.sock"),
        ..SidecarEndpoints::in_dir(tmp.path())
    };
    let daemon = ForemandBuilder::new(test_config(tmp.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(BOOT_NOW))
        .with_sidecar_endpoints(endpoints.clone())
        .start()
        .await
        .unwrap();
    std::os::unix::fs::symlink("d.sock", &endpoints.diag).unwrap();
    daemon
        .core()
        .store
        .upsert_repo(make_repo("acme/app"))
        .await
        .unwrap();
    daemon.trigger_watch_tick().await.unwrap();
    assert!(ingress_events(&daemon).await.is_empty());

    fs::remove_file(&endpoints.diag).unwrap();
    let diagnostic = WatchFeed::default();
    let task = diagnostic.serve(&endpoints.diag, "diag.watch_events");
    daemon.trigger_watch_tick().await.unwrap();
    diagnostic.push(7, json!({"state": "started", "pid": 901}));
    daemon.trigger_watch_tick().await.unwrap();
    assert!(matches!(
        ingress_events(&daemon).await.as_slice(),
        [WatchEvent::PrCheckStarted {
            pr_number: 7,
            pid: 901,
            ..
        }]
    ));
    daemon.shutdown().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn sleep_wake_detector_and_per_repo_catchup_silence_isolation() {
    let time = Arc::new(FakeTimeSource::new(100, 1_000));
    let mut det = SleepWakeDetector::new(Arc::clone(&time) as Arc<dyn TimeSource>, 60);
    time.advance(10, 10);
    assert_eq!(det.check_trigger(Some(1_000)), None);
    time.advance(2, 200);
    assert_eq!(
        det.check_trigger(Some(1_205)),
        Some(CatchupReason::WallClockJump { drift_secs: 198 })
    );
    time.advance(5, -50);
    assert!(matches!(
        det.check_trigger(Some(1_210)),
        Some(CatchupReason::WebhookSilence { .. })
    ));

    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(AtomicClock::new(1_000));
    let time = Arc::new(FakeTimeSource::new(100, 1_000));
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("per-repo-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(test_runtime())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
        .with_time_source(Arc::clone(&time) as Arc<dyn TimeSource>)
        .with_delta_client(Arc::clone(&delta) as Arc<dyn TrackerDeltaClient>)
        .start()
        .await
        .unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("per-repo-secret"));

    for repo in ["acme/alpha", "acme/beta"] {
        let inp = RegisterRepoInput {
            repo: repo.into(),
            default_branch: Some("main".into()),
            ..Default::default()
        };
        daemon.core().register_repo(inp).await.unwrap();
    }

    async fn tick_repos(d: &ForemandDaemon) -> Vec<String> {
        let mut r: Vec<String> = d
            .trigger_catchup_tick()
            .await
            .unwrap()
            .unwrap()
            .succeeded
            .into_iter()
            .map(|s| s.repo)
            .collect();
        r.sort();
        r
    }
    assert_eq!(tick_repos(&daemon).await, vec!["acme/alpha", "acme/beta"]);
    let _ = delta.take_calls();

    clock.set(1_030);
    time.advance(30, 30);
    for (repo, del) in [("acme/alpha", "wh-a1"), ("other/gamma", "wh-g1")] {
        wh.ok("ping", del, json!({ "repository": { "full_name": repo } }))
            .await;
    }

    clock.set(1_065);
    time.advance(35, 35);
    assert_eq!(tick_repos(&daemon).await, vec!["acme/beta"]);
    assert_eq!(delta.take_calls(), vec!["acme/beta"]);

    let time_cb = Arc::clone(&time);
    delta.set_on_sync(Some(Arc::new(move || {
        time_cb.advance(70, 70);
    })));
    clock.set(1_365);
    time.advance(2, 300);
    assert_eq!(tick_repos(&daemon).await, vec!["acme/alpha", "acme/beta"]);
    delta.set_on_sync(None);
    let _ = delta.take_calls();
    assert!(tick_repos(&daemon).await.is_empty());
    daemon.shutdown().await.unwrap();
}

struct CatchupRig {
    tmp: TempDir,
    remote: Arc<TestGitRemote>,
    clock: Arc<AtomicClock>,
    time: Arc<FakeTimeSource>,
    probe: Arc<StaticPressureProbe>,
    delta: Arc<MockDeltaClient>,
    daemon: ForemandDaemon,
    deliveries: AtomicUsize,
}

impl CatchupRig {
    async fn start() -> Self {
        Self::start_on(&Arc::new(TestGitRemote::create())).await
    }

    /// Registers `acme/app` and completes its first sync.
    async fn start_on(remote: &Arc<TestGitRemote>) -> Self {
        let tmp = TempDir::new().unwrap();
        let clock = Arc::new(AtomicClock::new(BOOT_NOW));
        let time = Arc::new(FakeTimeSource::new(1_000, BOOT_NOW));
        let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = Self::boot(&tmp, &clock, &time, &probe, &delta).await;
        let rig = Self {
            tmp,
            remote: Arc::clone(remote),
            clock,
            time,
            probe,
            delta,
            daemon,
            deliveries: AtomicUsize::new(0),
        };
        let sha = &rig.remote.new_main_sha;
        register_acme(&rig.daemon, &rig.remote, sha, Some(TEST_CFG_YAML)).await;
        assert_eq!(rig.tick().await, ["acme/app"]);
        rig
    }

    async fn boot(
        tmp: &TempDir,
        clock: &Arc<AtomicClock>,
        time: &Arc<FakeTimeSource>,
        probe: &Arc<StaticPressureProbe>,
        delta: &Arc<MockDeltaClient>,
    ) -> ForemandDaemon {
        let mut cfg = test_config(tmp.path(), Some("catchup-secret"));
        cfg.wake_handling = WakeHandlingMode::QueueForResume;
        ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_runtime(test_runtime())
            .with_sidecar_endpoints(test_sidecars(tmp))
            .with_clock(clock.clone())
            .with_time_source(time.clone())
            .with_pressure_probe(probe.clone())
            .with_delta_client(delta.clone())
            .start()
            .await
            .unwrap()
    }

    async fn restart(self) -> Self {
        self.daemon.shutdown().await.unwrap();
        let daemon = Self::boot(&self.tmp, &self.clock, &self.time, &self.probe, &self.delta).await;
        rpc_ok(
            daemon.socket_path(),
            "bootstrap",
            json!({"repo": "acme/app"}),
        )
        .await;
        Self { daemon, ..self }
    }

    fn advance(&self, secs: u32) {
        self.clock.advance(secs.into());
        self.time.advance(secs.into(), secs.into());
    }

    async fn set_pressure(&self, level: PressureLevel) {
        self.probe.set_level(level);
        let core = self.daemon.core();
        core.governor.poll_pressure(core).await.unwrap();
    }

    /// Runs one catch-up tick and returns the repositories it synced, successfully or not.
    async fn tick(&self) -> Vec<String> {
        let sweep = self.daemon.trigger_catchup_tick().await.unwrap().unwrap();
        let failed = sweep.failed.into_iter().map(|failure| failure.repo);
        let succeeded = sweep.succeeded.into_iter().map(|report| report.repo);
        succeeded.chain(failed).collect()
    }

    async fn deliver(&self, event: &str, body: &Value) -> (u16, Value) {
        let id = self.deliveries.fetch_add(1, Ordering::Relaxed);
        let wh = WhClient::new(self.daemon.webhook_addr().unwrap(), Some("catchup-secret"));
        let body = serde_json::to_vec(body).unwrap();
        wh.raw(Some(event), Some(&format!("d-{id}")), None, &body)
            .await
    }

    async fn unrelated_webhook(&self) {
        let body = json!({"repository": {"full_name": "acme/app"}});
        assert_eq!(self.deliver("ping", &body).await.0, 200);
    }

    async fn push_default(&self, after: &str) -> Value {
        let push = json!({
            "repository": {"full_name": "acme/app"}, "ref": "refs/heads/main", "after": after
        });
        let (status, reply) = self.deliver("push", &push).await;
        assert_eq!(status, 200, "{reply}");
        reply["detail"].clone()
    }

    async fn execute(&self, sql: impl Into<String>) {
        let sql = sql.into();
        let store = &self.daemon.core().store;
        let run = store.write_tx(move |tx| {
            tx.execute(&sql, [])?;
            Ok(())
        });
        run.await.unwrap();
    }

    async fn repo(&self) -> foreman_store::RepoRecord {
        let repo = self.daemon.core().store.get_repo("acme/app").await;
        repo.unwrap().unwrap()
    }
}

#[tokio::test]
async fn webhooks_and_warn_pressure_delay_a_sync_by_at_most_ten_minutes_and_critical_pauses_it() {
    let rig = CatchupRig::start().await;
    rig.set_pressure(PressureLevel::Warn).await;
    let mut synced_at = vec![0];
    for elapsed in (15..=1_230_u32).step_by(15) {
        rig.advance(15);
        if elapsed / 50 != (elapsed - 15) / 50 {
            rig.unrelated_webhook().await;
        }
        if !rig.tick().await.is_empty() {
            synced_at.push(elapsed);
        }
    }
    let gaps: Vec<_> = synced_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps.len(), 2, "{synced_at:?}");
    assert!(gaps.iter().all(|gap| *gap <= 600), "{synced_at:?}");

    rig.set_pressure(PressureLevel::Critical).await;
    rig.advance(900);
    assert!(rig.tick().await.is_empty());
    rig.set_pressure(PressureLevel::Warn).await;
    assert_eq!(rig.tick().await, ["acme/app"]);
    rig.daemon.shutdown().await.unwrap();
}

const QUOTA_RESET: i64 = BOOT_NOW + 1_000;

fn primary_limit() -> GitHubError {
    GitHubError::RateLimited {
        bucket: RateLimitBucket::Core,
        priority: Priority::Background,
        retry_at: DateTime::from_timestamp(QUOTA_RESET, 0).unwrap(),
        reason: RateLimitReason::PrimaryExhausted,
    }
}

fn secondary_limit() -> GitHubError {
    GitHubError::SecondaryRateLimited {
        bucket: RateLimitBucket::Core,
        retry_after: std::time::Duration::from_secs(940),
        retry_at: DateTime::from_timestamp(QUOTA_RESET, 0).unwrap(),
    }
}

#[tokio::test]
async fn an_exhausted_quota_ends_the_sync_and_pauses_every_repository_until_it_resets() {
    let remote = Arc::new(TestGitRemote::create());
    let quota_errors: [fn() -> GitHubError; 2] = [primary_limit, secondary_limit];
    for (case, (read, before)) in [
        ("default branch", &[][..]),
        ("config", &["default branch"][..]),
        ("issues", &["config"]),
        ("pulls", &["issues"]),
        ("files", &["pulls"]),
        ("checks", &["pulls"]),
        ("relations", &["checks"]),
        ("main health", &["relations"]),
        ("workflows", &["main health"]),
        ("merge states", &["main health"]),
    ]
    .into_iter()
    .enumerate()
    {
        let rig = CatchupRig::start_on(&remote).await;
        let store = &rig.daemon.core().store;
        let (head, base) = (&rig.remote.conflict_head, &rig.remote.base_sha);
        let cached = (read != "files").then_some("shared.txt");
        seed_open_pull(&rig.daemon, 21, head, base, cached).await;
        let clean = PullRecord {
            mergeable_local: MergeableLocal::Clean,
            ..get_pull(&rig.daemon, 21).await
        };
        store.upsert_pull(clean).await.unwrap();
        let issue = make_issue("acme/app", 1, "open");
        store.upsert_issue(issue).await.unwrap();
        let relation = make_relation(1, 2, IssueRelationKind::BlockedBy);
        store
            .upsert_issue_relation("acme/app", relation)
            .await
            .unwrap();
        let relations = async || {
            let stored = store.list_issue_relations("acme/app", None).await;
            stored.unwrap().len()
        };
        rig.advance(30);
        store.upsert_repo(make_repo("acme/other")).await.unwrap();
        assert_eq!(rig.tick().await, ["acme/other"], "{read}");

        rig.advance(30);
        {
            let mut delta = rig.delta.0.lock().unwrap();
            delta.failing_read = Some(read);
            delta.quota_error = Some(quota_errors[case % 2]);
            delta.reads.clear();
        }
        if matches!(read, "relations" | "main health") {
            rig.daemon
                .core()
                .set_relation_completeness("acme/app", RelationCompleteness::default());
        }
        assert_eq!(rig.tick().await, ["acme/app"], "{read}");
        let reads = std::mem::take(&mut rig.delta.0.lock().unwrap().reads);
        assert_eq!(reads.last().map(String::as_str), Some(read), "{reads:?}");
        assert!(before.iter().all(|step| reads.iter().any(|r| r == step)));
        rig.delta.fail_read(None);
        if read == "relations" {
            assert_eq!(relations().await, 1);
        }

        rig.advance(600);
        assert!(rig.tick().await.is_empty(), "{read}: stale");
        rig.clock.advance(30);
        rig.time.advance(0, 30);
        assert!(rig.tick().await.is_empty(), "{read}: clock jump");
        rig.advance(309);
        assert!(rig.tick().await.is_empty(), "{read}: last second");
        assert!(rig.delta.0.lock().unwrap().reads.is_empty(), "{read}");
        let unchecked = get_pull(&rig.daemon, 21).await.mergeable_local;
        assert_eq!(unchecked, MergeableLocal::Clean, "{read}");

        rig.advance(1);
        let mut synced = rig.tick().await;
        synced.sort();
        assert_eq!(synced, ["acme/app", "acme/other"], "{read}");
        let recovered = get_pull(&rig.daemon, 21).await.mergeable_local;
        assert_eq!(recovered, MergeableLocal::Conflicting, "{read}");
        assert_eq!(relations().await, 0, "{read}");

        rig.clock.advance(-600);
        rig.time.advance(0, -600);
        let mut synced = rig.tick().await;
        synced.sort();
        assert_eq!(synced, ["acme/app", "acme/other"], "{read}: clock set back");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_unchanged_default_head_is_read_again_only_after_an_interval_or_for_a_recovery() {
    let rig = CatchupRig::start().await;
    let refreshed = async || {
        {
            let mut delta = rig.delta.0.lock().unwrap();
            delta.main_commits = Some(Vec::new());
            delta.reads.clear();
        }
        rig.advance(60);
        assert_eq!(rig.tick().await, ["acme/app"]);
        let reads = &rig.delta.0.lock().unwrap().reads;
        reads.iter().any(|read| read == "main health")
    };
    let set_head = |head: &str| rig.delta.0.lock().unwrap().main_head = Some(head.to_owned());
    set_head(&rig.remote.base_sha);
    for expected in [true, false, false, false, false, true, false] {
        assert_eq!(refreshed().await, expected);
    }
    set_head(&rig.remote.new_main_sha);
    assert!(refreshed().await, "the head moved");
    assert!(!refreshed().await);
    rig.delta.fail_read(Some("config"));
    assert!(!refreshed().await);
    rig.delta.fail_read(None);
    assert!(refreshed().await, "a recovery");
    rig.daemon.shutdown().await.unwrap();
}

struct FixedGitHubClock;
impl foreman_github::Clock for FixedGitHubClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(BOOT_NOW, 0).unwrap()
    }
}

#[tokio::test]
async fn catchup_reads_leave_the_quota_reserve_to_webhooks() {
    let gh = MockGh::start().await;
    let http = GitHubClient::builder()
        .api_base_url(gh.0.uri())
        .graphql_url(format!("{}/graphql", gh.0.uri()))
        .clock(Arc::new(FixedGitHubClock))
        .build()
        .unwrap();
    let token = SecretString::from("fixture");
    let reset = QUOTA_RESET.to_string();
    let headers = [
        ("x-ratelimit-limit", "5000"),
        ("x-ratelimit-remaining", "500"),
        ("x-ratelimit-reset", &reset),
    ];
    let headers = headers
        .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
        .into_iter()
        .collect();
    for bucket in [RateLimitBucket::Core, RateLimitBucket::Graphql] {
        let scope = AuthScope::from_token(&token);
        http.governor()
            .record_response_headers(&scope, bucket, &headers);
    }
    let client = Arc::new(GitHubDeltaClient::new(Arc::new(http), token));

    let slug = RepoSlug::parse("acme/app").unwrap();
    let sha = "c".repeat(40);
    let refusals = [
        client.fetch_issues_delta(&slug, None, None).await.err(),
        client
            .fetch_pulls_delta(&slug, "all", None, None)
            .await
            .err(),
        client.fetch_pull_merge_states(&slug).await.err(),
        client.fetch_default_branch_sha(&slug, "main").await.err(),
        client.fetch_issue_relations(&slug, &[1]).await.err(),
        client.fetch_pull_files(&slug, 1).await.err(),
        client
            .fetch_default_branch_commits(&slug, "main", 5)
            .await
            .err(),
        client.fetch_workflow_files(&slug, &sha).await.err(),
        client.fetch_pull_checks(&slug, &sha).await.err(),
        client.fetch_pull_reviews(&slug, 1).await.err(),
        client.fetch_repo_config(&slug, "main", None).await.err(),
    ];
    for (read, refusal) in refusals.iter().enumerate() {
        assert!(
            matches!(
                refusal,
                Some(ForemandError::GitHub(GitHubError::RateLimited {
                    priority: Priority::Background,
                    ..
                }))
            ),
            "read {read}: {refusal:?}"
        );
    }
    assert!(gh.0.received_requests().await.unwrap().is_empty());

    let tmp = TempDir::new().unwrap();
    let remote = TestGitRemote::create();
    let daemon = start_ingress_test(&tmp, client).await;
    register_acme(&daemon, &remote, &remote.new_main_sha, None).await;
    let (head, base) = (&remote.clean_head, &remote.base_sha);
    seed_open_pull(&daemon, 20, head, base, None).await;
    let commit = format!("/repos/acme/app/commits/{head}");
    let run = json!({ "id": 7, "name": "CI", "status": "completed", "conclusion": "success" });
    gh.get(
        &format!("{commit}/check-runs"),
        json!({ "check_runs": [run] }),
    )
    .await;
    gh.get(&format!("{commit}/status"), json!({ "statuses": [] }))
        .await;
    gh.get(
        "/repos/acme/app/contents/.github/foreman.yml",
        json!({
            "sha": "e".repeat(40), "encoding": "base64",
            "content": base64::engine::general_purpose::STANDARD.encode(TEST_CFG_YAML),
        }),
    )
    .await;
    gh.get(
        "/repos/acme/app/pulls/21/files",
        json!([{ "filename": "clean.txt", "status": "modified" }]),
    )
    .await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let suite = json!({
        "action": "completed", "repository": {"full_name": "acme/app"},
        "check_suite": {"head_sha": head, "pull_requests": [{"number": 20}]}
    });
    wh.ok("check_suite", "suite", suite).await;
    let checks = get_pull(&daemon, 20).await.checks_json;
    assert!(checks.contains("CI"), "{checks}");
    let push = json!({
        "repository": {"full_name": "acme/app"},
        "ref": "refs/heads/main", "after": remote.new_main_sha,
    });
    wh.ok("push", "push", push).await;
    let opened = pr_ev("opened", 21, (head, base), "pr-21", false);
    wh.ok("pull_request", "pull", opened).await;
    let store = &daemon.core().store;
    let repo = store.get_repo("acme/app").await.unwrap().unwrap();
    assert_eq!(repo.config_yaml.as_deref(), Some(TEST_CFG_YAML));
    let files = store.list_pr_files_for_repo("acme/app").await.unwrap();
    assert_eq!(files[&21].files, ["clean.txt"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_deliveries_and_syncs_are_recovered_on_a_backoff_while_webhooks_arrive() {
    const LONG: &[u32] = &[15, 45, 105, 225, 810];
    const SHORT: &[u32] = &[15, 600];
    enum Fault {
        Read(&'static str),
        Store(&'static str, &'static str),
    }
    use Fault::{Read, Store};
    let refuse_watch_state = "CREATE TRIGGER refuse BEFORE INSERT ON repo_watch_state
         BEGIN SELECT RAISE(ABORT, 'injected'); END";
    let refuse_claim = "CREATE TRIGGER refuse BEFORE INSERT ON webhook_deliveries
         BEGIN SELECT RAISE(ABORT, 'injected'); END";
    let allow = "DROP TRIGGER refuse";
    let remote = Arc::new(TestGitRemote::create());
    for (event, fault, status, attempts) in [
        ("pull_request", Read("files"), 200, LONG),
        ("check_suite", Read("checks"), 200, LONG),
        ("pull_request", Store(refuse_watch_state, allow), 500, SHORT),
        ("pull_request", Store(refuse_claim, allow), 503, SHORT),
        (
            "pull_request",
            Store(
                "ALTER TABLE repos RENAME TO hidden_repos",
                "ALTER TABLE hidden_repos RENAME TO repos",
            ),
            503,
            SHORT,
        ),
        ("pull_request", Read("files panic"), 500, LONG),
        ("sync", Read("merge states"), 200, LONG),
        ("sync", Read("checks"), 200, LONG),
    ] {
        let rig = CatchupRig::start_on(&remote).await;
        let (head, base) = (&rig.remote.clean_head, &rig.remote.base_sha);
        seed_open_pull(&rig.daemon, 20, head, base, Some("clean.txt")).await;
        let known_checks = r#"[{"name":"status","state":"SUCCESS"}]"#;
        rig.execute(format!("UPDATE pulls SET checks_json = '{known_checks}'"))
            .await;
        match fault {
            Read(read) => rig.delta.fail_read(Some(read)),
            Store(refuse, _) => rig.execute(refuse).await,
        }
        let case = match fault {
            Read(name) | Store(name, _) => format!("{event}: {name}"),
        };
        match event {
            "sync" => {
                rig.advance(60);
                assert_eq!(rig.tick().await, ["acme/app"], "{case}");
            }
            "check_suite" => {
                let suite = json!({
                    "action": "completed", "repository": {"full_name": "acme/app"},
                    "check_suite": {"head_sha": head, "pull_requests": [{"number": 20}]}
                });
                assert_eq!(rig.deliver(event, &suite).await.0, status, "{case}");
            }
            _ => {
                let opened = pr_ev("opened", 21, (head, base), "pr-clean", false);
                assert_eq!(rig.deliver(event, &opened).await.0, status, "{case}");
            }
        }
        if let Store(_, allow) = fault {
            rig.execute(allow).await;
        }
        let checks = get_pull(&rig.daemon, 20).await.checks_json;
        assert_eq!(checks, known_checks, "{case}");
        let mut synced_at = Vec::new();
        for elapsed in (15..=810_u32).step_by(15) {
            rig.advance(15);
            rig.unrelated_webhook().await;
            if synced_at.len() == 3 {
                rig.delta.fail_read(None);
            }
            if !rig.tick().await.is_empty() {
                synced_at.push(elapsed);
            }
        }
        assert_eq!(synced_at, attempts, "{case}");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_slow_sync_holds_up_no_other_repository_and_settles_no_later_failure() {
    let rig = CatchupRig::start().await;
    let (entered, release) = rig.delta.gate("acme/app");
    let _ = rig.delta.take_calls();
    rig.advance(60);
    let mut slow = Box::pin(rig.tick());
    tokio::select! {
        _ = &mut slow => panic!("the sync did not wait for GitHub"),
        started = entered => started.unwrap(),
    }
    let other = make_repo("acme/other");
    rig.daemon.core().store.upsert_repo(other).await.unwrap();
    rig.advance(60);
    assert_eq!(rig.tick().await, ["acme/other"]);

    rig.delta.fail_read(Some("files"));
    let shas = (&*rig.remote.clean_head, &*rig.remote.base_sha);
    let opened = pr_ev("opened", 20, shas, "pr-clean", false);
    assert_eq!(rig.deliver("pull_request", &opened).await.0, 200);
    rig.delta.fail_read(None);
    release.send(Ok(Vec::new())).unwrap();
    assert_eq!(slow.await, ["acme/app"]);
    assert_eq!(rig.delta.take_calls(), ["acme/app", "acme/other"]);

    for expected in [&["acme/app"][..], &[]] {
        rig.advance(15);
        rig.unrelated_webhook().await;
        assert_eq!(rig.tick().await, expected);
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovery_and_restart_finish_cut_short_work_when_github_shows_no_change() {
    let remote = Arc::new(TestGitRemote::create());
    for restart in [false, true] {
        let mut rig = CatchupRig::start_on(&remote).await;
        let (base, conflicting) = (&rig.remote.base_sha, &rig.remote.conflict_head);
        seed_open_pull(&rig.daemon, 21, conflicting, base, Some("shared.txt")).await;
        let (lane, _) = seed_parked_lane(&rig.daemon, "acme/app", 20, 20).await;
        let store = &rig.daemon.core().store;
        for pull in [
            PullRecord {
                state: "merged".into(),
                ..make_pull("acme/app", 20, &rig.remote.clean_head, base)
            },
            PullRecord {
                mergeable_local: MergeableLocal::Clean,
                ..get_pull(&rig.daemon, 21).await
            },
        ] {
            store.upsert_pull(pull).await.unwrap();
        }

        store
            .upsert_issue(make_issue("acme/app", 1, "open"))
            .await
            .unwrap();
        let relation = make_relation(1, 2, IssueRelationKind::SubIssue);
        store
            .upsert_issue_relation("acme/app", relation)
            .await
            .unwrap();
        rig.delta
            .set_files("acme/app", 21, &["shared.txt", "missed.txt"]);
        let reread = async |daemon: &ForemandDaemon| {
            let store = &daemon.core().store;
            let files = store.list_pr_files_for_repo("acme/app").await.unwrap();
            let relations = store.list_issue_relations("acme/app", None).await.unwrap();
            (files[&21].files.len() == 2, relations.is_empty())
        };
        let shas = (&**conflicting, &**base);
        let mut backport = pr_ev("opened", 22, shas, "pr-conflict", false);
        backport["pull_request"]["base"]["ref"] = json!("release/1");
        assert_eq!(rig.deliver("pull_request", &backport).await.0, 200);

        rig.advance(60);
        assert_eq!(rig.tick().await, ["acme/app"]);
        assert_eq!(lane_state(&rig.daemon, &lane).await, LaneState::ParkedArmed);
        let unchecked = get_pull(&rig.daemon, 21).await.mergeable_local;
        assert_eq!(unchecked, MergeableLocal::Clean, "an ordinary sync");
        assert_eq!(reread(&rig.daemon).await, (false, false));

        if restart {
            rig = rig.restart().await;
        } else {
            rig.delta.fail_read(Some("config"));
            rig.push_default(&rig.remote.new_main_sha).await;
            rig.delta.fail_read(None);
            rig.advance(15);
            assert_eq!(rig.tick().await, ["acme/app"]);
        }
        let state = lane_state(&rig.daemon, &lane).await;
        assert_eq!(state, LaneState::Merged, "restart: {restart}");
        assert_eq!(
            reread(&rig.daemon).await,
            (true, true),
            "restart: {restart}"
        );
        let backport = get_pull(&rig.daemon, 22).await.mergeable_local;
        assert_eq!(backport, MergeableLocal::Unknown, "restart: {restart}");
        let checked = get_pull(&rig.daemon, 21).await.mergeable_local;
        assert_eq!(checked, MergeableLocal::Conflicting, "restart: {restart}");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_sync_that_cannot_settle_a_lane_is_repeated_on_the_backoff() {
    let remote = Arc::new(TestGitRemote::create());
    for (refused, merges) in [("UPDATE ON lanes", true), ("INSERT ON notices", false)] {
        let rig = CatchupRig::start_on(&remote).await;
        let (base, conflicting) = (&rig.remote.base_sha, &rig.remote.conflict_head);
        seed_open_pull(&rig.daemon, 20, conflicting, base, Some("shared.txt")).await;
        let (lane, _) = seed_parked_lane(&rig.daemon, "acme/app", 20, 20).await;
        let settled = async || {
            let store = &rig.daemon.core().store;
            let notices = store.list_notices(Some("acme/app"), false).await.unwrap();
            let state = lane_state(&rig.daemon, &lane).await;
            (state == LaneState::Merged, notices.len())
        };
        if merges {
            let merged = watch_delta_pull(20, "merged", conflicting, vec![20]);
            rig.delta.0.lock().unwrap().pulls = Some(vec![merged]);
        }
        let refuse = format!(
            "CREATE TRIGGER refuse BEFORE {refused} BEGIN SELECT RAISE(ABORT, 'injected'); END"
        );
        rig.execute(refuse).await;
        rig.advance(60);
        assert_eq!(rig.tick().await, ["acme/app"]);
        assert_eq!(settled().await, (false, 0), "{refused}");

        rig.execute("DROP TRIGGER refuse").await;
        for expected in [&["acme/app"][..], &[]] {
            rig.advance(15);
            rig.unrelated_webhook().await;
            assert_eq!(rig.tick().await, expected, "{refused}");
        }
        assert_eq!(settled().await, (merges, usize::from(!merges)), "{refused}");
        rig.daemon.shutdown().await.unwrap();
    }
}

fn changed_issue(number: u64, updated_at: i64) -> DeltaIssue {
    let issue = make_issue("acme/app", number, "open");
    DeltaIssue {
        number,
        state: issue.state,
        title: issue.title,
        body: issue.body,
        labels: issue.labels,
        milestone: issue.milestone,
        issue_type: issue.issue_type,
        updated_at,
    }
}

impl CatchupRig {
    async fn seed_relations(&self) {
        let store = &self.daemon.core().store;
        for number in [1, 2] {
            let issue = make_issue("acme/app", number, "open");
            store.upsert_issue(issue).await.unwrap();
        }
        let closed = make_issue("acme/app", 3, "closed");
        store.upsert_issue(closed).await.unwrap();
        let relations = [
            make_relation(1, 11, IssueRelationKind::SubIssue),
            make_relation(1, 12, IssueRelationKind::BlockedBy),
            make_relation(2, 21, IssueRelationKind::SubIssue),
            make_relation(2, 22, IssueRelationKind::BlockedBy),
        ];
        store
            .replace_issue_relations("acme/app", relations.to_vec())
            .await
            .unwrap();
    }

    /// Syncs a minute later, when GitHub returns `issues` and then `answer`. Returns the issues
    /// whose relations each read asked for.
    async fn sync_relations(
        &self,
        issues: Vec<DeltaIssue>,
        answer: HydratedRelations,
    ) -> Vec<Vec<u64>> {
        self.advance(60);
        let (_entered, finish) = self.delta.gate("acme/app");
        assert!(finish.send(Ok(issues)).is_ok());
        {
            let mut delta = self.delta.0.lock().unwrap();
            delta.relations = Some(answer);
            delta.relation_requests.clear();
        }
        assert_eq!(self.tick().await, ["acme/app"]);
        std::mem::take(&mut self.delta.0.lock().unwrap().relation_requests)
    }

    /// Parents or blocked issues with their children or blockers, sub-issues first.
    async fn relation_edges(&self) -> Vec<(u64, u64)> {
        let store = &self.daemon.core().store;
        let mut edges = Vec::new();
        for kind in [IssueRelationKind::SubIssue, IssueRelationKind::BlockedBy] {
            let stored = store.list_issue_relations("acme/app", Some(kind)).await;
            let stored = stored.unwrap().into_iter();
            edges.extend(stored.map(|r| (r.parent_or_blocked, r.child_or_blocker)));
        }
        edges
    }
}

#[tokio::test]
async fn a_sync_reads_relations_of_changed_open_issues_until_a_repair_is_due() {
    let rig = CatchupRig::start().await;
    rig.seed_relations().await;
    let none = || HydratedRelations::complete(Vec::new());
    let old = BOOT_NOW - 10_000;

    let unchanged = rig.sync_relations(vec![changed_issue(2, old)], none());
    assert!(unchanged.await.is_empty());
    let closed = DeltaIssue {
        state: "closed".into(),
        ..changed_issue(3, BOOT_NOW + 100)
    };
    assert!(rig.sync_relations(vec![closed], none()).await.is_empty());
    assert_eq!(rig.relation_edges().await.len(), 4);

    let page = vec![changed_issue(1, BOOT_NOW + 170), changed_issue(2, old)];
    assert_eq!(rig.sync_relations(page, none()).await, [[1]]);
    assert_eq!(rig.relation_edges().await, [(2, 21), (2, 22)]);

    let opened = vec![changed_issue(4, BOOT_NOW + 230)];
    let blocker = make_relation(4, 2, IssueRelationKind::BlockedBy);
    let answer = HydratedRelations::complete(vec![blocker]);
    assert_eq!(rig.sync_relations(opened, answer.clone()).await, [[4]]);
    assert_eq!(rig.relation_edges().await, [(2, 21), (2, 22), (4, 2)]);

    assert_eq!(rig.sync_relations(Vec::new(), answer).await, [[1, 2, 4]]);
    assert_eq!(rig.relation_edges().await, [(4, 2)], "a missed deletion");
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_issue_first_stored_from_an_old_version_has_its_relations_read() {
    let rig = CatchupRig::start().await;
    rig.seed_relations().await;
    let store = &rig.daemon.core().store;
    let old = rig.repo().await.last_sync_at.unwrap() - 120;
    for number in [1, 2, 5] {
        let issue = IssueRecord {
            updated_at: if number == 5 { old - 1 } else { old },
            ..make_issue("acme/app", number, "open")
        };
        store.upsert_issue(issue).await.unwrap();
    }
    let blocker = make_relation(4, 2, IssueRelationKind::BlockedBy);
    let answer = HydratedRelations::complete(vec![blocker]);
    let page = [4, 1, 2, 5].map(|number| changed_issue(number, old));
    let read = rig.sync_relations(page.to_vec(), answer).await;
    assert_eq!(read, [[4, 5]], "a new issue and a missed version");
    assert!(store.get_issue("acme/app", 4).await.unwrap().is_some());
    let edges = [(1, 11), (2, 21), (1, 12), (2, 22), (4, 2)];
    assert_eq!(rig.relation_edges().await, edges);
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn issues_that_close_or_open_during_a_relation_read_are_judged_when_it_is_stored() {
    let incoming = make_relation(2, 1, IssueRelationKind::SubIssue);
    let cleared = [(2, 1), (2, 21), (2, 22)];
    let added = [(1, 15), (2, 1), (2, 21), (2, 22)];
    let reread = [(1, 11), (2, 1), (2, 21), (1, 13), (2, 22)];
    let opened = [(2, 1), (2, 21), (2, 22), (4, 2)];
    for (case, during, requested, expected) in [
        ("closed", None, &[2][..], &cleared[..]),
        ("closed, then given a sub-issue", None, &[2], &added),
        ("reopened", Some((1, "open")), &[2, 1], &reread),
        ("another opened", Some((4, "open")), &[2, 4], &opened),
        ("the requested one closed", Some((2, "closed")), &[2], &[]),
    ] {
        for repair in [false, true] {
            let case = format!("{case}, repair: {repair}");
            let rig = CatchupRig::start().await;
            rig.seed_relations().await;
            let store = &rig.daemon.core().store;
            store
                .upsert_issue_relation("acme/app", incoming)
                .await
                .unwrap();
            if repair {
                rig.advance(300);
            }
            let (entered, started) = oneshot::channel();
            let (release, released) = oneshot::channel();
            {
                let mut delta = rig.delta.0.lock().unwrap();
                delta.relations_gate = Some((entered, released));
                let follow_up = HydratedRelations::complete(vec![
                    make_relation(1, 11, IssueRelationKind::SubIssue),
                    make_relation(1, 13, IssueRelationKind::BlockedBy),
                    make_relation(4, 2, IssueRelationKind::BlockedBy),
                ]);
                delta.follow_up_relations.push_back(follow_up);
            }
            let closed = DeltaIssue {
                state: "closed".into(),
                ..changed_issue(1, BOOT_NOW + 350)
            };
            let issues = vec![closed, changed_issue(2, BOOT_NOW + 350)];
            let answer = HydratedRelations::complete(vec![
                incoming,
                make_relation(2, 21, IssueRelationKind::SubIssue),
                make_relation(2, 22, IssueRelationKind::BlockedBy),
            ]);
            let mut sync = Box::pin(rig.sync_relations(issues, answer.clone()));
            tokio::select! {
                _ = &mut sync => panic!("the sync did not wait for GitHub"),
                started = started => started.unwrap(),
            }
            if let Some((number, state)) = during {
                let issue = make_issue("acme/app", number, state);
                store.upsert_issue(issue).await.unwrap();
            } else if expected == added {
                let child = make_relation(1, 15, IssueRelationKind::SubIssue);
                store
                    .upsert_issue_relation("acme/app", child)
                    .await
                    .unwrap();
            }
            release.send(()).unwrap();
            let requested: Vec<_> = requested.iter().map(|&issue| vec![issue]).collect();
            assert_eq!(sync.await, requested, "{case}");
            assert_eq!(rig.relation_edges().await, expected, "{case}");
            let stored = rig.daemon.core().relation_completeness("acme/app");
            assert!(stored.is_fully_complete(), "{case}");
            let next = rig.sync_relations(Vec::new(), answer).await;
            assert!(next.is_empty(), "{case}: {next:?}");
            rig.daemon.shutdown().await.unwrap();
        }
    }

    let rig = CatchupRig::start().await;
    rig.seed_relations().await;
    let closed = DeltaIssue {
        state: "closed".into(),
        ..changed_issue(1, BOOT_NOW + 50)
    };
    let none = HydratedRelations::complete(Vec::new());
    let read = rig.sync_relations(vec![closed], none).await;
    assert!(read.is_empty(), "no open issue changed");
    assert_eq!(rig.relation_edges().await, [(2, 21), (2, 22)]);
    rig.daemon.shutdown().await.unwrap();
}

enum DuringRead {
    Issue(u64, &'static str),
    SubIssueAdded(u64, u64),
    Failure,
}

#[tokio::test]
async fn relations_are_complete_only_once_every_read_of_a_sync_covers_the_open_issues() {
    use DuringRead::{Failure, Issue, SubIssueAdded};
    let complete = || HydratedRelations::complete(Vec::new());
    let partial = |issue| {
        let fetched = [(issue, IssueRelationKind::SubIssue)].into();
        HydratedRelations::partial(Vec::new(), fetched)
    };
    let opens = || vec![Issue(4, "open")];
    let all = RelationCompleteness::complete();
    let none = RelationCompleteness::default();
    let only_sub_issues = RelationCompleteness {
        sub_issues_complete: true,
        ..none
    };
    for (case, answers, during, requested, expected) in [
        (
            "issues open during two reads",
            [complete(), complete()],
            vec![opens(), vec![Issue(5, "open")]],
            vec![2, 4, 5],
            all,
        ),
        (
            "issues open during every read",
            [complete(), complete()],
            vec![opens(), vec![Issue(5, "open")], vec![Issue(6, "open")]],
            vec![2, 4, 5],
            none,
        ),
        (
            "an issue already read closes and reopens",
            [complete(), complete()],
            vec![
                vec![Issue(4, "open"), Issue(2, "closed")],
                vec![Issue(2, "open")],
            ],
            vec![2, 4],
            none,
        ),
        (
            "an unchanged issue closes and reopens",
            [complete(), complete()],
            vec![
                vec![Issue(4, "open"), Issue(1, "closed")],
                vec![Issue(1, "open")],
            ],
            vec![2, 4, 1],
            all,
        ),
        (
            "the first answer is partial",
            [partial(2), complete()],
            vec![opens()],
            vec![2, 4],
            only_sub_issues,
        ),
        (
            "the follow-up answer is partial",
            [complete(), partial(4)],
            vec![opens()],
            vec![2, 4],
            only_sub_issues,
        ),
        (
            "a webhook arrives during the follow-up",
            [complete(), complete()],
            vec![opens(), vec![SubIssueAdded(4, 15)]],
            vec![2, 4],
            all,
        ),
        (
            "the follow-up fails",
            [complete(), complete()],
            vec![opens(), vec![Failure]],
            vec![2, 4],
            none,
        ),
    ] {
        let rig = CatchupRig::start().await;
        rig.seed_relations().await;
        let store = &rig.daemon.core().store;
        let gate = || {
            let (entered, started) = oneshot::channel();
            let (release, released) = oneshot::channel();
            rig.delta.0.lock().unwrap().relations_gate = Some((entered, released));
            (started, release)
        };
        let [first, follow_up] = answers;
        rig.delta.0.lock().unwrap().follow_up_relations = [follow_up].into();
        let mut read = Some(gate());
        let changed = vec![changed_issue(2, BOOT_NOW + 50)];
        let mut sync = Box::pin(rig.sync_relations(changed, first));
        let last = during.len() - 1;
        for (index, events) in during.into_iter().enumerate() {
            let (started, release) = read.take().unwrap();
            tokio::select! {
                reads = &mut sync => panic!("{case}: the sync ended after reading {reads:?}"),
                started = started => started.unwrap(),
            }
            let known = rig.daemon.core().relation_completeness("acme/app");
            assert_eq!(
                known,
                if index == 0 { all } else { none },
                "{case}: read {index}"
            );
            for event in events {
                match event {
                    Issue(number, state) => {
                        let issue = make_issue("acme/app", number, state);
                        store.upsert_issue(issue).await.unwrap();
                    }
                    SubIssueAdded(parent, child) => {
                        let event = json!({
                            "action": "sub_issue_added",
                            "repository": {"full_name": "acme/app"},
                            "parent_issue": {"number": parent}, "sub_issue": {"number": child}
                        });
                        assert_eq!(rig.deliver("sub_issues", &event).await.0, 200, "{case}");
                    }
                    Failure => rig.delta.fail_read(Some("relations")),
                }
            }
            if index < last {
                read = Some(gate());
            }
            release.send(()).unwrap();
        }
        let requested: Vec<_> = requested.into_iter().map(|issue| vec![issue]).collect();
        assert_eq!(sync.await, requested, "{case}");
        let stored = rig.daemon.core().relation_completeness("acme/app");
        assert_eq!(stored, expected, "{case}");
        let webhook_edge = rig.relation_edges().await.contains(&(4, 15));
        assert_eq!(webhook_edge, case.starts_with("a webhook"), "{case}");

        rig.delta.fail_read(None);
        let next = rig.sync_relations(Vec::new(), complete()).await;
        assert_eq!(next.is_empty(), expected.is_fully_complete(), "{case}");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn goal_scoped_reads_wait_while_a_sync_reads_the_relations_of_opened_issues() {
    for fails in [false, true] {
        let rig = CatchupRig::start().await;
        rig.seed_relations().await;
        let gate = || {
            let (entered, started) = oneshot::channel();
            let (release, released) = oneshot::channel();
            rig.delta.0.lock().unwrap().relations_gate = Some((entered, released));
            (started, release)
        };
        let (started, release) = gate();
        let changed = vec![changed_issue(2, BOOT_NOW + 50)];
        let answer = HydratedRelations::complete(Vec::new());
        let mut sync = Box::pin(rig.sync_relations(changed, answer));
        tokio::select! {
            _ = &mut sync => panic!("the sync did not wait for GitHub"),
            started = started => started.unwrap(),
        }
        let opened = make_issue("acme/app", 4, "open");
        let store = &rig.daemon.core().store;
        store.upsert_issue(opened).await.unwrap();
        let (started, follow_up) = gate();
        release.send(()).unwrap();
        tokio::select! {
            _ = &mut sync => panic!("the sync did not read the opened issue"),
            started = started => started.unwrap(),
        }

        let sock = &rig.daemon.socket_path().to_owned();
        let scoped = json!({"repo": "ACME/App", "goal": {"version": 1, "select": {"issue": 4}}});
        let plan = async {
            if fails {
                let refused = rpc_err(sock, "plan", scoped).await;
                assert_eq!(refused.code, foreman_protocol::ERR_INVALID_PARAMS);
            } else {
                rpc_ok(sock, "plan", scoped).await;
            }
        };
        tokio::pin!(plan);
        tokio::select! {
            biased;
            () = &mut plan => panic!("the plan ran during the read, fails: {fails}"),
            _ = rpc_ok(sock, "plan", json!({"repo": "acme/app"})) => {}
        }
        assert_still_pending(&rig.daemon, &mut plan).await;
        if fails {
            rig.delta.fail_read(Some("relations"));
        }
        follow_up.send(()).unwrap();
        assert_eq!(sync.await, [[2], [4]]);
        plan.await;
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn relations_that_github_did_not_return_in_full_are_kept_until_a_repair_reads_them() {
    let rig = CatchupRig::start().await;
    rig.seed_relations().await;
    let completeness = || rig.daemon.core().relation_completeness("acme/app");

    let truncated = make_relation(1, 13, IssueRelationKind::BlockedBy);
    let fetched = [(1, IssueRelationKind::SubIssue)].into();
    let answer = HydratedRelations::partial(vec![truncated], fetched);
    let changed = vec![changed_issue(1, BOOT_NOW + 50)];
    assert_eq!(rig.sync_relations(changed, answer).await, [[1]]);
    assert_eq!(rig.relation_edges().await, [(2, 21), (1, 12), (2, 22)]);
    assert!(completeness().sub_issues_complete && !completeness().blocked_by_complete);

    let fetched = [
        (1, IssueRelationKind::SubIssue),
        (2, IssueRelationKind::SubIssue),
        (1, IssueRelationKind::BlockedBy),
    ];
    let answer = HydratedRelations::partial(Vec::new(), fetched.into());
    let changed = vec![changed_issue(1, BOOT_NOW + 110)];
    assert_eq!(rig.sync_relations(changed, answer).await, [[1, 2]]);
    assert_eq!(rig.relation_edges().await, [(2, 22)]);
    assert!(!completeness().blocked_by_complete);

    let answer = HydratedRelations::complete(Vec::new());
    assert_eq!(rig.sync_relations(Vec::new(), answer).await, [[1, 2]]);
    assert!(rig.relation_edges().await.is_empty());
    assert!(completeness().is_fully_complete());
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_relation_webhook_wins_over_an_older_read_still_in_flight() {
    for (repair, requested) in [(false, vec![1]), (true, vec![1, 2])] {
        let rig = CatchupRig::start().await;
        rig.seed_relations().await;
        if repair {
            rig.advance(300);
        }
        let (entered, started) = oneshot::channel();
        let (release, released) = oneshot::channel();
        rig.delta.0.lock().unwrap().relations_gate = Some((entered, released));
        let answer = HydratedRelations::complete(vec![
            make_relation(1, 11, IssueRelationKind::SubIssue),
            make_relation(1, 14, IssueRelationKind::SubIssue),
            make_relation(2, 21, IssueRelationKind::SubIssue),
            make_relation(2, 22, IssueRelationKind::BlockedBy),
        ]);
        let changed = vec![changed_issue(1, BOOT_NOW + 400)];
        let mut sync = Box::pin(rig.sync_relations(changed, answer));
        tokio::select! {
            _ = &mut sync => panic!("the sync did not wait for GitHub"),
            started = started => started.unwrap(),
        }
        for (action, child) in [("sub_issue_removed", 11), ("sub_issue_added", 15)] {
            let event = json!({
                "action": action, "repository": {"full_name": "acme/app"},
                "parent_issue": {"number": 1}, "sub_issue": {"number": child}
            });
            assert_eq!(rig.deliver("sub_issues", &event).await.0, 200);
        }
        release.send(()).unwrap();
        assert_eq!(sync.await, [requested]);
        let edges = [(1, 14), (1, 15), (2, 21), (2, 22)];
        assert_eq!(rig.relation_edges().await, edges, "repair: {repair}");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_recovery_checks_a_new_pull_against_a_push_that_landed_during_it() {
    let rig = CatchupRig::start().await;
    let known = &rig.remote.new_main_sha;
    rig.delta.0.lock().unwrap().main_head = Some(known.clone());
    rig.delta.fail_read(Some("config"));
    rig.push_default(known).await;
    rig.delta.fail_read(None);
    rig.advance(15);

    let (entered, started) = oneshot::channel();
    let (release, released) = oneshot::channel();
    rig.delta.0.lock().unwrap().pulls_gate = Some((entered, released));
    let mut recovery = Box::pin(rig.tick());
    tokio::select! {
        _ = &mut recovery => panic!("the sync did not wait for GitHub"),
        started = started => started.unwrap(),
    }
    let pushed = rig.remote.push_main("clean.txt", "conflicts with pr-clean");
    assert_eq!(rig.push_default(&pushed).await["default_sha"], *pushed);
    rig.delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
        base_sha: known.clone(),
        base_ref: "main".into(),
        ..watch_delta_pull(20, "open", &rig.remote.clean_head, vec![])
    }]);
    release.send(()).unwrap();
    assert_eq!(recovery.await, ["acme/app"]);

    let checked = get_pull(&rig.daemon, 20).await.mergeable_local;
    assert_eq!(checked, MergeableLocal::Conflicting);
    rig.advance(15);
    rig.unrelated_webhook().await;
    assert!(rig.tick().await.is_empty(), "the recovery was settled");
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_conflict_check_owes_a_recovery_only_if_the_default_branch_moved_under_it() {
    let remote = Arc::new(TestGitRemote::create());
    for (branch_moved, recovered, mergeable) in [
        (true, &["acme/app"][..], MergeableLocal::Conflicting),
        (false, &[], MergeableLocal::Unknown),
    ] {
        let rig = CatchupRig::start_on(&remote).await;
        let (clean, conflicting) = (&rig.remote.clean_head, &rig.remote.conflict_head);
        let base = &rig.remote.base_sha;
        seed_open_pull(&rig.daemon, 20, conflicting, base, None).await;
        let (head, current) = if branch_moved {
            (conflicting, &rig.remote.new_main_sha)
        } else {
            (clean, base)
        };
        rig.daemon
            .core()
            .update_repo_default_sha("acme/app", current)
            .await
            .unwrap();
        let context = rig.daemon.sync_context().unwrap();
        let candidates = vec![ConflictCandidate::new(20, head.clone())];
        let applied = context
            .run_conflict_check_for_candidates("acme/app", base, candidates)
            .await
            .unwrap();
        assert!(applied.is_empty(), "branch moved: {branch_moved}");

        rig.advance(15);
        rig.unrelated_webhook().await;
        assert_eq!(rig.tick().await, recovered);
        let stored = get_pull(&rig.daemon, 20).await.mergeable_local;
        assert_eq!(stored, mergeable, "branch moved: {branch_moved}");
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_commit_missing_from_the_mirror_owes_a_recovery_but_a_missing_mirror_does_not() {
    let remote = Arc::new(TestGitRemote::create());
    for (remote_url, recovered) in [(true, &["acme/app"][..]), (false, &[])] {
        let rig = CatchupRig::start_on(&remote).await;
        if !remote_url {
            rig.execute("UPDATE repos SET checkout_path = NULL").await;
            let mirrors = &rig.daemon.core().config.mirrors_root;
            fs::remove_dir_all(mirrors.join("mirrors/acme/app.git")).unwrap();
        }
        let absent = "d".repeat(40);
        let shas = (&*absent, &*rig.remote.base_sha);
        let opened = pr_ev("opened", 20, shas, "pr-absent", false);
        assert_eq!(rig.deliver("pull_request", &opened).await.0, 200);
        rig.advance(15);
        rig.unrelated_webhook().await;
        assert_eq!(rig.tick().await, recovered);
        rig.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_default_branch_push_applies_or_removes_the_configuration_at_once() {
    const NEXT: &str = "contract: 2\nareas: [docs]\n";
    let blob = |digit: &str| digit.repeat(40);
    let rig = CatchupRig::start().await;
    let head = rig.remote.new_main_sha.clone();
    let on_github = |file| rig.delta.0.lock().unwrap().config = Some(file);
    let stored = async || {
        let repo = rig.repo().await;
        repo.config_yaml.zip(repo.config_sha)
    };

    on_github(None);
    rig.push_default(&head).await;
    let registered = rig.repo().await;
    assert_eq!(registered.config_yaml.as_deref(), Some(TEST_CFG_YAML));

    on_github(Some((NEXT, blob("1"))));
    assert_eq!(rig.push_default(&head).await["skipped"], "no_op_same_sha");
    let first = Some((NEXT.to_owned(), blob("1")));
    assert_eq!(stored().await, first);

    on_github(Some((TEST_CFG_YAML, blob("2"))));
    rig.delta.fail_read(Some("config"));
    rig.push_default(&head).await;
    assert_eq!(stored().await, first, "a failed read changes nothing");
    rig.delta.fail_read(None);
    rig.advance(15);
    assert_eq!(rig.tick().await, ["acme/app"]);
    let second = Some((TEST_CFG_YAML.to_owned(), blob("2")));
    assert_eq!(stored().await, second);

    on_github(None);
    rig.push_default(&head).await;
    let repo = rig.repo().await;
    assert_eq!((repo.config_yaml, repo.config_sha), (None, None));

    on_github(Some((NEXT, blob("1"))));
    let moved = rig.remote.push_main("other.txt", "next");
    assert_eq!(rig.push_default(&moved).await["default_sha"], *moved);
    assert_eq!(stored().await, first);

    on_github(None);
    for (failing, expected) in [
        (Some("config"), first.clone()),
        (Some("default branch"), first),
        (None, None),
    ] {
        rig.delta.fail_read(failing);
        rig.advance(300);
        assert_eq!(rig.tick().await, ["acme/app"]);
        assert_eq!(
            stored().await,
            expected,
            "a sweep that cannot read {failing:?}"
        );
    }
    rig.daemon.shutdown().await.unwrap();
}

fn check_run(name: &str, state: &str) -> DeltaCheckRun {
    DeltaCheckRun {
        name: name.into(),
        state: state.into(),
        issuer: None,
        id: None,
        app_id: None,
    }
}

#[tokio::test]
async fn a_configuration_restored_during_a_sync_that_saw_it_deleted_stays() {
    let rig = CatchupRig::start().await;
    let file = (TEST_CFG_YAML, "1".repeat(40));
    let on_github = |file| rig.delta.0.lock().unwrap().config = Some(file);
    on_github(Some(file.clone()));
    let head = rig.remote.new_main_sha.clone();
    rig.push_default(&head).await;

    on_github(None);
    let (entered, started) = oneshot::channel();
    let (release, released) = oneshot::channel();
    rig.delta.0.lock().unwrap().pulls_gate = Some((entered, released));
    rig.advance(60);
    let mut sync = Box::pin(rig.tick());
    tokio::select! {
        _ = &mut sync => panic!("the sync did not wait for GitHub"),
        started = started => started.unwrap(),
    }
    on_github(Some(file.clone()));
    rig.push_default(&head).await;
    release.send(()).unwrap();
    assert_eq!(sync.await, ["acme/app"]);

    let repo = rig.repo().await;
    let stored = repo.config_yaml.as_deref().zip(repo.config_sha);
    assert_eq!(stored, Some(file));
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_missing_configuration_changes_no_required_check_until_the_branch_is_known_to_exist() {
    let rig = CatchupRig::start().await;
    let file = (TEST_CFG_YAML, "1".repeat(40));
    let on_github = |file| rig.delta.0.lock().unwrap().config = Some(file);
    on_github(Some(file.clone()));
    rig.push_default(&rig.remote.new_main_sha).await;
    let (head, base) = (&rig.remote.clean_head, &rig.remote.base_sha);
    seed_open_pull(&rig.daemon, 20, head, base, Some("clean.txt")).await;
    let checks = vec![
        check_run("CI", "SUCCESS"),
        check_run("optional-lint", "FAILURE"),
    ];
    rig.delta
        .0
        .lock()
        .unwrap()
        .pull_checks
        .insert(head.clone(), checks);

    on_github(None);
    rig.delta.fail_read(Some("default branch"));
    for branch_known in [false, true] {
        rig.advance(60);
        assert_eq!(rig.tick().await, ["acme/app"]);
        let states = |gates: Vec<GateStatus>| gates.into_iter().map(|gate| gate.state).collect();
        let events: Vec<(String, Vec<GateState>)> = ingress_events(&rig.daemon)
            .await
            .into_iter()
            .filter_map(|event| match event {
                WatchEvent::CheckFailed {
                    check_name, gates, ..
                } => Some((check_name, states(gates))),
                WatchEvent::ChecksPassed { gates, .. } => Some(("passed".into(), states(gates))),
                _ => None,
            })
            .collect();
        let (passed, failed) = (GateState::Passed, GateState::Failed);
        let optional = ("optional-lint".to_owned(), vec![passed, failed]);
        let required = ("passed".to_owned(), vec![passed]);
        assert_eq!(events, [optional, required], "branch known: {branch_known}");
        on_github(Some(file.clone()));
        rig.delta.fail_read(None);
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn each_sync_logs_what_no_webhook_had_reported_by_kind() {
    const NEXT: &str = "contract: 2\nareas: [docs]\n";
    let capture = LogCapture::of("catch-up sync findings");
    let _second_dispatcher = tracing::Dispatch::new(capture.clone());
    let _scope = tracing::subscriber::set_default(capture.clone());
    let rig = CatchupRig::start().await;
    let first = capture.take();
    assert_eq!(first["recovering"], "true");

    let head = &rig.remote.clean_head;
    let pull = |number, state| DeltaPull {
        base_sha: rig.remote.base_sha.clone(),
        base_ref: "main".into(),
        ..watch_delta_pull(number, state, head, vec![])
    };
    let mut opened = pr_ev(
        "opened",
        20,
        (head, &rig.remote.base_sha),
        "feat/20-synthetic",
        false,
    );
    opened["pull_request"]["body"] = Value::Null;
    let opened = dated(opened, BOOT_NOW);
    assert_eq!(rig.deliver("pull_request", &opened).await.0, 200);
    for (pulls, config, changes, events) in [
        (vec![pull(20, "open")], None, "{}", "{}"),
        (
            vec![pull(20, "merged"), pull(21, "open")],
            Some(Some((TEST_CFG_YAML, "1".repeat(40)))),
            r#"{"checks_changed": 1, "pull_merged": 1, "pull_new": 1}"#,
            r#"{"pr_merged": 1, "pr_opened": 1}"#,
        ),
        (
            vec![],
            Some(Some((NEXT, "2".repeat(40)))),
            r#"{"config_updated": 1}"#,
            "{}",
        ),
        (
            vec![DeltaPull {
                auto_merge: true,
                updated_at: 1,
                ..pull(20, "merged")
            }],
            Some(None),
            r#"{"config_deleted": 1}"#,
            "{}",
        ),
    ] {
        {
            let mut github = rig.delta.0.lock().unwrap();
            github.pulls = Some(pulls);
            if config.is_some() {
                let checks = vec![check_run("CI", "PENDING")];
                github.pull_checks.insert(head.clone(), checks);
            }
            github.config = config;
        }
        rig.advance(60);
        assert_eq!(rig.tick().await, ["acme/app"]);
        let logged = capture.take();
        assert_eq!((&*logged["changes"], &*logged["events"]), (changes, events));
        assert_eq!(logged["repo"], "acme/app");
        assert_eq!(logged["completed"], "true");
        assert_eq!(logged["recovering"], "false");
    }

    for (checks, expected_changes) in [
        (
            vec![
                commit_check("CI", "SUCCESS"),
                commit_check("lint", "SUCCESS"),
            ],
            r#"{"main_health_changed": 1}"#,
        ),
        (
            vec![
                commit_check("lint", "SUCCESS"),
                commit_check("CI", "SUCCESS"),
            ],
            "{}",
        ),
    ] {
        rig.delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
            oid: rig.remote.base_sha.clone(),
            checks,
        }]);
        rig.advance(301);
        assert_eq!(rig.tick().await, ["acme/app"]);
        let logged = capture.take();
        assert_eq!(&*logged["changes"], expected_changes);
    }
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_server_rejects_non_loopback_bind_and_helpers_work() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(tmp.path(), Some("sec"));
    cfg.ensure_directories().unwrap();
    let store = foreman_store::Store::open(&cfg.db_path).unwrap();
    cfg.webhook.bind_addr = "192.168.1.10:7432".parse().unwrap();
    let ep = SidecarEndpoints::in_dir(tmp.path());
    let broker = Arc::new(InMemoryBrokerClient::new());
    let core = Arc::new(
        foremand::DaemonCore::new(cfg, store, broker, Arc::new(AtomicClock::new(1_000)), ep)
            .unwrap(),
    );
    let lc = Arc::new(
        foremand::LaneLifecycle::new(Arc::clone(&core), test_runtime(), None, None, None).unwrap(),
    );
    let ctx = Arc::new(foremand::SyncContext::new(Arc::clone(&core), lc, None));
    assert!(matches!(
        WebhookServer::bind(ctx).await,
        Err(ForemandError::NonLoopbackWebhookBind { .. })
    ));

    for (body, want) in [
        (
            "Fixes #12, closes: #5, resolves #12, discloses #99, fixed #3",
            vec![3u64, 5, 12],
        ),
        ("```md\nFixes #10\n```\n~~~\nCloses #11\n~~~", vec![]),
        ("Inline `fixes #12` and <!-- resolves #13 -->", vec![]),
        (
            "https://example.test/closes#14 https://example.test/fixes #15",
            vec![],
        ),
        ("closes#16 fixes #17a resolves #18_ fixed: #19", vec![19]),
    ] {
        assert_eq!(foremand::extract_closing_issues(body), want, "body={body}");
    }
    core.register_repo(RegisterRepoInput {
        repo: "acme/app".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    core.store
        .record_main_health_head_commit("Acme/App", sha)
        .await
        .unwrap();
    let chk = foreman_store::StoredCommitCheck {
        name: "CI".into(),
        state: "failure".into(),
        issuer: Some("gh".into()),
        ..Default::default()
    };
    assert!(
        core.store
            .upsert_main_health_commit_check("acme/app", sha, chk, false)
            .await
            .unwrap()
    );
    assert_eq!(
        core.store
            .list_main_health_commits("ACME/APP")
            .await
            .unwrap()
            .unwrap()[0]
            .checks[0]
            .state,
        "FAILURE"
    );
    core.shutdown().await.unwrap();
}

fn watch_delta_pull(number: u64, state: &str, head: &str, issues: Vec<u64>) -> DeltaPull {
    DeltaPull {
        number,
        head_sha: head.into(),
        base_sha: "b".repeat(40),
        base_ref: "release/1".into(),
        branch: format!("feat/{number}-synthetic"),
        state: state.into(),
        draft: false,
        auto_merge: state == "open",
        body: None,
        closing_issues: issues,
        merge_sha: (state == "merged").then(|| "c".repeat(40)),
        updated_at: BOOT_NOW,
    }
}

#[tokio::test]
async fn first_sync_seeds_registered_repo_after_webhook_without_replaying_pr_history() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let (entered, first_sync) = delta.gate("acme/app");
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
        .with_time_source(Arc::new(FakeTimeSource::new(0, BOOT_NOW)))
        .with_delta_client(delta.clone())
        .start()
        .await
        .unwrap();
    let repo = "acme/app";
    rpc_ok(
        daemon.socket_path(),
        "repo.register",
        json!({
            "repo": repo, "config_yaml": TEST_CFG_YAML,
        }),
    )
    .await;
    entered.await.unwrap();
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let opened = |pr| {
        let mut payload = pr_ev("opened", pr, (&head, &base), "feat/watch-synthetic", false);
        payload["pull_request"]["base"]["ref"] = json!("release/1");
        payload
    };
    wh.ok("pull_request", "before-first-sync", opened(4)).await;
    let store = &daemon.core().store;
    assert!(store.get_pull(repo, 4).await.unwrap().is_some());
    assert!(!store.has_repo_watch_state(repo).await.unwrap());
    assert!(ingress_events(&daemon).await.is_empty());

    let history = [(1, "open"), (2, "merged"), (3, "closed")];
    delta.0.lock().unwrap().pulls = Some(
        history
            .map(|(pr, state)| watch_delta_pull(pr, state, &head, vec![pr]))
            .into(),
    );
    first_sync.send(Ok(Vec::new())).unwrap();
    sync_watch_repo(&daemon).await;
    for (pr, state) in history {
        assert_eq!(get_pull(&daemon, pr).await.state, state);
    }
    assert!(store.has_repo_watch_state(repo).await.unwrap());
    assert!(ingress_events(&daemon).await.is_empty());

    wh.ok("pull_request", "after-first-sync", opened(5)).await;
    assert!(matches!(
        ingress_events(&daemon).await.as_slice(),
        [WatchEvent::PrOpened { pr_number: 5, .. }]
    ));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn pull_ingest_binds_the_latest_exited_lane_for_a_unique_issue() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let daemon = start_ingress_test_with_provenance(&tmp, delta.clone(), provenance.clone()).await;
    let store = &daemon.core().store;
    let repo = "acme/app";
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let unlinked = DeltaPull {
        branch: "unlinked".into(),
        ..watch_delta_pull(47, "open", &head, Vec::new())
    };
    delta.0.lock().unwrap().pulls = Some(vec![unlinked.clone()]);
    sync_watch_repo(&daemon).await;

    let mut lanes = Vec::new();
    for (issue, attempt, state, retirement, pr, started_at, expected) in [
        (41, 1, LaneState::Exited, None, None, BOOT_NOW, Some(51)),
        (
            41,
            2,
            LaneState::Retired,
            Some(LaneRetirement::WithoutProcess),
            None,
            BOOT_NOW,
            None,
        ),
        (42, 1, LaneState::Exited, None, None, BOOT_NOW, None),
        (42, 2, LaneState::Running, None, None, BOOT_NOW, None),
        (43, 1, LaneState::Exited, None, Some(50), BOOT_NOW, Some(50)),
        (44, 1, LaneState::Exited, None, None, BOOT_NOW + 1, None),
        (45, 1, LaneState::Exited, None, None, BOOT_NOW, None),
        (46, 1, LaneState::Exited, None, None, BOOT_NOW, None),
        (47, 1, LaneState::Exited, None, None, BOOT_NOW, Some(47)),
    ] {
        let id = Uuid::new_v4().to_string();
        if let Some(target_pr) = match issue {
            41 => Some(51),
            42 => Some(52),
            43 => Some(53),
            44 => Some(54),
            45 | 46 => Some(55),
            47 => Some(47),
            _ => None,
        } {
            provenance.record(repo, target_pr, &head, &id);
        }
        store
            .insert_lane(LaneRecord {
                state,
                retirement,
                pr_number: pr,
                started_at,
                ..starting_lane(&id, repo, issue, attempt)
            })
            .await
            .unwrap();
        lanes.push((id, issue, attempt, expected));
    }

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    for (pr, issue, branch_issue) in [
        (51, 41, 41),
        (52, 42, 42),
        (53, 43, 43),
        (54, 44, 44),
        (55, 45, 46),
    ] {
        let mut payload = pr_ev(
            "opened",
            pr,
            (&head, &base),
            &format!("fix/{branch_issue}-synthetic"),
            false,
        );
        payload["pull_request"]["body"] = json!(format!("Closes #{issue}"));
        let payload = dated(payload, BOOT_NOW);
        wh.ok("pull_request", &format!("opened-{pr}"), payload)
            .await;
    }
    delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
        closing_issues: vec![47],
        ..unlinked
    }]);
    sync_watch_repo(&daemon).await;

    let mut bound = Vec::new();
    for (id, issue, attempt, expected) in lanes {
        let lane = store.get_lane(&id).await.unwrap().unwrap();
        bound.push(((issue, attempt), lane.pr_number, expected));
    }
    let actual: Vec<_> = bound.iter().map(|(lane, pr, _)| (lane, pr)).collect();
    let expected: Vec<_> = bound.iter().map(|(lane, _, pr)| (lane, pr)).collect();
    assert_eq!(actual, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_watch_seeds_silently_and_deduplicates_webhook_and_sync_across_restart() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let head = "a".repeat(40);
    let initial = watch_delta_pull(1, "open", &head, Vec::new());
    delta.0.lock().unwrap().pulls = Some(vec![initial.clone()]);
    let mut gated = make_issue("acme/app", 41, "open");
    gated.labels = vec!["needs: approval".into()];
    daemon.core().store.upsert_issue(gated).await.unwrap();
    sync_watch_repo(&daemon).await;
    assert!(ingress_events(&daemon).await.is_empty());

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let changes = vec![
        DeltaPull {
            closing_issues: vec![41],
            ..initial
        },
        watch_delta_pull(2, "open", &head, vec![42, 43]),
        watch_delta_pull(3, "merged", &head, vec![44]),
        watch_delta_pull(4, "open", &head, vec![45]),
    ];
    delta.0.lock().unwrap().pulls = Some(changes.clone());
    let webhook = pr_ev(
        "opened",
        2,
        (&head, &"b".repeat(40)),
        "feat/2-synthetic",
        false,
    );
    let mut webhook = dated(webhook, BOOT_NOW);
    webhook["pull_request"]["body"] = json!("Closes #42 and closes #43");
    webhook["pull_request"]["base"]["ref"] = json!("release/1");
    {
        let (observed, waiting) = oneshot::channel();
        let (finish, release) = oneshot::channel();
        delta.0.lock().unwrap().merge_state_gate = Some((observed, release));
        let sync = sync_watch_repo(&daemon);
        tokio::pin!(sync);
        tokio::select! {
            biased;
            ready = waiting => ready.unwrap(),
            () = &mut sync => panic!("catch-up finished before observing the merge states"),
        }
        wh.ok("pull_request", "open-2", webhook.clone()).await;
        let events = ingress_events(&daemon).await;
        assert!(events.iter().any(|e| matches!(e, WatchEvent::PrMerged {
            pr_number: 3, issue: Some(44), merge_sha: Some(sha), ..
        } if sha == &"c".repeat(40))));
        finish.send(()).unwrap();
        sync.await;
    }
    wh.ok("pull_request", "same-state-new-delivery", webhook)
        .await;
    let events = ingress_events(&daemon).await;
    assert_eq!(
        events
            .iter()
            .map(WatchEvent::kind_str)
            .collect::<Vec<_>>()
            .len(),
        5,
        "{events:?}"
    );
    for number in [2, 4] {
        assert_eq!(events.iter().filter(|e| matches!(e,
            WatchEvent::PrOpened { pr_number, issues, branch: Some(branch), armed: true, .. }
            if *pr_number == number && !issues.is_empty() && branch == &format!("feat/{number}-synthetic")
        )).count(), 1);
    }
    assert!(events.iter().any(|e| matches!(e, WatchEvent::PrLinked {
        pr_number: 1, issues, head_sha, ..
    } if issues == &[41] && head_sha == &head)));
    assert!(events.iter().any(|e| matches!(
        e,
        WatchEvent::ApprovalArmed {
            pr_number: 1,
            issue: 41,
            ..
        }
    )));

    daemon.shutdown().await.unwrap();
    delta.0.lock().unwrap().pulls = Some(changes);
    let daemon = start_ingress_test(&tmp, delta).await;
    sync_watch_repo(&daemon).await;
    assert_eq!(ingress_events(&daemon).await, events);
    daemon.shutdown().await.unwrap();
}

fn watch_issue_body(base: &str, ready: bool) -> String {
    let mut body = "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n## Out of scope\nNone\n\n## Choices made\nDirect\n".to_owned();
    if ready {
        let refreshed = chrono::DateTime::from_timestamp(BOOT_NOW, 0)
            .unwrap()
            .to_rfc3339();
        body.push_str(&format!(
            "\n## Foreman\n```yaml\nlane:\n  base: {base}\n  refreshed_at: {refreshed}\n  touches: [src/a.rs]\n```\n"
        ));
    }
    body
}

#[tokio::test]
async fn issue_webhooks_publish_gates_readiness_refinability_and_pause_transitions() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let repo = "acme/app";
    let store = &daemon.core().store;
    let base = "a".repeat(40);
    let mut record = store.get_repo(repo).await.unwrap().unwrap();
    record.default_sha = Some(base.clone());
    record.config_yaml = Some(format!("{TEST_CFG_YAML}control_issue: 99\n"));
    store.upsert_repo(record).await.unwrap();
    let labels = ["area: core", "priority: p1", "spec: ready"];
    store
        .upsert_issues(vec![
            foreman_store::IssueRecord {
                body: watch_issue_body(&base, true),
                issue_type: Some("Task".into()),
                labels: labels
                    .iter()
                    .copied()
                    .chain(["needs: decision"])
                    .map(str::to_owned)
                    .collect(),
                ..make_issue(repo, 7, "open")
            },
            make_issue(repo, 99, "open"),
        ])
        .await
        .unwrap();
    sync_watch_repo(&daemon).await;
    assert!(ingress_events(&daemon).await.is_empty());
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    for (updated_at, (delivery, number, names)) in (BOOT_NOW + 100..).zip([
        ("decision", 7, labels.as_slice()),
        ("pause", 99, ["foreman: paused"].as_slice()),
        ("resume", 99, [].as_slice()),
    ]) {
        wh.ok("issues", delivery, json!({
            "repository": { "full_name": repo },
            "issue": { "number": number, "state": "open", "updated_at": foreman_store::format_rfc3339_utc(updated_at), "labels": names.iter().map(|name| json!({"name": name})).collect::<Vec<_>>() },
        })).await;
    }
    wh.ok("issue_comment", "draft", json!({
        "repository": { "full_name": repo },
        "issue": {
            "number": 8, "state": "open", "title": "Synthetic draft",
            "body": watch_issue_body(&base, false),
            "type": { "name": "Task" }, "milestone": { "title": "v2" },
            "labels": [{"name": "area: core"}, {"name": "priority: p1"}, {"name": "spec: draft"}],
        }
    })).await;
    sync_watch_repo(&daemon).await;

    let events = ingress_events(&daemon).await;
    assert_eq!(
        events.iter().map(WatchEvent::kind_str).collect::<Vec<_>>(),
        [
            "gate_cleared",
            "became_ready",
            "paused",
            "resumed",
            "refinable_changed",
        ],
        "{events:?}"
    );
    assert!(
        matches!(&events[0], WatchEvent::GateCleared { issue: 7, gate, .. } if gate == "needs: decision")
    );
    assert!(matches!(
        events[1],
        WatchEvent::BecameReady { issue: 7, .. }
    ));
    assert!(matches!(events[2], WatchEvent::Paused { issue: None, .. }));
    assert!(matches!(events[3], WatchEvent::Resumed { issue: None, .. }));
    assert!(
        matches!(&events[4], WatchEvent::RefinableChanged { issues, candidates, .. } if issues == &[8] && candidates == &[8])
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn attention_events_use_current_head_evidence_for_all_reasons() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let store = &daemon.core().store;
    let repo = "acme/app";
    let config = format!(
        "{TEST_CFG_YAML}  review_round_alert: 1\n  review_stalled_minutes: 5\n  disarmed_alert_minutes: 10\n"
    );
    let mut record = store.get_repo(repo).await.unwrap().unwrap();
    record.config_yaml = Some(config);
    store.upsert_repo(record).await.unwrap();
    sync_watch_repo(&daemon).await;

    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let cases = [
        (10, PrAttentionReason::Disarmed),
        (11, PrAttentionReason::CleanDisarmed),
        (12, PrAttentionReason::ReviewRoundsExceeded),
        (13, PrAttentionReason::ReviewBlocked),
        (14, PrAttentionReason::ReviewStalled),
        (15, PrAttentionReason::RequiredCheckMissing),
        (16, PrAttentionReason::Conflicting),
    ];
    let mut rows = Vec::new();
    for (number, reason) in cases {
        let mut pr = make_pull(repo, number, &head, &base);
        pr.auto_merge = reason != PrAttentionReason::Disarmed;
        pr.closing_issues = vec![number];
        pr.updated_at = BOOT_NOW - 720;
        match reason {
            PrAttentionReason::CleanDisarmed => {
                pr.mergeable_local = MergeableLocal::Clean;
                pr.checks_json = json!([{"name":"CI","state":"SUCCESS"}]).to_string();
            }
            PrAttentionReason::ReviewBlocked => {
                pr.checks_json = json!([{"name":"CI","state":"FAILURE"}]).to_string();
            }
            PrAttentionReason::ReviewStalled | PrAttentionReason::ReviewRoundsExceeded => {
                let review = |id| json!({"id": id, "state": "changes_requested", "submitted_at": BOOT_NOW - 360});
                pr.reviews_json = match reason {
                    PrAttentionReason::ReviewStalled => json!([review(1)]),
                    _ => json!([review(1), review(2)]),
                }
                .to_string();
            }
            PrAttentionReason::Conflicting => pr.mergeable_local = MergeableLocal::Conflicting,
            _ => {}
        }
        if matches!(number, 11 | 13 | 14 | 15) {
            let id = Uuid::new_v4().to_string();
            let mut lane = starting_lane(&id, repo, number, 1);
            if number != 14 {
                lane.state = LaneState::Exited;
                lane.ended_at = Some(BOOT_NOW - 600);
            }
            lane.capability_id = None;
            lane.workspace_path = None;
            lane.port_base = None;
            store.insert_lane(lane).await.unwrap();
        }
        store.upsert_pull(pr.clone()).await.unwrap();
        rows.push(pr);
    }
    store
        .observe_open_pulls(repo, rows.clone(), BOOT_NOW - 480)
        .await
        .unwrap();
    rows[1].auto_merge = false;
    store.upsert_pull(rows[1].clone()).await.unwrap();
    store
        .observe_open_pulls(repo, rows, BOOT_NOW - 360)
        .await
        .unwrap();

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    wh.ok(
        "issues",
        "refresh-attention",
        json!({
            "repository": { "full_name": repo },
            "issue": { "number": 99, "state": "open", "title": "Synthetic issue" },
        }),
    )
    .await;
    sync_watch_repo(&daemon).await;

    let events = ingress_events(&daemon).await;
    let attention = events
        .iter()
        .filter_map(|event| match event {
            WatchEvent::PrAttentionChanged {
                pr_number,
                reason: Some(reason),
                evidence,
                ..
            } => Some(((*pr_number, *reason), evidence.as_ref())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(attention.len(), cases.len(), "{attention:?}");
    for (number, reason) in cases {
        let (_, evidence) = attention
            .iter()
            .find(|(key, _)| *key == (number, reason))
            .unwrap();
        assert_eq!(evidence.head_sha.as_deref(), Some(head.as_str()));
        assert_eq!(evidence.owner_issues, [number]);
        match reason {
            PrAttentionReason::Disarmed => {
                assert_eq!(
                    (evidence.alert, evidence.minutes, evidence.limit),
                    (Some(true), Some(12), Some(10))
                );
            }
            PrAttentionReason::ReviewBlocked => assert_eq!(evidence.exited_issues, [number]),
            PrAttentionReason::ReviewRoundsExceeded => {
                assert_eq!((evidence.rounds, evidence.limit), (Some(2), Some(1)));
            }
            PrAttentionReason::ReviewStalled => {
                assert_eq!((evidence.minutes, evidence.limit), (Some(6), Some(5)));
                assert!(evidence.since.is_some());
            }
            PrAttentionReason::RequiredCheckMissing => {
                assert_eq!(evidence.exited_issues, [number]);
                assert_eq!(evidence.missing, ["CI"]);
            }
            _ => {}
        }
    }
    daemon.shutdown().await.unwrap();
}

fn commit_check(name: &str, state: &str) -> SnapshotCheck {
    SnapshotCheck {
        name: name.into(),
        state: state.into(),
        ..SnapshotCheck::default()
    }
}

#[tokio::test]
async fn health_and_release_emit_terminal_transitions_with_merge_and_recovery_evidence() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let repo = "acme/app";
    let store = &daemon.core().store;
    let mut record = store.get_repo(repo).await.unwrap().unwrap();
    record.config_yaml = Some(format!("{TEST_CFG_YAML}release:\n  checks: [publish]\n"));
    store.upsert_repo(record).await.unwrap();
    sync_watch_repo(&daemon).await;

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let commit = "b".repeat(40);
    wh.ok(
        "pull_request",
        "merge-9",
        pr_ev(
            "closed",
            9,
            (&"a".repeat(40), &commit),
            "feat/9-synthetic",
            true,
        ),
    )
    .await;
    let status = |name, state| {
        json!({
            "repository": { "full_name": repo }, "sha": commit, "context": name, "state": state,
        })
    };
    wh.ok("status", "ci-failure", status("CI", "failure")).await;
    delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
        oid: commit.clone(),
        checks: vec![commit_check("CI", "FAILURE")],
    }]);
    sync_watch_repo(&daemon).await;
    delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
        oid: commit.clone(),
        checks: vec![
            commit_check("CI", "SUCCESS"),
            commit_check("publish", "FAILURE"),
        ],
    }]);
    sync_watch_repo(&daemon).await;
    wh.ok("status", "publish-success", status("publish", "success"))
        .await;
    sync_watch_repo(&daemon).await;

    let events = ingress_events(&daemon).await;
    assert_eq!(
        events.iter().map(WatchEvent::kind_str).collect::<Vec<_>>(),
        [
            "pr_merged",
            "health_changed",
            "health_changed",
            "release_changed",
            "release_changed",
        ],
        "{events:?}"
    );
    let WatchEvent::HealthChanged {
        status,
        incident: Some(incident),
        pr: Some(9),
        commit: failed_commit,
        ..
    } = &events[1]
    else {
        panic!("missing source failure evidence: {:?}", events[1]);
    };
    assert_eq!(failed_commit, &commit);
    assert!(matches!(
        status,
        foreman_protocol::HealthStatus::Failed {
            kind: foreman_protocol::HealthFailureKind::Source,
            ..
        }
    ));
    assert_eq!(incident.checks[0].name, "CI");
    assert!(matches!(&events[2], WatchEvent::HealthChanged {
        status: foreman_protocol::HealthStatus::Passed, pr: Some(9), recovered: Some(fingerprint), ..
    } if fingerprint == &incident.fingerprint));
    assert!(matches!(
        &events[3],
        WatchEvent::ReleaseChanged {
            status: foreman_protocol::ReleaseLifecycleState::Failed,
            pr: Some(9),
            ..
        }
    ));
    assert!(matches!(&events[4], WatchEvent::ReleaseChanged {
        status: foreman_protocol::ReleaseLifecycleState::Passed, pr: Some(9), recovered: Some(fingerprint), ..
    } if fingerprint.starts_with("sha256:")));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_commit_status_keeps_one_issuer_across_webhooks_and_delta_sync() {
    let repo = "acme/app";
    let slug = RepoSlug::new("acme", "app").unwrap();
    let (head, main) = ("a".repeat(40), "b".repeat(40));
    for (creator, issuer) in [
        (json!({ "login": "ci-bot" }), Some("status:ci-bot")),
        (Value::Null, None),
        (json!({ "login": "" }), None),
        (json!({ "login": " \t" }), None),
    ] {
        let gh = MockGh::start().await;
        gh.get("/repos/acme/app/commits", json!([{ "sha": main }]))
            .await;
        for sha in [&head, &main] {
            let commit = format!("/repos/acme/app/commits/{sha}");
            let runs = json!({ "check_runs": [] });
            gh.get(&format!("{commit}/check-runs"), runs).await;
            let combined = |state| json!({ "statuses": [{ "context": "CI", "state": state, "creator": creator }] });
            let path = format!("{commit}/status");
            gh.get_once(&path, combined("failure")).await;
            gh.get(&path, combined("success")).await;
        }
        let github = gh.delta_client();
        let tmp = TempDir::new().unwrap();
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = start_ingress_test(&tmp, delta.clone()).await;
        let store = &daemon.core().store;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let status = |sha: &str, state: &str| {
            json!({
                "repository": { "full_name": repo }, "sha": sha, "context": "CI", "state": state,
                "commit": { "author": { "login": "commit-author" } }, "sender": creator,
            })
        };
        let sync_main = async || {
            let commits = github.fetch_default_branch_commits(&slug, "main", 1).await;
            delta.0.lock().unwrap().main_commits = commits.unwrap();
            sync_watch_repo(&daemon).await;
        };

        sync_main().await;
        for state in ["success", "failure"] {
            wh.ok("status", &format!("main-{state}"), status(&main, state))
                .await;
        }
        let stored = store.list_main_health_commits(repo).await.unwrap().unwrap();
        let stored: Vec<_> = stored[0]
            .checks
            .iter()
            .map(|check| (check.state.as_str(), check.issuer.as_deref()))
            .collect();
        assert_eq!(stored, [("FAILURE", issuer)], "creator {creator}");
        sync_main().await;

        seed_open_pull(&daemon, 1, &head, &"c".repeat(40), None).await;
        let checks = github.fetch_pull_checks(&slug, &head).await.unwrap();
        let pull_checks = HashMap::from([(head.clone(), checks.unwrap())]);
        delta.0.lock().unwrap().pull_checks = pull_checks;
        let suite = json!({
            "action": "completed", "repository": { "full_name": repo },
            "check_suite": { "head_sha": head, "pull_requests": [{ "number": 1 }] }
        });
        wh.ok("check_suite", "pull-failure", suite).await;
        wh.ok("status", "pull-success", status(&head, "success"))
            .await;
        let checks: Vec<DeltaCheckRun> =
            serde_json::from_str(&get_pull(&daemon, 1).await.checks_json).unwrap();
        let checks: Vec<_> = checks
            .iter()
            .map(|check| (check.state.as_str(), check.issuer.as_deref()))
            .collect();
        assert_eq!(checks, [("SUCCESS", issuer)], "creator {creator}");

        let events = ingress_events(&daemon).await;
        let health: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                WatchEvent::HealthChanged {
                    status, recovered, ..
                } => Some((
                    matches!(status, foreman_protocol::HealthStatus::Passed),
                    recovered.is_some(),
                )),
                _ => None,
            })
            .collect();
        let (failed, recovered) = ((false, false), (true, true));
        assert_eq!(
            health,
            [recovered, failed, recovered],
            "creator {creator}: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WatchEvent::ChecksPassed { pr_number: 1, .. })),
            "creator {creator}: {events:?}"
        );
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_status_without_a_creator_never_replaces_a_check_run_without_an_app() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let store = &daemon.core().store;
    let head = "a".repeat(40);
    seed_open_pull(&daemon, 1, &head, &"c".repeat(40), None).await;
    store
        .record_main_health_head_commit("acme/app", &head)
        .await
        .unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let run = json!({
        "action": "completed", "repository": { "full_name": "acme/app" },
        "check_run": { "id": 7, "name": "CI", "head_sha": head, "status": "completed",
            "conclusion": "failure", "pull_requests": [{ "number": 1 }] }
    });
    let status = |state: &str| {
        json!({
            "repository": { "full_name": "acme/app" }, "sha": head, "context": "CI", "state": state,
        })
    };
    wh.ok("check_run", "run-failure", run.clone()).await;
    wh.ok("status", "status-pending", status("pending")).await;
    wh.ok("status", "status-success", status("success")).await;
    wh.ok("check_run", "run-failure-again", run).await;

    let expected = [(Some(7), "FAILURE"), (None, "SUCCESS")];
    let checks: Vec<DeltaCheckRun> =
        serde_json::from_str(&get_pull(&daemon, 1).await.checks_json).unwrap();
    let checks: Vec<_> = checks.iter().map(|c| (c.id, c.state.as_str())).collect();
    assert_eq!(checks, expected);
    let main = store.list_main_health_commits("acme/app").await;
    let main = main.unwrap().unwrap();
    let main: Vec<_> = main[0]
        .checks
        .iter()
        .map(|c| (c.job, c.state.as_str()))
        .collect();
    assert_eq!(main, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_check_run_webhook_names_its_run_job_and_url() {
    let tmp = TempDir::new().unwrap();
    let daemon = start_ingress_test(&tmp, Arc::new(MockDeltaClient::new())).await;
    let commit = "b".repeat(40);
    let store = &daemon.core().store;
    store
        .record_main_health_head_commit("acme/app", &commit)
        .await
        .unwrap();
    sync_watch_repo(&daemon).await;
    let url = "https://github.com/acme/app/actions/runs/7/job/70";
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let failed = json!({
        "action": "completed", "repository": { "full_name": "acme/app" },
        "check_run": {
            "id": 70, "name": "CI", "head_sha": commit, "status": "completed",
            "conclusion": "failure", "html_url": "https://github.com/acme/app/runs/70",
            "details_url": url, "app": { "slug": "github-actions" }
        }
    });
    wh.ok("check_run", "ci-failure", failed).await;
    let events = ingress_events(&daemon).await;
    let [
        WatchEvent::HealthChanged {
            incident: Some(incident),
            ..
        },
    ] = events.as_slice()
    else {
        panic!("{events:?}");
    };
    let check = &incident.checks[0];
    assert_eq!(
        (check.run, check.job, check.url.as_deref()),
        (Some(7), Some(70), Some(url))
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_incomplete_workflow_keeps_the_release_source_and_owes_a_recovery() {
    let rig = CatchupRig::start().await;
    let gh = MockGh::start().await;
    rig.delta.0.lock().unwrap().workflows = Some(gh.delta_client());
    let workflow = |name, job: &str| {
        let text = format!("on: push\njobs: {{{job}: {{}}}}");
        workflow_entry(name, "blob", json!({ "text": text, "isTruncated": false }))
    };
    let source = async || {
        let stored = rig.repo().await.release_source_json.unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        (stored["commit"].clone(), stored["source"]["checks"].clone())
    };
    let first = rig.remote.new_main_sha.clone();
    let entries = json!([workflow("a.yml", "release")]);
    gh.workflows_once(&first, json!({ "entries": entries }))
        .await;
    rig.advance(300);
    assert_eq!(rig.tick().await, ["acme/app"]);
    let before = (json!(first), json!(["release"]));
    assert_eq!(source().await, before);

    let moved = rig.remote.push_main("other.txt", "next");
    rig.push_default(&moved).await;
    rig.advance(300);
    for incomplete in [
        json!({ "text": "on: push", "isTruncated": true }),
        json!({ "text": null, "isTruncated": false }),
        Value::Null,
    ] {
        let entries = json!([
            workflow_entry("a.yml", "blob", incomplete),
            workflow("b.yml", "publish"),
        ]);
        gh.workflows_once(&moved, json!({ "entries": entries }))
            .await;
        assert_eq!(
            rig.tick().await,
            ["acme/app"],
            "a webhook defers all but a recovery: {entries}"
        );
        assert_eq!(source().await, before, "{entries}");
        rig.advance(300);
        rig.unrelated_webhook().await;
    }
    let entries = json!([workflow("a.yml", "publication")]);
    gh.workflows_once(&moved, json!({ "entries": entries }))
        .await;
    rig.unrelated_webhook().await;
    assert_eq!(rig.tick().await, ["acme/app"]);
    assert_eq!(source().await, (json!(moved), json!(["publication"])));
    rig.advance(15);
    rig.unrelated_webhook().await;
    assert!(rig.tick().await.is_empty(), "nothing is owed any more");
    rig.daemon.shutdown().await.unwrap();
}

const QA_REVIEWER_APP: u64 = foremand::test_support::REVIEWER_APP_ID;

fn start_visual_qa_mock(github: Arc<MockTrackerClient>) -> MockUnixRpcServer {
    github.state().foreman_app_id = Some(1001);
    MockUnixRpcServer::start("qa-founder.sock", move |op, params| {
        if op == "qa.watch_events" {
            return Ok(json!([]));
        }
        if op == "qa.ping" {
            return Ok(json!({"app_identities": {
                "foreman_app_id": 1001, "qa_app_id": 3001, "reviewer_app_id": QA_REVIEWER_APP
            }}));
        }
        let pr = params["pr"].as_u64().unwrap();
        let head = params["head_sha"].as_str().unwrap();
        let mut tracker = github.state();
        let gate_id = format!("pair-qa-gate:v1:{pr}:{head}");
        if op == "qa.revoke_non_ui_gate" {
            let check = tracker
                .check_runs
                .iter_mut()
                .find(|check| check["external_id"] == gate_id && check["app"]["id"] == 3001)
                .unwrap();
            check["conclusion"] = json!("action_required");
            return Ok(json!({"gate_check_run_id": 100}));
        }
        assert_eq!(op, "qa.gate");
        let attestation = tracker
            .check_runs
            .iter()
            .rev()
            .find(|check| {
                check["external_id"] == format!("foreman-visual-attest:v1:{pr}:{head}")
                    && check["app"]["id"] == 1001
            })
            .map(classification_text)
            .unwrap();
        let (conclusion, reason) = if attestation["classification"] == "non-ui" {
            ("success", "non_ui_classification")
        } else if attestation.get("delegation").is_some() {
            ("success", "delegated_acceptance_only")
        } else {
            ("action_required", "visual_classification_unknown")
        };
        let text = format!("<!-- pair-qa-gate:v1 -->\n{}", json!({"reasons": [reason]}));
        if let Some(check) = tracker
            .check_runs
            .iter_mut()
            .find(|check| check["external_id"] == gate_id && check["app"]["id"] == 3001)
        {
            check["status"] = json!("completed");
            check["conclusion"] = json!(conclusion);
            check["output"]["text"] = json!(text);
        } else {
            tracker.check_runs.push(json!({
                "name": "Visual QA", "head_sha": head, "external_id": gate_id,
                "status": "completed", "conclusion": conclusion,
                "app": {"id": 3001},
                "output": {"text": text},
            }));
        }
        Ok(json!({"evaluation": {"conclusion": conclusion}, "gate_check_run_id": 100}))
    })
}

fn classification_text(check: &Value) -> Value {
    let text = check["output"]["text"].as_str().unwrap();
    serde_json::from_str(
        text.strip_prefix("<!-- foreman-visual-attest:v1 -->\n")
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn acceptance_only_pulls_publish_visual_qa_and_arm_after_pair_review_when_covered() {
    let tmp = TempDir::new().unwrap();
    let github = Arc::new(MockTrackerClient::new(1));
    let repo = "acme/app";
    let live_pulls = Arc::new(Mutex::new(HashMap::new()));
    let lookup_unavailable = Arc::new(AtomicBool::new(false));
    github.override_response(Arc::new({
        let live_pulls = live_pulls.clone();
        let lookup_unavailable = lookup_unavailable.clone();
        move |_, _, call| match call {
            RecordedCall::RestGet(path) => live_pulls.lock().unwrap().get(path).cloned().map(Ok),
            RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaHeadRepository") => {
                if lookup_unavailable.load(Ordering::SeqCst) {
                    return Some(Err(GitHubError::Api {
                        status: 503,
                        message: "Repository read temporarily unavailable".into(),
                        body: None,
                    }.into()));
                }
                Some(Ok(json!({"repository": {"pullRequest": {"headRepository": {"nameWithOwner": "Acme/App"}}}})))
            }
            RecordedCall::GraphqlQuery(query, vars) if query.contains("VisualQaTree") => {
                let replies = live_pulls.lock().unwrap();
                Some(Ok(json!({"repository": {"object": replies.get(vars["expr"].as_str().unwrap())}})))
            }
            _ => None,
        }
    }));
    let qa = start_visual_qa_mock(github.clone());
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(SidecarEndpoints {
                qa_founder: qa.socket_path.clone(),
                ..test_sidecars(&tmp)
            })
            .assume_no_workflow_changes()
            .with_clock(AtomicClock::arc(BOOT_NOW))
            .with_delta_client(delta.clone())
            .with_tracker_write(github.clone())
            .with_merge_planner(Arc::new(ApproveMergePlan))
            .start().await.unwrap();
        let store = &daemon.core().store;
        let mut record = make_repo(repo);
        record.config_yaml = Some(format!("{}{}", TEST_CFG_YAML.replace(
                "  required_checks: [CI]", "  auto: true\n  required_checks: [Pair review, Visual QA, CI]"
        ), format_args!("{QA_CONFIG}  generated_acceptance:\n    - path: generated.json\n      recipes: [recipes/screen#header]\ndesign:\n  skill: visual-design\n  sources: [design.md]\n  seed_export: seed/export.json\n")));
        github.state().config_yaml = record.config_yaml.clone();
        let config_yaml = record.config_yaml.clone();
        store.upsert_repo(record).await.unwrap();
        seed_repo_catalog(daemon.core(), repo, "main", config_yaml.as_deref());
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let base = "b".repeat(40);
        let checks_file = "recipes/screen/checks.json";
        let declaration = QA_SCENARIO;
        for (pr, design, covered, paths, delegated) in [
            (7, true, true, vec![checks_file], true),
            (8, true, false, vec![checks_file], false),
            (9, false, true, vec![checks_file], true),
            (10, false, false, vec![checks_file], false),
            (11, false, true, vec![checks_file, "src/lib.rs"], false),
            (12, false, true, vec!["generated.json"], false),
            (13, true, true, vec![declaration], true),
            (14, true, true, vec!["qa/designs/7-demo/orphan.png"], false),
            (15, true, true, vec![declaration], false),
            (16, true, true, vec![declaration], false),
            (17, true, true, vec![declaration], true),
            (18, true, true, vec!["qa/designs/7-demo/uncertified.yml"], false),
            (19, false, true, vec![checks_file], true),
            (20, false, true, vec![checks_file], false),
            (21, false, true, vec![checks_file], false),
            (22, false, true, vec![checks_file], true),
            (23, true, true, vec![checks_file], false),
            (24, true, true, vec![".github/foreman.yml"], false),
            (25, true, true, vec!["qa/designs/999-other/mockup.html"], false),
            (26, false, false, vec!["src/lib.rs"], false),
            (27, false, false, vec!["src/lib.rs"], false),
            (28, true, true, vec![checks_file, "generated.json"], true),
            (29, true, true, vec![checks_file], true),
        ] {
            let issue = pr + 100;
            let product = pr + 200;
            let head = format!("{pr:040x}");
            let branch = format!("fix/{issue}-acceptance");
            let design_dir = format!("qa/designs/{product}-demo");
            let paths: Vec<_> = paths.iter().map(|path| path.replace("qa/designs/7-demo", &design_dir)).collect();
            let paths: Vec<_> = paths.iter().map(String::as_str).collect();
            let mut item = make_issue(repo, issue, "open");
            item.body = watch_issue_body(&base, true);
            item.issue_type = Some("Task".into());
            let (action, subject) = if design {
                item.body = item.body.replace("lane:", &format!("design:\n  for: {product}\nlane:"))
                    .replace("[src/a.rs]", &json!(paths).to_string());
                if pr != 23 {
                    item.labels.push("spec: ready".into());
                }
                store.upsert_issue(make_issue(repo, product, "open")).await.unwrap();
                (AuthorityAction::DesignApproval, product)
            } else {
                (AuthorityAction::AcceptanceChange, issue)
            };
            let grant = if pr == 29 {
                handle_authority_role_set(daemon.core(), AuthorityRoleSetParams {
                    scope: "acme".into(),
                    role: AuthorityRole::Autonomous,
                    actor: None,
                    expires_at: None,
                    retry_cap: None,
                    expect_revision: None,
                    dry_run: false,
                }).await.unwrap();
                "role:acme".into()
            } else if covered {
                let id = format!("approval-{pr}");
                handle_authority_grant(daemon.core(), AuthorityGrantParams {
                    repo: repo.into(),
                    id: id.clone(),
                    allow: vec![action],
                    expires: foreman_store::format_rfc3339_utc(BOOT_NOW + 86_400),
                    actor: None,
                    subjects: vec![subject],
                    retry_allowance: None,
                    intake_org: None,
                    environment: None,
                    workload: None,
                    staging_reasons: vec![],
                    expect_revision: None,
                    dry_run: false,
                }).await.unwrap();
                id
            } else {
                String::new()
            };
            github.seed_issue(repo, issue, MockIssue::new(&item.title, &item.body, item.issue_type.as_deref(), None, item.labels.clone()));
            store.upsert_issue(item).await.unwrap();
            let attempt = Uuid::new_v4().to_string();
            store.insert_lane(LaneRecord {
                state: LaneState::Running,
                pr_number: Some(pr),
                ..starting_lane(&attempt, repo, issue, 1)
            }).await.unwrap();
            let (closing, body) = match pr {
                19 => (vec![], format!("Refs #{issue}\n\nRefs #{issue}\n\n```\nRefs #999\n```")),
                20 => (vec![], "Refs #999".into()),
                21 => (vec![issue, 999], format!("Refs #{issue}")),
                22 => (vec![], "Refs #998\nRefs #999".into()),
                _ => (vec![issue], format!("Closes #{issue}")),
            };
            let (live_base, base_ref) = if pr == 26 {
                let revision = "c".repeat(40);
                github.state().file_at_ref.insert(format!("{revision}:.github/foreman.yml"), None);
                (revision, "release")
            } else {
                (base.clone(), "main")
            };
            let mut live = MockPull::open(&branch, &head, closing.clone());
            live.node["baseRefOid"] = json!(live_base);
            live.node["baseRefName"] = json!(base_ref);
            live.node["body"] = json!(body);
            github.seed_pull(repo, pr, live);
            if (13..=18).contains(&pr) {
                let mut replies = qa_github_fixture(&head, &base);
                let dir = design_dir.as_str();
                let entries = replies.remove(&format!("{head}:qa/designs/7-demo")).unwrap();
                replies.insert(format!("{head}:{dir}"), entries);
                replies.insert(format!("{head}:qa/designs"), json!({"entries": [
                    {"name": format!("{product}-demo"), "oid": head, "size": 0, "mode": 0o040000},
                ]}));
                let annotated = (15..=17).contains(&pr);
                let mockup = if annotated { r#"<span data-seed="header">Heading</span>"# } else { "<span>Heading</span>" };
                let export = r#"{"version":1,"values":{"header":"Heading"},"rules":{}}"#;
                add_qa_tree_file(&mut replies, &head, dir, "mockup.html", mockup);
                add_qa_tree_file(&mut replies, &base, "seed", "export.json", export);
                if pr == 16 || pr == 17 {
                    let digest = foreman_contract::sha256::sha256_hex;
                    let record = json!({
                        "version": 1, "mockup_sha256": digest(mockup.as_bytes()),
                        "export_sha256": digest(if pr == 16 { b"stale" } else { export.as_bytes() }),
                        "states": [{"state": "header", "checked": 1}],
                    });
                    add_qa_tree_file(&mut replies, &head, dir, "seed-check.yml", &record.to_string());
                }
                if pr == 14 {
                    add_qa_tree_file(&mut replies, &head, dir, "orphan.png", "orphan");
                }
                if pr == 18 {
                    add_qa_tree_file(&mut replies, &head, dir, "uncertified.yml", "states: invalid");
                }
                live_pulls.lock().unwrap().extend(replies);
            }
            if pr == 28 {
                add_qa_tree_file(&mut live_pulls.lock().unwrap(), &head, "", "generated.json", "{}");
            }
            live_pulls.lock().unwrap().insert(format!("/repos/{repo}/pulls/{pr}"), json!({
                "state": "open", "head": {"sha": head, "ref": branch},
                "base": {"sha": live_base, "ref": base_ref},
            }));
            let mut pull = make_pull(repo, pr, &head, &live_base);
            pull.branch = branch;
            pull.closing_issues = closing;
            store.upsert_pull(pull).await.unwrap();
            delta.set_files(repo, pr, &paths);
            github.state().compare_responses.insert(format!("{live_base}...{head}"), json!({
                "total_commits": if pr == 27 { 250 } else { 1 },
                "status": "ahead", "files": paths.iter().map(|name| json!({"filename": name, "status": "modified"})).collect::<Vec<_>>(),
            }));
            let run = json!({
                "id": 1000 + pr, "name": "Pair review", "head_sha": head, "status": "completed",
                "conclusion": "success", "app": {"id": QA_REVIEWER_APP, "slug": "pair"}, "pull_requests": [{"number": pr}],
            });
            let event = |run| json!({"action": "completed", "repository": {"full_name": repo}, "check_run": run});
            if pr == 7 {
                let mut untrusted = run.clone();
                untrusted["app"]["id"] = json!(9999);
                github.state().check_runs.push(untrusted.clone());
                wh.ok("check_run", "untrusted-review", event(untrusted)).await;
                let tracker = github.state();
                assert!(tracker.check_runs.iter().filter(|row| row["head_sha"] == head)
                    .all(|row| row["name"] != "Visual QA" && (row["name"] != "Visual QA classification"
                        || classification_text(row).get("delegation").is_none())));
            }
            github.state().check_runs.push(run.clone());
            wh.ok("check_run", &format!("review-{pr}"), event(run.clone())).await;
            if matches!(pr, 26 | 27) {
                assert!(get_pull(&daemon, pr).await.auto_merge, "PR {pr}");
                assert!(github.state().check_runs.iter().filter(|row| row["head_sha"] == head)
                    .all(|row| row["name"] != "Visual QA"), "PR {pr}");
                continue;
            }
            let (att, gate) = {
                let tracker = github.state();
                let att = tracker.check_runs.iter().rev().find(|row| row["head_sha"] == head && row["name"] == "Visual QA classification").unwrap();
                let gate = tracker.check_runs.iter().find(|row| row["head_sha"] == head && row["name"] == "Visual QA")
                    .unwrap_or_else(|| panic!("PR {pr} had no Visual QA check after Pair review: {att}"));
                (classification_text(att), gate.clone())
            };
            assert_eq!(att["classification"], "unknown", "PR {pr}");
            assert_eq!(att.get("delegation").is_some(), delegated, "PR {pr}: {att}");
            if delegated {
                assert_eq!(att["delegation"]["grant"], grant);
                assert!(att["delegation"]["revision"].as_i64().is_some_and(|revision| revision > 0));
                assert_eq!(att["delegation"]["decision_id"].as_str().unwrap().len(), 64);
            }
            assert_eq!(gate["conclusion"], if delegated {"success"} else {"action_required"}, "PR {pr}");
            assert_eq!(get_pull(&daemon, pr).await.auto_merge, delegated, "PR {pr}");
            assert_eq!(lane_state(&daemon, &attempt).await,
                if delegated { LaneState::ParkedArmed } else { LaneState::Running }, "PR {pr}");
            if pr == 7 {
                lookup_unavailable.store(true, Ordering::SeqCst);
                wh.ok("check_run", "review-during-repository-read-outage", event(run.clone())).await;
                lookup_unavailable.store(false, Ordering::SeqCst);
                {
                    let tracker = github.state();
                    let current = tracker.check_runs.iter().rev().find(|row| row["head_sha"] == head
                        && row["name"] == "Visual QA classification").unwrap();
                    assert_eq!(classification_text(current), att);
                    assert!(tracker.check_runs.iter().any(|row| row["head_sha"] == head
                        && row["name"] == "Visual QA" && row["conclusion"] == "success"));
                }
                github.state().check_runs.retain(|row| !(row["head_sha"] == head && row["name"] == "Visual QA"));
                wh.ok("check_run", "review-without-gate", event(run)).await;
                let tracker = github.state();
                assert!(tracker.check_runs.iter().any(|row| {
                    row["head_sha"] == head && row["name"] == "Visual QA" && row["conclusion"] == "success"
                }));
                assert_eq!(
                    tracker.check_runs.iter().filter(|row| row["head_sha"] == head && row["name"] == "Visual QA classification"
                        && classification_text(row).get("delegation").is_some()).count(),
                    1
                );
            }
        }
        daemon.shutdown().await.unwrap();
    });
}

#[test]
fn opened_non_ui_pull_publishes_visual_classification() {
    let tmp = TempDir::new().unwrap();
    let github = Arc::new(MockTrackerClient::new(1));
    let base = "b".repeat(40);
    let revisions = Arc::new(Mutex::new(HashMap::new()));
    github.override_response(Arc::new({
        let revisions = revisions.clone();
        move |tracker, _, call| match call {
            RecordedCall::RestGet(path) => revisions.lock().unwrap().get(path).cloned().map(Ok),
            RecordedCall::Rest {
                method: foremand::WriteMethod::Post,
                path,
                body: Some(check),
            } if path == "/repos/acme/app/check-runs" => {
                let mut check = check.clone();
                check["app"] = json!({"id": 1001});
                check["id"] = json!(1000 + tracker.check_runs.len());
                tracker.check_runs.push(check.clone());
                Some(Ok(check))
            }
            RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaHeadRepository") => {
                let deleted_fork = json!({"headRepository": null});
                Some(Ok(json!({"repository": {"pullRequest": deleted_fork}})))
            }
            _ => None,
        }
    }));
    let qa = start_visual_qa_mock(github.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let delta = Arc::new(MockDeltaClient::new());
        let endpoints = SidecarEndpoints {
            qa_founder: qa.socket_path.clone(),
            ..test_sidecars(&tmp)
        };
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints)
            .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
            .with_delta_client(delta.clone())
            .with_tracker_write(github.clone())
            .start()
            .await
            .unwrap();
        let mut repo = make_repo("acme/app");
        repo.config_yaml = Some(format!(
            "{}{}",
            TEST_CFG_YAML.replace("[CI]", "[CI, Visual QA]"),
            r#"visual_qa:
  scenario_dir: qa/scenarios
  ui_paths:
    - paths: ["ui/**"]
      recipes: ["recipes/screen#preview"]
  shared_paths:
    - paths: ["assets/**"]
      affects: ["recipes/screen#preview"]
  exemptions:
    - paths: ["ui/README.md"]
      reason: Documentation
    - paths: ["ui/blank.md"]
      reason: " "
  generated_acceptance:
    - path: generated.json
      recipes: ["recipes/screen#preview"]
"#
        ));
        let policy = foreman_contract::config::parse_config(repo.config_yaml.as_deref().unwrap())
            .unwrap()
            .visual_qa
            .unwrap();
        let digest =
            foreman_contract::sha256::canonical_json_digest(&serde_json::to_value(policy).unwrap());
        github.state().config_yaml = repo.config_yaml.clone();
        daemon.core().store.upsert_repo(repo).await.unwrap();
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        type Case = (
            u64,
            &'static [&'static str],
            Option<&'static [&'static str]>,
        );
        let cases: &[Case] = &[
            (1, &["src/lib.rs", "ui/README.md"], Some(&[])),
            (2, &["ui/view#mobile.ts"], Some(&["ui_paths_touched", "unverified_head_repository"])),
            (3, &["assets/shared.png"], Some(&["ui_paths_touched", "unverified_head_repository"])),
            (4, &["ui/blank.md"], Some(&["ui_paths_touched", "unverified_head_repository"])),
            (
                5,
                &[".github/foreman.yml"],
                Some(&["acceptance_inputs_changed"]),
            ),
            (
                6,
                &["qa/scenarios/a.json"],
                Some(&["acceptance_inputs_changed"]),
            ),
            (7, &["generated.json"], Some(&["acceptance_inputs_changed"])),
            (
                8,
                &["recipes/screen/checks.json"],
                Some(&["acceptance_inputs_changed"]),
            ),
            (
                9,
                &["recipes/screen/SKILL.md"],
                Some(&["acceptance_inputs_changed"]),
            ),
            (10, &[], None),
            (11, &["src/lib.rs"], Some(&[])),
            (12, &["ui/known.ts"], Some(&["ui_paths_touched"])),
            (15, &["src/lib.rs"], None),
            (16, &["src/lib.rs"], None),
        ];
        for &(pr, paths, expected_reasons) in cases {
            let head = format!("{pr:040x}");
            let live_base = if pr == 11 {
                "c".repeat(40)
            } else {
                base.clone()
            };
            revisions.lock().unwrap().insert(
                format!("/repos/acme/app/pulls/{pr}"),
                json!({
                    "state": "open", "head": {"sha": head},
                    "base": {"sha": live_base, "ref": if pr == 15 { "release" } else { "main" }},
                }),
            );
            if !paths.is_empty() {
                delta.set_files("acme/app", pr, paths);
            }
            let pinned_paths = if pr == 16 { &["ui/current.ts"][..] } else { paths };
            github.state().compare_responses.insert(format!("{live_base}...{head}"), json!({
                "status": "ahead", "files": pinned_paths.iter().map(|name| json!({"filename": name})).collect::<Vec<_>>(),
            }));
            if pr == 12 {
                let rich = json!({ "version": 1, "head_sha": head, "base_sha": base,
                    "classification": "ui", "policy_digest": digest });
                github.state().check_runs.push(json!({
                    "id": 800, "name": "Visual QA classification", "head_sha": head,
                    "external_id": format!("foreman-visual-attest:v1:{pr}:{head}"),
                    "status": "completed", "conclusion": "success",
                    "app": {"id": 1001},
                    "output": {"text": format!("<!-- foreman-visual-attest:v1 -->\n{rich}")},
                }));
            }
            let event = pr_ev("opened", pr, (&head, &base), &format!("pr-{pr}"), false);
            let opened = format!("open-{pr}");
            let duplicate = format!("duplicate-{pr}");
            tokio::join!(
                wh.ok("pull_request", &opened, event.clone()),
                wh.ok("pull_request", &duplicate, event),
            );
            let checks: Vec<_> = github
                .state()
                .check_runs
                .iter()
                .filter(|check| check["head_sha"] == head)
                .cloned()
                .collect();
            let Some(reasons) = expected_reasons else {
                assert!(checks.is_empty(), "PR {pr}: {checks:?}");
                continue;
            };
            let non_ui = reasons.is_empty();
            assert_eq!(
                checks.len(),
                if non_ui { 2 } else { 1 },
                "PR {pr}: {checks:?}"
            );
            assert_eq!(checks[0]["name"], "Visual QA classification");
            let text = checks[0]["output"]["text"].as_str().unwrap();
            let att: Value = serde_json::from_str(
                text.strip_prefix("<!-- foreman-visual-attest:v1 -->\n")
                    .unwrap(),
            )
            .unwrap();
            if pr == 12 {
                assert_eq!(att["classification"], "ui");
                continue;
            }
            assert_eq!(
                att,
                json!({"version": 1, "classification": if non_ui { "non-ui" } else { "unknown" },
                "head_sha": head, "base_sha": live_base, "policy_digest": digest, "obligations": [],
                "reason": non_ui.then_some("no_ui_paths_touched"), "reasons": reasons })
            );
            if non_ui {
                assert_eq!(checks[1]["name"], "Visual QA");
                assert_eq!(checks[1]["conclusion"], "success");
                assert_eq!(get_pull(&daemon, pr).await.base_sha, live_base);
            }
        }
        for (pr, source) in [(13, "checks"), (14, "catch-up")] {
            let head = format!("{pr:040x}");
            revisions.lock().unwrap().insert(
                format!("/repos/acme/app/pulls/{pr}"),
                json!({
                    "state": "open", "head": {"sha": head}, "base": {"sha": base, "ref": "main"},
                }),
            );
            seed_open_pull(&daemon, pr, &head, &base, None).await;
            delta.set_files("acme/app", pr, &["src/lib.rs"]);
            github.state().compare_responses.insert(format!("{base}...{head}"), json!({
                "status": "ahead", "files": [{"filename": "src/lib.rs"}],
            }));
            if source == "checks" {
                let spoofed = json!({"version": 1, "head_sha": head, "base_sha": base, "policy_digest": digest,
                    "classification": "ui", "obligations": [], "reasons": []});
                github.state().check_runs.push(json!({
                    "id": 9900, "name": "Visual QA classification", "head_sha": head,
                    "external_id": format!("foreman-visual-attest:v1:{pr}:{head}"),
                    "status": "completed", "conclusion": "success", "app": {"id": 9999},
                    "output": {"text": format!("<!-- foreman-visual-attest:v1 -->\n{spoofed}")},
                }));
                wh.ok("check_run", "pair-success", json!({
                    "action": "completed", "repository": {"full_name": "acme/app"},
                    "check_run": { "name": "Pair review", "head_sha": head, "status": "completed",
                        "conclusion": "success", "app": {"id": QA_REVIEWER_APP},
                        "pull_requests": [{"number": pr}] },
                })).await;
            } else {
                github.state().check_runs.push(json!({
                    "name": "Visual QA", "head_sha": head, "external_id": format!("pair-qa-gate:v1:{pr}:{head}"),
                    "status": "in_progress", "app": {"id": 3001},
                }));
                sync_watch_repo(&daemon).await;
            }
            assert!(
                github.state().check_runs.iter().any(|check| {
                    check["external_id"] == format!("pair-qa-gate:v1:{pr}:{head}")
                        && check["conclusion"] == "success"
                }),
                "{source}"
            );
        }
        let head = format!("{:040x}", 1);
        let files_key = ("acme/app".into(), 1);
        let files = delta.0.lock().unwrap().pull_files.remove(&files_key).unwrap();
        wh.ok(
            "pull_request",
            "repeated-push-1",
            pr_ev("synchronize", 1, (&head, &base), "pr-1", false),
        )
        .await;
        delta.0.lock().unwrap().pull_files.insert(files_key, files);
        let gate_id = format!("pair-qa-gate:v1:1:{head}");
        let gate = github.state().check_runs.iter().find(|row| row["external_id"] == gate_id).cloned().unwrap();
        assert_eq!(gate["conclusion"], "success", "PR 1 without a file listing");

        let new_base = "c".repeat(40);
        let current_config = github.state().config_yaml.as_ref().unwrap().replace("ui/**", "src/**");
        github.state().file_at_ref.insert(format!("{new_base}:.github/foreman.yml"), Some(current_config));
        github.state().compare_responses.insert(format!("{new_base}...{head}"), json!({
            "status": "ahead", "files": [{"filename": "src/lib.rs"}, {"filename": "ui/README.md"}],
        }));
        revisions.lock().unwrap().insert("/repos/acme/app/pulls/1".to_owned(), json!({
            "state": "open", "head": {"sha": head}, "base": {"sha": new_base, "ref": "main"},
        }));
        delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
            base_sha: new_base.clone(),
            base_ref: "main".into(),
            ..watch_delta_pull(1, "open", &head, vec![1])
        }]);
        sync_watch_repo(&daemon).await;
        let runs = github.state().check_runs.clone();
        let gate = runs.iter().find(|row| row["external_id"] == format!("pair-qa-gate:v1:1:{head}")).unwrap();
        assert_eq!(gate["conclusion"], "action_required");
        let att = runs.iter().rev().find(|row| row["external_id"] == format!("foreman-visual-attest:v1:1:{head}")).unwrap();
        assert_eq!(att["conclusion"], "neutral");
        let text = att["output"]["text"].as_str().unwrap();
        let attestation: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(attestation["base_sha"], new_base);
        assert_eq!(attestation["reasons"], json!(["ui_paths_touched", "unverified_head_repository"]));
        for (pr, superseded) in [(13, true), (14, false)] {
            let head = format!("{pr:040x}");
            let gate_id = format!("pair-qa-gate:v1:{pr}:{head}");
            revisions.lock().unwrap().insert(format!("/repos/acme/app/pulls/{pr}"), json!({
                "state": "open", "head": {"sha": head}, "base": {"sha": new_base, "ref": "main"},
            }));
            if superseded {
                github.state().check_runs.push(json!({
                    "id": 9901, "name": "Visual QA", "head_sha": head, "external_id": gate_id,
                    "status": "completed", "conclusion": "success", "app": {"id": 3001},
                    "output": {"text": "<!-- pair-qa-gate:v1 -->\n{\"reasons\":[]}"},
                }));
            }
            {
                let mut state = delta.0.lock().unwrap();
                state.pull_files.remove(&("acme/app".into(), pr));
                state.pulls = Some(vec![DeltaPull {
                    base_sha: new_base.clone(),
                    base_ref: "main".into(),
                    ..watch_delta_pull(pr, "open", &head, vec![pr])
                }]);
            }
            sync_watch_repo(&daemon).await;
            let runs = &github.state().check_runs;
            let original = runs.iter().find(|run| run["external_id"] == gate_id).unwrap();
            assert_eq!(original["conclusion"], if superseded { "success" } else { "action_required" });
        }
        assert!(
            qa.captured
                .lock()
                .unwrap()
                .iter()
                .filter(|(op, _)| op == "qa.gate")
                .all(|(_, params)| match params["pr"].as_u64() {
                    Some(1 | 13 | 14) => params["base_sha"] == base,
                    Some(11) => params["base_sha"] == new_base,
                    _ => false,
                })
        );
        daemon.shutdown().await.unwrap();
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackfillRevision {
    Stable,
    HeadMoved,
    BaseMovedDuringCompare,
    Retargeted,
    Closed,
    Draft,
}

#[test]
fn pair_review_backfills_visual_qa_at_live_pull_base() {
    use BackfillRevision::*;

    let tmp = TempDir::new().unwrap();
    let github = Arc::new(MockTrackerClient::new(1));
    let qa = start_visual_qa_mock(github.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let delta = Arc::new(MockDeltaClient::new());
        let endpoints = SidecarEndpoints {
            qa_founder: qa.socket_path.clone(),
            ..test_sidecars(&tmp)
        };
        let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints)
            .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
            .with_delta_client(delta.clone())
            .with_tracker_write(github.clone())
            .start()
            .await
            .unwrap();
        let store = &daemon.core().store;
        let cached_base = "b".repeat(40);
        let live_base = "c".repeat(40);
        let config = format!("{TEST_CFG_YAML}visual_qa:\n  scenario_dir: qa\n  ui_paths: []\n");
        let mut repo = make_repo("acme/app");
        repo.config_yaml = Some(config.clone());
        repo.default_sha = Some(live_base.clone());
        store.upsert_repo(repo).await.unwrap();
        let policy_ref = format!("{live_base}:.github/foreman.yml");
        github
            .state()
            .file_at_ref
            .insert(policy_ref.clone(), Some(config));
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
        let cases = [
            Stable,
            HeadMoved,
            BaseMovedDuringCompare,
            Retargeted,
            Closed,
            Draft,
        ];
        for (index, case) in cases.into_iter().enumerate() {
            let pr = index as u64 + 1;
            let head = format!("{pr:040x}");
            let mut pull = make_pull("acme/app", pr, &head, &cached_base);
            pull.draft = case == Draft;
            pull.updated_at = BOOT_NOW - 10;
            pull.checks_json = serde_json::to_string(&[DeltaCheckRun {
                name: "Pair review".into(),
                state: "SUCCESS".into(),
                issuer: None,
                id: None,
                app_id: Some(QA_REVIEWER_APP),
            }])
            .unwrap();
            store.upsert_pull(pull).await.unwrap();
            delta.set_files("acme/app", pr, &["src/lib.rs"]);
            let range = format!("{live_base}...{head}");
            github.state().compare_responses.insert(
                range.clone(),
                json!({
                    "status": "ahead", "files": [{"filename": "src/lib.rs"}],
                }),
            );
            let compare_path = format!("/repos/acme/app/compare/{range}?per_page=1");
            let pull_path = format!("/repos/acme/app/pulls/{pr}");
            let mut live_pull = json!({
                "state": "open", "draft": case == Draft, "head": {"sha": head},
                "base": {"sha": live_base, "ref": "main"},
            });
            match case {
                HeadMoved => live_pull["head"]["sha"] = json!("e".repeat(40)),
                Retargeted => live_pull["base"]["ref"] = json!("release"),
                Closed => live_pull["state"] = json!("closed"),
                _ => {}
            }
            github.clear();
            github.override_response(Arc::new({
                let compare_path = compare_path.clone();
                let compared = AtomicBool::new(false);
                move |_, _, call| {
                    let RecordedCall::RestGet(path) = call else {
                        return None;
                    };
                    if path == &compare_path {
                        compared.store(true, Ordering::Relaxed);
                    }
                    if path != &pull_path {
                        return None;
                    }
                    let mut live = live_pull.clone();
                    if case == BaseMovedDuringCompare && compared.load(Ordering::Relaxed) {
                        live["base"]["sha"] = json!("d".repeat(40));
                    }
                    Some(Ok(live))
                }
            }));
            wh.ok(
                "check_run",
                &format!("pair-success-{pr}"),
                json!({
                    "action": "completed", "repository": {"full_name": "acme/app"},
                    "check_run": {"name": "Pair review", "head_sha": head, "status": "completed",
                        "conclusion": "success", "app": {"id": QA_REVIEWER_APP},
                        "pull_requests": [{"number": pr}]},
                }),
            )
            .await;
            let checks: Vec<_> = github
                .state()
                .check_runs
                .iter()
                .filter(|check| check["head_sha"] == head)
                .cloned()
                .collect();
            if matches!(case, Stable | Draft) {
                let names: Vec<_> = checks
                    .iter()
                    .map(|check| check["name"].as_str().unwrap())
                    .collect();
                assert_eq!(names, ["Visual QA classification", "Visual QA"], "{case:?}");
                assert!(
                    checks.iter().all(|check| check["conclusion"] == "success"),
                    "{case:?}"
                );
                let text = checks[0]["output"]["text"].as_str().unwrap();
                let attestation: Value =
                    serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
                assert_eq!(attestation["base_sha"], live_base, "{case:?}");
                assert!(
                    qa.captured.lock().unwrap().iter().any(|(op, params)| {
                        op == "qa.gate"
                            && params["pr"] == pr
                            && params["head_sha"] == head
                            && params["base_sha"] == live_base
                    }),
                    "{case:?}"
                );
            } else {
                assert!(checks.is_empty(), "{case:?}: {checks:?}");
            }
            let compared = matches!(case, Stable | BaseMovedDuringCompare | Draft);
            let calls = github.calls();
            assert_eq!(
                calls.iter().any(|call| matches!(
                    call, RecordedCall::GraphqlQuery(_, vars) if vars["expr"] == policy_ref
                )),
                compared,
                "{case:?}"
            );
            assert_eq!(
                calls.iter().any(|call| matches!(
                    call, RecordedCall::RestGet(path) if path == &compare_path
                )),
                compared,
                "{case:?}"
            );
            let stored = get_pull(&daemon, pr).await;
            let expected_base = if matches!(case, HeadMoved | Closed) {
                &cached_base
            } else {
                &live_base
            };
            assert_eq!(&stored.base_sha, expected_base, "{case:?}");
            assert_eq!(stored.updated_at, BOOT_NOW - 10, "{case:?}");
        }
        daemon.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn default_visual_result_requires_a_default_qa_check_on_a_known_merge() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let repo = "acme/app";
    let store = &daemon.core().store;
    let mut record = store.get_repo(repo).await.unwrap().unwrap();
    record.config_yaml = Some(format!(
        "{TEST_CFG_YAML}visual_qa:\n  scenario_dir: qa\n  ui_paths: []\n"
    ));
    store.upsert_repo(record).await.unwrap();
    sync_watch_repo(&daemon).await;
    assert!(
        store
            .list_main_health_commits(repo)
            .await
            .unwrap()
            .is_none()
    );
    let commit = "b".repeat(40);
    delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
        base_ref: "main".into(),
        merge_sha: Some(commit.clone()),
        ..watch_delta_pull(9, "merged", &"a".repeat(40), vec![9])
    }]);
    for (name, state) in [
        ("Visual QA (default branch)", "FAILURE"),
        ("Visual QA (default branch)", "FAILURE"),
        ("Visual QA (default branch)", "PENDING"),
        ("Visual QA", "FAILURE"),
    ] {
        delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
            oid: commit.clone(),
            checks: vec![commit_check(name, state)],
        }]);
        sync_watch_repo(&daemon).await;
        let events: Vec<_> = ingress_events(&daemon)
            .await
            .into_iter()
            .filter(|event| matches!(event, WatchEvent::VisualDefaultResult { .. }))
            .collect();
        assert_eq!(events.len(), 1, "{name}: {state}");
        assert!(matches!(&events[0], WatchEvent::VisualDefaultResult {
            commit: sha, pr: 9, status, scenarios, run_id, reason: Some(reason), ..
        } if sha == &commit && status == "failed" && scenarios.is_empty() && run_id.starts_with(&commit) && reason == "FAILURE"));
    }
    daemon.shutdown().await.unwrap();
}

const QA_PR: u64 = 7;
const QA_SCENARIO: &str = "qa/designs/7-demo/header.json";
const QA_OTHER_SCENARIO: &str = "qa/designs/8-other/header.json";
const QA_CONFIG: &str = "visual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: [ui/**]\n      recipes: [recipes/screen#header]\n";
const QA_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";

struct QaIngressFixture {
    daemon: ForemandDaemon,
    github: Arc<MockTrackerClient>,
    delta: Arc<MockDeltaClient>,
    replies: Arc<Mutex<HashMap<String, Value>>>,
    sidecar: Arc<QaIngressSidecar>,
    requests: mpsc::UnboundedReceiver<(String, Value)>,
    task: JoinHandle<()>,
    diag: JoinHandle<()>,
    transfers: mpsc::UnboundedReceiver<DiagnosticRequest>,
    mirrors: MirrorManager,
    separate_mirror: bool,
    _origin: TestGitRepo,
    pin: String,
    base: String,
    commit: String,
    heads: Vec<String>,
}

struct QaIngressSidecar {
    feed: WatchFeed,
    requests: mpsc::UnboundedSender<(String, Value)>,
    active: Mutex<HashMap<String, oneshot::Sender<()>>>,
}

impl QaIngressSidecar {
    async fn dispatch(&self, op: &str, params: Value) -> Result<Value, foreman_protocol::RpcError> {
        match op {
            "qa.watch_events" => Ok(json!(*self.feed.0.lock().unwrap())),
            "qa.ping" => Ok(json!({"app_identities": {
                "foreman_app_id": 1001, "qa_app_id": 3001, "reviewer_app_id": QA_REVIEWER_APP
            }})),
            "qa.assess" => {
                let (done, completion) = oneshot::channel();
                let id = params["run_id"].as_str().unwrap().to_owned();
                self.active.lock().unwrap().insert(id, done);
                self.event(&params, json!({"state": "started", "pid": 42}));
                self.requests.send((op.to_owned(), params)).unwrap();
                completion.await.unwrap();
                Ok(json!({"verdict": "passed"}))
            }
            "qa.cancel" => {
                let id = params["run_id"].as_str().unwrap();
                let cancelled = self
                    .active
                    .lock()
                    .unwrap()
                    .remove(id)
                    .is_some_and(|done| done.send(()).is_ok());
                self.requests.send((op.to_owned(), params)).unwrap();
                Ok(json!({"cancelled": cancelled, "count": usize::from(cancelled)}))
            }
            "qa.gate" => {
                self.requests.send((op.to_owned(), params)).unwrap();
                Ok(json!({"evaluation": {"conclusion": "success"}}))
            }
            _ => panic!("unexpected RPC {op}"),
        }
    }

    fn event(&self, params: &Value, change: Value) {
        let mut row = json!({
            "id": Uuid::new_v4(), "repo": "acme/app", "pr": params["pr"],
            "head_sha": params["head_sha"], "ts_unix": BOOT_NOW,
            "run_id": params["run_id"], "target": params["target"],
        });
        row.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        self.feed.0.lock().unwrap().push(row);
    }

    fn finish(&self, assessed: &Value) {
        self.event(
            assessed,
            json!({"state": "result", "status": "passed", "reason": null}),
        );
        self.active
            .lock()
            .unwrap()
            .remove(assessed["run_id"].as_str().unwrap())
            .unwrap()
            .send(())
            .unwrap();
    }
}

fn serve_qa_ingress(path: &Path, sidecar: Arc<QaIngressSidecar>) -> JoinHandle<()> {
    let listener = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(result) = connections.join_next(), if !connections.is_empty() => result.unwrap(),
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.unwrap();
                    let sidecar = sidecar.clone();
                    connections.spawn(async move {
                        let mut reader = FrameReader::new();
                        while let Ok(Some(req)) = reader.read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES).await {
                            let op = req.validate().unwrap().to_owned();
                            let response = match sidecar.dispatch(&op, req.params).await {
                                Ok(value) => RpcResponse::ok(req.id, value),
                                Err(err) => RpcResponse::err(req.id, err),
                            };
                            if write_json_frame(&mut stream, &response, MAX_CONTROL_FRAME_BYTES).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        }
    })
}

fn qa_github_fixture(base: &str, commit: &str) -> HashMap<String, Value> {
    let png = base64::engine::general_purpose::STANDARD
        .decode(QA_PNG)
        .unwrap();
    let scenario = json!({
        "version": 1, "repository": "acme/app", "implementation": {"commit": base},
        "reference": {"kind": "approved_design", "revision": "approved", "path": "header.png",
            "sha256": foreman_contract::sha256::sha256_hex(&png)},
        "state": {"scenario": "Header", "id": "header"}, "fixture": {"identity": "fixture"},
        "recipe": {"reference": "recipes/screen#header", "revision": "declaration"},
        "viewport": {"width": 1, "height": 1, "scale": 1.0},
        "acceptance": {"details": ["Header is visible"], "accepted_differences": []},
    });
    let mut other_scenario = scenario.clone();
    other_scenario["acceptance"]["details"] = json!(["Header is visible in the compact layout"]);
    let other_scenario = other_scenario.to_string();
    let other_oid = "d".repeat(40);
    let design = "states:\n- state: Empty\n  reference: empty.png\n  reason: Fixture unavailable\n";
    let blobs = [
        ("a".repeat(40), scenario.to_string().into_bytes()),
        ("b".repeat(40), png),
        ("c".repeat(40), design.as_bytes().to_vec()),
    ];
    let entries = ["header.json", "header.png", "uncertified.yml", "empty.png"].into_iter()
        .zip(blobs.iter().chain(blobs.iter().skip(1))).map(|(name, (oid, bytes))| {
            json!({"name": name, "oid": oid, "size": bytes.len(), "mode": 0o100644})
        }).collect::<Vec<_>>();
    let mut replies = HashMap::from([
        (
            format!("{base}:{QA_SCENARIO}"),
            json!({"text": scenario.to_string(), "isTruncated": false}),
        ),
        (
            format!("{base}:{QA_OTHER_SCENARIO}"),
            json!({"text": other_scenario, "isTruncated": false}),
        ),
        (
            format!("{base}:qa"),
            json!({"entries": [{"name": "designs", "oid": base, "size": 0, "mode": 0o040000}]}),
        ),
        (
            format!("{base}:qa/designs"),
            json!({"entries": [
                {"name": "7-demo", "oid": base, "size": 0, "mode": 0o040000},
                {"name": "8-other", "oid": base, "size": 0, "mode": 0o040000},
            ]}),
        ),
        (
            format!("{base}:qa/designs/7-demo"),
            json!({"entries": entries}),
        ),
        (
            format!("{base}:qa/designs/8-other"),
            json!({"entries": [
                {"name": "header.json", "oid": other_oid, "size": other_scenario.len(), "mode": 0o100644},
                entries[1],
            ]}),
        ),
        (
            format!("{commit}:qa/designs/7-demo"),
            json!({"entries": entries}),
        ),
        (
            format!("{commit}:qa/designs"),
            json!({"entries": [{"name": "7-demo", "oid": commit, "size": 0, "mode": 0o040000}]}),
        ),
        (
            format!("merge:{commit}"),
            json!({"parents": {"nodes": [{"oid": base}]},
            "associatedPullRequests": {"nodes": [{"number": QA_PR, "merged": true,
                "baseRefName": "main", "mergeCommit": {"oid": commit},
                "closingIssuesReferences": {"nodes": []}}]}}),
        ),
    ]);
    for (oid, bytes) in blobs
        .into_iter()
        .chain([(other_oid, other_scenario.into_bytes())])
    {
        replies.insert(
            format!("/repos/acme/app/git/blobs/{oid}"),
            json!({
                "encoding": "base64", "size": bytes.len(), "sha": oid,
                "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
        );
    }
    replies
}

fn add_qa_tree_file(
    replies: &mut HashMap<String, Value>,
    sha: &str,
    dir: &str,
    name: &str,
    text: &str,
) {
    let oid = &foreman_contract::sha256::sha256_hex(text.as_bytes())[..40];
    let tree = replies
        .entry(format!("{sha}:{dir}"))
        .or_insert_with(|| json!({"entries": []}));
    let entries = tree["entries"].as_array_mut().unwrap();
    entries.retain(|entry| entry["name"] != name);
    entries.push(json!({"name": name, "oid": oid, "size": text.len(), "mode": 0o100644}));
    replies.insert(
        format!("/repos/acme/app/git/blobs/{oid}"),
        json!({
            "encoding": "base64", "size": text.len(), "sha": oid,
            "content": base64::engine::general_purpose::STANDARD.encode(text),
        }),
    );
}

impl QaIngressFixture {
    async fn start(tmp: &TempDir, separate_mirror: bool) -> Self {
        let origin = TestGitRepo::named("acme", "app");
        let pin = origin.commit_file("recipe.txt", b"reviewed recipe", "recipe");
        let base = origin.commit_file("ui/header.ts", b"base", "base");
        origin.push_ref("main");
        let config = test_config(tmp.path(), Some("ingress-secret"));
        let mirrors = MirrorManager::new(config.mirrors_root.clone());
        let slug = RepoSlug::parse("acme/app").unwrap();
        mirrors
            .ensure_mirror(&slug, origin.origin_url())
            .await
            .unwrap();
        let commit = origin.commit_file("ui/header.ts", b"merged", "merged");
        let heads = (1..=4)
            .map(|id| origin.commit_file("ui/header.ts", &[id], "pull"))
            .collect::<Vec<_>>();
        origin.push_ref("main");
        assert!(!mirrors.has_commit(&slug, &heads[0]).await.unwrap());
        let github = Arc::new(MockTrackerClient::new(1));
        let replies = Arc::new(Mutex::new(qa_github_fixture(&base, &commit)));
        github.override_response(Arc::new({
            let replies = replies.clone();
            let pin = pin.clone();
            move |tracker, _, call| {
                let replies = replies.lock().unwrap();
                match call {
                    RecordedCall::RestGet(path) => replies.get(path).cloned().map(Ok),
                    RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaHeadRepository") => {
                        let name = replies.get("head_repository").and_then(Value::as_str).unwrap_or("acme/app");
                        Some(Ok(json!({"repository": {"pullRequest": {"headRepository": {"nameWithOwner": name}}}})))
                    }
                    RecordedCall::GraphqlQuery(query, vars) if query.contains("VisualQaTree") =>
                        Some(Ok(json!({"repository": {"object": replies.get(vars["expr"].as_str().unwrap())}}))),
                    RecordedCall::GraphqlQuery(query, vars) if query.contains("VisualQaScenarios") => {
                        let entries = vars.as_object().unwrap().iter().filter_map(|(key, value)| {
                            let index = key.strip_prefix("path")?;
                            Some((format!("entry{index}"), replies.get(value.as_str()?).cloned().unwrap_or(Value::Null)))
                        }).collect::<serde_json::Map<_, _>>();
                        Some(Ok(json!({"repository": entries})))
                    }
                    RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaDeclarationPin") =>
                        Some(Ok(json!({"repository": {"object": {"history": {"nodes": [{"oid": pin}]}}}}))),
                    RecordedCall::GraphqlQuery(query, vars) if query.contains("VisualQaMerge") =>
                        Some(Ok(json!({"repository": {"object": replies.get(&format!("merge:{}", vars["sha"].as_str().unwrap()))}}))),
                    RecordedCall::Rest { method: foremand::WriteMethod::Post, path, body: Some(value) }
                    if path == "/repos/acme/app/check-runs" => {
                        let mut check = value.clone();
                        check["app"] = json!({"id": 1001});
                        check["id"] = json!(1000 + tracker.check_runs.len());
                        tracker.check_runs.push(check.clone());
                        Some(Ok(check))
                    }
                    _ => None,
                }
            }
        }));
        let endpoints = test_sidecars(tmp);
        let mirror_root = config.mirrors_root.canonicalize().unwrap();
        let (transfers, diag) = configured_diagnostic_socket(
            &endpoints.diag,
            &WatchFeed::default(),
            if separate_mirror {
                mirror_root.with_file_name("diagnostic-git")
            } else {
                mirror_root
            },
        );
        let (send, requests) = mpsc::unbounded_channel();
        let sidecar = Arc::new(QaIngressSidecar {
            feed: WatchFeed::default(),
            requests: send,
            active: Mutex::default(),
        });
        let task = serve_qa_ingress(&endpoints.qa_founder, sidecar.clone());
        let delta = Arc::new(MockDeltaClient::new());
        let daemon = ForemandBuilder::new(config)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(endpoints)
            .assume_no_workflow_changes()
            .with_clock(AtomicClock::arc(BOOT_NOW))
            .with_delta_client(delta.clone())
            .with_tracker_write(github.clone())
            .with_merge_planner(Arc::new(ApproveMergePlan))
            .start()
            .await
            .unwrap();
        let mut repo = make_repo("acme/app");
        repo.checkout_path = Some(origin.origin_url().into());
        repo.config_yaml = Some(format!("{TEST_CFG_YAML}{QA_CONFIG}"));
        repo.default_sha = Some(base.clone());
        github.state().config_yaml = repo.config_yaml.clone();
        let recipe =
            json!({"environment": "isolated", "launch": {"timeoutSeconds": 600}, "checks": [{
                "id": "header", "drive": {"argv": ["app-check"]},
                "state": {"scenario": "Header", "id": "header"}, "fixture": "fixture",
                "recording": "video", "regions": {"header": "#header"},
                "captures": [{"op": "navigate", "path": "/screen"},
                    {"op": "screenshot", "name": "header", "region": "header"},
                    {"op": "screenshot", "name": "viewport"}],
            }]})
            .to_string();
        github
            .state()
            .file_at_ref
            .insert(format!("{pin}:recipes/screen/checks.json"), Some(recipe));
        daemon.core().store.upsert_repo(repo).await.unwrap();
        sync_watch_repo(&daemon).await;
        Self {
            daemon,
            github,
            delta,
            replies,
            sidecar,
            requests,
            task,
            diag,
            transfers,
            mirrors,
            separate_mirror,
            _origin: origin,
            pin,
            base,
            commit,
            heads,
        }
    }

    fn live_head(&self, head: &str) {
        self.replies.lock().unwrap().insert(
            format!("/repos/acme/app/pulls/{QA_PR}"),
            json!({
                "state": "open", "head": {"sha": head}, "base": {"sha": self.base, "ref": "main"},
            }),
        );
        self.delta.set_files("acme/app", QA_PR, &["ui/header.ts"]);
        self.github.state().compare_responses.insert(
            format!("{}...{head}", self.base),
            json!({
                "status": "ahead", "files": [{"filename": "ui/header.ts"}],
            }),
        );
    }

    fn webhook(&self) -> WhClient {
        WhClient::new(self.daemon.webhook_addr().unwrap(), Some("ingress-secret"))
    }

    fn record_pair_review(&self, head: &str, id: u64, app: u64, conclusion: Option<&str>) -> Value {
        let status = if conclusion.is_some() {
            "completed"
        } else {
            "in_progress"
        };
        let run = json!({
            "id": id, "name": "Pair review", "head_sha": head, "status": status,
            "conclusion": conclusion, "app": {"id": app}, "pull_requests": [{"number": QA_PR}],
        });
        let mut tracker = self.github.state();
        tracker.check_runs.retain(|check| check["id"] != id);
        tracker.check_runs.push(run.clone());
        run
    }

    async fn complete_pair_review(&self, head: &str, id: u64, app: u64, conclusion: &str) {
        let run = self.record_pair_review(head, id, app, Some(conclusion));
        self.webhook()
            .ok(
                "check_run",
                &format!("review-{id}"),
                json!({
                    "action": "completed", "repository": {"full_name": "acme/app"}, "check_run": run,
                }),
            )
            .await;
    }

    fn classifications(&self, head: &str) -> Vec<Value> {
        self.github
            .state()
            .check_runs
            .iter()
            .filter(|check| {
                check["head_sha"] == head && check["name"] == "Visual QA classification"
            })
            .map(|check| {
                assert_eq!(check["conclusion"], "success");
                let text = check["output"]["text"].as_str().unwrap();
                serde_json::from_str(text.lines().nth(1).unwrap()).unwrap()
            })
            .collect()
    }

    fn classification(&self, head: &str) -> Value {
        let mut checks = self.classifications(head);
        assert_eq!(checks.len(), 1, "expected one classification for {head}");
        checks.pop().unwrap()
    }

    fn assert_no_qa_dispatch(&self) {
        assert_eq!(self.requests.len(), 0, "unexpected Visual QA RPC");
        assert_eq!(
            self.transfers.len(),
            0,
            "unexpected diagnostic mirror transfer"
        );
    }

    fn checked_head_repository(&self) -> bool {
        self.github.calls().iter().any(|call| {
            matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaHeadRepository"))
        })
    }

    async fn next(&mut self, operation: &str) -> Value {
        let (op, params) = tokio::time::timeout(HANG_GUARD, self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("QA ingress fixture did not receive {operation}"))
            .expect("QA ingress sidecar disconnected");
        assert_eq!(operation, op);
        params
    }

    async fn assessment(&mut self, head: &str) -> Value {
        tokio::time::timeout(HANG_GUARD, async {
            if self.separate_mirror {
                for sha in [head, &self.base, &self.pin] {
                    let sync = tokio::select! {
                        request = self.requests.recv() => panic!("QA request preceded mirror sync: {request:?}"),
                        sync = self.transfers.recv() => sync.unwrap(),
                    };
                    assert_eq!(sync.request.op(), Some("diag.sync_mirror"));
                    assert_eq!(sync.request.params, json!({
                        "repo": "acme/app", "commit_sha": sha,
                        "source_mirror_root": self.mirrors.root().canonicalize().unwrap(),
                    }));
                    sync.reply.send(Ok(json!({"synced": true, "already_present": false}))).unwrap();
                }
            }
            let assessed = tokio::select! {
                request = self.requests.recv() => request.unwrap(),
                _ = self.transfers.recv() => panic!("unexpected diagnostic mirror transfer"),
            };
            assert_eq!(assessed.0, "qa.assess");
            let slug = RepoSlug::parse("acme/app").unwrap();
            for sha in [head, &self.base, &self.pin] {
                assert!(self.mirrors.has_commit(&slug, sha).await.unwrap());
            }
            assessed.1
        }).await.expect("Visual QA assessment was not dispatched")
    }

    async fn stop(self) {
        self.daemon.shutdown().await.unwrap();
        self.task.abort();
        self.diag.abort();
    }
}

fn assert_ui_classification(rig: &QaIngressFixture, assessed: &Value) {
    let att = rig.classification(assessed["head_sha"].as_str().unwrap());
    let [screen] = assessed["screens"].as_array().unwrap().as_slice() else {
        panic!("expected one screen in {assessed}");
    };
    assert_eq!(att["classification"], "ui");
    assert_eq!(att["base_sha"], rig.base);
    assert_eq!(att["policy_digest"], assessed["policy_digest"]);
    assert_eq!(
        att["obligations"],
        json!([{
            "recipe": "recipes/screen#header", "scenario": QA_SCENARIO, "review_id": screen["review_id"],
        }])
    );
    assert_eq!(
        att["uncertified_states"],
        json!([{
            "issue": QA_PR, "state": "Empty", "reference": "qa/designs/7-demo/empty.png",
            "reason": "Fixture unavailable",
        }])
    );
    assert_eq!(screen["recipe_revision"], rig.pin);
    assert_eq!(screen["check_id"], "header");
    assert_eq!(screen["timeout_secs"], 780);
    assert_eq!(
        screen["state"],
        json!({"scenario": "Header", "id": "header"})
    );
    assert_eq!(screen["reference_png_b64"], QA_PNG);
    assert_eq!(screen["acceptance_details"], json!(["Header is visible"]));
    assert_eq!(
        screen["steps"][0],
        json!({"action": "navigate", "url": "/screen"})
    );
    assert_eq!(screen["steps"][2]["selector"], "#header");
    assert_eq!(
        screen["steps"][3],
        json!({"action": "screenshot", "full_page": false})
    );
}

fn assert_no_visual_tree_reads(github: &MockTrackerClient) {
    let reads = github
        .calls()
        .into_iter()
        .filter(|call| match call {
            RecordedCall::GraphqlQuery(query, _) => {
                query.contains("VisualQaTree") || query.contains("VisualQaScenarios")
            }
            RecordedCall::RestGet(path) => path.contains("/git/blobs/"),
            _ => false,
        })
        .collect::<Vec<_>>();
    assert!(reads.is_empty(), "{reads:?}");
}

#[tokio::test]
async fn ui_assessment_waits_for_current_pair_approval_and_cancels_stale_heads() {
    let tmp = TempDir::new().unwrap();
    let mut rig = QaIngressFixture::start(&tmp, true).await;
    let wh = rig.webhook();
    let [first, second, third, fourth]: [String; 4] = rig.heads.clone().try_into().unwrap();
    rig.live_head(&first);
    let open = |head: &str, base: &str, action| pr_ev(action, QA_PR, (head, base), "ui", false);
    wh.ok("pull_request", "ui-open", open(&first, &rig.base, "opened"))
        .await;
    assert_eq!(rig.classification(&first)["classification"], "ui");
    rig.assert_no_qa_dispatch();

    rig.github.clear();
    rig.record_pair_review(&first, 1, QA_REVIEWER_APP, None);
    sync_watch_repo(&rig.daemon).await;
    assert_eq!(rig.classification(&first)["classification"], "ui");
    assert!(!rig.checked_head_repository());
    rig.assert_no_qa_dispatch();
    rig.complete_pair_review(&first, 1, QA_REVIEWER_APP, "action_required")
        .await;
    rig.assert_no_qa_dispatch();

    rig.live_head(&second);
    rig.record_pair_review(&second, 2, QA_REVIEWER_APP, Some("success"));
    rig.record_pair_review(&second, 3, QA_REVIEWER_APP, None);
    wh.ok(
        "pull_request",
        "ui-change",
        open(&second, &rig.base, "synchronize"),
    )
    .await;
    assert_eq!(rig.classification(&second)["classification"], "ui");
    rig.assert_no_qa_dispatch();
    rig.github.clear();
    rig.complete_pair_review(&second, 4, 9999, "success").await;
    assert!(!rig.checked_head_repository());
    rig.assert_no_qa_dispatch();

    rig.complete_pair_review(&second, 3, QA_REVIEWER_APP, "success")
        .await;
    assert!(rig.checked_head_repository());
    let second_run = rig.assessment(&second).await;
    assert_eq!(second_run["head_sha"], second);
    assert_ui_classification(&rig, &second_run);

    rig.github.clear();
    wh.ok(
        "pull_request",
        "ui-duplicate",
        open(&second, &rig.base, "opened"),
    )
    .await;
    sync_watch_repo(&rig.daemon).await;
    rig.assert_no_qa_dispatch();
    assert_no_visual_tree_reads(&rig.github);

    rig.live_head(&third);
    wh.ok(
        "pull_request",
        "ui-next-head",
        open(&third, &rig.base, "synchronize"),
    )
    .await;
    assert_eq!(rig.next("qa.cancel").await["run_id"], second_run["run_id"]);
    assert_eq!(rig.classification(&third)["classification"], "ui");
    rig.assert_no_qa_dispatch();

    rig.github.clear();
    rig.record_pair_review(&third, 5, QA_REVIEWER_APP, Some("success"));
    let suite = json!({
        "action": "completed", "repository": {"full_name": "acme/app"},
        "check_suite": {"head_sha": third, "pull_requests": [{"number": QA_PR}]},
    });
    let spoofed = json!([{ "id": 5, "name": "Pair review", "state": "SUCCESS", "app_id": 9999 }]);
    rig.delta
        .0
        .lock()
        .unwrap()
        .pull_checks
        .insert(third.clone(), serde_json::from_value(spoofed).unwrap());
    wh.ok("check_suite", "spoofed-suite", suite.clone()).await;
    assert!(!rig.checked_head_repository());
    rig.assert_no_qa_dispatch();
    rig.delta.0.lock().unwrap().pull_checks.insert(
        third.clone(),
        vec![DeltaCheckRun {
            name: "Pair review".into(),
            state: "SUCCESS".into(),
            issuer: Some("pair".into()),
            id: Some(5),
            app_id: Some(QA_REVIEWER_APP),
        }],
    );
    let pending = rig.record_pair_review(&third, 5, QA_REVIEWER_APP, None);
    let rerequested = json!({
        "action": "rerequested", "repository": {"full_name": "acme/app"}, "check_run": pending,
    });
    let (entered, release) = rig.delta.gate_checks();
    let refresh = wh.ok("check_suite", "stale-suite", suite.clone());
    tokio::pin!(refresh);
    tokio::select! {
        _ = &mut refresh => panic!("the refresh did not fetch the checks"),
        entered = entered => entered.unwrap(),
    }
    wh.ok("check_run", "rerequested-during-fetch", rerequested)
        .await;
    rig.record_pair_review(&third, 5, QA_REVIEWER_APP, Some("success"));
    let approved = {
        let mut github = rig.delta.0.lock().unwrap();
        let checks = github.pull_checks.get_mut(&third).unwrap();
        let approved = checks.clone();
        checks[0].state = "PENDING".into();
        approved
    };
    release.send(()).unwrap();
    refresh.await;
    assert!(!rig.checked_head_repository());
    rig.assert_no_qa_dispatch();
    {
        let mut github = rig.delta.0.lock().unwrap();
        github.pull_checks.insert(third.clone(), approved);
    }
    wh.ok("check_suite", "ui-suite-completed", suite).await;
    assert!(rig.checked_head_repository());
    let third_run = rig.assessment(&third).await;
    assert_eq!(third_run["head_sha"], third);
    assert_ui_classification(&rig, &third_run);

    let mut closed = open(&third, &rig.base, "closed");
    closed["pull_request"]["state"] = json!("closed");
    wh.ok("pull_request", "ui-close", closed).await;
    assert_eq!(rig.next("qa.cancel").await["run_id"], third_run["run_id"]);

    rig.live_head(&fourth);
    rig.record_pair_review(&fourth, 6, QA_REVIEWER_APP, Some("success"));
    rig.delta.0.lock().unwrap().pull_checks.insert(
        fourth.clone(),
        vec![DeltaCheckRun {
            name: "Pair review".into(),
            state: "SUCCESS".into(),
            issuer: Some("pair".into()),
            id: Some(6),
            app_id: Some(QA_REVIEWER_APP),
        }],
    );
    rig.delta.0.lock().unwrap().pulls = Some(vec![DeltaPull {
        base_sha: rig.base.clone(),
        base_ref: "main".into(),
        ..watch_delta_pull(QA_PR, "open", &fourth, vec![QA_PR])
    }]);
    sync_watch_repo(&rig.daemon).await;
    let fourth_run = rig.assessment(&fourth).await;
    assert_ui_classification(&rig, &fourth_run);
    rig.sidecar.event(
        &fourth_run,
        json!({"state": "held", "reason": "concurrency_limit", "status": "resource_waiting"}),
    );
    rig.sidecar.finish(&fourth_run);
    rig.sidecar.event(
        &fourth_run,
        json!({"state": "gate", "conclusion": "failure", "reasons": ["qa_review_missing"]}),
    );
    rig.daemon.trigger_watch_tick().await.unwrap();
    let events = ingress_events(&rig.daemon).await;
    assert!(
        events.iter().any(
            |e| matches!(e, WatchEvent::VisualQaStarted {head_sha, ..} if head_sha == &fourth)
        )
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, WatchEvent::VisualQaHeld {head_sha, ..} if head_sha == &fourth))
    );
    assert!(events.iter().any(|e| matches!(e, WatchEvent::VisualQaResult {head_sha, status, ..} if head_sha == &fourth && status == "passed")));
    assert!(events.iter().any(
        |e| matches!(e, WatchEvent::AcceptanceGateHeld {head_sha, ..} if head_sha == &fourth)
    ));
    rig.stop().await;
}

#[tokio::test]
async fn merged_default_assessment_dispatches_and_emits_one_default_result() {
    let tmp = TempDir::new().unwrap();
    let mut rig = QaIngressFixture::start(&tmp, true).await;
    let wh = rig.webhook();
    let pull = rig.heads[0].clone();
    rig.live_head(&pull);
    rig.record_pair_review(&pull, 1, QA_REVIEWER_APP, Some("success"));
    wh.ok(
        "pull_request",
        "default-open",
        pr_ev("opened", QA_PR, (&pull, &rig.base), "ui", false),
    )
    .await;
    let on_pull = rig.assessment(&pull).await;
    rig.daemon
        .core()
        .store
        .upsert_issue(make_issue("acme/app", QA_PR, "open"))
        .await
        .unwrap();
    rig.github.state().compare_responses.insert(
        format!("{}...{}", rig.base, rig.commit),
        json!({
            "status": "ahead", "files": [{"filename": "ui/header.ts"}],
        }),
    );
    let push = json!({
        "repository": {"full_name": "acme/app"}, "ref": "refs/heads/main", "after": rig.commit,
    });
    let lookup = format!("merge:{}", rig.commit);
    let merge = rig.replies.lock().unwrap().remove(&lookup).unwrap();
    wh.ok("push", "default-push-before-merge-indexed", push.clone())
        .await;
    rig.replies.lock().unwrap().insert(lookup, merge);
    wh.ok(
        "pull_request",
        "default-merged",
        pr_ev("closed", QA_PR, (&pull, &rig.commit), "ui", true),
    )
    .await;
    assert_eq!(rig.next("qa.cancel").await["run_id"], on_pull["run_id"]);
    let assessed = rig.assessment(&rig.commit.clone()).await;
    assert_eq!(assessed["target"], "default_branch");
    assert_eq!(assessed["head_sha"], rig.commit);
    assert_eq!(assessed["screens"][0]["recipe_revision"], rig.pin);

    rig.github.clear();
    wh.ok("push", "default-push", push).await;
    sync_watch_repo(&rig.daemon).await;
    assert_no_visual_tree_reads(&rig.github);
    assert!(rig.github.calls().iter().all(|call| !matches!(
        call, RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaMerge")
    )));
    rig.sidecar.finish(&assessed);
    rig.daemon.trigger_watch_tick().await.unwrap();
    rig.delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
        oid: rig.commit.clone(),
        checks: vec![commit_check("Visual QA (default branch)", "SUCCESS")],
    }]);
    sync_watch_repo(&rig.daemon).await;
    let events = ingress_events(&rig.daemon).await;
    let default: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, WatchEvent::VisualDefaultResult { .. }))
        .collect();
    assert!(
        matches!(default.as_slice(), [WatchEvent::VisualDefaultResult {commit, pr: QA_PR, status, ..}]
        if commit == &rig.commit && status == "passed"),
        "{events:?}"
    );
    assert!(!events.iter().any(|e| matches!(e,
        WatchEvent::VisualQaStarted { head_sha, .. } | WatchEvent::VisualQaResult { head_sha, .. }
        if head_sha == &rig.commit
    )));
    rig.stop().await;
}

#[tokio::test]
async fn fork_pr_visual_qa_withholds_assessment_before_a_same_repo_head() {
    let tmp = TempDir::new().unwrap();
    let mut rig = QaIngressFixture::start(&tmp, false).await;
    let wh = rig.webhook();
    let fork = rig.heads[0].clone();
    rig.live_head(&fork);
    rig.record_pair_review(&fork, 1, QA_REVIEWER_APP, Some("success"));
    rig.replies
        .lock()
        .unwrap()
        .insert("head_repository".into(), json!("other/app"));
    wh.ok(
        "pull_request",
        "fork",
        pr_ev("opened", QA_PR, (&fork, &rig.base), "ui", false),
    )
    .await;
    let att = rig.github.state().check_runs.last().unwrap().clone();
    assert_eq!(att["conclusion"], "neutral");
    let payload: Value = serde_json::from_str(
        att["output"]["text"]
            .as_str()
            .unwrap()
            .lines()
            .nth(1)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["classification"], "unknown");
    assert_no_visual_tree_reads(&rig.github);

    let local = rig.heads[1].clone();
    rig.live_head(&local);
    rig.record_pair_review(&local, 2, QA_REVIEWER_APP, Some("success"));
    rig.replies.lock().unwrap().remove("head_repository");
    wh.ok(
        "pull_request",
        "local",
        pr_ev("synchronize", QA_PR, (&local, &rig.base), "ui", false),
    )
    .await;
    assert_eq!(rig.assessment(&local).await["head_sha"], local);
    rig.stop().await;
}

#[tokio::test]
async fn pair_approval_assesses_updated_closing_issue_obligations() {
    let tmp = TempDir::new().unwrap();
    let mut rig = QaIngressFixture::start(&tmp, true).await;
    let wh = rig.webhook();
    let head = rig.heads[0].clone();
    rig.live_head(&head);
    wh.ok(
        "pull_request",
        "one-closing-issue",
        pr_ev("opened", QA_PR, (&head, &rig.base), "ui", false),
    )
    .await;
    let initial = rig.classification(&head);
    assert_eq!(initial["classification"], "ui");
    let [obligation] = initial["obligations"].as_array().unwrap().as_slice() else {
        panic!("expected one obligation in {initial}");
    };
    assert_eq!(obligation["scenario"], QA_SCENARIO);
    rig.assert_no_qa_dispatch();

    let mut edited = pr_ev("edited", QA_PR, (&head, &rig.base), "ui", false);
    edited["pull_request"]["body"] = json!(format!("Closes #{QA_PR}\nCloses #8"));
    wh.ok("pull_request", "two-closing-issues", edited).await;
    assert_eq!(
        get_pull(&rig.daemon, QA_PR).await.closing_issues,
        [QA_PR, 8]
    );
    assert_eq!(rig.classification(&head), initial);
    rig.assert_no_qa_dispatch();

    rig.complete_pair_review(&head, 1, QA_REVIEWER_APP, "success")
        .await;
    let classifications = rig.classifications(&head);
    let [_, refreshed] = classifications.as_slice() else {
        panic!("expected a refreshed classification after approval");
    };
    assert_eq!(refreshed["classification"], "ui");
    let [retained, added] = refreshed["obligations"].as_array().unwrap().as_slice() else {
        panic!("expected two obligations in {refreshed}");
    };
    assert_eq!(retained, obligation);
    assert_eq!(added["scenario"], QA_OTHER_SCENARIO);
    assert_ne!(retained["review_id"], added["review_id"]);

    let assessed = rig.assessment(&head).await;
    assert_eq!(assessed["head_sha"], head);
    let [first, second] = assessed["screens"].as_array().unwrap().as_slice() else {
        panic!("expected two screens in {assessed}");
    };
    assert_eq!(first["review_id"], retained["review_id"]);
    assert_eq!(second["review_id"], added["review_id"]);
    rig.stop().await;
}

#[tokio::test]
async fn the_first_assessment_covers_the_closing_issues_that_arming_reads() {
    for required in ["Pair review", "Pair review, Visual QA"] {
        let tmp = TempDir::new().unwrap();
        let mut rig = QaIngressFixture::start(&tmp, false).await;
        let store = &rig.daemon.core().store;
        let mut repo = store.get_repo("acme/app").await.unwrap().unwrap();
        repo.config_yaml = Some(format!(
            "{}{QA_CONFIG}",
            TEST_CFG_YAML.replace(
                "  required_checks: [CI]",
                &format!("  auto: true\n  required_checks: [{required}]"),
            )
        ));
        rig.github.state().config_yaml = repo.config_yaml.clone();
        let config_yaml = repo.config_yaml.clone();
        store.upsert_repo(repo).await.unwrap();
        seed_repo_catalog(
            rig.daemon.core(),
            "acme/app",
            "main",
            config_yaml.as_deref(),
        );
        for number in [QA_PR, 8] {
            let mut issue = make_issue("acme/app", number, "open");
            issue.body = watch_issue_body(&rig.base, true);
            store.upsert_issue(issue).await.unwrap();
        }
        let lane = LaneRecord {
            state: LaneState::Running,
            pr_number: Some(QA_PR),
            ..starting_lane(&Uuid::new_v4().to_string(), "acme/app", QA_PR, 1)
        };
        store.insert_lane(lane).await.unwrap();
        let head = rig.heads[0].clone();
        rig.live_head(&head);
        let mut pull = make_pull("acme/app", QA_PR, &head, &rig.base);
        pull.closing_issues = vec![QA_PR];
        let mut live = MockPull::open(&pull.branch, &head, vec![QA_PR, 8]);
        live.node["baseRefOid"] = json!(rig.base);
        store.upsert_pull(pull).await.unwrap();
        rig.github.seed_pull("acme/app", QA_PR, live);

        let compared = Arc::new(Semaphore::new(0));
        rig.github.delay_answers(move |call| {
            let compared = compared.clone();
            match call {
                RecordedCall::RestGet(path) if path.contains("/compare/") => {
                    compared.add_permits(1);
                    None
                }
                RecordedCall::GraphqlQuery(query, _) if query.contains("armingEvents:") => {
                    Some(Box::pin(async move {
                        compared.acquire().await.unwrap().forget();
                    }))
                }
                _ => None,
            }
        });
        let delivery = rig.complete_pair_review(&head, 1, QA_REVIEWER_APP, "success");
        let delivered = tokio::time::timeout(HANG_GUARD, delivery).await;
        delivered.unwrap_or_else(|_| panic!("{required}: arming held back the pass"));

        let stored = get_pull(&rig.daemon, QA_PR).await;
        assert!(stored.auto_merge, "{required}");
        assert_eq!(stored.closing_issues, [QA_PR, 8], "{required}");
        let classification = rig.classification(&head);
        let obligations = classification["obligations"].as_array().unwrap();
        let scenarios: Vec<_> = obligations.iter().map(|owed| &owed["scenario"]).collect();
        assert_eq!(scenarios, [QA_SCENARIO, QA_OTHER_SCENARIO], "{required}");
        let assessed = rig.assessment(&head).await;
        assert_eq!(
            assessed["screens"].as_array().unwrap().len(),
            2,
            "{required}"
        );
        rig.stop().await;
    }
}

#[tokio::test]
async fn pair_approval_refreshes_a_persisted_visual_gate_waiting_for_review() {
    let tmp = TempDir::new().unwrap();
    let mut rig = QaIngressFixture::start(&tmp, true).await;
    let wh = rig.webhook();
    for (n, (reason, status, conclusion)) in [
        ("pair_review_not_approved", "completed", Some("failure")),
        ("pair_review_in_progress", "in_progress", None),
    ]
    .into_iter()
    .enumerate()
    {
        let head = rig.heads[n].clone();
        rig.live_head(&head);
        let action = if n == 0 { "opened" } else { "synchronize" };
        wh.ok(
            "pull_request",
            reason,
            pr_ev(action, QA_PR, (&head, &rig.base), "ui", false),
        )
        .await;
        assert_eq!(rig.classification(&head)["classification"], "ui");
        rig.assert_no_qa_dispatch();
        rig.github.state().check_runs.push(json!({
            "id": 9000 + n, "name": "Visual QA", "head_sha": head,
            "status": status, "conclusion": conclusion, "app": {"id": 3001},
            "external_id": format!("pair-qa-gate:v1:{QA_PR}:{head}"),
            "output": {"text": format!("<!-- pair-qa-gate:v1 -->\n{}", json!({"reasons": [reason]}))},
        }));
        rig.github.clear();
        rig.complete_pair_review(&head, n as u64 + 1, QA_REVIEWER_APP, "success")
            .await;
        let (op, refreshed) = rig
            .requests
            .try_recv()
            .expect("approval must refresh the held gate");
        assert_eq!(op, "qa.gate");
        assert_eq!(refreshed["head_sha"], head);
        assert_eq!(refreshed["base_sha"], rig.base);
        assert!(!rig.checked_head_repository());
        rig.assert_no_qa_dispatch();
        assert_no_visual_tree_reads(&rig.github);
    }
    rig.stop().await;
}

#[tokio::test]
async fn newly_configured_watch_components_seed_existing_health_and_attention_silently() {
    let tmp = TempDir::new().unwrap();
    let delta = Arc::new(MockDeltaClient::new());
    let daemon = start_ingress_test(&tmp, delta.clone()).await;
    let repo = "acme/app";
    let store = &daemon.core().store;
    let mut record = store.get_repo(repo).await.unwrap().unwrap();
    record.config_yaml = None;
    store.upsert_repo(record.clone()).await.unwrap();
    let commit = "b".repeat(40);
    let mut pull = make_pull(repo, 17, &"a".repeat(40), &commit);
    pull.mergeable_local = MergeableLocal::Conflicting;
    store.upsert_pull(pull.clone()).await.unwrap();
    delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
        oid: commit.clone(),
        checks: vec![
            commit_check("CI", "SUCCESS"),
            commit_check("publish", "FAILURE"),
        ],
    }]);
    sync_watch_repo(&daemon).await;
    assert!(store.has_repo_watch_state(repo).await.unwrap());
    assert!(ingress_events(&daemon).await.is_empty());

    record.config_yaml = Some(format!("{TEST_CFG_YAML}release:\n  checks: [publish]\n"));
    store.upsert_repo(record).await.unwrap();
    sync_watch_repo(&daemon).await;
    assert!(ingress_events(&daemon).await.is_empty());

    pull.mergeable_local = MergeableLocal::Clean;
    store.upsert_pull(pull).await.unwrap();
    delta.0.lock().unwrap().main_commits = Some(vec![MainCommit {
        oid: commit,
        checks: vec![
            commit_check("CI", "SUCCESS"),
            commit_check("publish", "SUCCESS"),
        ],
    }]);
    sync_watch_repo(&daemon).await;
    let events = ingress_events(&daemon).await;
    assert!(
        matches!(
            events.as_slice(),
            [
                WatchEvent::PrAttentionChanged {
                    pr_number: 17,
                    reason: None,
                    ..
                },
                WatchEvent::ReleaseChanged {
                    status: foreman_protocol::ReleaseLifecycleState::Passed,
                    recovered: Some(_),
                    ..
                },
            ]
        ),
        "{events:?}"
    );
    daemon.shutdown().await.unwrap();
}
