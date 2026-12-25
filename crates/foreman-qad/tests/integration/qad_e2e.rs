mod observability;

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use foreman_github::{GitHubClient, GovernorConfig};
use foreman_ipc::{IpcError, TargetUser, drop_privileges_permanently};
use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, FrameReader, HarnessKind, LaneAccount,
    MAX_ARTIFACT_FRAME_BYTES as MAX_F, PeerRole, RpcError, RpcRequest, RpcResponse,
    write_json_frame,
};
use foreman_qa::test_support::{
    MockCapture, MockQaGitHub, MockQaGitHubSpec, MockVision, make_qa_png as make_png,
};
use foreman_qa::*;
use foreman_qad::broker::{BoxFuture as Bf, *};
use foreman_qad::config::*;
use foreman_qad::diag_client::*;
use foreman_qad::peer::*;
use foreman_qad::rpc::*;
use foreman_qad::service::*;
use foreman_qad::vision_backend::*;
use foreman_runtime::subprocess::SubprocessOutcome;
use foreman_runtime::{
    DirectPipeTransport, RuntimeResult, SessionDescriptor, SessionExecution, SessionHandle,
    SessionProcess, SessionRequest, SessionRole, SessionTransport,
};
use foreman_store::{
    QaBaselineRecord, QaClassification, QaObligationRecord, QaObligationStatus, SchemaProfile,
    Store, StoreConfig,
};
use foreman_test_support::{
    FakeCapabilityBroker, FixedClock, SwitchPeerAuth, UID_BROKER, UID_DIAGNOSTIC, UID_FOUNDER,
    UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN,
    assert_dropped, lane_claims, rpc_call_with_limit, test_uid_role_map, wait_until_async,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};
use tracing::instrument::WithSubscriber as _;
use uuid::Uuid;
use wiremock::matchers::{any, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ALL_ROLES: &[PeerRole] = &[
    PeerRole::LanePrimary,
    PeerRole::LaneRouted,
    PeerRole::Founder,
    PeerRole::Reviewer,
    PeerRole::Relay,
    PeerRole::Broker,
    PeerRole::Diagnostic,
    PeerRole::Qa,
];
pub(super) const APP_IDS: AppIdentities = AppIdentities {
    qa_app_id: 3001,
    reviewer_app_id: 2001,
    foreman_app_id: 1001,
};
const QA_APP_SLUG: &str = "example-qa";
const BOX4: PixelBox = PixelBox {
    x: 4,
    y: 4,
    width: 8,
    height: 8,
};

#[derive(Default)]
pub(super) struct MockBroker {
    pub(super) capabilities: FakeCapabilityBroker,
    evidence_reads: AtomicUsize,
    pub(super) qa_token_calls: AtomicUsize,
    pub(super) qa_token_error: Mutex<Option<BrokerClientError>>,
    qa_app_id: Mutex<Option<u64>>,
    token_gate: Mutex<Option<TokenGate>>,
}

struct TokenGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl MockBroker {
    fn gate_token(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        *self.token_gate.lock().unwrap() = Some(TokenGate { entered, release });
        (observed, resume)
    }
}
fn btok(s: &str) -> Bf<'static, BrokerResult<BrokerToken>> {
    let t = BrokerToken {
        token: SecretString::from(s),
        expires_at: "2030-01-01T00:00:00Z".into(),
        cached: true,
        app_id: None,
        app_slug: None,
    };
    Box::pin(async move { Ok(t) })
}
impl CapabilityBroker for MockBroker {
    fn sync_capability_state(&self) -> Bf<'_, Result<CapabilitySyncState, IpcError>> {
        self.capabilities.sync_capability_state()
    }
    fn is_revoked(&self, cap_id: Uuid) -> Bf<'_, Result<RevocationCheck, IpcError>> {
        self.capabilities.is_revoked(cap_id)
    }
}
impl QaBrokerClient for MockBroker {
    fn ping(&self) -> Bf<'_, BrokerResult<BrokerPingStatus>> {
        Box::pin(async {
            Ok(BrokerPingStatus {
                status: "ok".into(),
                generation: Uuid::new_v4(),
                role: "qa".into(),
            })
        })
    }
    fn qa_token<'a>(&'a self, _: &'a str) -> Bf<'a, BrokerResult<BrokerToken>> {
        self.qa_token_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.qa_token_error.lock().unwrap().take() {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.token_gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.entered.send(()).unwrap();
                gate.release.await.unwrap();
            }
            let mut token = btok("ghs_qa").await?;
            token.app_id = *self.qa_app_id.lock().unwrap();
            token.app_slug = token.app_id.map(|_| QA_APP_SLUG.to_owned());
            Ok(token)
        })
    }
    fn qa_evidence_token<'a>(&'a self, _: &'a str) -> Bf<'a, BrokerResult<BrokerToken>> {
        btok("ghs_ev_w")
    }
    fn qa_evidence_read_token<'a>(&'a self, _: &'a str) -> Bf<'a, BrokerResult<BrokerToken>> {
        self.evidence_reads.fetch_add(1, Ordering::SeqCst);
        btok("ghs_ev_r")
    }
}

pub(super) fn hex_n(ch: char, n: usize) -> String {
    std::iter::repeat_n(ch, n).collect()
}

pub(super) struct TestRig {
    cfg: QadConfig,
    pub(super) svc: Arc<QadService>,
    auth: Arc<SwitchPeerAuth>,
    pub(super) broker: Arc<MockBroker>,
    cap: Arc<MockCapture>,
    vis: Arc<MockVision>,
    pub(super) tx: watch::Sender<bool>,
    pub(super) task: tokio::task::JoinHandle<Result<(), IpcError>>,
}

pub(super) fn spawn_qad(
    dir: &Path,
    gh_uri: String,
    store: Store,
    (shots, fail_screen): (BTreeMap<String, Vec<u8>>, &str),
    (uid, limits): (u32, QadServerLimits),
) -> TestRig {
    spawn_qad_with_backends(
        QadConfig::from_layers(qad_system_layer(dir, &gh_uri), None, dir).unwrap(),
        store,
        (MockCapture::new(shots), fail_screen, None),
        (uid, limits),
    )
}

pub(super) fn qad_system_layer(dir: &Path, gh_uri: &str) -> SystemQaConfigLayer {
    serde_json::from_value(json!({
        "lane_socket_path": dir.join("qa-lane.sock"), "founder_socket_path": dir.join("qa-founder.sock"),
        "broker_socket_path": dir.join("broker.sock"), "diag_socket_path": dir.join("diag.sock"),
        "state_db_path": dir.join("qad.db"), "api_base_url": gh_uri, "evidence_repo": "acme/qa-evidence",
        "app_identities": APP_IDS, "capture_concurrency": 2, "vision_concurrency": 4, "upload_concurrency": 4
    }))
    .unwrap()
}

fn spawn_qad_with_backends(
    mut cfg: QadConfig,
    store: Store,
    (mut cap_inner, fail_screen, harness): (MockCapture, &str, Option<VisionBackend>),
    (uid, limits): (u32, QadServerLimits),
) -> TestRig {
    cfg.roles_path = cfg.qa_home.join("roles.json");
    cfg.roles_owner_uid = foreman_ipc::current_euid();
    std::fs::write(
        &cfg.roles_path,
        roles_fixture(json!({"qa": {"model":"sonnet"}})).to_string(),
    )
    .unwrap();
    cfg.qa_user = Some("vulcan-qa".into());
    cfg.uid_map = test_uid_role_map();
    let gov = GovernorConfig {
        mutation_spacing: Duration::ZERO,
        ..Default::default()
    };
    let github = Arc::new(
        GitHubClient::builder()
            .api_base_url(cfg.api_base_url.as_str())
            .governor_config(gov)
            .build()
            .unwrap(),
    );
    let broker = Arc::new(MockBroker::default());
    cap_inner.measurements_json = "{\"lcp_ms\":42}".into();
    let active_cap = Arc::clone(&cap_inner.active_captures);
    let cap = Arc::new(cap_inner);
    let fail_list = if fail_screen.is_empty() {
        Vec::new()
    } else {
        vec![fail_screen.to_owned()]
    };
    let mut vis_inner = MockVision::new(fail_list, active_cap);
    vis_inner.finding_box = BOX4;
    let vis = Arc::new(vis_inner);
    let svc = Arc::new(
        QadService::new(
            cfg.clone(),
            store,
            QadDependencies {
                broker: Arc::clone(&broker) as Arc<dyn QaBrokerClient>,
                github,
                executor: Arc::clone(&cap) as Arc<dyn CaptureExecutor>,
                assessor: harness.map_or_else(
                    || QaAssessor::Injected(Arc::clone(&vis) as Arc<dyn VisionAssessor>),
                    QaAssessor::Harness,
                ),
                clock: FixedClock::arc(1_700_000_200),
            },
        )
        .with_limits(limits),
    );
    let auth = SwitchPeerAuth::arc(uid);
    let srv = QadServer::bind(
        &cfg.lane_socket_path,
        &cfg.founder_socket_path,
        Arc::clone(&svc),
        Arc::clone(&auth) as Arc<dyn PeerAuthenticator>,
        0o600,
    )
    .unwrap();
    let (tx, rx) = watch::channel(false);
    TestRig {
        cfg,
        svc,
        auth,
        broker,
        cap,
        vis,
        tx: tx.clone(),
        task: tokio::spawn(srv.serve((tx, rx))),
    }
}

impl TestRig {
    fn as_lane(&self, mut params: Value) -> Value {
        let claims = lane_claims("acme/app", 12, LaneAccount::Primary, 1_700_003_800);
        params["capability"] = json!(self.broker.capabilities.sign(&claims));
        params
    }
}

pub(super) async fn mount_owned_pull(gh: &MockServer, pr: u64, head: &str) {
    let repo = json!({ "full_name": "acme/app" });
    Mock::given(method("GET"))
        .and(path(format!("/repos/acme/app/pulls/{pr}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": { "sha": head, "ref": "feat/12-own", "repo": repo }, "base": { "repo": repo },
        })))
        .with_priority(1)
        .mount(gh)
        .await;
}

async fn rpc_raw(sock: &Path, op: &str, params: Value) -> RpcResponse {
    rpc_call_with_limit(sock, op, params, MAX_F).await
}
async fn rpc_ok(sock: &Path, op: &str, params: Value) -> Value {
    let r = rpc_raw(sock, op, params).await;
    assert!(r.is_ok(), "{op} failed: {r:?}");
    r.result().cloned().unwrap()
}

#[tokio::test]
async fn optional_status_reports_unconfigured_qa_app_and_preserves_other_broker_errors() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let gh = MockServer::start().await;
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store,
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let broker_rpc = |code: &str, message: &str| {
        BrokerClientError::from(IpcError::from_rpc_error(RpcError::new(code, message)))
    };
    let mint_error = |status, message| {
        broker_rpc(
            "token_issue_failed",
            &format!(
                "upstream GitHub token minting failed (status Some({status})): GitHub API error (HTTP {status}): {message}"
            ),
        )
    };
    let not_installed = || {
        mint_error(
            422,
            "There is at least one repository that does not exist or is not accessible to the parent installation.",
        )
    };
    let head = hex_n('a', 40);
    let base = hex_n('b', 40);
    let status_args = json!({ "repo": "acme/app", "pr": 7, "head_sha": head, "base_sha": base });
    for (error, required, unconfigured) in [
        (not_installed(), false, true),
        (not_installed(), true, false),
        (
            broker_rpc(
                "repo_not_allowed",
                "repository acme/app is not in the broker allowlist",
            ),
            false,
            true,
        ),
        (
            broker_rpc("not_configured", "qa_app is not configured"),
            false,
            true,
        ),
        (
            broker_rpc(
                "not_configured",
                "no qa_app installation_id configured for repository owner",
            ),
            false,
            true,
        ),
        (
            broker_rpc("not_configured", "qa_app PEM key is not loaded"),
            false,
            false,
        ),
        (
            mint_error(
                422,
                "Permissions requested are not granted to this installation",
            ),
            false,
            false,
        ),
        (mint_error(401, "Bad credentials"), false, false),
        (mint_error(503, "Service Unavailable"), false, false),
        (
            BrokerClientError::Io(std::io::ErrorKind::ConnectionRefused.into()),
            false,
            false,
        ),
    ] {
        *rig.broker.qa_token_error.lock().unwrap() = Some(error);
        let mut args = status_args.clone();
        args["visual_qa_required_check"] = json!(required);
        let response = rpc_raw(&rig.cfg.lane_socket_path, "qa.status", args).await;
        if unconfigured {
            let projection = response.result().unwrap_or_else(|| panic!("{response:?}"));
            assert_eq!(projection["checks_readable"], false);
            assert_eq!(projection["decided"], false);
            assert_eq!(projection["unavailable_reason"], "qa_app_unconfigured");
            assert_eq!(projection["qa"]["state"], "missing");
            let decoded: QaStatusProjection = serde_json::from_value(projection.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), *projection);
        } else {
            assert_eq!(response.error().unwrap().code, ERR_BROKER_ERROR);
        }
    }

    let review_id = hex_n('c', 64);
    let assess_args = json!({
        "repo": "acme/app", "pr": 7, "head_sha": head, "base_sha": base,
        "dep_manifest_hash": "dep-v1", "recipe_revision": "recipe-v1", "policy_digest": hex_n('d', 64),
        "screens": [{
            "scenario_id": "home", "review_id": review_id, "stable_id": review_id,
            "run_name": "run-0", "viewport_key": "desktop", "capture_command": ["echo", "ok"],
            "timeout_secs": 30, "reference_png_b64": B64.encode(make_png(16, 16, [20, 40, 60, 255], None)),
            "reference_is_passing_baseline": true, "acceptance_details": ["Header ok"]
        }]
    });
    let publish_args = json!({
        "repo": "acme/app", "pr": 7, "head_sha": head, "findings": [],
        "rounds": [{ "review_id": review_id, "receipt_sha256": hex_n('e', 64), "run": "run-0", "verdict": "passed" }]
    });
    for (op, args) in [
        ("qa.assess", assess_args),
        ("qa.publish", publish_args),
        ("qa.gate", status_args.clone()),
        ("qa.revoke_non_ui_gate", status_args),
    ] {
        *rig.broker.qa_token_error.lock().unwrap() = Some(not_installed());
        let response = rpc_raw(&rig.cfg.founder_socket_path, op, args).await;
        assert_eq!(response.error().unwrap().code, ERR_BROKER_ERROR, "{op}");
    }
    assert!(gh.received_requests().await.unwrap().is_empty());

    let _ = rig.tx.send(true);
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn dual_socket_channel_peer_isolation_and_lane_saturation_cannot_starve_founder() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let limits = QadServerLimits {
        max_lane_connections: 2,
        max_founder_connections: 2,
        max_connections_per_uid: 2,
    };
    let rig = spawn_qad(
        dir.path(),
        "http://127.0.0.1:1".into(),
        store,
        (BTreeMap::new(), ""),
        (UID_LANE_PRIMARY, limits),
    );
    let lane_ops = [QaOp::Ping, QaOp::Publish, QaOp::Gate, QaOp::Status];
    let fnd_only = [QaOp::Assess, QaOp::Cancel, QaOp::Restart];

    for role in ALL_ROLES.iter().copied().map(Some).chain([None]) {
        let lp = matches!(
            role,
            Some(PeerRole::LanePrimary | PeerRole::LaneRouted | PeerRole::Founder)
        );
        let ef = matches!(role, Some(PeerRole::Founder));
        for &op in QaOp::ALL {
            for (ch, allow) in [
                (QaChannel::Lane, lp && lane_ops.contains(&op)),
                (QaChannel::Founder, ef),
            ] {
                assert_eq!(is_op_allowed_on_channel(ch, role, op), allow);
                if !allow {
                    let r = rig
                        .svc
                        .handle_request(ch, role, RpcRequest::new(op.as_str(), json!({})))
                        .await;
                    assert_eq!(r.error().unwrap().code, ERR_FORBIDDEN);
                }
            }
        }
    }

    let connect_lane_ping = |sock: &Path| {
        let sock = sock.to_path_buf();
        async move {
            wait_until_async(Duration::from_secs(5), || {
                let sock = sock.clone();
                async move {
                    let mut s = UnixStream::connect(&sock).await.ok()?;
                    write_json_frame(&mut s, &RpcRequest::new("qa.ping", Value::Null), MAX_F)
                        .await
                        .ok()?;
                    let mut r = FrameReader::new();
                    let resp: RpcResponse = r.read_json_frame(&mut s, MAX_F).await.ok()??;
                    Some((s, r, resp.result()?.clone()))
                }
            })
            .await
            .expect("lane socket must accept connection once prior close drains")
        }
    };

    for uid in [UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_FOUNDER] {
        rig.auth.set_uid(uid);
        let (mut s, mut r, ping_val) = connect_lane_ping(&rig.cfg.lane_socket_path).await;
        assert_eq!(ping_val["channel"], "lane");
        for &op in &fnd_only {
            write_json_frame(&mut s, &RpcRequest::new(op.as_str(), json!({})), MAX_F)
                .await
                .unwrap();
            let resp: RpcResponse = r.read_json_frame(&mut s, MAX_F).await.unwrap().unwrap();
            assert_eq!(resp.error().unwrap().code, ERR_FORBIDDEN);
        }
    }
    for uid in [
        UID_LANE_PRIMARY,
        UID_LANE_ROUTED,
        UID_REVIEWER,
        UID_RELAY,
        UID_BROKER,
        UID_DIAGNOSTIC,
        UID_QA,
        UID_UNKNOWN,
    ] {
        rig.auth.set_uid(uid);
        assert_dropped(&rig.cfg.founder_socket_path).await;
        if !matches!(uid, UID_LANE_PRIMARY | UID_LANE_ROUTED) {
            assert_dropped(&rig.cfg.lane_socket_path).await;
        }
    }

    rig.auth.set_uid(UID_LANE_PRIMARY);
    let (hold1, _r1, _) = connect_lane_ping(&rig.cfg.lane_socket_path).await;
    let (hold2, _r2, _) = connect_lane_ping(&rig.cfg.lane_socket_path).await;
    assert_dropped(&rig.cfg.lane_socket_path).await;

    rig.auth.set_uid(UID_FOUNDER);
    let p = rpc_ok(&rig.cfg.founder_socket_path, "qa.ping", Value::Null).await;
    assert_eq!(
        (p["channel"].as_str(), p["user"].as_str()),
        (Some("founder"), Some("vulcan-qa"))
    );
    for op in ["qa.coverage", "qa.screens", "qa.findings", "qa.churn"] {
        let response = rpc_raw(&rig.cfg.founder_socket_path, op, Value::Null).await;
        assert_eq!(response.error().unwrap().code, ERR_UNKNOWN_OP, "{op}");
    }
    drop((hold1, hold2));

    let _ = rig.tx.send(true);
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_on_the_founder_socket_alone_stops_both_listeners() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let rig = spawn_qad(
        dir.path(),
        "http://127.0.0.1:1".into(),
        store,
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let (lane, founder) = (&rig.cfg.lane_socket_path, &rig.cfg.founder_socket_path);
    for (socket, params, code, supported) in [
        (lane, json!({}), ERR_FORBIDDEN, false),
        (founder, json!({"force": true}), ERR_INVALID_PARAMS, true),
    ] {
        let response = rpc_raw(socket, "qa.restart", params).await;
        assert_eq!(response.error().unwrap().code, code);
        let ping = rpc_ok(socket, "qa.ping", json!({})).await;
        assert_eq!(ping["restart_supported"], supported);
    }
    assert!(!*rig.tx.borrow());
    let mut open_lane = UnixStream::connect(lane).await.unwrap();
    let mut lane_reader = FrameReader::new();
    let ping = RpcRequest::new("qa.ping", Value::Null);
    write_json_frame(&mut open_lane, &ping, MAX_F)
        .await
        .unwrap();
    let pong: Option<RpcResponse> = lane_reader
        .read_json_frame(&mut open_lane, MAX_F)
        .await
        .unwrap();
    assert!(pong.unwrap().is_ok());

    let ack = rpc_ok(founder, "qa.restart", Value::Null).await;

    assert_eq!(ack, json!({"ok": true, "pid": std::process::id()}));
    let closed: Option<RpcResponse> = lane_reader
        .read_json_frame(&mut open_lane, MAX_F)
        .await
        .unwrap();
    assert!(closed.is_none());
    rig.task.await.unwrap().unwrap();
    assert!(*rig.tx.borrow());
    assert!(!lane.exists() && !founder.exists());
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn non_ui_gate_publishes_once_without_pair_review_or_evidence_reads() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let gh = MockServer::start().await;
    let (head, base) = (hex_n('a', 40), hex_n('b', 40));
    let attestation = json!({
        "version": 1, "head_sha": head, "base_sha": base, "classification": "non-ui",
        "policy_digest": hex_n('1', 64), "reason": "no_ui_paths_touched", "obligations": [], "reasons": [],
    });
    let checks = Arc::new(Mutex::new(vec![json!({
        "id": 800, "name": "Visual QA classification", "head_sha": head,
        "status": "completed", "conclusion": "success", "app": { "id": APP_IDS.foreman_app_id },
        "external_id": format!("foreman-visual-attest:v1:7:{head}"),
        "output": { "text": format!("<!-- foreman-visual-attest:v1 -->\n{attestation}") },
    })]));
    let live_pr = Arc::new(Mutex::new(json!({
        "state": "open", "head": {"sha": head},
        "base": {"sha": base, "ref": "main", "repo": {"default_branch": "main"}},
    })));
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with({
            let live_pr = live_pr.clone();
            move |_: &Request| {
                ResponseTemplate::new(200).set_body_json(live_pr.lock().unwrap().clone())
            }
        })
        .mount(&gh)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/acme/app/commits/{head}/check-runs")))
        .respond_with({
            let checks = checks.clone();
            move |_: &Request| {
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "check_runs": *checks.lock().unwrap() }))
            }
        })
        .mount(&gh)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .and(header("authorization", "Bearer ghs_qa"))
        .respond_with({
            let checks = checks.clone();
            move |req: &Request| {
                let mut check: Value = req.body_json().unwrap();
                check["id"] = json!(801);
                check["app"] = json!({ "id": APP_IDS.qa_app_id });
                checks.lock().unwrap().push(check);
                ResponseTemplate::new(201).set_body_json(json!({ "id": 801 }))
            }
        })
        .expect(1)
        .mount(&gh)
        .await;
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store,
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let args = json!({ "repo": "acme/app", "pr": 7, "head_sha": head, "base_sha": base });
    let founder = &rig.cfg.founder_socket_path;
    let (first, duplicate) = tokio::join!(
        rpc_ok(founder, "qa.gate", args.clone()),
        rpc_ok(founder, "qa.gate", args),
    );
    assert_eq!(first, duplicate);
    assert_eq!(first["evaluation"]["conclusion"], "success");
    assert_eq!(
        first["evaluation"]["reasons"],
        json!(["non_ui_classification"])
    );
    assert_eq!(first["gate_check_run_id"], 801);
    assert_eq!(rig.broker.evidence_reads.load(Ordering::SeqCst), 0);
    let posted = checks.lock().unwrap()[1].clone();
    assert_eq!(posted["name"], "Visual QA");
    assert_eq!(posted["external_id"], format!("pair-qa-gate:v1:7:{head}"));
    assert_eq!(posted["status"], "completed");
    assert_eq!(posted["conclusion"], "success");
    let mut sibling = posted.clone();
    sibling["id"] = json!(802);
    sibling["external_id"] = json!(format!("pair-qa-gate:v1:8:{head}"));
    checks.lock().unwrap().push(sibling);
    for (id, reasons) in [(804, json!([])), (803, json!(["non_ui_classification"]))] {
        let mut check = posted.clone();
        check["id"] = json!(id);
        check["external_id"] = json!(format!("pair-qa-gate:v1:9:{head}"));
        check["output"]["text"] = json!(format!(
            "<!-- pair-qa-gate:v1 -->\n{}",
            json!({ "reasons": reasons })
        ));
        checks.lock().unwrap().push(check);
    }
    for (id, writes) in [(801u64, 1), (802, 1), (803, 0), (804, 0)] {
        Mock::given(method("PATCH"))
            .and(path(format!("/repos/acme/app/check-runs/{id}")))
            .and(header("authorization", "Bearer ghs_qa"))
            .respond_with({
                let checks = checks.clone();
                move |req: &Request| {
                    let patch: Value = req.body_json().unwrap();
                    let mut checks = checks.lock().unwrap();
                    let check = checks.iter_mut().find(|check| check["id"] == id).unwrap();
                    check["conclusion"] = patch["conclusion"].clone();
                    check["output"] = patch["output"].clone();
                    ResponseTemplate::new(200).set_body_json(json!({ "id": id }))
                }
            })
            .expect(writes)
            .mount(&gh)
            .await;
    }
    let current_base = hex_n('c', 40);
    live_pr.lock().unwrap()["base"]["sha"] = json!(current_base);
    let stale = json!({ "repo": "acme/app", "pr": 7, "head_sha": head, "base_sha": base });
    assert_eq!(
        rpc_raw(founder, "qa.gate", stale)
            .await
            .error()
            .unwrap()
            .code,
        ERR_FORBIDDEN
    );
    let args = json!({ "repo": "acme/app", "pr": 7, "head_sha": head, "base_sha": current_base });
    live_pr.lock().unwrap()["base"]["ref"] = json!("release");
    assert_eq!(
        rpc_ok(founder, "qa.revoke_non_ui_gate", args.clone()).await["gate_check_run_id"],
        801
    );
    assert_eq!(checks.lock().unwrap()[2]["conclusion"], "success");
    live_pr.lock().unwrap()["base"]["ref"] = json!("main");
    assert_eq!(
        rpc_ok(founder, "qa.revoke_non_ui_gate", args.clone()).await["gate_check_run_id"],
        802
    );
    assert!(rpc_ok(founder, "qa.revoke_non_ui_gate", args).await["gate_check_run_id"].is_null());
    assert_eq!(checks.lock().unwrap()[1]["conclusion"], "action_required");
    assert_eq!(checks.lock().unwrap()[2]["conclusion"], "action_required");
    for check in &checks.lock().unwrap()[3..] {
        assert_eq!(check["conclusion"], "success");
    }
    let _ = rig.tx.send(true);
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn acceptance_only_gate_publishes_without_qa_evidence_reads() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let gh = MockServer::start().await;
    let base = hex_n('b', 40);
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store,
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    for (pr, digit, grant, conclusion, reason) in [
        (
            7,
            'a',
            Some("acceptance"),
            "success",
            "delegated_acceptance_only",
        ),
        (
            8,
            'c',
            Some("role:acme"),
            "success",
            "delegated_acceptance_only",
        ),
        (
            9,
            'd',
            Some("role:acme/app.test_v2"),
            "success",
            "delegated_acceptance_only",
        ),
        (
            10,
            'e',
            None,
            "action_required",
            "visual_classification_unknown",
        ),
    ] {
        let head = hex_n(digit, 40);
        let mut att = json!({
            "version": 1, "head_sha": head, "base_sha": base, "classification": "unknown",
            "policy_digest": hex_n('1', 64), "reason": null, "obligations": [],
            "reasons": ["acceptance_inputs_changed", "acceptance_only: reviewed"],
        });
        if let Some(grant) = grant {
            att["delegation"] =
                json!({"grant": grant, "revision": 1, "decision_id": hex_n('2', 64)});
        }
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/app/pulls/{pr}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(live_assessment_pull(&head, &base)),
            )
            .mount(&gh)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/app/pulls/{pr}/reviews")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&gh)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/app/commits/{head}/check-runs")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "check_runs": [{
                "id": 800, "name": "Visual QA classification", "head_sha": head,
                "status": "completed", "conclusion": "neutral", "app": { "id": APP_IDS.foreman_app_id },
                "external_id": format!("foreman-visual-attest:v1:{pr}:{head}"),
                "output": { "text": format!("<!-- foreman-visual-attest:v1 -->\n{att}") },
            }] })))
            .mount(&gh)
            .await;
        let args = json!({"repo": "acme/app", "pr": pr, "head_sha": head, "base_sha": base});
        let posted = Arc::new(Mutex::new(Value::Null));
        let write = Mock::given(method("POST"))
            .and(path("/repos/acme/app/check-runs"))
            .and(header("authorization", "Bearer ghs_qa"))
            .respond_with({
                let posted = posted.clone();
                move |req: &Request| {
                    *posted.lock().unwrap() = req.body_json().unwrap();
                    ResponseTemplate::new(201).set_body_json(json!({"id": 801}))
                }
            })
            .mount_as_scoped(&gh)
            .await;
        let reply = rpc_ok(&rig.cfg.founder_socket_path, "qa.gate", args).await;
        drop(write);
        assert_eq!(reply["evaluation"]["conclusion"], conclusion, "{grant:?}");
        assert_eq!(reply["evaluation"]["reasons"], json!([reason]), "{grant:?}");
        assert_eq!(
            posted.lock().unwrap()["conclusion"],
            conclusion,
            "{grant:?}"
        );
        assert_eq!(
            rig.broker.evidence_reads.load(Ordering::SeqCst),
            0,
            "{grant:?}"
        );
    }
    let _ = rig.tx.send(true);
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn founder_assess_six_screens_gate_contents_readback_and_lane_publish_anti_forgery() {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let (repo, pr, c_ev) = ("acme/app", 7u64, hex_n('3', 40));
    let (head, base, pol) = (hex_n('a', 40), hex_n('b', 40), hex_n('c', 64));

    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let base_png = make_png(16, 16, [20, 40, 60, 255], None);
    let chg_png = make_png(16, 16, [20, 40, 60, 255], Some((BOX4, [240, 10, 10, 255])));
    let (mut shots, mut screens_in, mut obs, mut tree_entries) = (
        BTreeMap::new(),
        Vec::new(),
        Vec::new(),
        BTreeMap::<String, (String, usize)>::new(),
    );

    for i in 0..6usize {
        let (sid, run) = (format!("screen-{i}"), format!("run-{i}"));
        let rev_id = hex_n(char::from_digit((i + 1) as u32, 16).unwrap(), 64);
        let st_id = hex_n(char::from_digit((i + 7) as u32, 16).unwrap(), 64);
        let actual = if i >= 4 { &chg_png } else { &base_png };
        let rec: QaBaselineRecord = serde_json::from_value(json!({
            "repo": repo, "base_sha": base, "scenario_id": sid, "viewport_key": "1280x800",
            "dep_manifest_hash": "dep-v1", "recipe_revision": "recipe-v1",
            "screenshot_sha256": sha256_hex(&base_png), "artifacts_dir": "/tmp/b",
            "measurements_json": "{}", "created_at": 1_700_000_000
        }))
        .unwrap();
        store.upsert_qa_baseline(rec).await.unwrap();
        shots.insert(sid.clone(), actual.clone());
        obs.push(rev_id.clone());

        let pfx = format!("{repo}/pr-{pr}/{head}/{rev_id}/{run}");
        tree_entries.insert(
            format!("{pfx}/reference.png"),
            (git_blob_sha1(&base_png), base_png.len()),
        );
        tree_entries.insert(
            format!("{pfx}/actual.png"),
            (git_blob_sha1(actual), actual.len()),
        );
        if i == 5 {
            let mk = encode_png_rgba(
                &mark_findings(&decode_png_rgba(actual).unwrap(), &[BOX4]).unwrap(),
            )
            .unwrap();
            tree_entries.insert(
                format!("{pfx}/marked-actual.png"),
                (git_blob_sha1(&mk), mk.len()),
            );
        }
        screens_in.push(json!({
            "scenario_id": sid, "review_id": rev_id, "stable_id": st_id, "run_name": run, "viewport_key": "1280x800",
            "capture_command": ["echo", "ok"], "timeout_secs": 30, "reference_png_b64": B64.encode(&base_png),
            "reference_is_passing_baseline": true, "acceptance_details": ["Header ok"]
        }));
    }

    let tamper = Arc::new(AtomicBool::new(false));
    let contents_calls = Arc::new(AtomicUsize::new(0));
    let att = serde_json::to_string(&json!({ "head_sha": head, "base_sha": base, "classification": "ui", "policy_digest": pol, "obligations": obs })).unwrap();
    let mock_gh = MockQaGitHub {
        evidence_repo: "acme/qa-evidence".into(),
        product_repo: repo.into(),
        pr,
        head: Arc::new(Mutex::new(head.clone())),
        commit_ev: c_ev.clone(),
        app_ids: APP_IDS,
        qa_app_slug: Some(QA_APP_SLUG),
        att_text: format!("<!-- foreman-visual-attest:v1 -->\n{att}"),
        tree_entries: Mutex::new(tree_entries),
        blob_sizes: Mutex::new(BTreeMap::new()),
        dynamic_trees: false,
        include_default_checks: true,
        tamper_contents: Arc::clone(&tamper),
        contents_calls: Arc::clone(&contents_calls),
        reviews: Mutex::new(Vec::new()),
        next_rev_id: AtomicUsize::new(901),
        gate_check_id: 8801,
    };
    Mock::given(any()).respond_with(mock_gh).mount(&gh).await;
    mount_owned_pull(&gh, pr, &head).await;

    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store,
        (shots, "screen-5"),
        (UID_FOUNDER, Default::default()),
    );
    *rig.broker.qa_app_id.lock().unwrap() = Some(APP_IDS.qa_app_id);
    let (fnd, lane) = (&rig.cfg.founder_socket_path, &rig.cfg.lane_socket_path);
    let as_lane = |params| rig.as_lane(params);

    rig.auth.set_uid(UID_LANE_PRIMARY);
    let forged_r0 = json!({ "receipt_sha256": hex_n('d', 64), "review_id": obs[0], "run": "run-0", "verdict": "passed" });
    let forged_resp = rpc_raw(lane, "qa.publish", as_lane(json!({
        "repo": repo, "pr": pr, "head_sha": head, "findings": [], "evidence_commit": c_ev, "rounds": [forged_r0]
    }))).await;
    assert_eq!(forged_resp.error().unwrap().code, ERR_NOT_FOUND);

    rig.auth.set_uid(UID_FOUNDER);
    let s = rpc_ok(fnd, "qa.assess", json!({
        "repo": repo, "pr": pr, "head_sha": head, "base_sha": base,
        "dep_manifest_hash": "dep-v1", "recipe_revision": "recipe-v1", "policy_digest": pol, "screens": screens_in
    })).await;
    assert_eq!(s["gate_conclusion"], "failure");
    assert_eq!(s["total_screens"], 6);
    assert_eq!(s["baseline_hits"], 6);
    assert_eq!(s["base_replays"], 0);
    assert_eq!(s["vision_calls"], 2);
    assert_eq!(s["vision_skipped"], 4);
    assert_eq!(
        (
            rig.vis.calls.load(Ordering::SeqCst),
            rig.cap.total_calls.load(Ordering::SeqCst)
        ),
        (2, 6)
    );

    rig.auth.set_uid(UID_LANE_PRIMARY);
    let spoof_status = rpc_raw(lane, "qa.status", as_lane(json!({
        "repo": repo, "pr": pr, "head_sha": head, "base_sha": base,
        "code_job": { "state": "finished", "head_sha": head, "round": 1, "approved": true, "reviewer_approved_on_github": true }
    }))).await;
    assert_eq!(spoof_status.error().unwrap().code, ERR_INVALID_PARAMS);

    let sq = json!({ "repo": repo, "pr": pr, "head_sha": head, "base_sha": base, "visual_qa_required_check": true });
    assert_eq!(
        rpc_ok(lane, "qa.status", as_lane(sq.clone())).await["qa"]["state"],
        "changes_requested"
    );
    *rig.broker.qa_app_id.lock().unwrap() = Some(APP_IDS.reviewer_app_id);
    let mismatched = rpc_ok(lane, "qa.status", as_lane(sq)).await;
    assert_eq!(mismatched["qa"]["lacks"][0]["reason"], "qa_review");
    *rig.broker.qa_app_id.lock().unwrap() = Some(APP_IDS.qa_app_id);

    let calls_before = contents_calls.load(Ordering::SeqCst);
    let g = rpc_ok(
        lane,
        "qa.gate",
        as_lane(json!({ "repo": repo, "pr": pr, "head_sha": head, "base_sha": base })),
    )
    .await;
    assert_eq!(g["evidence_verification"]["status"], "verified");
    assert_eq!(g["evidence_verification"]["file_count"], 13);
    assert_eq!(g["evaluation"]["conclusion"], "failure");
    assert!(contents_calls.load(Ordering::SeqCst) > calls_before);
    assert!(rig.broker.evidence_reads.load(Ordering::SeqCst) >= 1);

    tamper.store(true, Ordering::SeqCst);
    let g_bad = rpc_ok(
        lane,
        "qa.gate",
        as_lane(json!({ "repo": repo, "pr": pr, "head_sha": head, "base_sha": base })),
    )
    .await;
    assert_eq!(g_bad["evidence_verification"]["status"], "unverified");
    assert_eq!(g_bad["evaluation"]["conclusion"], "failure");
    tamper.store(false, Ordering::SeqCst);

    let forged_bad_receipt = rpc_raw(lane, "qa.publish", as_lane(json!({
        "repo": repo, "pr": pr, "head_sha": head, "findings": [], "evidence_commit": c_ev,
        "rounds": [{ "receipt_sha256": hex_n('d', 64), "review_id": obs[0], "run": "run-0", "verdict": "passed" }]
    }))).await;
    assert_eq!(forged_bad_receipt.error().unwrap().code, ERR_FORBIDDEN);

    let runs = rig
        .svc
        .store()
        .list_qa_runs_for_pr_head(repo, pr, &head)
        .await
        .unwrap();
    let run0 = runs.iter().find(|r| r.run_name == "run-0").unwrap();
    let real_receipt = sha256_hex(run0.result_json.as_deref().unwrap().as_bytes());
    let lane_img_resp = rpc_raw(lane, "qa.publish", as_lane(json!({
        "repo": repo, "pr": pr, "head_sha": head, "findings": [], "evidence_commit": c_ev,
        "rounds": [{ "receipt_sha256": real_receipt, "review_id": obs[0], "run": "run-0", "verdict": "passed" }],
        "images": [{ "repo_path": format!("{repo}/pr-{pr}/{head}/forged.png"), "png_b64": "NOT_EVEN_VALID_BASE64!!!" }]
    }))).await;
    assert_eq!(lane_img_resp.error().unwrap().code, ERR_FORBIDDEN);

    let pub_ok = rpc_ok(lane, "qa.publish", as_lane(json!({
        "repo": repo, "pr": pr, "head_sha": head, "findings": [], "evidence_commit": c_ev,
        "rounds": [{ "receipt_sha256": real_receipt, "review_id": obs[0], "run": "run-0", "verdict": "passed" }]
    }))).await;
    assert_eq!(pub_ok["review"]["verdict"], "passed");
    assert_eq!(pub_ok["review"]["superseded_reviews"], 1);

    let _ = rig.tx.send(true);
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn unix_diag_capture_executor_e2e_strict_wire_compat_and_timeout_clamp() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PrCheckWire {
        repo: String,
        pr: u64,
        commit_sha: String,
        command: Vec<String>,
        timeout_secs: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReplayWire {
        repo: String,
        pr: u64,
        commit_sha: String,
        scenario_id: String,
        viewport_key: String,
        app_origin: Option<String>,
        recipe_path: Option<String>,
        recipe_revision: Option<String>,
        check_id: Option<String>,
        state: Option<foreman_protocol::diag::VisualState>,
        work_kind: CaptureWorkKind,
        timeout_secs: u64,
    }

    let dir = tempdir().unwrap();
    let sock = dir.path().join("diag.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let png = make_png(8, 8, [10, 20, 30, 255], None);
    let b64 = B64.encode(&png);
    let seen = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
    let seen_srv = Arc::clone(&seen);

    let srv = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut r = FrameReader::new();
        while let Ok(Some(req)) = r.read_json_frame::<RpcRequest, _>(&mut s, MAX_F).await {
            let op = req.op().unwrap_or("").to_owned();
            let resp = match op.as_str() {
                "diag.replay" => {
                    let w: ReplayWire =
                        serde_json::from_value(req.params).expect("strict diag.replay wire");
                    assert_eq!(
                        (
                            w.repo.as_str(),
                            w.pr,
                            w.commit_sha.len(),
                            w.viewport_key.as_str()
                        ),
                        ("acme/app", 3, 40, "1280x800")
                    );
                    if w.scenario_id == "recipe" {
                        assert_eq!(w.app_origin, None);
                        assert_eq!(w.recipe_path.as_deref(), Some("qa/checks.json"));
                        assert_eq!(w.recipe_revision.as_deref(), Some(hex_n('b', 40).as_str()));
                        assert_eq!(w.check_id.as_deref(), Some("home"));
                        assert_eq!(w.state.unwrap().id, "signed-in");
                    } else {
                        assert_eq!(w.app_origin.as_deref(), Some("http://127.0.0.1:4173"));
                    }
                    assert!(
                        !w.scenario_id.is_empty()
                            && matches!(
                                w.work_kind,
                                CaptureWorkKind::ScreenHead | CaptureWorkKind::ScreenBase
                            )
                    );
                    seen_srv.lock().unwrap().push((op, w.timeout_secs));
                    let shot = if w.scenario_id == "empty" {
                        String::new()
                    } else {
                        b64.clone()
                    };
                    RpcResponse::ok(
                        req.id,
                        json!({
                            "exit_code": 0, "screenshot_png_b64": shot, "measurements_json": { "fps": 60 },
                            "stdout_summary": "ok", "artifacts_dir": "/tmp/d"
                        }),
                    )
                }
                "diag.pr_check" => {
                    let w: PrCheckWire =
                        serde_json::from_value(req.params).expect("strict diag.pr_check wire");
                    assert_eq!(
                        (w.repo.as_str(), w.pr, w.command.as_slice()),
                        ("acme/app", 3, &["cmd".to_owned()][..])
                    );
                    assert_eq!(w.commit_sha.len(), 40);
                    seen_srv.lock().unwrap().push((op, w.timeout_secs));
                    RpcResponse::ok(req.id, json!({ "exit_code": 0, "stdout_summary": "green" }))
                }
                other => RpcResponse::err(req.id, RpcError::new("unknown_op", other)),
            };
            write_json_frame(&mut s, &resp, MAX_F).await.unwrap();
        }
    });

    for (k, exp) in [
        (CaptureWorkKind::PrCheck, "diag.pr_check"),
        (CaptureWorkKind::ScreenHead, "diag.replay"),
        (CaptureWorkKind::ScreenBase, "diag.replay"),
    ] {
        assert_eq!(diag_op_for_work_kind(k), exp);
    }
    let exec = UnixDiagCaptureExecutor::with_options(
        &sock,
        Duration::from_secs(15),
        Duration::from_secs(900),
        None,
    );
    let mk = |sid: &str, work_kind, timeout_secs| CaptureRequest {
        repo: "acme/app".into(),
        pr: 3,
        commit_sha: hex_n('a', 40),
        scenario_id: sid.into(),
        viewport_key: "1280x800".into(),
        command: vec!["cmd".into()],
        timeout_secs,
        work_kind,
        recipe_path: None,
        recipe_revision: None,
        check_id: None,
        state: None,
        steps: None,
        viewport_width: None,
        viewport_height: None,
        device_scale_factor: None,
        app_origin: None,
    };
    let o1 = exec
        .execute_capture(&mk("home", CaptureWorkKind::ScreenHead, 10))
        .await
        .unwrap();
    assert_eq!(o1.screenshot_png.as_deref(), Some(png.as_slice()));
    assert_eq!(o1.measurements_json.as_deref(), Some("{\"fps\":60}"));
    for kind in [CaptureWorkKind::ScreenHead, CaptureWorkKind::ScreenBase] {
        let recipe = CaptureRequest {
            recipe_path: Some("qa/checks.json".into()),
            recipe_revision: Some(hex_n('b', 40)),
            check_id: Some("home".into()),
            state: Some(foreman_protocol::diag::VisualState {
                scenario: "Home".into(),
                id: "signed-in".into(),
            }),
            ..mk("recipe", kind, 780)
        };
        assert_eq!(
            exec.execute_capture(&recipe)
                .await
                .unwrap()
                .screenshot_png
                .as_deref(),
            Some(png.as_slice())
        );
    }
    let o2 = exec
        .execute_capture(&mk("lint", CaptureWorkKind::PrCheck, 999))
        .await
        .unwrap();
    assert_eq!((o2.exit_code, o2.stdout_summary.as_str()), (0, "green"));
    let empty_err = exec
        .execute_capture(&mk("empty", CaptureWorkKind::ScreenBase, 10))
        .await;
    assert!(matches!(empty_err, Err(QaError::ImageDecode(_))));

    drop(exec);
    srv.await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            ("diag.replay".into(), 10),
            ("diag.replay".into(), 780),
            ("diag.replay".into(), 780),
            ("diag.pr_check".into(), 885),
            ("diag.replay".into(), 10)
        ]
    );
}

#[tokio::test]
async fn unix_qa_broker_client_e2e_redaction_and_timeout_pool_drop() {
    let dir = tempdir().unwrap();
    let sock = dir.path().join("broker.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let stall_once = Arc::new(AtomicUsize::new(0));
    let (rel_tx, rel_rx) = watch::channel(false);

    let srv = tokio::spawn({
        let stall_once = Arc::clone(&stall_once);
        async move {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let (stall, mut rx) = (Arc::clone(&stall_once), rel_rx.clone());
                tokio::spawn(async move {
                    let mut r = FrameReader::new();
                    while let Ok(Some(req)) =
                        r.read_json_frame::<RpcRequest, _>(&mut s, 256 * 1024).await
                    {
                        let op = req.op().unwrap_or("");
                        if op == "broker.qa_evidence_read_token"
                            && stall.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            let _ = rx.changed().await;
                            return;
                        }
                        let drop_after = op == "broker.qa_evidence_token";
                        let resp = match op {
                            "broker.ping" => RpcResponse::ok(
                                req.id,
                                json!({ "status": "ok", "generation": Uuid::new_v4().to_string(), "role": "qa" }),
                            ),
                            "broker.qa_token" => {
                                RpcResponse::ok(req.id, json!({ "token": "ghs_secret_qa_123" }))
                            }
                            "broker.qa_evidence_token" => {
                                RpcResponse::ok(req.id, json!({ "token": "ghs_secret_ev_w" }))
                            }
                            "broker.qa_evidence_read_token" => {
                                RpcResponse::ok(req.id, json!({ "token": "ghs_secret_ev_r" }))
                            }
                            other => RpcResponse::err(req.id, RpcError::new("forbidden", other)),
                        };
                        if write_json_frame(&mut s, &resp, 256 * 1024).await.is_err() || drop_after
                        {
                            break;
                        }
                    }
                });
            }
        }
    });

    let c = UnixQaBrokerClient::with_options(&sock, Duration::from_millis(25), None);
    assert_eq!(c.ping().await.unwrap().role, "qa");
    let qt = c.qa_token("acme/app").await.unwrap();
    let dbg = format!("{qt:?}");
    assert_eq!(qt.token.expose_secret(), "ghs_secret_qa_123");
    assert!(dbg.contains("[REDACTED]") && !dbg.contains("ghs_secret_qa_123"));
    assert_eq!(
        c.qa_evidence_token("acme/qa-evidence")
            .await
            .unwrap()
            .token
            .expose_secret(),
        "ghs_secret_ev_w"
    );
    assert!(matches!(
        c.qa_evidence_read_token("acme/qa-evidence").await,
        Err(BrokerClientError::Timeout(_))
    ));
    assert_eq!(
        c.qa_evidence_read_token("acme/qa-evidence")
            .await
            .unwrap()
            .token
            .expose_secret(),
        "ghs_secret_ev_r"
    );

    let wrong = Some(nix::unistd::geteuid().as_raw().wrapping_add(1));
    let bad = UnixQaBrokerClient::with_options(&sock, Duration::from_secs(1), wrong);
    let _ = rel_tx.send(true);
    assert!(matches!(
        bad.ping().await,
        Err(BrokerClientError::PeerUidMismatch { .. } | BrokerClientError::Io(_))
    ));
    srv.await.unwrap();
}

#[derive(Default)]
struct RecordingVisionTransport(Mutex<Option<SessionDescriptor>>);

impl SessionTransport for RecordingVisionTransport {
    fn start<'a>(
        &'a self,
        descriptor: SessionDescriptor,
        request: SessionRequest<'a>,
    ) -> foreman_runtime::BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
        assert!(matches!(request, SessionRequest::Subprocess { .. }));
        *self.0.lock().unwrap() = Some(descriptor.clone());
        DirectPipeTransport.start(descriptor, request)
    }
}

#[tokio::test]
async fn vision_assessor_argv_env_isolation_and_execution() {
    use HarnessKind::{Claude, Codex};

    let dir = tempdir().unwrap();
    let imgs = ["reference.png", "actual.png"];
    let (cp, ca) = build_vision_argv(
        HarnessKind::Claude,
        ("claude-sonnet-4-6", None),
        None,
        dir.path(),
        &imgs,
    )
    .unwrap();
    assert_eq!(cp, Path::new("claude"));
    assert!(
        ca.iter()
            .any(|a| a.starts_with("Read(//") && a.ends_with("/**)"))
    );
    for f in [
        "-p",
        "--setting-sources",
        "user",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--settings",
        r#"{"disableAllHooks":true}"#,
        "--tools",
        "Read",
        "--disallowedTools",
        "WebFetch,WebSearch,Write,Edit,Agent,Task,Bash",
        "--permission-mode",
        "plan",
        "--output-format",
        "json",
        "--json-schema",
    ] {
        assert!(ca.contains(&f.into()), "missing Claude flag {f}");
    }

    let (xp, xa) = build_vision_argv(
        HarnessKind::Codex,
        ("gpt-6.2-sol", None),
        None,
        dir.path(),
        &imgs,
    )
    .unwrap();
    assert_eq!(xp, Path::new("codex"));
    for f in [
        "exec",
        "--sandbox",
        "read-only",
        "--skip-git-repo-check",
        "--ignore-user-config",
        "-c",
        r#"web_search="disabled""#,
        "--disable",
        "shell_tool",
        "--image",
        "--output-schema",
        "--output-last-message",
    ] {
        assert!(xa.contains(&f.into()), "missing Codex flag {f}");
    }
    assert_eq!(xa.iter().filter(|a| a.as_str() == "--image").count(), 2);
    assert_eq!(&xa[xa.len() - 2..], ["--", "-"]);

    const BAD: &[&str] = &[
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "PAIR_APP_PEM",
        "PAIR_QA_CHANNEL",
        "FOREMAN_LANE_CAP",
        "DYLD_INSERT_LIBRARIES",
        "LD_PRELOAD",
        "XDG_CONFIG_HOME",
    ];
    let amb: HashMap<String, String> = BAD
        .iter()
        .map(|&k| (k.into(), "x".into()))
        .chain([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), "/Users/bad".into()),
        ])
        .collect();
    let creds = HashMap::from([
        ("ANTHROPIC_API_KEY".into(), SecretString::from("sk-ok")),
        ("OPENAI_API_KEY".into(), SecretString::from("sk-other")),
        ("GITHUB_TOKEN".into(), SecretString::from("ghs_inj")),
        (
            "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB".into(),
            SecretString::from("0"),
        ),
    ]);
    for (backend, keep, strip) in [
        (HarnessKind::Claude, "ANTHROPIC_API_KEY", "OPENAI_API_KEY"),
        (HarnessKind::Codex, "OPENAI_API_KEY", "ANTHROPIC_API_KEY"),
    ] {
        let env = build_scrubbed_vision_env(backend, &amb, Path::new("/var/lib/vulcan-qa"), &creds);
        assert_eq!(env["HOME"].expose_secret(), "/var/lib/vulcan-qa");
        assert_eq!(env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"].expose_secret(), "1");
        assert_eq!(env[keep].expose_secret(), creds[keep].expose_secret());
        for &key in BAD.iter().chain([&strip]) {
            assert!(!env.contains_key(key));
        }
    }
    let schema_json = &ca
        .windows(2)
        .find(|args| args[0] == "--json-schema")
        .unwrap()[1];
    let schema: Value = serde_json::from_str(schema_json).unwrap();
    let finding_schema = &schema["properties"]["findings"]["items"];
    let statuses = [
        FindingCheckStatus::Verified,
        FindingCheckStatus::UnknownOrNonImageEvidence,
        FindingCheckStatus::FailedCheck {
            reason: "image unavailable".into(),
        },
    ];
    let findings = statuses.each_ref().map(|status| {
        let finding = json!({
            "id": "finding-1", "detail_id": "hero", "kind": "position", "severity": "medium",
            "expected": "Centered", "actual": "Offset", "correction": "Center the hero",
            "reference_region": BOX4, "actual_region": BOX4, "superseded": false,
            "declared": true, "check_status": status, "tolerated": false,
            "missed_earlier": false, "pre_existing": false
        });
        assert_required_schema_keys(&finding, finding_schema);
        let check = &finding["check_status"];
        let variant = finding_schema["properties"]["check_status"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| {
                variant["properties"]["status"]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&check["status"])
            })
            .expect("fixture status must appear in the vision schema");
        assert_required_schema_keys(check, variant);
        finding
    });
    let answer = json!({
        "answered": true, "blocked": false, "incomplete": false, "limitations": false,
        "unresolved_prior": false, "decision_requested": false, "findings": findings
    });
    assert_required_schema_keys(&answer, &schema);

    let r_img = decode_png_rgba(&make_png(8, 8, [0, 0, 0, 255], None)).unwrap();
    let a_img = decode_png_rgba(&make_png(8, 8, [255, 255, 255, 255], None)).unwrap();
    let sc = VisionScenarioInput {
        scenario_id: "hero".into(),
        review_id: hex_n('a', 64),
        viewport_key: "1280x800".into(),
        acceptance_details: vec!["Hero".into()],
        accepted_differences: vec![],
        private_contents: BTreeMap::new(),
    };
    let payload = build_vision_payload(
        &sc,
        &r_img,
        &a_img,
        &diff_images(&r_img, &a_img, 0).unwrap(),
        &[],
    )
    .unwrap();
    let req = VisionAssessmentRequest {
        scenario_id: "hero".into(),
        review_id: hex_n('a', 64),
        viewport_key: "1280x800".into(),
        payload,
        transcript: Default::default(),
    };
    let claude_reply = |field: &str, value: Value| {
        let envelope = json!({
            "type": "result", "subtype": "success", "is_error": false, (field): value
        });
        format!(
            r#"test "${{ANTHROPIC_API_KEY:-}}" = sk-ok
test -z "${{OPENAI_API_KEY:-}}"
cat <<'REPLY'
{envelope}
REPLY
"#
        )
    };
    let prose = claude_reply(
        "result",
        json!(format!("For example: ```json\n{answer}\n```")),
    );
    let claude = claude_reply("structured_output", answer);
    let codex = r#"test "${OPENAI_API_KEY:-}" = sk-other
test -z "${ANTHROPIC_API_KEY:-}"
while [ "$#" -gt 1 ]; do
    case "$1" in
        --output-schema) test -s "$2"; shift ;;
        --output-last-message) result=$2; shift ;;
    esac
    shift
done
printf '%s\n' '{"answered":true,"findings":[]}' > "$result"
printf '\033[32mexample: {"answered":false}\033[0m\r\n'
"#;
    for (backend, model, body, expected) in [
        (
            Claude,
            "claude-sonnet-4-6",
            claude.as_str(),
            Some(statuses.as_slice()),
        ),
        (Claude, "claude-sonnet-4-6", prose.as_str(), None),
        (Codex, "gpt-6.2-sol", codex, Some(&[][..])),
    ] {
        let script = dir.path().join(model);
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
set -eu
for path in input.json reference.png actual.png; do
    test -f "$path"
done
test "$CLAUDE_CODE_SUBPROCESS_ENV_SCRUB" = 1
test -z "${{GITHUB_TOKEN:-}}"
cat >/dev/null
{body}"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let transport = Arc::new(RecordingVisionTransport::default());
        let vis = VisionBackend::new(VisionBackendConfig {
            command: Some((backend, script)),
            qa_home: dir.path().to_path_buf(),
            vision_tmp_dir: None,
            timeout: Duration::from_secs(5),
            credential_env: creds.clone(),
        })
        .with_session_transport(transport.clone())
        .assessor(VisionSelection {
            backend,
            model: model.into(),
            effort: None,
        });
        match (vis.assess(&req).await, expected) {
            (Ok(out), Some(expected)) => {
                assert!(out.answered);
                assert!(
                    out.findings
                        .iter()
                        .map(|finding| &finding.check_status)
                        .eq(expected)
                );
            }
            (Err(QaError::Vision(_)), None) => {}
            (actual, expected) => panic!("{backend:?} returned {actual:?}, expected {expected:?}"),
        }
        let session = transport.0.lock().unwrap().take().unwrap();
        assert_eq!(session.role, SessionRole::Qa);
        assert_eq!(session.target_id, req.review_id);
        assert_eq!(
            (session.harness, session.model.as_deref()),
            (Some(backend), Some(model))
        );
    }
}

fn assert_required_schema_keys(instance: &Value, schema: &Value) {
    let actual = instance.as_object().unwrap();
    let required = schema["required"].as_array().unwrap();
    assert_eq!(actual.len(), required.len());
    assert!(required.iter().all(|field| {
        let key = field.as_str().unwrap();
        actual.contains_key(key) && schema["properties"].get(key).is_some()
    }));
}

#[test]
fn config_and_privilege_hardening() {
    assert_eq!(SYSTEM_CONFIG_PATH, "/etc/pair/qad.json");
    let dir = tempdir().unwrap();
    let uid = nix::unistd::geteuid().as_raw();
    let same = dir.path().join("same.sock");
    let traversal = dir.path().join("../escape.sock");
    for bad in [
        json!({ "evidence_repo": "acme/qa-evidence", "app_identities": { "qa_app_id": 10, "reviewer_app_id": 10, "foreman_app_id": 30 } }),
        json!({ "lane_socket_path": same, "founder_socket_path": same, "evidence_repo": "acme/qa-evidence", "app_identities": APP_IDS }),
        json!({ "lane_socket_path": same, "broker_socket_path": same, "evidence_repo": "acme/qa-evidence", "app_identities": APP_IDS }),
        json!({ "lane_socket_path": traversal, "evidence_repo": "acme/qa-evidence", "app_identities": APP_IDS }),
        json!({ "evidence_repo": "acme/qa-evidence", "app_identities": APP_IDS, "capture_concurrency": 65 }),
        json!({ "evidence_repo": "acme/qa-evidence", "app_identities": APP_IDS, "vision_timeout_secs": 3601 }),
    ] {
        let layer: SystemQaConfigLayer = serde_json::from_value(bad).unwrap();
        assert!(matches!(
            QadConfig::from_layers(layer, None, dir.path()),
            Err(QadConfigError::Invalid(_))
        ));
    }
    assert!(
        serde_json::from_str::<UserQaConfigLayer>(r#"{"vision_command":"/tmp/evil"}"#).is_err()
    );

    let (real_cfg, link_cfg) = (dir.path().join("real.json"), dir.path().join("link.json"));
    std::fs::write(&real_cfg, r#"{"evidence_repo":"acme/qa-evidence","app_identities":{"qa_app_id":1,"reviewer_app_id":2,"foreman_app_id":3}}"#).unwrap();
    std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();
    assert!(matches!(
        QadConfig::load_from_paths(&link_cfg, None, uid, uid, dir.path()),
        Err(QadConfigError::UnsafePath { .. })
    ));

    let creds_file = dir.path().join("qa-credentials.json");
    std::fs::write(&creds_file, r#"{"ANTHROPIC_API_KEY":"sk-test-cred"}"#).unwrap();
    std::fs::set_permissions(&creds_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        load_private_credentials(&creds_file, uid),
        Err(QadConfigError::UnsafePath { .. })
    ));
    std::fs::set_permissions(&creds_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let loaded = load_private_credentials(&creds_file, uid).unwrap();
    assert_eq!(loaded["ANTHROPIC_API_KEY"].expose_secret(), "sk-test-cred");

    let root = TargetUser {
        name: "root".into(),
        uid: 0,
        gid: 0,
        home: dir.path().to_path_buf(),
    };
    let qa = TargetUser {
        name: "qa-synthetic".into(),
        uid: uid.wrapping_add(1).max(1),
        gid: uid.wrapping_add(1).max(1),
        home: dir.path().to_path_buf(),
    };
    assert!(matches!(
        drop_privileges_permanently(&root),
        Err(IpcError::RootTargetForbidden)
    ));
    if uid != 0 {
        assert!(matches!(
            drop_privileges_permanently(&qa),
            Err(IpcError::NotRoot { .. })
        ));
    }
}

pub(super) fn managed_assessment(pr: u64, head: &str, base: &str, png: &[u8]) -> Value {
    json!({
        "repo": "acme/app", "pr": pr, "head_sha": head, "base_sha": base,
        "dep_manifest_hash": base, "recipe_revision": base, "policy_digest": hex_n('d', 64),
        "run_id": format!("managed-{pr}"),
        "screens": [{
            "scenario_id": "header", "review_id": hex_n('e', 64), "stable_id": hex_n('f', 64),
            "run_name": "header-check", "viewport_key": "desktop", "capture_command": ["app-check"],
            "reference_png_b64": B64.encode(png), "acceptance_details": ["Header is visible"],
        }],
    })
}

fn live_assessment_pull(head: &str, base: &str) -> Value {
    json!({
        "state": "open", "head": {"sha": head, "repo": {"full_name": "acme/app"}},
        "base": {"sha": base, "ref": "main", "repo": {"default_branch": "main"}},
    })
}

#[tokio::test]
async fn managed_pull_assessment_refuses_stale_or_untrusted_revisions() {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let head = hex_n('a', 40);
    let base = hex_n('b', 40);
    let png = make_png(8, 8, [8, 24, 32, 255], None);
    for (number, (pointer, value)) in [
        ("/head/repo/full_name", json!("other/app")),
        ("/head/sha", json!(hex_n('c', 40))),
        ("/base/sha", json!(hex_n('d', 40))),
        ("/base/ref", json!("release")),
    ]
    .into_iter()
    .enumerate()
    {
        let pr = 42 + u64::try_from(number).unwrap();
        let mut live = live_assessment_pull(&head, &base);
        *live.pointer_mut(pointer).unwrap() = value;
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/app/pulls/{pr}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(live))
            .expect(1)
            .mount(&gh)
            .await;
        let result = rpc_raw(
            &rig.cfg.founder_socket_path,
            "qa.assess",
            managed_assessment(pr, &head, &base, &png),
        )
        .await;
        assert_eq!(result.error().unwrap().code, ERR_CANCELLED, "{pointer}");
    }
    assert_eq!(rig.cap.total_calls.load(Ordering::SeqCst), 0);
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn exhausted_github_quota_is_reported_with_its_reset_and_held_instead_of_failed() {
    const RESET: i64 = 4_000_000_000;
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", RESET.to_string())
                .set_body_json(json!({"message": "API rate limit exceeded"})),
        )
        .mount(&gh)
        .await;
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let (head, base) = (hex_n('a', 40), hex_n('b', 40));
    let png = make_png(8, 8, [8, 24, 32, 255], None);
    let revision = json!({"repo": "acme/app", "pr": 42, "head_sha": head, "base_sha": base});
    let mut merge = managed_assessment(43, &head, &base, &png);
    merge["target"] = json!("default_branch");
    let sock = &rig.cfg.founder_socket_path;
    for (op, params) in [
        ("qa.assess", managed_assessment(42, &head, &base, &png)),
        ("qa.assess", merge),
        ("qa.gate", revision.clone()),
        ("qa.revoke_non_ui_gate", revision.clone()),
    ] {
        let response = rpc_raw(sock, op, params).await;
        let error = response.error().unwrap();
        assert_eq!(
            (error.code.as_str(), error.retry_at),
            (ERR_RATE_LIMITED, Some(RESET)),
            "{op}"
        );
    }
    rig.auth.set_uid(UID_LANE_PRIMARY);
    let params = rig.as_lane(revision);
    let response = rpc_raw(&rig.cfg.lane_socket_path, "qa.status", params).await;
    let error = response.error().unwrap();
    assert_eq!(
        (error.code.as_str(), error.retry_at),
        (ERR_RATE_LIMITED, Some(RESET))
    );
    rig.auth.set_uid(UID_FOUNDER);
    let observed = rpc_ok(sock, "qa.watch_events", json!({})).await;
    let observed = observed.as_array().unwrap();
    assert_eq!(observed.len(), 2);
    assert!(observed.iter().all(|row| row["state"] == "held"));
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn already_assessed_pull_refreshes_its_gate_without_replaying() {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let head = hex_n('a', 40);
    let base = hex_n('b', 40);
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    store
        .upsert_qa_obligation(QaObligationRecord {
            repo: "acme/app".into(),
            pr: 42,
            head_sha: head.clone(),
            review_id: hex_n('e', 64),
            base_sha: base.clone(),
            classification: QaClassification::Ui,
            policy_digest: hex_n('d', 64),
            override_json: None,
            delegation_json: None,
            attestation_check_id: Some(301),
            status: QaObligationStatus::Approved,
            updated_at: 1_700_000_200,
        })
        .await
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(live_assessment_pull(&head, &base)))
        .mount(&gh)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&gh)
        .await;
    let att = json!({"head_sha": head, "base_sha": base, "classification": "ui",
        "policy_digest": hex_n('d', 64), "obligations": [hex_n('e', 64)]});
    Mock::given(method("GET")).and(path(format!("/repos/acme/app/commits/{head}/check-runs")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
            {"id": 301, "name": "Visual QA classification", "head_sha": head, "status": "completed",
                "app": {"id": APP_IDS.foreman_app_id}, "external_id": format!("foreman-visual-attest:v1:42:{head}"),
                "output": {"text": format!("<!-- foreman-visual-attest:v1 -->\n{att}")}},
            {"id": 302, "name": "Pair review", "head_sha": head, "status": "completed",
                "conclusion": "success", "app": {"id": APP_IDS.reviewer_app_id}},
        ]}))).mount(&gh).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .and(header("authorization", "Bearer ghs_qa"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 303})))
        .expect(1)
        .mount(&gh)
        .await;
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store,
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let png = make_png(8, 8, [8, 24, 32, 255], None);
    let result = rpc_ok(
        &rig.cfg.founder_socket_path,
        "qa.assess",
        managed_assessment(42, &head, &base, &png),
    )
    .await;
    assert_eq!(result["already_assessed"], true);
    let founder = &rig.cfg.founder_socket_path;
    let history = rpc_ok(founder, "qa.list_assessments", json!({})).await;
    let assessment = &history["assessments"][0];
    assert_eq!(assessment["status"], "already_assessed");
    let id = json!({"assessment_id": assessment["assessment_id"]});
    let detail = rpc_ok(founder, "qa.assessment_detail", id).await;
    assert_eq!(detail["screens"][0]["status"], "already_assessed");
    assert_eq!(rig.cap.total_calls.load(Ordering::SeqCst), 0);
    let writes: Vec<Value> = gh
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.method.as_str() == "POST")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    let [gate] = writes.as_slice() else {
        panic!("unexpected checks: {writes:?}")
    };
    assert_eq!(gate["name"], "Visual QA");
    assert_eq!(
        parse_gate_reasons(gate["output"]["text"].as_str().unwrap()).unwrap(),
        ["qa_review_missing"]
    );
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn successful_pull_assessments_prune_all_but_the_default_head_and_bases_in_use() {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let repo_dir = dir.path().join("baselines/acme/app");
    let (assessed, default_head) = (hex_n('a', 40), hex_n('b', 40));
    let (in_use, superseded, linked) = (hex_n('c', 40), hex_n('d', 40), hex_n('e', 40));
    let outside = dir.path().join("outside");
    for base in [&default_head, &in_use, &superseded, &linked] {
        store
            .upsert_qa_baseline(QaBaselineRecord {
                repo: "acme/app".into(),
                base_sha: base.clone(),
                scenario_id: "header".into(),
                viewport_key: "desktop".into(),
                dep_manifest_hash: base.clone(),
                recipe_revision: base.clone(),
                screenshot_sha256: hex_n('0', 64),
                artifacts_dir: String::new(),
                measurements_json: "{}".into(),
                created_at: 1_600_000_000,
            })
            .await
            .unwrap();
        let base_dir = if *base == linked {
            outside.clone()
        } else {
            repo_dir.join(base)
        };
        std::fs::create_dir_all(base_dir.join("header")).unwrap();
        std::fs::write(base_dir.join("header/desktop.png"), b"png").unwrap();
    }
    std::os::unix::fs::symlink(&outside, repo_dir.join(&linked)).unwrap();
    let rows = async || {
        let read = store.read(|conn| {
            let mut statement =
                conn.prepare("SELECT base_sha FROM qa_baselines ORDER BY base_sha")?;
            let bases = statement.query_map([], |row| row.get::<_, String>(0))?;
            Ok(bases.collect::<Result<Vec<_>, _>>()?)
        });
        read.await.unwrap()
    };
    let has_png = |base: &str| repo_dir.join(base).join("header/desktop.png").is_file();

    let current_head = MockQaGitHub::mount_dynamic(
        &gh,
        MockQaGitHubSpec {
            evidence_repo: "acme/qa-evidence",
            product_repo: "acme/app",
            pr: 42,
            head_sha: &hex_n('1', 40),
            commit_ev: &hex_n('9', 40),
            app_ids: APP_IDS,
            review_id_gh: 901,
            gate_check_id: 8801,
        },
        None,
    )
    .await;
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        store.clone(),
        (BTreeMap::from([("header".to_owned(), png.clone())]), ""),
        (UID_FOUNDER, Default::default()),
    );
    let founder = rig.cfg.founder_socket_path.clone();
    let request = |pr, head: &str, base: &str| {
        let mut params = managed_assessment(pr, head, base, &png);
        params.as_object_mut().unwrap().remove("run_id");
        params
    };
    let assess = async |ch: char| {
        let head = hex_n(ch, 40);
        current_head.lock().unwrap().clone_from(&head);
        rpc_ok(&founder, "qa.assess", request(42, &head, &assessed)).await
    };

    assert_eq!(assess('1').await["base_replays"], 1);
    let everything = [&assessed, &default_head, &in_use, &superseded, &linked];
    assert_eq!(rows().await, everything.map(String::clone));
    assert!(has_png(&superseded));

    Mock::given(method("GET"))
        .and(path("/repos/acme/app/commits"))
        .and(query_param("per_page", "1"))
        .and(header("authorization", "Bearer ghs_qa"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"sha": default_head}])))
        .with_priority(1)
        .mount(&gh)
        .await;
    let (active, _release) = rig.broker.gate_token();
    let running = tokio::spawn({
        let (founder, params) = (founder.clone(), request(43, &hex_n('7', 40), &in_use));
        async move { rpc_raw(&founder, "qa.assess", params).await }
    });
    active.await.unwrap();
    assert_eq!(assess('2').await["baseline_hits"], 1);
    let retained = [&assessed, &default_head, &in_use, &linked].map(String::clone);
    assert_eq!(rows().await, retained);
    assert!(!repo_dir.join(&superseded).exists());
    assert!(has_png(&default_head) && has_png(&in_use) && has_png(&assessed));

    rpc_ok(&founder, "qa.cancel", json!({"repo": "acme/app", "pr": 43})).await;
    let cancelled = running.await.unwrap();
    assert_eq!(cancelled.error().unwrap().code, ERR_CANCELLED);
    assert_eq!(rows().await, retained);
    assert!(has_png(&in_use));

    let (root, moved) = (dir.path().join("baselines"), dir.path().join("moved"));
    std::fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &root).unwrap();
    assess('4').await;
    assert_eq!(rows().await, retained);
    assert!(has_png(&in_use));
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&moved, &root).unwrap();

    assess('3').await;
    let retained = [&assessed, &default_head, &linked].map(String::clone);
    assert_eq!(rows().await, retained);
    assert!(!repo_dir.join(&in_use).exists());
    assert!(has_png(&default_head) && outside.join("header/desktop.png").is_file());

    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

async fn assess_alongside_pr_cancellation(rig: &TestRig, default: Value) -> Value {
    let founder = rig.cfg.founder_socket_path.clone();
    let (active, release) = rig.broker.gate_token();
    let default_run = tokio::spawn({
        let founder = founder.clone();
        let request = default.clone();
        async move { rpc_ok(&founder, "qa.assess", request).await }
    });
    active.await.unwrap();
    let mut duplicate = default.clone();
    duplicate["run_id"] = json!("duplicate-default");
    let refused = rpc_raw(&founder, "qa.assess", duplicate).await;
    assert_eq!(refused.error().unwrap().code, ERR_CONCURRENCY_LIMIT);

    let (active, _release_pull) = rig.broker.gate_token();
    let mut pull = default;
    pull["target"] = json!("pull");
    pull["run_id"] = json!("managed-pull");
    let pull_run = tokio::spawn({
        let founder = founder.clone();
        async move { rpc_raw(&founder, "qa.assess", pull).await }
    });
    active.await.unwrap();
    let cancelled = rpc_ok(&founder, "qa.cancel", json!({"repo": "acme/app", "pr": 42})).await;
    assert_eq!(cancelled["cancelled_runs"], json!(["managed-pull"]));
    assert_eq!(pull_run.await.unwrap().error().unwrap().code, ERR_CANCELLED);
    release.send(()).unwrap();
    default_run.await.unwrap()
}

async fn mock_default_branch_check(gh: &MockServer, merge: &str, checks: u64) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "state": "closed", "merged": true, "merge_commit_sha": merge,
            "head": {"sha": hex_n('a', 40)},
            "base": {"ref": "main", "repo": {"default_branch": "main"}},
        })))
        .mount(gh)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .and(header("authorization", "Bearer ghs_qa"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 501})))
        .expect(checks)
        .mount(gh)
        .await;
}

async fn stored_default_assessment(store: &Store, merge: &str) -> Value {
    let merge = merge.to_owned();
    let (verdict, scenario, detail, scenarios, recorded_at) = store
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT verdict, scenario, detail, scenarios_json, recorded_at
                 FROM qa_default_runs
                 WHERE repo = 'acme/app' AND pr = 42 AND commit_sha = ?1 AND policy_digest = ?2",
                [merge, hex_n('d', 64)],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )?)
        })
        .await
        .unwrap();
    json!({
        "verdict": verdict,
        "scenario": scenario,
        "detail": detail,
        "scenarios": serde_json::from_str::<Value>(&scenarios).unwrap(),
        "recorded_at": recorded_at,
    })
}

#[tokio::test]
async fn founder_assesses_a_merge_commit_and_publishes_only_the_default_branch_check() {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let base = hex_n('b', 40);
    let merge = hex_n('c', 40);
    let policy = hex_n('d', 64);
    mock_default_branch_check(&gh, &merge, 1).await;
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        (BTreeMap::from([("header".to_owned(), png.clone())]), ""),
        (UID_FOUNDER, Default::default()),
    );
    let mut params = managed_assessment(42, &merge, &base, &png);
    let run = format!("header-check-{}", "r".repeat(70_000));
    params["screens"][0]["run_name"] = json!(run);
    params["target"] = json!("default_branch");
    params["run_id"] = json!("managed-merge-assessment");
    let founder = &rig.cfg.founder_socket_path;
    let refused = rpc_raw(&rig.cfg.lane_socket_path, "qa.assess", params.clone()).await;
    assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN);
    let refused = rig
        .svc
        .handle_request(
            QaChannel::Founder,
            Some(PeerRole::LanePrimary),
            RpcRequest::new("qa.assess", params.clone()),
        )
        .await;
    assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN);
    let result = assess_alongside_pr_cancellation(&rig, params).await;
    assert_eq!(result["verdict"], "passed");
    let requests = gh.received_requests().await.unwrap();
    let [read, write] = requests.as_slice() else {
        panic!("unexpected GitHub requests: {requests:?}")
    };
    assert_eq!(read.url.path(), "/repos/acme/app/pulls/42");
    let check: Value = serde_json::from_slice(&write.body).unwrap();
    assert_eq!(check["name"], "Visual QA (default branch)");
    assert_eq!(check["head_sha"], merge);
    assert_eq!(check["conclusion"], "success");
    let text = check["output"]["text"].as_str().unwrap();
    for field in ["header", "header-check", "passed"] {
        assert!(text.contains(field), "missing {field} in check output");
    }
    assert!(text.len() < 65_535);
    assert_eq!(
        check["external_id"],
        format!("foreman-visual-default:v1:42:{merge}:{policy}")
    );
    let feed = rpc_ok(founder, "qa.watch_events", json!({})).await;
    let default_feed: Vec<_> = feed
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["target"] == "default_branch")
        .collect();
    let [started, result] = default_feed.as_slice() else {
        panic!("unexpected QA feed: {feed}")
    };
    assert_eq!(started["state"], "started");
    assert_eq!(result["state"], "result");
    assert_eq!(result["target"], "default_branch");
    assert_eq!(result["head_sha"], merge);
    assert_eq!(result["run_id"], "managed-merge-assessment");
    let scenarios = json!([{
        "scenario": "header", "review_id": hex_n('e', 64), "run": run, "verdict": "passed",
    }]);
    assert_eq!(result["scenarios"], scenarios);
    assert!(started.get("scenarios").is_none());
    assert_eq!(
        stored_default_assessment(rig.svc.store(), &merge).await,
        json!({
            "verdict": "passed", "scenario": null, "detail": null,
            "scenarios": scenarios, "recorded_at": 1_700_000_200,
        }),
    );
    assert_eq!(rig.cap.base_calls.load(Ordering::SeqCst), 0);
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

const PRIVATE_CAPTION: &str = "synthetic-private-caption";

// With a single dispatcher, tracing-core caches a callsite's interest without a lock, from
// whichever thread hits it first, so a parallel test without a subscriber could switch an event
// off. Two permanent dispatchers end that mode while the global maximum level is still OFF.
static OFF_DISPATCHERS: LazyLock<[tracing::Dispatch; 2]> = LazyLock::new(|| {
    [(); 2].map(|()| {
        tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::level_filters::LevelFilter::OFF)
                .finish(),
        )
    })
});

async fn assert_blocked_default_details(
    dir: &Path,
    capture: MockCapture,
    harness: Option<VisionBackend>,
    cause: &str,
    secrets: &[&str],
) {
    let gh = MockServer::start().await;
    let merge = hex_n('c', 40);
    mock_default_branch_check(&gh, &merge, 1).await;
    let rig = spawn_qad_with_backends(
        QadConfig::from_layers(qad_system_layer(dir, &gh.uri()), None, dir).unwrap(),
        Store::open_with_config(
            dir.join("qad.db"),
            StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
        )
        .unwrap(),
        (capture, "", harness),
        (UID_FOUNDER, Default::default()),
    );
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let mut params = managed_assessment(42, &merge, &hex_n('b', 40), &png);
    params["target"] = json!("default_branch");
    params["screens"][0]["private_contents"] = json!({"caption": PRIVATE_CAPTION});
    let log_path = dir.join("qad.log");
    LazyLock::force(&OFF_DISPATCHERS);
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::fs::File::create(&log_path).unwrap())
        .finish();
    let response = rig
        .svc
        .handle_request(
            QaChannel::Founder,
            Some(PeerRole::Founder),
            RpcRequest::new("qa.assess", params),
        )
        .with_subscriber(subscriber)
        .await;
    assert_eq!(response.result().unwrap()["verdict"], "blocked");
    let request = gh
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|request| request.url.path() == "/repos/acme/app/check-runs")
        .unwrap();
    let check: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(check["name"], "Visual QA (default branch)");
    assert_eq!(check["conclusion"], "action_required");
    assert!(
        check["output"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("header")),
        "check output must identify the failed scenario: {}",
        check["output"]
    );
    let check_text = check["output"]["text"].as_str().unwrap();
    let feed = rpc_ok(&rig.cfg.founder_socket_path, "qa.watch_events", json!({})).await;
    let held = feed.as_array().unwrap().last().unwrap();
    assert_eq!(held["state"], "held");
    assert_eq!(held["status"], "blocked");
    assert_eq!(held["scenario"], "header");
    assert_eq!(held["scenarios"], json!([]));
    let detail = held["detail"].as_str().unwrap();
    assert!(detail.len() < 2048);
    assert!(detail.contains(cause));
    assert!(check_text.contains(detail));
    let fence = check_text.lines().next().unwrap();
    assert!(fence.starts_with("```") && !detail.contains(fence));
    let logs = std::fs::read_to_string(&log_path).unwrap();
    let fields = logs
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|log| log["fields"]["code"] == ERR_QA_ERROR)
        .unwrap()["fields"]
        .clone();
    assert_eq!(fields["repo"], "acme/app");
    assert_eq!(fields["pr"], 42);
    assert_eq!(fields["head"], merge);
    assert_eq!(fields["scenario"], "header");
    assert_eq!(fields["error"], detail);
    let stored = stored_default_assessment(rig.svc.store(), &merge).await;
    assert_eq!(
        stored,
        json!({
            "verdict": "blocked", "scenario": "header", "detail": detail,
            "scenarios": [], "recorded_at": 1_700_000_200,
        }),
    );
    for text in [check_text, detail, &logs, &stored.to_string()] {
        assert!(
            secrets.iter().all(|secret| !text.contains(secret)),
            "blocked outcome exposed a secret"
        );
    }
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn default_branch_capture_failure_publishes_details() {
    const FAILED_STEP: &str = "selector wait failed";
    const PROXY_PASSWORD: &str = "synthetic-proxy-password";
    let dir = tempdir().unwrap();
    let mut capture = MockCapture::new(BTreeMap::new());
    capture.stdout_summary = format!(
        "{FAILED_STEP}\n```\n{PRIVATE_CAPTION} ghs_qa https://proxy:{PROXY_PASSWORD}@example.invalid/path {}",
        "é".repeat(1024)
    );
    assert_blocked_default_details(
        dir.path(),
        capture,
        None,
        FAILED_STEP,
        &[PRIVATE_CAPTION, "ghs_qa", PROXY_PASSWORD],
    )
    .await;
}

struct FailedVisionTransport(String);

impl SessionTransport for FailedVisionTransport {
    fn start<'a>(
        &'a self,
        descriptor: SessionDescriptor,
        _request: SessionRequest<'a>,
    ) -> foreman_runtime::BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
        Box::pin(async move {
            let process = SessionProcess::Subprocess(Box::pin(async {
                Ok(SubprocessOutcome::Exited {
                    status: ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: self.0.as_bytes().to_vec(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                })
            }));
            Ok((SessionHandle::new(descriptor), process))
        })
    }
}

#[derive(Default)]
struct CaptureVisionCommand(Mutex<Vec<(PathBuf, Vec<String>)>>);

impl SessionTransport for CaptureVisionCommand {
    fn start<'a>(
        &'a self,
        descriptor: SessionDescriptor,
        request: SessionRequest<'a>,
    ) -> foreman_runtime::BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
        let SessionRequest::Subprocess { command, .. } = request else {
            panic!("expected a vision subprocess");
        };
        let command = command.as_std();
        self.0.lock().unwrap().push((
            command.get_program().into(),
            command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect(),
        ));
        Box::pin(async move {
            let process = SessionProcess::Subprocess(Box::pin(async {
                Ok(SubprocessOutcome::Exited {
                    status: ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"synthetic vision failure".to_vec(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                })
            }));
            Ok((SessionHandle::new(descriptor), process))
        })
    }
}

fn roles_fixture(roles: Value) -> Value {
    json!({"version": 1, "revision": 1, "updated_at": "2026-12-17T00:00:00Z", "roles": roles})
}

#[tokio::test]
async fn assessment_uses_current_qa_role_and_refuses_retired_role_settings() {
    use HarnessKind::Claude;

    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let gh = MockServer::start().await;
    let merge = hex_n('c', 40);
    let wrapper = dir.path().join("qa-wrapper");
    let roles_path = dir.path().join("roles.json");
    let system = dir.path().join("qad.json");
    let user = dir.path().join("qa.json");
    let uid = foreman_ipc::current_euid();
    let layers = SystemQaConfigLayer {
        vision_backend: Some(Claude),
        vision_model: Some("haiku".into()),
        vision_command: Some(wrapper.clone()),
        ..qad_system_layer(dir.path(), &gh.uri())
    };
    std::fs::write(&system, serde_json::to_vec(&layers).unwrap()).unwrap();
    std::fs::write(&user, r#"{"vision_backend":"codex","vision_model":null}"#).unwrap();
    std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg = QadConfig::load_from_paths(&system, Some(&user), uid, uid, dir.path()).unwrap();
    let transport = Arc::new(CaptureVisionCommand::default());
    let harness = VisionBackend::new(VisionBackendConfig {
        command: cfg.vision_command.clone(),
        qa_home: dir.path().to_path_buf(),
        vision_tmp_dir: None,
        timeout: Duration::from_secs(5),
        credential_env: HashMap::new(),
    })
    .with_session_transport(transport.clone());
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let rig = spawn_qad_with_backends(
        cfg,
        Store::open(dir.path().join("qad.db")).unwrap(),
        (
            MockCapture::new(BTreeMap::from([("header".into(), png.clone())])),
            "",
            Some(harness),
        ),
        (UID_FOUNDER, Default::default()),
    );
    let founder = &rig.cfg.founder_socket_path;
    let mut params = managed_assessment(42, &merge, &hex_n('b', 40), &png);
    params["target"] = json!("default_branch");
    mock_default_branch_check(&gh, &merge, 3).await;
    for (backend, role) in [
        ("claude", json!({"model": "sonnet"})),
        (
            "codex",
            json!({"model": "gpt-6.3-astra", "effort": "medium"}),
        ),
        ("claude", json!({"model": "sonnet", "effort": "high"})),
    ] {
        let file = roles_fixture(json!({"qa": role}));
        std::fs::write(&roles_path, file.to_string()).unwrap();
        std::fs::set_permissions(&roles_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            rpc_ok(founder, "qa.assess", params.clone()).await["verdict"],
            "blocked"
        );
        let ping = rpc_ok(founder, "qa.ping", json!({})).await;
        assert_eq!(ping["backend"], backend);
        assert_eq!(ping["model"], role["model"]);
        assert_eq!(ping.get("effort"), Some(&role["effort"]));
        assert_eq!(
            ping["roles_file"],
            json!({"path": roles_path, "state": "ok", "error": null})
        );
    }
    std::fs::remove_file(&roles_path).unwrap();
    let reply = rpc_raw(founder, "qa.assess", params).await;
    let error = reply
        .error()
        .expect("assessment should require the roles file");
    assert_eq!(error.code, ERR_QA_ERROR);
    assert!(error.message.contains(roles_path.to_str().unwrap()));
    assert!(error.message.contains("foreman roles set"));
    let commands = std::mem::take(&mut *transport.0.lock().unwrap());
    let observed: Vec<_> = commands
        .iter()
        .map(|(program, args)| {
            let value_after = |flag| {
                args.windows(2)
                    .find(|pair| pair[0] == flag)
                    .map(|pair| pair[1].as_str())
            };
            let codex_effort = args.windows(2).find_map(|pair| {
                (pair[0] == "-c")
                    .then(|| pair[1].strip_prefix("model_reasoning_effort="))
                    .flatten()
            });
            (
                program.as_path(),
                value_after("--model"),
                value_after("--effort"),
                codex_effort,
            )
        })
        .collect();
    assert_eq!(
        observed,
        [
            (wrapper.as_path(), Some("sonnet"), None, None),
            (
                Path::new("codex"),
                Some("gpt-6.3-astra"),
                None,
                Some(r#""medium""#)
            ),
            (wrapper.as_path(), Some("sonnet"), Some("high"), None),
        ]
    );
    for socket in [founder, &rig.cfg.lane_socket_path] {
        let ping = rpc_ok(socket, "qa.ping", json!({})).await;
        assert_eq!(
            ping["leftover_role_keys"],
            json!([
                {"path":system,"key":"vision_model"},
                {"path":user,"key":"vision_backend"},
                {"path":user,"key":"vision_model"}
            ])
        );
    }
    let ping = rpc_ok(founder, "qa.ping", json!({})).await;
    assert_eq!(ping["status"], "ok");
    assert_eq!(ping["roles_file"]["state"], "missing");
    assert_eq!(ping["roles_file"]["path"], json!(roles_path));
    assert!(
        ping["roles_file"]["error"]
            .as_str()
            .unwrap()
            .contains(roles_path.to_str().unwrap())
    );
    for field in ["backend", "model", "effort"] {
        assert_eq!(ping.get(field), Some(&Value::Null), "{field}");
    }
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn untrusted_or_invalid_qa_roles_refuse_new_assessments() {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let gh = MockServer::start().await;
    let roles_path = dir.path().join("roles.json");
    let rig = spawn_qad(
        dir.path(),
        gh.uri(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        (BTreeMap::new(), ""),
        (UID_FOUNDER, Default::default()),
    );
    let founder = &rig.cfg.founder_socket_path;
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let mut params = managed_assessment(42, &hex_n('c', 40), &hex_n('b', 40), &png);
    params["target"] = json!("default_branch");
    for (contents, mode, state) in [
        (
            roles_fixture(json!({"qa": {"model": "sonnet"}})).to_string(),
            0o664,
            "untrusted",
        ),
        ("{".to_owned(), 0o644, "invalid"),
        (roles_fixture(json!({})).to_string(), 0o644, "invalid"),
        (
            roles_fixture(json!({"qa": {"model": "gemini-4-neon"}})).to_string(),
            0o644,
            "invalid",
        ),
    ] {
        std::fs::write(&roles_path, contents).unwrap();
        std::fs::set_permissions(&roles_path, std::fs::Permissions::from_mode(mode)).unwrap();
        let reply = rpc_raw(founder, "qa.assess", params.clone()).await;
        let error = reply.error().unwrap();
        assert_eq!(error.code, ERR_QA_ERROR, "{state}: {error:?}");
        assert!(error.message.contains(roles_path.to_str().unwrap()));
        let ping = rpc_ok(founder, "qa.ping", json!({})).await;
        assert_eq!(ping["status"], "ok");
        assert_eq!(
            ping["roles_file"],
            json!({"path": roles_path, "state": state, "error": error.message})
        );
        for field in ["backend", "model", "effort"] {
            assert_eq!(ping.get(field), Some(&Value::Null));
        }
        let feed = rpc_ok(founder, "qa.watch_events", json!({})).await;
        let last = feed.as_array().unwrap().last().unwrap();
        assert_eq!(last["status"], "failed");
        assert_eq!(last["reason"], ERR_QA_ERROR);
    }
    assert!(gh.received_requests().await.unwrap().is_empty());
    rig.tx.send(true).unwrap();
    rig.task.await.unwrap().unwrap();
    rig.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn default_branch_vision_failure_redacts_backend_credentials() {
    const PROVIDER_FAILURE: &str = "vision provider refused the session";
    const VISION_TOKEN: &str = "synthetic-opaque-vision-credential";
    let dir = tempdir().unwrap();
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let capture = MockCapture::new(BTreeMap::from([("header".to_owned(), png)]));
    let harness = VisionBackend::new(VisionBackendConfig {
        command: None,
        qa_home: dir.path().to_path_buf(),
        vision_tmp_dir: None,
        timeout: Duration::from_secs(5),
        credential_env: HashMap::from([(
            "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            SecretString::from(VISION_TOKEN),
        )]),
    })
    .with_session_transport(Arc::new(FailedVisionTransport(format!(
        "{PROVIDER_FAILURE}: {VISION_TOKEN}"
    ))));
    assert_blocked_default_details(
        dir.path(),
        capture,
        Some(harness),
        PROVIDER_FAILURE,
        &[VISION_TOKEN],
    )
    .await;
}
