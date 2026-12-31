use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::{Arc, Mutex};

use foreman_contract::schema::validate_watch_event;
use foreman_protocol::{LaneState, RpcError};
use foreman_test_support::{MockUnixRpcServer, rpc_ok};
use foremand::config::VisualQaMode;
use foremand::{ForemandDaemon, InMemoryBrokerClient, WorkspaceProvisioningMode};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    CFG_YAML, GatedPosixRuntime, RecordingBroker, T0, builder, get_lane, jstr, launch_one,
    put_issue, ready_issue, register_repo, test_cfg, wait_until,
};

const REPO: &str = "acme/app";
const CI: &str = ".github/workflows/ci.yml";
const TRACKER: &str = ".github/workflows/tracker.yml";
const EXTRA: &str = ".github/workflows/extra.yml";
const SECRETS: &str = ".github/workflows/secrets.yml";

fn policy(tier1: &[&str], tier2: &[&str], deny: &[&str]) -> Value {
    json!({ "policy_version": 1, "pr_only": true, "workflows": { "Acme/App": {
        "allow_tier1": tier1, "allow_tier2": tier2, "deny": deny
    }}})
}

fn open_policy() -> Value {
    policy(&[CI, EXTRA], &[TRACKER, SECRETS], &[SECRETS])
}

#[derive(Default)]
struct Sidecars {
    /// Replaces the answer to an operation. `null` is an error.
    answers: BTreeMap<&'static str, Value>,
    calls: BTreeSet<String>,
}

struct Host {
    dir: TempDir,
    sidecars: Arc<Mutex<Sidecars>>,
    broker: Arc<InMemoryBrokerClient>,
    _servers: [MockUnixRpcServer; 3],
}

impl Host {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let sidecars = Arc::new(Mutex::new(Sidecars::default()));
        let servers = ["r.sock", "rv.sock", "qf.sock"].map(|socket| {
            let sidecars = Arc::clone(&sidecars);
            MockUnixRpcServer::start_at(dir.path().join(socket), move |op, _| {
                let mut sidecars = sidecars.lock().unwrap();
                sidecars.calls.insert(op.to_owned());
                match sidecars.answers.get(op) {
                    Some(Value::Null) => Err(RpcError::new("unknown_op", "injected")),
                    Some(answer) => Ok(answer.clone()),
                    None if op == "relay.policy" => Ok(open_policy()),
                    None => Ok(json!({ "workflow_claims_supported": true })),
                }
            })
        });
        let broker = Arc::new(InMemoryBrokerClient::new());
        broker.set_workflow_support(true, "ACME/app");
        Self {
            dir,
            sidecars,
            broker,
            _servers: servers,
        }
    }

    fn answer(&self, op: &'static str, answer: Value) {
        self.sidecars.lock().unwrap().answers.insert(op, answer);
    }

    fn recover(&self) {
        self.sidecars.lock().unwrap().answers.clear();
        self.broker.set_workflow_support(true, REPO);
    }

    async fn start(&self, pr_only: bool, visual_qa: VisualQaMode) -> ForemandDaemon {
        let mut cfg = test_cfg(self.dir.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_args = vec!["-c".into(), "exit 0".into()];
        cfg.disable_auto_merge = pr_only;
        cfg.visual_qa = visual_qa;
        let runtime = GatedPosixRuntime::new(53_300, 4, None);
        builder(self.dir.path(), cfg, RecordingBroker::new(), runtime, T0)
            .with_broker(self.broker.clone())
            .start()
            .await
            .unwrap()
    }

    async fn launch(&self, daemon: &ForemandDaemon, touches: &[&str]) -> String {
        let base = "a".repeat(40);
        register_repo(daemon.socket_path(), None, &base, CFG_YAML).await;
        put_issue(daemon, ready_issue(42, &base, touches)).await;
        let id = jstr(&launch_one(daemon.socket_path(), 42).await, "attempt_id");
        exited(daemon, &id).await;
        id
    }

    /// Resumes the lane and returns the grants of its new capability.
    async fn resume(&self, daemon: &ForemandDaemon, id: &str) -> Value {
        let params = json!({ "attempt_id": id, "reason": "manual" });
        rpc_ok(daemon.socket_path(), "resume", params).await;
        exited(daemon, id).await;
        self.minted()
    }

    fn minted(&self) -> Value {
        json!(self.broker.minted_claims().last().unwrap().workflow_grants)
    }
}

async fn exited(daemon: &ForemandDaemon, id: &str) {
    let done = async || get_lane(daemon, id).await.state == LaneState::Exited;
    wait_until(done, "lane exits").await;
}

async fn stored(daemon: &ForemandDaemon, id: &str) -> Value {
    json!(get_lane(daemon, id).await.workflow_grants)
}

/// The granted files, refused files and host-wide reason of every recorded decision.
async fn decisions(daemon: &ForemandDaemon) -> Vec<Value> {
    let store = &daemon.core().store;
    let rows = store.query_events_since(None, 0, 1_000).await.unwrap();
    rows.into_iter()
        .filter(|row| row.event_type == "workflow_scope_decided")
        .map(|row| {
            let event: Value = serde_json::from_str(&row.payload_json).unwrap();
            validate_watch_event(&event).unwrap();
            json!([event["granted"], event["refused"], event["reason"]])
        })
        .collect()
}

fn tier1(path: &str) -> Value {
    json!({ "path": path, "tier": "tier1_safe_ci" })
}

fn refused(path: &str, reason: &str) -> Value {
    json!({ "path": path, "reason": reason })
}

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Runtime::new().unwrap().block_on(test);
}

#[test]
fn an_ordinary_lane_contacts_no_sidecar_and_records_no_scope() {
    let host = Host::new();
    run(async {
        let daemon = host.start(false, VisualQaMode::Disabled).await;
        let id = host.launch(&daemon, &["src/a.rs"]).await;
        assert_eq!(host.minted(), json!([]));
        assert_eq!(host.resume(&daemon, &id).await, json!([]));
        assert!(host.sidecars.lock().unwrap().calls.is_empty());
        assert!(decisions(&daemon).await.is_empty());
        daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_launch_on_a_disabled_host_starts_without_grants_and_never_gains_any() {
    let host = Host::new();
    let policy = json!({ "policy_version": 1, "pr_only": false });
    host.answer("relay.policy", policy);
    run(async {
        let daemon = host.start(false, VisualQaMode::Disabled).await;
        let id = host.launch(&daemon, &["src/a.rs", CI]).await;
        assert_eq!(stored(&daemon, &id).await, json!([]));
        assert_eq!(host.minted(), json!([]));
        let disabled = "publication_disabled";
        let decision = json!([[], [refused(CI, disabled)], disabled]);
        assert_eq!(decisions(&daemon).await, [decision]);

        host.recover();
        assert_eq!(host.resume(&daemon, &id).await, json!([]));
        daemon.shutdown().await.unwrap();
    });
}

#[test]
fn resumes_only_narrow_the_grants_stored_at_launch() {
    let host = Host::new();
    host.answer("qa.ping", Value::Null);
    run(async {
        let granted = json!([tier1(CI), { "path": TRACKER, "tier": "tier2_pr_only" }]);
        let daemon = host.start(true, VisualQaMode::Disabled).await;
        let glob = ".github/workflows/*.yml";
        let quoted = format!("\"{glob}\"");
        let touches = ["src/a.rs", TRACKER, CI, SECRETS, &quoted];
        let id = host.launch(&daemon, &touches).await;
        assert_eq!(stored(&daemon, &id).await, granted);
        assert_eq!(host.minted(), granted);
        let refusals = [
            refused(glob, "invalid_path"),
            refused(SECRETS, "path_denied"),
        ];
        let decision = json!([granted, refusals, null]);
        assert_eq!(decisions(&daemon).await, [decision]);
        daemon.shutdown().await.unwrap();

        let daemon = host.start(true, VisualQaMode::Disabled).await;
        let edited = ready_issue(42, &"a".repeat(40), &[CI, TRACKER, EXTRA]);
        put_issue(&daemon, edited).await;
        let launched = host.broker.minted_claims()[0].cap_id;
        assert_eq!(host.resume(&daemon, &id).await, granted);
        assert!(daemon.core().is_cap_revoked_locally(launched));
        let calls = std::mem::take(&mut host.sidecars.lock().unwrap().calls);
        let expected = ["relay.ping", "relay.policy", "reviewer.ping"];
        assert_eq!(calls, expected.map(str::to_owned).into());
        daemon.shutdown().await.unwrap();

        host.recover();
        assert!(!VisualQaMode::default().is_disabled());
        let daemon = host.start(false, VisualQaMode::default()).await;
        narrow_and_recover(&host, &daemon, &id).await;
        assert_eq!(stored(&daemon, &id).await, granted);
        daemon.shutdown().await.unwrap();
    });
}

async fn narrow_and_recover(host: &Host, daemon: &ForemandDaemon, id: &str) {
    let needs_pr_only = refused(TRACKER, "tier2_requires_pr_only");
    let denied = refused(CI, "path_denied");
    for (policy, granted, refusal) in [
        (open_policy(), tier1(CI), needs_pr_only),
        (policy(&[CI, TRACKER], &[], &[CI]), tier1(TRACKER), denied),
    ] {
        host.answer("relay.policy", policy);
        assert_eq!(host.resume(daemon, id).await, json!([granted]));
        let decision = decisions(daemon).await.pop().unwrap();
        assert_eq!(decision, json!([[granted], [refusal], null]));
    }

    let assert_unready = async |reason: &str| {
        assert_eq!(host.resume(daemon, id).await, json!([]), "{reason}");
        let refusals = [refused(CI, reason), refused(TRACKER, reason)];
        let decision = decisions(daemon).await.pop().unwrap();
        assert_eq!(decision, json!([[], refusals, reason]));
        host.recover();
    };
    host.recover();
    for (op, reason) in [
        ("relay.policy", "relay_policy_unavailable"),
        ("relay.ping", "relay_not_ready"),
        ("reviewer.ping", "reviewer_not_ready"),
        ("qa.ping", "qa_not_ready"),
    ] {
        let mut unsupported = open_policy();
        unsupported["policy_version"] = json!(2);
        unsupported["workflow_claims_supported"] = json!(false);
        for answer in [Value::Null, json!({ "status": "ok" }), unsupported] {
            host.answer(op, answer);
            assert_unready(reason).await;
        }
    }
    host.broker.set_workflow_support(false, REPO);
    assert_unready("broker_not_ready").await;
    host.broker.set_workflow_support(true, "acme/other");
    assert_unready("workflow_app_missing").await;
    let socket = host.dir.path().join("rv.sock");
    let hidden = host.dir.path().join("hidden.sock");
    fs::rename(&socket, &hidden).unwrap();
    assert_unready("reviewer_not_ready").await;
    fs::rename(&hidden, &socket).unwrap();
    assert_eq!(host.resume(daemon, id).await, json!([tier1(CI)]));
}
