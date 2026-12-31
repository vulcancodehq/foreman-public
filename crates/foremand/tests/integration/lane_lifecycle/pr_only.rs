mod workflow_landing;

use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use foreman_github::GitHubError;
use foreman_ipc::current_euid;
use foreman_protocol::relay::{
    RELAY_CLASSIFY_WORKFLOW_PR_OP, RELAY_POLICY_OP, RELAY_POLICY_VERSION,
};
use foreman_protocol::{
    ERR_PR_ONLY, HarnessKind, LaneState, MergeableLocal, NoticeKind, PeerRole, RearmAction,
    RearmParams, RpcError, WatchEvent,
};
use foreman_relayd::broker_client::{DEFAULT_BROKER_RPC_TIMEOUT, UnixBrokerClient as RelayBroker};
use foreman_relayd::config::{RelayConfig, default_protected_branches};
use foreman_relayd::server::{RelayServer, RelayService};
use foreman_runtime::ProcessIdentity;
use foreman_store::test_support::make_pull as store_pull;
use foreman_store::{LaneRecord, PrFilesUpdate, format_rfc3339_utc};
use foreman_test_support::{
    AtomicClock, FifoRendezvous, MockUnixRpcServer, rpc_call as rpc, rpc_ok,
};
use foremand::config::VisualQaMode;
use foremand::test_support::{
    InMemoryReviewerProvenance, MockPull, MockTrackerClient, REVIEWER_APP_ID, RecordedCall,
    WhClient, seed_repo_catalog,
};
use foremand::tracker_ops::handle_rearm;
use foremand::{
    Clock, DaemonConfig, ERR_INVALID_PARAMS, ForemandDaemon, ForemandError, InMemoryBrokerClient,
    WorkspaceProvisioningMode,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

use super::{
    CFG_YAML, GatedPosixRuntime, RecordingBroker, T0, builder, get_lane, jstr, lane_row,
    launch_one, persist_test_lane_process, put_issue, put_pull, ready_issue, register_repo,
    stop_kill, test_cfg, wait_for_event, wait_until,
};
use crate::harness::ApproveMergePlan;

const NAME: &str = "acme/app";
const SECRET: &str = "pr-only-test";
const PR: u64 = 52;

type Policy = Arc<Mutex<Result<Value, RpcError>>>;

fn enforcing() -> Result<Value, RpcError> {
    Ok(json!({ "policy_version": RELAY_POLICY_VERSION, "pr_only": true }))
}

fn relay(dir: &Path) -> (MockUnixRpcServer, Policy) {
    let policy: Policy = Arc::new(Mutex::new(enforcing()));
    let answer = Arc::clone(&policy);
    let server = MockUnixRpcServer::start_at(dir.join("r.sock"), move |op, params| {
        if op == RELAY_CLASSIFY_WORKFLOW_PR_OP {
            return Ok(workflow_landing::classified("no_workflow_changes", params));
        }
        assert_eq!(op, RELAY_POLICY_OP);
        answer.lock().unwrap().clone()
    });
    (server, policy)
}

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

fn pr_only_cfg(root: &Path) -> DaemonConfig {
    let mut cfg = test_cfg(root, WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.disable_auto_merge = true;
    cfg.visual_qa = VisualQaMode::Disabled;
    cfg.webhook.secret = Some(SecretString::from(SECRET));
    cfg.lane_socket_path = Some(root.join("run/foremand-lane.sock"));
    cfg
}

fn harness_cfg(root: &Path, script: &str) -> DaemonConfig {
    let program = root.join("harness");
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = pr_only_cfg(root);
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.harness_commands.insert(HarnessKind::Codex, program);
    cfg
}

struct Rig {
    daemon: ForemandDaemon,
    runtime: Arc<GatedPosixRuntime>,
    github: Arc<MockTrackerClient>,
    provenance: Arc<InMemoryReviewerProvenance>,
    clock: Arc<AtomicClock>,
    head: String,
    base: String,
}

impl Rig {
    async fn start(root: &Path, cfg: DaemonConfig, config_yaml: &str) -> Self {
        Self::start_with_provenance(
            root,
            cfg,
            config_yaml,
            Arc::new(InMemoryReviewerProvenance::new()),
        )
        .await
    }

    async fn start_with_provenance(
        root: &Path,
        cfg: DaemonConfig,
        config_yaml: &str,
        provenance: Arc<InMemoryReviewerProvenance>,
    ) -> Self {
        let runtime = GatedPosixRuntime::new(52_700, 4, None);
        let github = Arc::new(MockTrackerClient::new(1));
        let clock = AtomicClock::arc(T0);
        let broker = Arc::new(InMemoryBrokerClient::with_clock(clock.clone()));
        let daemon = builder(root, cfg, RecordingBroker::new(), runtime.clone(), T0)
            .with_clock(clock.clone())
            .with_broker(broker)
            .with_tracker_write(github.clone())
            .with_reviewer_provenance(provenance.clone())
            .with_merge_planner(Arc::new(ApproveMergePlan))
            .start()
            .await
            .unwrap();
        let (head, base) = ("b".repeat(40), "a".repeat(40));
        register_repo(daemon.socket_path(), None, &base, config_yaml).await;
        seed_repo_catalog(daemon.core(), NAME, "main", Some(config_yaml));
        put_issue(&daemon, ready_issue(42, &base, &["src/a.rs"])).await;
        Self {
            daemon,
            runtime,
            github,
            provenance,
            clock,
            head,
            base,
        }
    }

    async fn open_pull(&self, armed: bool) {
        let mut pull = store_pull(NAME, PR, &self.head, &self.base);
        pull.closing_issues = vec![42];
        pull.auto_merge = armed;
        pull.updated_at = T0;
        put_pull(&self.daemon, pull).await;
        let files = PrFilesUpdate {
            repo: NAME,
            pr_number: PR,
            head_sha: &self.head,
            files: vec!["src/a.rs".into()],
            updated_at: T0,
        };
        self.daemon.core().store.set_pr_files(files).await.unwrap();
        let mut live = MockPull::open("feat/42-example", &self.head, vec![42]);
        live.node["baseRefOid"] = json!(self.base);
        self.github.seed_pull(NAME, PR, live);
    }

    async fn check(&self, delivery: &str, name: &str, conclusion: &str) {
        self.check_pull(delivery, (PR, &self.head), name, conclusion)
            .await;
    }

    async fn check_pull(
        &self,
        delivery: &str,
        (pr, head): (u64, &str),
        name: &str,
        conclusion: &str,
    ) {
        let hook = WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET));
        let payload = json!({
            "action": "completed", "repository": { "full_name": NAME },
            "check_run": { "name": name, "status": "completed", "conclusion": conclusion,
                "head_sha": head, "app": { "id": REVIEWER_APP_ID },
                "pull_requests": [{ "number": pr }] },
        });
        hook.ok("check_run", delivery, payload).await;
    }

    async fn pull_event(&self, delivery: &str, action: &str, change: impl FnOnce(&mut Value)) {
        self.other_pull_event(delivery, action, PR, change).await;
    }

    async fn other_pull_event(
        &self,
        delivery: &str,
        action: &str,
        number: u64,
        change: impl FnOnce(&mut Value),
    ) {
        self.clock.advance(1);
        let mut pull = json!({
            "number": number, "state": "open", "draft": false, "auto_merge": null,
            "body": "Closes #42", "updated_at": format_rfc3339_utc(self.clock.now_unix()),
            "head": { "sha": self.head, "ref": "feat/42-example" },
            "base": { "sha": self.base, "ref": "main" }
        });
        change(&mut pull);
        let hook = WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET));
        let payload = json!({
            "action": action, "repository": { "full_name": NAME }, "pull_request": pull
        });
        hook.ok("pull_request", delivery, payload).await;
    }

    async fn notices(&self, prefix: &str) -> Vec<NoticeKind> {
        let notices = self.daemon.core().store.list_notices(Some(NAME), true);
        notices
            .await
            .unwrap()
            .into_iter()
            .filter(|notice| notice.notice_id.starts_with(prefix))
            .map(|notice| notice.kind)
            .collect()
    }

    async fn action_required(&self) -> Vec<String> {
        let notices = self.daemon.core().store.list_notices(Some(NAME), true);
        let mut notices = notices.await.unwrap();
        notices.retain(|notice| notice.kind == NoticeKind::ActionRequired);
        notices.into_iter().map(|notice| notice.notice_id).collect()
    }

    fn revoked(&self, lane: &LaneRecord) -> bool {
        let id = Uuid::parse_str(lane.capability_id.as_deref().unwrap()).unwrap();
        self.daemon.core().is_cap_revoked_locally(id)
    }

    async fn wait_for_state(&self, id: &str, state: LaneState) {
        let reached = async || get_lane(&self.daemon, id).await.state == state;
        wait_until(reached, "lane reaches its state").await;
    }

    fn mutations(&self) -> Vec<String> {
        self.github
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                RecordedCall::GraphqlMutation { query, .. } => Some(query),
                RecordedCall::Rest { path, .. } => Some(path),
                _ => None,
            })
            .collect()
    }
}

async fn assert_pr_only(sock: &Path, op: &str, params: Value) {
    let answer = rpc(sock, op, params).await;
    let code = answer.error().map(|error| error.code.as_str());
    assert_eq!(code, Some(ERR_PR_ONLY), "{op}: {answer:?}");
}

#[test]
fn pr_only_lanes_start_only_while_the_relay_confirms_the_policy() {
    let tmp = TempDir::new().unwrap();
    let (server, policy) = relay(tmp.path());
    run(async {
        let rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        let sock = rig.daemon.socket_path();
        let launch = json!({ "repo": NAME, "issues": [42] });
        let exit = rig.runtime.gate_next_exit();
        let id = jstr(&launch_one(sock, 42).await, "attempt_id");
        exit.send(true).unwrap();
        let exited = async || get_lane(&rig.daemon, &id).await.state == LaneState::Exited;
        wait_until(exited, "lane exits").await;
        let resume = json!({ "attempt_id": id, "reason": "manual" });

        let unknown = || {
            Err(RpcError::new(
                "unknown_op",
                "unknown relay op: relay.policy",
            ))
        };
        let hidden = tmp.path().join("hidden.sock");
        for (case, answer) in [
            ("no relay", None),
            ("older relay", Some(unknown())),
            (
                "relay without --pr-only",
                Some(Ok(json!({ "policy_version": 1, "pr_only": false }))),
            ),
            (
                "other policy version",
                Some(Ok(json!({ "policy_version": 2, "pr_only": true }))),
            ),
            (
                "silent on pr_only",
                Some(Ok(json!({ "policy_version": 1 }))),
            ),
        ] {
            let missing = answer.is_none();
            if let Some(answer) = answer {
                *policy.lock().unwrap() = answer;
            } else {
                fs::rename(&server.socket_path, &hidden).unwrap();
            }
            let lanes = rig.daemon.core().store.list_lanes_for_repo(NAME);
            let before = lanes.await.unwrap();
            assert_pr_only(sock, "launch", launch.clone()).await;
            assert_pr_only(sock, "resume", resume.clone()).await;
            let mut preview = launch.clone();
            preview["dry_run"] = json!(true);
            assert_pr_only(sock, "launch", preview).await;
            let lanes = rig.daemon.core().store.list_lanes_for_repo(NAME);
            assert_eq!(lanes.await.unwrap(), before, "{case}");

            let mut events = rig.daemon.core().subscribe_events();
            for _ in 0..2 {
                rig.daemon.trigger_watch_tick().await.unwrap();
            }
            let alerts = rig.notices("pr-only-relay:").await;
            assert_eq!(alerts, [NoticeKind::ActionRequired], "{case}");
            let mut announced = 0;
            while let Ok(event) = events.try_recv() {
                announced += usize::from(matches!(event.event, WatchEvent::NoticeEmitted { .. }));
            }
            assert_eq!(announced, 1, "{case}");
            let status = rpc_ok(sock, "status", json!({})).await;
            assert!(status["relay_policy_error"].is_string(), "{case}");

            if missing {
                fs::rename(&hidden, &server.socket_path).unwrap();
            }
            *policy.lock().unwrap() = enforcing();
            rig.daemon.trigger_watch_tick().await.unwrap();
            assert!(rig.notices("pr-only-relay:").await.is_empty(), "{case}");
        }
        rpc_ok(sock, "resume", resume).await;
        let status = rpc_ok(sock, "status", json!({})).await;
        assert_eq!(status["relay_policy_error"], Value::Null);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn the_real_relay_satisfies_the_policy_check_only_with_pr_only() {
    for pr_only in [false, true] {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("r.sock");
        let mut uid_map = foreman_relayd::peer::UidRoleMap::new();
        uid_map.insert(current_euid(), PeerRole::Founder).unwrap();
        let config = RelayConfig {
            socket_path: sock.clone(),
            broker_socket_path: tmp.path().join("no-broker.sock"),
            expected_broker_uid: None,
            api_base_url: "http://127.0.0.1:9".parse().unwrap(),
            gh_bin: None,
            uid_map,
            protected_branches: default_protected_branches(),
            verify_revocation_with_broker: true,
            workflows: Default::default(),
        };
        let broker = Arc::new(RelayBroker::with_options(
            &config.broker_socket_path,
            DEFAULT_BROKER_RPC_TIMEOUT,
            None,
        ));
        let service = RelayService::with_system_clock(config, None, broker).unwrap();
        let service = Arc::new(service.with_pr_only(pr_only));
        let server = RelayServer::bind_os(&sock, service, 0o600).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let serving = tokio::spawn(server.serve(stopped));

        let rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        let launch = json!({ "repo": NAME, "issues": [42] });
        let answer = rpc(rig.daemon.socket_path(), "launch", launch).await;
        assert_eq!(answer.is_ok(), pr_only, "{answer:?}");
        rig.daemon.shutdown().await.unwrap();
        stop.send(true).unwrap();
        serving.await.unwrap().unwrap();
    }
}

#[test]
fn pr_only_approval_ends_in_an_unarmed_hand_back_and_never_arms_or_merges() {
    let tmp = TempDir::new().unwrap();
    let (_relay, _policy) = relay(tmp.path());
    run(async {
        let auto = CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n");
        let mut rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), &auto).await;
        let sock = rig.daemon.socket_path().to_owned();
        let lane_sock = rig.daemon.lane_socket_path().unwrap().to_owned();
        let exit = rig.runtime.gate_next_successful_exit();
        let id = jstr(&launch_one(&sock, 42).await, "attempt_id");
        rig.provenance.record(NAME, PR, &rig.head, &id);
        rig.open_pull(false).await;

        rig.check("approval", "Pair review", "success").await;
        rig.check("checks", "CI", "success").await;
        rig.check("approval-again", "Pair review", "success").await;
        let token = {
            let specs = rig.runtime.captured_specs.lock().unwrap();
            specs[0].capability_token.clone().unwrap()
        };
        let park = json!({ "attempt_id": id, "pr_number": PR });
        assert_pr_only(&sock, "lane.park_armed", park).await;
        let park = json!({ "capability": token, "pr_number": PR });
        assert_pr_only(&lane_sock, "lane.park_armed", park).await;
        for (pr, dry_run) in [(Some(PR), false), (None, false), (Some(PR), true)] {
            let params = RearmParams {
                repo: NAME.into(),
                pr,
                dry_run,
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
            };
            let result = handle_rearm(rig.daemon.core(), params).await.unwrap();
            assert_eq!(result.results.len(), 1);
            assert_eq!(result.results[0].action, RearmAction::Refused);
        }
        assert_eq!(get_lane(&rig.daemon, &id).await.state, LaneState::Running);
        assert_eq!(rig.mutations(), Vec::<String>::new());

        let mut events = rig.daemon.core().subscribe_events();
        exit.send(true).unwrap();
        let exited = wait_for_event(&mut events, |event| {
            matches!(event, WatchEvent::LaneExited { .. })
        })
        .await;
        let WatchEvent::LaneExited {
            outcome,
            pr,
            details,
            ..
        } = exited
        else {
            unreachable!()
        };
        assert_eq!(outcome.as_deref(), Some("hand_back"));
        assert_eq!(pr, Some(PR));
        assert_eq!(details.cause.as_deref(), Some("founder_step"));
        assert_eq!(details.disagreements, None);
        let settled = async || get_lane(&rig.daemon, &id).await.state == LaneState::Exited;
        wait_until(settled, "lane is stored as exited").await;
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);
        assert!(rig.notices("lane-result:").await.is_empty());

        rig.daemon.shutdown().await.unwrap();
        let yaml = auto.clone();
        let head = rig.head.clone();
        rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), &yaml).await;
        let mut events = rig.daemon.core().subscribe_events();
        rig.clock.advance(3_600);
        rig.check("replay-2", "Pair review", "success").await;
        rig.pull_event("replay-3", "edited", |_| {}).await;
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(
                    event.event,
                    WatchEvent::NoticeEmitted { .. }
                        | WatchEvent::PrAttentionChanged {
                            reason: Some(_),
                            ..
                        }
                ),
                "{event:?}"
            );
        }
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);

        rig.check("review-regressed", "Pair review", "failure")
            .await;
        assert!(rig.notices("pr-only-handoff:").await.is_empty());
        rig.check("review-passed", "Pair review", "success").await;
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);

        let mut pull = rig
            .daemon
            .core()
            .store
            .get_pull(NAME, PR)
            .await
            .unwrap()
            .unwrap();
        pull.mergeable_local = MergeableLocal::Conflicting;
        put_pull(&rig.daemon, pull.clone()).await;
        rig.check("conflict", "lint", "success").await;
        assert!(rig.notices("pr-only-handoff:").await.is_empty());
        pull.mergeable_local = MergeableLocal::Clean;
        put_pull(&rig.daemon, pull).await;
        rig.check("conflict-gone", "lint", "success").await;
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);

        rig.pull_event("draft", "converted_to_draft", |pull| {
            pull["draft"] = json!(true);
        })
        .await;
        assert!(rig.notices("").await.is_empty());
        rig.pull_event("undrafted", "ready_for_review", |_| {})
            .await;
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);

        rig.pull_event("new-head", "synchronize", |pull| {
            pull["head"]["sha"] = json!("c".repeat(40));
        })
        .await;
        assert!(rig.notices("").await.is_empty());
        rig.head = "c".repeat(40);
        rig.check("new-approval", "Pair review", "success").await;
        assert_eq!(rig.notices("pr-only-handoff:").await, [NoticeKind::Info]);
        assert_ne!(rig.head, head);
        assert_eq!(rig.mutations(), Vec::<String>::new());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_remotely_armed_pull_halts_its_issue_until_it_is_disarmed() {
    let tmp = TempDir::new().unwrap();
    let (_relay, _policy) = relay(tmp.path());
    run(async {
        let rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        let sock = rig.daemon.socket_path();
        let exit = rig.runtime.gate_next_exit();
        let id = jstr(&launch_one(sock, 42).await, "attempt_id");
        rig.open_pull(false).await;
        exit.send(true).unwrap();
        let exited = async || get_lane(&rig.daemon, &id).await.state == LaneState::Exited;
        wait_until(exited, "lane exits").await;

        rig.pull_event("armed", "auto_merge_enabled", |pull| {
            pull["auto_merge"] = json!({ "merge_method": "squash" });
        })
        .await;
        rig.check("seen-again", "lint", "success").await;
        assert_eq!(
            rig.notices("pr-only-armed:").await,
            [NoticeKind::ActionRequired]
        );
        let resume = json!({ "attempt_id": id, "reason": "manual" });
        assert_pr_only(sock, "resume", resume.clone()).await;
        let launch = json!({ "repo": NAME, "issues": [42] });
        assert_pr_only(sock, "launch", launch).await;

        rig.pull_event("disarmed", "auto_merge_disabled", |_| {})
            .await;
        assert!(rig.notices("pr-only-armed:").await.is_empty());
        rpc_ok(sock, "resume", resume).await;
        assert_eq!(rig.mutations(), Vec::<String>::new());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_running_lane_stops_when_its_pull_is_armed_remotely() {
    let tmp = TempDir::new().unwrap();
    let (_relay, _policy) = relay(tmp.path());
    run(async {
        let mut rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        put_issue(&rig.daemon, ready_issue(43, &rig.base, &["src/b.rs"])).await;
        let armed = jstr(
            &launch_one(rig.daemon.socket_path(), 42).await,
            "attempt_id",
        );
        let other = jstr(
            &launch_one(rig.daemon.socket_path(), 43).await,
            "attempt_id",
        );
        rig.open_pull(false).await;
        let mut unarmed = store_pull(NAME, 53, &"d".repeat(40), &rig.base);
        unarmed.closing_issues = vec![43];
        let files = PrFilesUpdate {
            repo: NAME,
            pr_number: 53,
            head_sha: &unarmed.head_sha,
            files: vec!["src/b.rs".into()],
            updated_at: T0,
        };
        rig.daemon.core().store.set_pr_files(files).await.unwrap();
        put_pull(&rig.daemon, unarmed).await;
        let lane = get_lane(&rig.daemon, &armed).await;
        assert_eq!(lane.state, LaneState::Running);

        rig.pull_event("armed", "auto_merge_enabled", |pull| {
            pull["auto_merge"] = json!({ "merge_method": "squash" });
        })
        .await;
        rig.wait_for_state(&armed, LaneState::Exited).await;
        assert!(rig.revoked(&lane));
        assert_eq!(
            rig.notices("pr-only-armed:").await,
            [NoticeKind::ActionRequired]
        );
        let resume = json!({ "attempt_id": armed, "reason": "manual" });
        assert_pr_only(rig.daemon.socket_path(), "resume", resume.clone()).await;
        let running = get_lane(&rig.daemon, &other).await;
        assert_eq!(running.state, LaneState::Running);
        assert!(!rig.revoked(&running));

        rig.daemon.shutdown().await.unwrap();
        rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        assert_pr_only(rig.daemon.socket_path(), "resume", resume.clone()).await;
        rig.clock.advance(60);
        rig.pull_event("disarmed", "auto_merge_disabled", |_| {})
            .await;
        rpc_ok(rig.daemon.socket_path(), "resume", resume).await;
        let resumed = get_lane(&rig.daemon, &armed).await;
        assert_eq!(resumed.state, LaneState::Running);

        rig.open_pull(true).await;
        rig.daemon.shutdown().await.unwrap();
        rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        rig.wait_for_state(&armed, LaneState::Exited).await;
        assert!(rig.revoked(&resumed));
        let running = get_lane(&rig.daemon, &other).await;
        assert_eq!(running.state, LaneState::Running);
        stop_kill(rig.daemon.socket_path(), &other).await;
        assert_eq!(rig.mutations(), Vec::<String>::new());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_lane_that_could_not_be_stopped_is_stopped_by_the_next_watch_tick() {
    let tmp = TempDir::new().unwrap();
    let (_relay, _policy) = relay(tmp.path());
    run(async {
        let rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
        let id = jstr(
            &launch_one(rig.daemon.socket_path(), 42).await,
            "attempt_id",
        );
        let lane = get_lane(&rig.daemon, &id).await;
        let pid = lane.pid.unwrap();
        let identity = ProcessIdentity {
            pid,
            pgid: pid,
            start_time_ns: lane.start_time_ns.unwrap().try_into().unwrap(),
        };
        rig.runtime.fail_stop_once.lock().unwrap().insert(identity);
        rig.open_pull(true).await;
        rig.daemon.trigger_watch_tick().await.unwrap();
        let failed = async || rig.runtime.stop_calls.lock().unwrap().contains(&pid);
        wait_until(failed, "first stop is attempted").await;
        let stopped = async || {
            rig.daemon.trigger_watch_tick().await.unwrap();
            get_lane(&rig.daemon, &id).await.state == LaneState::Exited
        };
        wait_until(stopped, "a later tick stops the lane").await;
        assert_eq!(rig.runtime.stop_calls.lock().unwrap().len(), 2);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn an_exit_hands_over_a_ready_pull_and_still_asks_what_it_must() {
    let explicit = json!({ "outcome": "hand_back", "cause": "founder_step", "notes": "Rotate" });
    let mut asking = explicit.clone();
    asking["questions"] = json!([{ "owner": "founder", "question": "Which?",
        "options": ["a", "b"], "recommendation": "a" }]);
    let ask_user = json!({ "outcome": "ask_user", "cause": "founder_step" });
    for (report, code, draft, handed, asks) in [
        (json!({}), 0, false, false, true),
        (explicit.clone(), 0, false, true, false),
        (explicit.clone(), 1, false, false, true),
        (asking, 0, false, false, true),
        (json!({ "outcome": "merged" }), 0, false, false, true),
        (json!({ "outcome": "ask_user" }), 0, false, false, true),
        (ask_user, 0, false, false, true),
        (explicit, 0, true, false, true),
        (Value::Null, 0, false, true, false),
        (Value::Null, 1, false, false, false),
        (Value::Null, 0, true, false, false),
    ] {
        let case = format!("{report} code {code} draft {draft}");
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut gate = FifoRendezvous::open(tmp.path().join("gate")).unwrap();
            let write = if report.is_null() {
                String::new()
            } else {
                format!("printf '%s' '{report}' > \"$FOREMAN_RESULT\"\n")
            };
            let script = format!(
                "#!/bin/sh\nread -r _ < '{}'\n{write}exit {code}\n",
                gate.path().display()
            );
            let rig = Rig::start(tmp.path(), harness_cfg(tmp.path(), &script), CFG_YAML).await;
            let launched = launch_one(rig.daemon.socket_path(), 42).await;
            let id = jstr(&launched, "attempt_id");
            rig.provenance.record(NAME, PR, &rig.head, &id);
            rig.open_pull(false).await;
            rig.pull_event("state", "edited", |pull| pull["draft"] = json!(draft))
                .await;
            rig.check("approval", "Pair review", "success").await;
            assert!(rig.notices("").await.is_empty(), "{case}");

            gate.signal().unwrap();
            rig.wait_for_state(&id, LaneState::Exited).await;
            let expected: Vec<_> = asks
                .then(|| format!("lane-result:{id}"))
                .into_iter()
                .collect();
            for replay in [false, true] {
                if replay {
                    rig.check("approval-replayed", "Pair review", "success")
                        .await;
                }
                assert_eq!(
                    rig.notices("pr-only-handoff:").await,
                    vec![NoticeKind::Info; usize::from(handed)],
                    "{case}, replay {replay}"
                );
                assert_eq!(
                    rig.action_required().await,
                    expected,
                    "{case}, replay {replay}"
                );
            }
            if handed && !asks && !report.is_null() {
                let notices = rig.daemon.core().store.list_notices(Some(NAME), true);
                assert!(notices.await.unwrap()[0].message.contains("Rotate"));
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_resumed_lane_that_ends_otherwise_takes_its_hand_back_with_it() {
    let clean = json!({ "outcome": "hand_back", "cause": "founder_step" });
    let mut asking = clean.clone();
    asking["questions"] = json!([{ "owner": "founder", "question": "Which?",
        "options": ["a", "b"], "recommendation": "a" }]);
    let ask_user = json!({ "outcome": "ask_user" });
    for (report, code, stop, handed, asks) in [
        (&clean, 0, false, true, false),
        (&asking, 0, false, false, true),
        (&ask_user, 0, false, false, true),
        (&clean, 1, false, false, true),
        (&clean, 0, true, false, false),
    ] {
        let case = format!("{report} code {code} stop {stop}");
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut gate = FifoRendezvous::open(tmp.path().join("gate")).unwrap();
            let script = format!(
                "#!/bin/sh\nread -r _ < '{}'\n[ -e '{again}' ] || {{ : > '{again}'; exit 0; }}\nprintf '%s' '{report}' > \"$FOREMAN_RESULT\"\nexit {code}\n",
                gate.path().display(),
                again = tmp.path().join("again").display(),
            );
            let cfg = || harness_cfg(tmp.path(), &script);
            let mut rig = Rig::start(tmp.path(), cfg(), CFG_YAML).await;
            let launched = launch_one(rig.daemon.socket_path(), 42).await;
            let id = jstr(&launched, "attempt_id");
            rig.provenance.record(NAME, PR, &rig.head, &id);
            rig.open_pull(false).await;
            rig.check("approval", "Pair review", "success").await;
            gate.signal().unwrap();
            rig.wait_for_state(&id, LaneState::Exited).await;
            assert_eq!(rig.notices("").await, [NoticeKind::Info], "{case}");

            let resume = json!({ "attempt_id": id, "reason": "manual" });
            rpc_ok(rig.daemon.socket_path(), "resume", resume).await;
            assert_eq!(get_lane(&rig.daemon, &id).await.state, LaneState::Running);
            if stop {
                stop_kill(rig.daemon.socket_path(), &id).await;
            } else {
                gate.signal().unwrap();
            }
            rig.wait_for_state(&id, LaneState::Exited).await;
            let result: Vec<_> = asks
                .then(|| format!("lane-result:{id}"))
                .into_iter()
                .collect();
            let handoffs = vec![NoticeKind::Info; usize::from(handed)];
            for step in ["exit", "replay", "restart", "replay-after-restart"] {
                match step {
                    "exit" => {}
                    "restart" => {
                        rig.daemon.shutdown().await.unwrap();
                        rig = Rig::start(tmp.path(), cfg(), CFG_YAML).await;
                    }
                    _ => rig.check(step, "Pair review", "success").await,
                }
                let handoff = rig.notices("pr-only-handoff:").await;
                assert_eq!(handoff, handoffs, "{case}, {step}");
                assert_eq!(rig.action_required().await, result, "{case}, {step}");
            }

            rig.clock.advance(31 * 60);
            for op in ["plan", "bootstrap"] {
                let params = json!({ "repo": NAME });
                let answer = rpc_ok(rig.daemon.socket_path(), op, params).await;
                let findings = answer["pr_attention"].as_array().unwrap();
                let disarmed = findings.iter().any(|f| f["reason"] == "disarmed");
                assert_eq!(disarmed, !handed, "{case}, {op}");
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_exit_with_several_open_pulls_hands_back_only_the_one_it_names() {
    for named in [None, Some(PR)] {
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut gate = FifoRendezvous::open(tmp.path().join("gate")).unwrap();
            let mut report = json!({ "outcome": "hand_back", "cause": "founder_step" });
            if let Some(pr) = named {
                report["pr"] = json!(pr);
            }
            let script = format!(
                "#!/bin/sh\nread -r _ < '{}'\nprintf '%s' '{report}' > \"$FOREMAN_RESULT\"\n",
                gate.path().display()
            );
            let cfg = || harness_cfg(tmp.path(), &script);
            let mut rig = Rig::start(tmp.path(), cfg(), CFG_YAML).await;
            let launched = launch_one(rig.daemon.socket_path(), 42).await;
            let id = jstr(&launched, "attempt_id");
            rig.provenance.record(NAME, PR, &rig.head, &id);
            rig.open_pull(false).await;
            let sibling = "d".repeat(40);
            rig.provenance.record(NAME, 53, &sibling, &id);
            rig.other_pull_event("sibling", "opened", 53, |pull| {
                pull["head"] = json!({ "sha": sibling, "ref": "feat/42-again" });
            })
            .await;
            rig.check("approval", "Pair review", "success").await;
            rig.check_pull("sibling-ok", (53, &sibling), "Pair review", "success")
                .await;
            assert_eq!(get_lane(&rig.daemon, &id).await.pr_number, None);

            gate.signal().unwrap();
            rig.wait_for_state(&id, LaneState::Exited).await;
            let handoffs = vec![NoticeKind::Info; usize::from(named.is_some())];
            let asks = named
                .is_none()
                .then(|| format!("lane-result:{id}"))
                .into_iter()
                .collect::<Vec<_>>();
            assert_eq!(rig.notices("pr-only-handoff:").await, handoffs);
            assert_eq!(rig.action_required().await, asks);

            let third = "e".repeat(40);
            rig.other_pull_event("third", "opened", 54, |pull| {
                pull["head"] = json!({ "sha": third, "ref": "feat/42-third" });
            })
            .await;
            rig.check_pull("third-ok", (54, &third), "Pair review", "success")
                .await;
            for restarted in [false, true] {
                if restarted {
                    rig.daemon.shutdown().await.unwrap();
                    rig = Rig::start(tmp.path(), cfg(), CFG_YAML).await;
                }
                let step = |name: &str| format!("{name}-{restarted}");
                rig.check(&step("replay"), "Pair review", "success").await;
                rig.check_pull(&step("sibling"), (53, &sibling), "Pair review", "success")
                    .await;
                assert_eq!(get_lane(&rig.daemon, &id).await.pr_number, named);
                assert_eq!(rig.notices("pr-only-handoff:").await, handoffs);
                assert_eq!(rig.action_required().await, asks);
            }

            rig.clock.advance(31 * 60);
            let plan = rpc_ok(rig.daemon.socket_path(), "plan", json!({ "repo": NAME })).await;
            let findings = plan["pr_attention"].as_array().unwrap();
            let disarmed: Vec<_> = findings
                .iter()
                .filter(|finding| finding["reason"] == "disarmed")
                .map(|finding| finding["pr"].as_u64().unwrap())
                .collect();
            let open = [PR, 53, 54].into_iter();
            let expected: Vec<_> = open.filter(|pr| named != Some(*pr)).collect();
            assert_eq!(disarmed, expected);

            for (number, head) in [(PR, &rig.head), (54, &third)] {
                rig.other_pull_event(&format!("closed-{number}"), "closed", number, |pull| {
                    pull["state"] = json!("closed");
                    pull["head"]["sha"] = json!(head);
                })
                .await;
            }
            rig.other_pull_event("sibling-reopened", "reopened", 53, |pull| {
                pull["head"] = json!({ "sha": sibling, "ref": "feat/42-again" });
            })
            .await;
            rig.check_pull("last", (53, &sibling), "Pair review", "success")
                .await;
            assert!(rig.notices("pr-only-handoff:").await.is_empty());
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_lane_that_ended_while_the_daemon_was_down_is_handed_over_at_startup() {
    for (recorded, several, bound) in [
        (Some(PR), false, Some(PR)),
        (Some(PR), true, Some(PR)),
        (None, false, Some(PR)),
        (None, true, None),
    ] {
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut rig = Rig::start(tmp.path(), pr_only_cfg(tmp.path()), CFG_YAML).await;
            let id = Uuid::new_v4().to_string();
            let mut lane = lane_row(&id, 42, LaneState::Running, Uuid::new_v4());
            lane.pr_number = recorded;
            lane.spawn_attempted = true;
            let gone = ProcessIdentity {
                pid: 88_142,
                pgid: 88_142,
                start_time_ns: 999_142,
            };
            persist_test_lane_process(&rig.daemon, lane, gone, 0, 52_700).await;
            rig.open_pull(false).await;
            let provenance = Arc::clone(&rig.provenance);
            provenance.record(NAME, PR, &rig.head, &id);
            if several {
                let mut sibling = store_pull(NAME, 53, &"d".repeat(40), &rig.base);
                sibling.closing_issues = vec![42];
                provenance.record(NAME, 53, &sibling.head_sha, &id);
                put_pull(&rig.daemon, sibling).await;
            }
            rig.check("approval", "Pair review", "success").await;
            assert!(rig.notices("").await.is_empty());
            rig.daemon.shutdown().await.unwrap();

            rig = Rig::start_with_provenance(
                tmp.path(),
                pr_only_cfg(tmp.path()),
                CFG_YAML,
                provenance,
            )
            .await;
            let lane = get_lane(&rig.daemon, &id).await;
            assert_eq!((lane.state, lane.pr_number), (LaneState::Exited, bound));
            rig.check("replay", "Pair review", "success").await;
            let expected = vec![NoticeKind::Info; usize::from(bound.is_some())];
            assert_eq!(rig.notices("").await, expected);
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn only_a_handed_back_pull_leaves_the_disarm_alerts() {
    for pr_only in [true, false] {
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut cfg = pr_only_cfg(tmp.path());
            cfg.disable_auto_merge = pr_only;
            let rig = Rig::start(tmp.path(), cfg, CFG_YAML).await;
            let sock = rig.daemon.socket_path();
            let exit = rig.runtime.gate_next_successful_exit();
            let id = jstr(&launch_one(sock, 42).await, "attempt_id");
            rig.provenance.record(NAME, PR, &rig.head, &id);
            rig.open_pull(false).await;
            rig.pull_event("bound", "edited", |_| {}).await;
            if pr_only {
                rig.check("approval", "Pair review", "success").await;
            }
            exit.send(true).unwrap();
            rig.wait_for_state(&id, LaneState::Exited).await;

            let head = "d".repeat(40);
            rig.other_pull_event("sibling", "opened", 53, |pull| {
                pull["head"] = json!({ "sha": head, "ref": "feat/42-again" });
            })
            .await;
            if pr_only {
                rig.check_pull("sibling-approval", (53, &head), "Pair review", "success")
                    .await;
            }
            let handoffs = rig.notices("pr-only-handoff:").await.len();
            assert_eq!(handoffs, usize::from(pr_only));

            rig.clock.advance(31 * 60);
            let expected = if pr_only { vec![53] } else { vec![PR, 53] };
            for op in ["plan", "bootstrap"] {
                let answer = rpc_ok(sock, op, json!({ "repo": NAME })).await;
                let findings = answer["pr_attention"].as_array().unwrap();
                let disarmed: Vec<_> = findings
                    .iter()
                    .filter(|finding| finding["reason"] == "disarmed")
                    .map(|finding| finding["pr"].as_u64().unwrap())
                    .collect();
                assert_eq!(disarmed, expected, "{op}, PR-only {pr_only}");
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_clean_pull_is_merged_directly_only_outside_pr_only_mode() {
    for pr_only in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut cfg = pr_only_cfg(tmp.path());
            cfg.disable_auto_merge = pr_only;
            let yaml = CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n");
            let rig = Rig::start(tmp.path(), cfg, &yaml).await;
            rig.github.override_response(Arc::new(|_, _, call| {
                let RecordedCall::GraphqlMutation { query, .. } = call else {
                    return None;
                };
                query.contains("enablePullRequestAutoMerge").then(|| {
                    let errors = serde_json::from_value(json!([{
                        "type": "UNPROCESSABLE", "message": "Pull request is in clean status",
                        "path": ["enablePullRequestAutoMerge"],
                    }]))
                    .unwrap();
                    Err(ForemandError::GitHub(GitHubError::GraphQl { errors }))
                })
            }));
            let id = jstr(
                &launch_one(rig.daemon.socket_path(), 42).await,
                "attempt_id",
            );
            rig.provenance.record(NAME, PR, &rig.head, &id);
            rig.open_pull(false).await;
            rig.github.state().check_runs.push(json!({
                "name": "CI",
                "head_sha": &rig.head,
                "status": "completed",
                "conclusion": "success",
            }));
            rig.check("approval", "Pair review", "success").await;
            let params = RearmParams {
                repo: NAME.into(),
                pr: Some(PR),
                dry_run: false,
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
            };
            if pr_only {
                let rearmed = handle_rearm(rig.daemon.core(), params).await.unwrap();
                assert_eq!(rearmed.results[0].action, RearmAction::Refused);
                assert_eq!(rig.mutations(), Vec::<String>::new());
            } else {
                let writes = rig.mutations();
                assert_eq!(writes.len(), 2, "{writes:?}");
                assert!(writes[0].contains("enablePullRequestAutoMerge"));
                assert!(writes[1].contains("mergePullRequest"));
            }
            for lane in rig
                .daemon
                .core()
                .store
                .list_active_lanes(Some(NAME))
                .await
                .unwrap()
            {
                stop_kill(rig.daemon.socket_path(), &lane.attempt_id).await;
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_synced_visual_qa_requirement_halts_lanes_unless_the_founder_merges() {
    for pr_only in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (_relay, _policy) = relay(tmp.path());
        run(async {
            let mut cfg = pr_only_cfg(tmp.path());
            cfg.disable_auto_merge = pr_only;
            let rig = Rig::start(tmp.path(), cfg, CFG_YAML).await;
            let sock = rig.daemon.socket_path();
            put_issue(&rig.daemon, ready_issue(43, &rig.base, &["src/b.rs"])).await;
            let exit = rig.runtime.gate_next_exit();
            let id = jstr(&launch_one(sock, 42).await, "attempt_id");
            exit.send(true).unwrap();
            rig.wait_for_state(&id, LaneState::Exited).await;

            let core = rig.daemon.core();
            let required = CFG_YAML.replace("[CI]", "[CI, Visual QA]");
            core.update_repo_config(NAME, &required, &rig.head)
                .await
                .unwrap();
            let stored = core.store.get_repo(NAME).await.unwrap().unwrap();
            assert_eq!(stored.config_yaml.as_deref(), Some(required.as_str()));
            let launch = json!({ "repo": NAME, "issues": [43] });
            let resume = json!({ "attempt_id": id, "reason": "manual" });
            if !pr_only {
                assert_eq!(rig.action_required().await.len(), 1);
                for (op, params) in [("launch", &launch), ("resume", &resume)] {
                    let answer = rpc(sock, op, params.clone()).await;
                    let code = answer.error().map(|error| error.code.as_str());
                    assert_eq!(code, Some(ERR_INVALID_PARAMS), "{op}: {answer:?}");
                }
                core.update_repo_config(NAME, CFG_YAML, &rig.base)
                    .await
                    .unwrap();
            }
            assert!(rig.action_required().await.is_empty());
            let launched = rpc_ok(sock, "launch", launch).await;
            rpc_ok(sock, "resume", resume).await;
            stop_kill(sock, &id).await;
            stop_kill(sock, &jstr(&launched["launched"][0], "attempt_id")).await;
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_resume_is_refused_when_the_relay_drops_the_policy_while_it_prepares() {
    let tmp = TempDir::new().unwrap();
    let confirmations = Arc::new(Mutex::new(usize::MAX));
    let left = Arc::clone(&confirmations);
    let _relay = MockUnixRpcServer::start_at(tmp.path().join("r.sock"), move |_, _| {
        let mut left = left.lock().unwrap();
        let pr_only = *left > 0;
        *left = left.saturating_sub(1);
        Ok(json!({ "policy_version": RELAY_POLICY_VERSION, "pr_only": pr_only }))
    });
    run(async {
        let cfg = harness_cfg(tmp.path(), "#!/bin/sh\n");
        let rig = Rig::start(tmp.path(), cfg, CFG_YAML).await;
        let sock = rig.daemon.socket_path();
        let id = jstr(&launch_one(sock, 42).await, "attempt_id");
        rig.wait_for_state(&id, LaneState::Exited).await;
        let resume = json!({ "attempt_id": id, "reason": "manual" });
        *confirmations.lock().unwrap() = 1;
        assert_pr_only(sock, "resume", resume.clone()).await;
        assert_eq!(get_lane(&rig.daemon, &id).await.state, LaneState::Exited);
        assert_eq!(rig.runtime.captured_specs.lock().unwrap().len(), 1);
        *confirmations.lock().unwrap() = usize::MAX;
        rpc_ok(sock, "resume", resume).await;
        rig.wait_for_state(&id, LaneState::Exited).await;
        rig.daemon.shutdown().await.unwrap();
    });
}

const VISUAL: &str = "visual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: [src/**]\n      recipes: [recipes/screen#header]\n  generated_acceptance:\n    - path: generated.json\n      recipes: [recipes/screen#header]\n";

#[tokio::test]
async fn without_visual_qa_an_approval_still_settles_and_nothing_asks_foreman_qad() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = pr_only_cfg(tmp.path());
    cfg.disable_auto_merge = false;
    let yaml = format!(
        "{VISUAL}{}",
        CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n")
    );
    let rig = Rig::start(tmp.path(), cfg, &yaml).await;
    let sock = rig.daemon.socket_path();
    let _exit = rig.runtime.gate_next_exit();
    let id = jstr(&launch_one(sock, 42).await, "attempt_id");
    rig.provenance.record(NAME, PR, &rig.head, &id);
    rig.open_pull(false).await;
    rig.check("approval", "Pair review", "success").await;
    assert_eq!(
        get_lane(&rig.daemon, &id).await.state,
        LaneState::ParkedArmed
    );
    let mutations = rig.mutations();
    assert_eq!(mutations.len(), 1, "{mutations:?}");
    assert!(mutations[0].contains("enablePullRequestAutoMerge"));
    let status = rpc_ok(sock, "status", json!({})).await;
    let sidecars = status["sidecars"].as_array().unwrap();
    assert!(
        !sidecars
            .iter()
            .any(|probe| { probe["name"].as_str().unwrap().starts_with("qa-") })
    );
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_required_visual_qa_check_refuses_disable_visual_qa_unless_the_founder_merges() {
    let tmp = TempDir::new().unwrap();
    let required = CFG_YAML.replace("[CI]", "[CI, Visual QA]");
    assert_ne!(required, CFG_YAML);
    let start = async |cfg| {
        let runtime = GatedPosixRuntime::new(52_700, 4, None);
        builder(tmp.path(), cfg, RecordingBroker::new(), runtime, T0)
            .start()
            .await
    };
    let mut cfg = pr_only_cfg(tmp.path());
    cfg.webhook.secret = None;
    let daemon = start(cfg.clone()).await.unwrap();
    register_repo(daemon.socket_path(), None, &"a".repeat(40), &required).await;
    let status = rpc_ok(daemon.socket_path(), "status", json!({})).await;
    assert_eq!(status["visual_qa_required_by"], json!([NAME]));
    daemon.shutdown().await.unwrap();

    cfg.disable_auto_merge = false;
    let refused = start(cfg.clone()).await.err().unwrap();
    assert!(
        matches!(refused, ForemandError::InvalidConfig { .. }),
        "{refused}"
    );

    let other = TempDir::new().unwrap();
    let mut fresh = pr_only_cfg(other.path());
    fresh.disable_auto_merge = false;
    let runtime = GatedPosixRuntime::new(52_700, 4, None);
    let daemon = builder(other.path(), fresh, RecordingBroker::new(), runtime, T0)
        .start()
        .await
        .unwrap();
    let register = json!({ "repo": NAME, "default_branch": "main", "config_yaml": required });
    let answer = rpc(daemon.socket_path(), "repo.register", register).await;
    assert!(answer.error().is_some());
    daemon.shutdown().await.unwrap();
}
