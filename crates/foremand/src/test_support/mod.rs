//! Feature-gated in-process `foremand` test harness and signed webhook client shared across
//! `foremand`, `foreman-cli`, and `pair-cli` test suites.

mod mock_tracker;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_contract::config::{MergeMethod, parse_config};
use foreman_contract::snapshot::{IssueState, Milestone, RepoSettings};
use foreman_contract::vocab::{ISSUE_TYPES, vocabulary};
use foreman_git::RepoSlug;
use foreman_ipc::Clock;
use foreman_runtime::BoxFuture;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use uuid::Uuid;

pub use mock_tracker::{
    MockIssue, MockProjectBoard, MockProjectPaging, MockPull, MockTrackerClient, MockTrackerState,
    REVIEWER_APP_ID, RecordedCall,
};

use crate::{
    DaemonConfig, DaemonCore, DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder,
    ForemandDaemon, ForemandResult, HydratedRelations, InMemoryBrokerClient, LaneIdentityPolicy,
    RepoCatalog, ReviewerProvenance, TrackerDeltaClient, TrackerWriteClient,
    WorkspaceProvisioningMode, compute_github_signature,
};

/// Builds a complete [`RepoCatalog`] matching the metadata the snapshot used to derive from config.
pub fn complete_repo_catalog(default_branch: &str, config_yaml: Option<&str>) -> RepoCatalog {
    let cfg = config_yaml.and_then(|yaml| parse_config(yaml).ok());
    RepoCatalog {
        default_branch: default_branch.to_owned(),
        settings: RepoSettings {
            auto_merge_allowed: true,
            merge_methods_allowed: cfg
                .as_ref()
                .map_or_else(|| vec![MergeMethod::Squash], |cfg| vec![cfg.merge.method]),
        },
        required_checks: cfg
            .as_ref()
            .map(|cfg| cfg.merge.required_checks.clone())
            .unwrap_or_default(),
        pinned_issues: cfg
            .as_ref()
            .and_then(|cfg| cfg.control_issue)
            .into_iter()
            .collect(),
        issue_types: ISSUE_TYPES.iter().map(|name| (*name).to_owned()).collect(),
        labels: cfg
            .as_ref()
            .map(|cfg| vocabulary(&cfg.areas))
            .unwrap_or_default(),
        milestones: vec![
            Milestone {
                number: 1,
                title: "v1".to_owned(),
                state: IssueState::Open,
            },
            Milestone {
                number: 2,
                title: "v2".to_owned(),
                state: IssueState::Open,
            },
        ],
        complete: true,
    }
}

/// Seeds a complete live repository catalog on `core` for `repo`.
pub fn seed_repo_catalog(
    core: &DaemonCore,
    repo: &str,
    default_branch: &str,
    config_yaml: Option<&str>,
) -> RepoCatalog {
    let catalog = complete_repo_catalog(default_branch, config_yaml);
    core.set_repo_catalog(repo, Some(catalog.clone()));
    catalog
}

/// In-memory fake for [`ReviewerProvenance`] mapping `(repo, pr, head_sha)` to authenticated
/// `origin_attempt_id`s.
#[derive(Default)]
pub struct InMemoryReviewerProvenance {
    records: Mutex<BTreeMap<(String, u64, String), BTreeSet<String>>>,
}

impl InMemoryReviewerProvenance {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, repo: &str, pr: u64, head_sha: &str, origin_attempt_id: &str) {
        self.records
            .lock()
            .unwrap()
            .entry((repo.to_ascii_lowercase(), pr, head_sha.to_ascii_lowercase()))
            .or_default()
            .insert(origin_attempt_id.to_owned());
    }

    pub fn clear(&self) {
        self.records.lock().unwrap().clear();
    }
}

impl ReviewerProvenance for InMemoryReviewerProvenance {
    fn origin_attempt_ids<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        head_sha: &'a str,
    ) -> BoxFuture<'a, ForemandResult<BTreeSet<String>>> {
        let key = (repo.to_ascii_lowercase(), pr, head_sha.to_ascii_lowercase());
        let ids = self
            .records
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(ids) })
    }
}

/// Builds a self-contained test [`DaemonConfig`] rooted in `root` with `127.0.0.1:0` webhook
/// binding, `unsafe_current_user_for_tests`, `empty_dir_for_tests`, and `/bin/sh -c "exec sleep 60"`.
pub fn test_daemon_config(root: &Path, webhook_secret: Option<&str>) -> DaemonConfig {
    let mut cfg = DaemonConfig::in_dir(root);
    cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    cfg.sync_tick_interval = Duration::from_secs(3600);
    cfg.lane_log_drain = Duration::from_secs(30);
    cfg.revocation_retry_interval = Duration::from_secs(3600);
    cfg.governor.pressure_poll_interval_secs = 3600;
    cfg.webhook.secret = webhook_secret.map(SecretString::from);
    cfg.webhook.catchup_silence_secs = 60;
    cfg.default_lane_program = Some(PathBuf::from("/bin/sh"));
    cfg.default_lane_args = vec!["-c".into(), "exec sleep 60".into()];
    cfg.stop_running_lanes_on_shutdown = true;
    cfg
}

/// Async signed GitHub webhook test client for `foremand` webhook/sync integration suites.
pub struct WhClient {
    addr: SocketAddr,
    secret: Option<SecretString>,
}

impl WhClient {
    pub fn new(addr: SocketAddr, secret: Option<&str>) -> Self {
        Self {
            addr,
            secret: secret.map(SecretString::from),
        }
    }

    pub async fn raw(
        &self,
        ev: Option<&str>,
        del: Option<&str>,
        sig_ov: Option<&str>,
        body: &[u8],
    ) -> (u16, Value) {
        let mut req = format!(
            "POST /foreman/webhooks HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.addr,
            body.len()
        );
        if let Some(e) = ev {
            req.push_str(&format!("X-GitHub-Event: {e}\r\n"));
        }
        if let Some(d) = del {
            req.push_str(&format!("X-GitHub-Delivery: {d}\r\n"));
        }
        if let Some(s) = sig_ov {
            if !s.is_empty() {
                req.push_str(&format!("X-Hub-Signature-256: {s}\r\n"));
            }
        } else if let Some(ref sec) = self.secret {
            req.push_str(&format!(
                "X-Hub-Signature-256: {}\r\n",
                compute_github_signature(sec, body)
            ));
        }
        req.push_str("\r\n");

        let mut s = TcpStream::connect(self.addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        let (head, bp) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let st = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap();
        (
            st,
            serde_json::from_str(bp).unwrap_or_else(|_| json!({ "raw": bp })),
        )
    }

    pub async fn ok(&self, ev: &str, del: &str, body: Value) -> Value {
        let bytes = serde_json::to_vec(&body).unwrap();
        let (st, val) = self.raw(Some(ev), Some(del), None, &bytes).await;
        assert_eq!(st, 200, "ev={ev} del={del} body={val}");
        val
    }
}

pub(crate) struct InertDeltaClient;

impl TrackerDeltaClient for InertDeltaClient {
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
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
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

/// Deterministic epoch pinned for [`InProcessForemand`] (`2027-01-15T08:00:00Z`).
pub const TEST_BASE_UNIX: i64 = 1_800_000_000;

struct FixedTestClock(i64);

impl Clock for FixedTestClock {
    fn now_unix(&self) -> i64 {
        self.0
    }
}

/// Self-contained in-process `foremand` running on an owned Tokio runtime for synchronous CLI
/// (`foreman-cli` and `pair-cli`) end-to-end tests. `_state_dir` is declared last so `rt` shuts
/// down completely before the temporary state directory is deleted.
pub struct InProcessForemand {
    pub socket_path: PathBuf,
    pub lane_socket_path: PathBuf,
    pub webhook_addr: String,
    webhook_path: String,
    webhook_secret: SecretString,
    daemon: Option<ForemandDaemon>,
    rt: Runtime,
    _state_dir: TempDir,
}

impl InProcessForemand {
    pub fn start() -> Self {
        Self::start_inner(std::convert::identity)
    }

    pub fn start_with_github_sync() -> Self {
        Self::start_inner(|builder| builder.with_delta_client(Arc::new(InertDeltaClient)))
    }

    pub fn start_with_tracker_write(writer: Arc<dyn TrackerWriteClient>) -> Self {
        Self::start_inner(|builder| builder.with_tracker_write(writer))
    }

    fn start_inner(configure: impl FnOnce(ForemandBuilder) -> ForemandBuilder) -> Self {
        let state_dir = TempDir::new().unwrap();
        let root = state_dir.path();
        let secret = "test-inproc-foremand-webhook-secret";
        let mut cfg = test_daemon_config(root, Some(secret));
        cfg.lane_socket_path = Some(root.join("run/foremand-lane.sock"));
        let socket_path = cfg.socket_path.clone();
        let lane_socket_path = cfg.lane_socket_path.clone().unwrap();
        let webhook_path = cfg.webhook.path.clone();
        let webhook_secret = SecretString::from(secret);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let clock: Arc<dyn Clock> = Arc::new(FixedTestClock(TEST_BASE_UNIX));
        let builder = ForemandBuilder::new(cfg)
            .with_clock(Arc::clone(&clock))
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock)))
            .with_pressure_probe(Arc::new(foreman_runtime::StaticPressureProbe::with_level(
                foreman_protocol::PressureLevel::Normal,
            )))
            .with_webhook_enabled(true);
        let daemon = rt.block_on(configure(builder).start()).unwrap();
        let webhook_addr = daemon.webhook_addr().unwrap().to_string();
        Self {
            socket_path,
            lane_socket_path,
            webhook_addr,
            webhook_path,
            webhook_secret,
            daemon: Some(daemon),
            rt,
            _state_dir: state_dir,
        }
    }

    pub fn daemon(&self) -> &ForemandDaemon {
        self.daemon.as_ref().expect("foremand still running")
    }

    pub fn now_unix(&self) -> i64 {
        self.daemon().core().clock.now_unix()
    }

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    pub fn shutdown(&mut self) {
        if let Some(d) = self.daemon.take() {
            let _ = self.rt.block_on(d.shutdown());
        }
    }

    pub fn send_signed_webhook(&self, event: &str, payload: &Value) {
        let raw = serde_json::to_vec(payload).unwrap();
        let sig = compute_github_signature(&self.webhook_secret, &raw);
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nX-GitHub-Event: {event}\r\nX-GitHub-Delivery: {}\r\n\
             X-Hub-Signature-256: {sig}\r\nConnection: close\r\n\r\n",
            self.webhook_path,
            self.webhook_addr,
            raw.len(),
            Uuid::new_v4(),
        );
        let mut stream = StdTcpStream::connect(&self.webhook_addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(&raw).unwrap();
        stream.flush().unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 200"),
            "unexpected webhook response: {resp}"
        );
    }

    pub fn send_signed_issue_webhook(&self, repo: &str, issue: Value) {
        self.send_signed_webhook(
            "issues",
            &json!({
                "action": "opened",
                "repository": { "full_name": repo },
                "issue": issue,
            }),
        );
    }

    pub fn seed_ready_issue(&self, repo: &str, issue_number: u64) {
        let base_sha = "a".repeat(40);
        let today = self
            .daemon()
            .core()
            .clock
            .now_utc()
            .format("%Y-%m-%dT00:00:00Z")
            .to_string();
        let body = format!(
            "## Goal\nImplement #{issue_number}.\n\n## Done when\n- [ ] Passes.\n\n\
             ## Out of scope\nNone.\n\n## Choices made\nDirect.\n\n## Foreman\n```yaml\n\
             lane:\n  base: {base_sha}\n  refreshed_at: {today}\n  touches: [src/i_{issue_number}.rs]\n```\n"
        );
        self.send_signed_issue_webhook(
            repo,
            json!({
                "number": issue_number,
                "state": "open",
                "title": format!("Issue #{issue_number}"),
                "body": body,
                "labels": [{"name": "area: core"}, {"name": "priority: p1"}, {"name": "spec: ready"}],
                "milestone": {"title": "v1"},
                "type": {"name": "Task"},
                "updated_at": today,
            }),
        );
    }

    pub fn seed_exited_lane_and_pull(
        &self,
        repo: &str,
        issue: u64,
        pr_number: u64,
        (draft, checks_json): (bool, &str),
    ) {
        let repo = repo.to_owned();
        let checks = checks_json.to_owned();
        self.block_on(async move {
            let store = &self.daemon().core().store;
            store
                .insert_lane(foreman_store::LaneRecord {
                    attempt_id: Uuid::new_v4().to_string(),
                    repo: repo.clone(),
                    issue,
                    attempt_num: 1,
                    state: foreman_protocol::LaneState::Exited,
                    route: "default".into(),
                    account: foreman_protocol::LaneAccount::Primary,
                    skill: None,
                    role_selection: None,
                    pid: None,
                    start_time_ns: None,
                    thread_id: None,
                    workspace_path: None,
                    port_base: None,
                    capability_id: None,
                    token_sha256: None,
                    token_exp_unix: None,
                    pr_number: Some(pr_number),
                    exit_cause: Some("done".into()),
                    started_at: 1_800_000_000,
                    ended_at: Some(1_800_000_100),
                    retirement: None,
                    spawn_attempted: true,
                    workflow_grants: Vec::new(),
                })
                .await
                .unwrap();
            store
                .upsert_pull(foreman_store::PullRecord {
                    repo,
                    number: pr_number,
                    head_sha: "b".repeat(40),
                    base_sha: "a".repeat(40),
                    merge_base_sha: None,
                    branch: format!("feat/{issue}-work"),
                    state: "open".into(),
                    draft,
                    auto_merge: false,
                    mergeable_local: foreman_protocol::MergeableLocal::Clean,
                    conflicting_files: None,
                    checks_json: checks,
                    reviews_json: "[]".into(),
                    closing_issues: vec![issue],
                    updated_at: 1_800_000_100,
                })
                .await
                .unwrap();
        });
    }
}

impl Drop for InProcessForemand {
    fn drop(&mut self) {
        self.shutdown();
    }
}
