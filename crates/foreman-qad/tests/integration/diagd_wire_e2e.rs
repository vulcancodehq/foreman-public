use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use foreman_diagd::browser::{
    BoxFuture as DiagBoxFuture, BrowserError, BrowserShimDriver, BrowserStep, BrowserStepResult,
    OpenTabRequest, TabHandle, WarmBrowserInfo,
};
use foreman_diagd::config::DiagConfig;
use foreman_diagd::foreman_git::RepoSlug;
use foreman_diagd::peer::UidRoleMap as DiagUidRoleMap;
use foreman_diagd::recipe::BrowserProfile;
use foreman_diagd::service::{DiagServer, DiagService};
use foreman_diagd::workspace::DiagWorkspaceManager;
use foreman_github::{GitHubClient, GovernorConfig};
use foreman_ipc::{IpcError, current_euid};
use foreman_protocol::{
    FrameReader, MAX_ARTIFACT_FRAME_BYTES, PeerRole, RpcRequest, RpcResponse, write_json_frame,
};
use foreman_qa::{
    AppIdentities, BoxFuture as QaBoxFuture, CaptureExecutor, CaptureOutput, CaptureRequest,
    CaptureWorkKind, PipelineConfig, QaPipeline, QaResult, ScreenSpec, VisionAssessmentOutput,
    VisionAssessmentRequest, VisionAssessor, git_blob_sha1,
};
use foreman_qad::broker::{
    BoxFuture as BrokerBoxFuture, BrokerPingStatus, BrokerResult, BrokerToken, CapabilityBroker,
    CapabilitySyncState, QaBrokerClient, RevocationCheck,
};
use foreman_qad::config::{QadConfig, SystemQaConfigLayer};
use foreman_qad::diag_client::{
    DEFAULT_DIAG_MAX_TIMEOUT, DEFAULT_DIAG_RPC_GRACE, UnixDiagCaptureExecutor,
};
use foreman_qad::peer::OsPeerAuthenticator;
use foreman_qad::rpc::{ERR_CANCELLED, ERR_FORBIDDEN};
use foreman_qad::service::{QaAssessor, QadDependencies, QadServer, QadService};
use foreman_qad::vision_backend::parse_vision_output;
use foreman_store::{
    PrCheckClaimOutcome, PrCheckClaimRequest, QaRunRecord, QaRunStage,
    QaRunVerdict as StoreVerdict, SchemaProfile, Store, StoreConfig,
};
use foreman_test_support::{FakeCapabilityBroker, FixedClock, SwitchPeerAuth, TestGitRepo};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::sync::{Notify, watch};
use uuid::Uuid;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const APP_IDS: AppIdentities = AppIdentities {
    qa_app_id: 3001,
    reviewer_app_id: 2001,
    foreman_app_id: 1001,
};
const POLICY_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const REVIEW_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const EVIDENCE_COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE_SHA: &str = "dddddddddddddddddddddddddddddddddddddddd";

#[derive(Default)]
struct RecordingBrowserState {
    open_requests: Vec<OpenTabRequest>,
    steps: Vec<BrowserStep>,
    next_png_b64: Option<String>,
    default_png_b64: String,
}

struct RecordingBrowser {
    st: Mutex<RecordingBrowserState>,
}

impl RecordingBrowser {
    fn new(default_png: &[u8]) -> Self {
        Self {
            st: Mutex::new(RecordingBrowserState {
                default_png_b64: B64.encode(default_png),
                ..Default::default()
            }),
        }
    }
}

impl BrowserShimDriver for RecordingBrowser {
    fn ensure_warm<'a>(
        &'a self,
        p: &'a BrowserProfile,
    ) -> DiagBoxFuture<'a, Result<WarmBrowserInfo, BrowserError>> {
        let info = WarmBrowserInfo {
            playwright_version: p.playwright_version.clone(),
            browser_version: p.browser_version.clone(),
            pid: Some(99),
        };
        Box::pin(async move { Ok(info) })
    }

    fn open_tab<'a>(
        &'a self,
        req: OpenTabRequest,
    ) -> DiagBoxFuture<'a, Result<TabHandle, BrowserError>> {
        let mut g = self.st.lock().unwrap();
        let tab_id = req
            .tab_id
            .clone()
            .unwrap_or_else(|| format!("tab-{}", g.open_requests.len() + 1));
        g.open_requests.push(req);
        Box::pin(async move { Ok(TabHandle { tab_id }) })
    }

    fn step<'a>(
        &'a self,
        _tab_id: &'a str,
        step: &'a BrowserStep,
    ) -> DiagBoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        let mut g = self.st.lock().unwrap();
        g.steps.push(step.clone());
        let png = matches!(step, BrowserStep::Screenshot { .. }).then(|| {
            g.next_png_b64
                .take()
                .unwrap_or_else(|| g.default_png_b64.clone())
        });
        Box::pin(async move {
            Ok(BrowserStepResult {
                screenshot_png_b64: png,
                measurement: None,
            })
        })
    }

    fn close_tab<'a>(&'a self, _tab_id: &'a str) -> DiagBoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a self) -> DiagBoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async { Ok(()) })
    }

    fn is_warm(&self) -> bool {
        true
    }
}

fn capture_repo() -> (TestGitRepo, String, String, String) {
    let repo = TestGitRepo::empty();
    let recipe = json!({
        "version": 1,
        "recipe": "web",
        "environment": "isolated",
        "browser_profile": {
            "locale": "en-US",
            "timezone": "UTC",
            "theme": "light",
            "fonts": ["Inter"],
            "playwright_version": "1.52.0",
            "browser_version": "136.0"
        },
        "launch": { "argv": ["node", "server.mjs"], "timeoutSeconds": 30 },
        "doctor": { "argv": ["node", "--version"] },
        "cleanup": { "argv": ["node", "cleanup.mjs"] },
        "checks": [{
            "id": "unit",
            "feature": "src/app.js",
            "credentials": [],
            "env": {},
            "drive": { "argv": ["node", "-e", "process.exit(0)"] },
            "evidence": ["out.png"]
        }]
    });
    repo.write_file("checks.json", recipe.to_string().as_bytes());
    let base_sha = repo.commit_file("app.txt", b"base\n", "base");
    let head1_sha = repo.commit_file("app.txt", b"head1\n", "head1");
    let head2_sha = repo.commit_file("app.txt", b"head2\n", "head2");
    repo.push_ref("main");
    (repo, base_sha, head1_sha, head2_sha)
}

fn make_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    foreman_test_support::make_png(w, h, rgba, None)
}

struct MockEvidenceGitHub {
    head_sha: Mutex<String>,
    tree: Mutex<BTreeMap<String, (String, usize)>>,
    blobs: Mutex<BTreeMap<String, usize>>,
}
impl MockEvidenceGitHub {
    fn new(head_sha: String) -> Self {
        Self {
            head_sha: Mutex::new(head_sha),
            tree: Mutex::new(BTreeMap::new()),
            blobs: Mutex::new(BTreeMap::new()),
        }
    }
}
impl Respond for MockEvidenceGitHub {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let j = |code: u16, v: Value| ResponseTemplate::new(code).set_body_json(v);
        match (req.method.as_str(), req.url.path()) {
            ("GET", "/repos/acme/qa-evidence") => {
                j(200, json!({ "private": true, "default_branch": "main" }))
            }
            ("GET", "/repos/acme/qa-evidence/git/ref/heads/main") => j(
                200,
                json!({ "object": { "sha": "1111111111111111111111111111111111111111" } }),
            ),
            ("GET", p) if p.starts_with("/repos/acme/qa-evidence/git/commits/") => {
                j(200, json!({ "tree": { "sha": TREE_SHA } }))
            }
            ("POST", "/repos/acme/qa-evidence/git/blobs") => {
                let b: Value = serde_json::from_slice(&req.body).unwrap();
                let raw = B64.decode(b["content"].as_str().unwrap()).unwrap();
                let sha = git_blob_sha1(&raw);
                self.blobs.lock().unwrap().insert(sha.clone(), raw.len());
                j(201, json!({ "sha": sha }))
            }
            ("POST", "/repos/acme/qa-evidence/git/trees") => {
                let b: Value = serde_json::from_slice(&req.body).unwrap();
                let blobs = self.blobs.lock().unwrap();
                let mut tree = self.tree.lock().unwrap();
                for item in b["tree"].as_array().into_iter().flatten() {
                    if let (Some(p), Some(s)) = (item["path"].as_str(), item["sha"].as_str()) {
                        tree.insert(
                            p.to_owned(),
                            (s.to_owned(), blobs.get(s).copied().unwrap_or(1)),
                        );
                    }
                }
                j(201, json!({ "sha": TREE_SHA }))
            }
            ("POST", "/repos/acme/qa-evidence/git/commits") => {
                j(201, json!({ "sha": EVIDENCE_COMMIT }))
            }
            ("PATCH", "/repos/acme/qa-evidence/git/refs/heads/main") => {
                j(200, json!({ "object": { "sha": EVIDENCE_COMMIT } }))
            }
            ("GET", p) if p.starts_with("/repos/acme/qa-evidence/contents/") => {
                let pfx = format!(
                    "{}/",
                    p.trim_start_matches("/repos/acme/qa-evidence/contents/")
                );
                let rows: Vec<Value> = self
                    .tree
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.starts_with(&pfx))
                    .map(|(k, (sha, sz))| {
                        json!({ "type": "file", "path": k, "sha": sha, "size": sz })
                    })
                    .collect();
                j(200, Value::Array(rows))
            }
            ("GET", "/repos/acme/app/pulls/7") => {
                let sha = self.head_sha.lock().unwrap().clone();
                j(200, json!({ "head": { "sha": sha } }))
            }
            ("GET", p) if p.ends_with("/reviews") => j(200, json!([])),
            ("POST", p) if p.ends_with("/reviews") => j(
                200,
                json!({ "id": 9001, "html_url": "https://github.com/acme/app/pull/7#r-9001" }),
            ),
            ("PUT", p) if p.ends_with("/dismissals") => j(200, json!({ "state": "DISMISSED" })),
            ("POST", "/repos/acme/app/check-runs") => j(201, json!({ "id": 8801 })),
            ("GET", p) if p.ends_with("/check-runs") => j(200, json!({ "check_runs": [] })),
            _ => ResponseTemplate::new(404),
        }
    }
}

struct NoopVision(AtomicUsize);
impl VisionAssessor for NoopVision {
    fn assess<'a>(
        &'a self,
        _req: &'a VisionAssessmentRequest,
    ) -> QaBoxFuture<'a, QaResult<VisionAssessmentOutput>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            parse_vision_output(
                json!({ "answered": true, "findings": [] })
                    .to_string()
                    .as_bytes(),
            )
        })
    }
}

#[tokio::test]
async fn qad_to_diagd_wire_threads_replay_persists_baseline_and_transfers_17mib_frame() {
    let tmp = TempDir::new().unwrap();
    let diag_sock = tmp.path().join("diag.sock");
    let my_uid = current_euid();

    let base_png = make_png(16, 16, [20, 40, 60, 255]);
    let browser = Arc::new(RecordingBrowser::new(&base_png));

    let mut diag_uids = DiagUidRoleMap::new();
    diag_uids.insert(my_uid, PeerRole::Qa).unwrap();
    let diag_cfg = DiagConfig::for_testing(tmp.path(), diag_sock.clone(), diag_uids);
    let diag_ws = Arc::new(DiagWorkspaceManager::start(&diag_cfg).unwrap());
    let (repo, base_sha, head1_sha, head2_sha) = capture_repo();
    let slug = RepoSlug::parse("acme/app").unwrap();
    diag_ws
        .mirrors()
        .ensure_mirror(&slug, repo.origin_url())
        .await
        .unwrap();
    diag_ws.mirrors().fetch(&slug).await.unwrap();

    let diag_svc = Arc::new(DiagService::new(
        diag_cfg,
        Arc::clone(&diag_ws),
        Arc::clone(&browser) as Arc<dyn BrowserShimDriver>,
        Arc::new(FixedClock(1_700_000_100)),
    ));
    let diag_srv = DiagServer::bind(
        &diag_sock,
        Arc::clone(&diag_svc),
        SwitchPeerAuth::arc(my_uid),
        0o600,
    )
    .unwrap();
    let (diag_stop_tx, diag_stop_rx) = watch::channel(false);
    let diag_handle = tokio::spawn(diag_srv.serve(diag_stop_rx));

    let exec = Arc::new(
        UnixDiagCaptureExecutor::with_options(
            diag_sock.clone(),
            DEFAULT_DIAG_RPC_GRACE,
            DEFAULT_DIAG_MAX_TIMEOUT,
            Some(my_uid),
        )
        .with_app_origin("http://127.0.0.1:4173"),
    );

    let pr_out = exec
        .execute_capture(&CaptureRequest {
            repo: "acme/app".to_owned(),
            pr: 7,
            commit_sha: head1_sha.clone(),
            scenario_id: "unit".to_owned(),
            viewport_key: "desktop".to_owned(),
            command: vec!["node".into(), "-e".into(), "process.exit(0)".into()],
            timeout_secs: 20,
            work_kind: CaptureWorkKind::PrCheck,
            recipe_path: None,
            recipe_revision: None,
            check_id: None,
            state: None,
            steps: None,
            viewport_width: None,
            viewport_height: None,
            device_scale_factor: None,
            app_origin: None,
        })
        .await
        .unwrap();
    assert_eq!(pr_out.exit_code, 0);
    assert!(!pr_out.timed_out);

    let gh_mock = MockServer::start().await;
    let gh_head = Arc::new(Mutex::new(head1_sha.clone()));
    Mock::given(any())
        .respond_with({
            let head_ref = Arc::clone(&gh_head);
            let inner = MockEvidenceGitHub::new(head1_sha.clone());
            move |req: &Request| {
                *inner.head_sha.lock().unwrap() = head_ref.lock().unwrap().clone();
                inner.respond(req)
            }
        })
        .mount(&gh_mock)
        .await;
    let gh = Arc::new(
        GitHubClient::builder()
            .api_base_url(gh_mock.uri())
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let store = Store::open_with_config(
        tmp.path().join("qad.db"),
        StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
    )
    .unwrap();
    let baselines_dir = tmp.path().join("baselines");
    let vision = Arc::new(NoopVision(AtomicUsize::new(0)));
    let pipe = QaPipeline::new(
        store.clone(),
        gh,
        Arc::clone(&exec) as Arc<dyn CaptureExecutor>,
        Arc::clone(&vision) as Arc<dyn VisionAssessor>,
    );

    let custom_steps = vec![
        json!({ "action": "navigate", "url": "/dashboard" }),
        json!({ "action": "screenshot", "full_page": true }),
    ];
    let mk_screen = || ScreenSpec {
        scenario_id: "dashboard".to_owned(),
        review_id: REVIEW_ID.to_owned(),
        stable_id: REVIEW_ID.to_owned(),
        run_name: "qa-dashboard".to_owned(),
        viewport_key: "1440x900@2".to_owned(),
        capture_command: vec!["echo".into(), "ok".into()],
        timeout_secs: 20,
        cached_baseline_png: None,
        reference_png: base_png.clone(),
        reference_is_passing_baseline: false,
        acceptance_details: vec!["Dashboard renders".to_owned()],
        accepted_differences: Vec::new(),
        private_contents: BTreeMap::new(),
        recipe_path: Some("checks.json".to_owned()),
        check_id: None,
        state: None,
        steps: Some(custom_steps.clone()),
        viewport_width: Some(1440),
        viewport_height: Some(900),
        device_scale_factor: Some(2.0),
        app_origin: Some("http://127.0.0.1:4555".to_owned()),
    };

    let cfg1 = PipelineConfig {
        repo: "acme/app".to_owned(),
        pr: 7,
        head_sha: head1_sha.clone(),
        base_sha: base_sha.clone(),
        dep_manifest_hash: "dep-1".to_owned(),
        recipe_revision: base_sha.clone(),
        policy_digest: POLICY_DIGEST.to_owned(),
        evidence_repo: "acme/qa-evidence".to_owned(),
        app_identities: APP_IDS,
        qa_app_slug: None,
        capture_concurrency: 2,
        vision_concurrency: 2,
        upload_concurrency: 2,
        now_unix: 1_700_000_200,
        baselines_dir: Some(baselines_dir.clone()),
    };
    let qa_tok = SecretString::from("ghs_qa");
    let ev_tok = SecretString::from("ghs_ev");

    let run1 = pipe
        .run(&cfg1, &qa_tok, &ev_tok, &[mk_screen()])
        .await
        .unwrap();
    assert_eq!(run1.screens.len(), 1);
    assert!(!run1.screens[0].baseline_hit);
    assert!(run1.screens[0].base_replayed);

    let opens_after_run1 = {
        let g = browser.st.lock().unwrap();
        assert_eq!(
            g.open_requests.len(),
            2,
            "run 1 should capture head + base via diagd"
        );
        let last_open = g.open_requests.last().unwrap();
        assert_eq!(last_open.app_origin, "http://127.0.0.1:4555");
        assert_eq!(last_open.viewport_width, 1440);
        assert_eq!(last_open.viewport_height, 900);
        assert!((last_open.device_scale_factor - 2.0).abs() < f64::EPSILON);
        assert!(g.steps.iter().any(|s| matches!(
            s,
            BrowserStep::Navigate { url } if url == "/dashboard"
        )));
        g.open_requests.len()
    };

    let expected_baseline_png = baselines_dir
        .join("acme")
        .join("app")
        .join(&base_sha)
        .join("dashboard")
        .join("1440x900@2.png");
    assert!(
        expected_baseline_png.is_file(),
        "expected persisted baseline at {}",
        expected_baseline_png.display()
    );

    *gh_head.lock().unwrap() = head2_sha.clone();
    let mut cfg2 = cfg1.clone();
    cfg2.head_sha = head2_sha;
    cfg2.now_unix = 1_700_000_300;
    let run2 = pipe
        .run(&cfg2, &qa_tok, &ev_tok, &[mk_screen()])
        .await
        .unwrap();
    assert!(run2.screens[0].baseline_hit, "run 2 must hit disk baseline");
    assert!(!run2.screens[0].base_replayed, "run 2 must not replay base");
    assert_eq!(
        browser.st.lock().unwrap().open_requests.len(),
        opens_after_run1 + 1,
        "diagd must only be called once for head on baseline hit"
    );

    let big_bytes = vec![0x42u8; 13 * 1024 * 1024];
    let big_b64 = B64.encode(&big_bytes);
    assert!(
        big_b64.len() > 16 * 1024 * 1024,
        "base64 payload must exceed 16 MiB control cap"
    );
    browser.st.lock().unwrap().next_png_b64 = Some(big_b64);
    let big_out = exec
        .execute_capture(&CaptureRequest {
            repo: "acme/app".to_owned(),
            pr: 7,
            commit_sha: head1_sha,
            scenario_id: "big_frame".to_owned(),
            viewport_key: "desktop".to_owned(),
            command: vec!["echo".into(), "ok".into()],
            timeout_secs: 30,
            work_kind: CaptureWorkKind::ScreenHead,
            recipe_path: Some("checks.json".to_owned()),
            recipe_revision: Some(base_sha),
            check_id: None,
            state: None,
            steps: None,
            viewport_width: None,
            viewport_height: None,
            device_scale_factor: None,
            app_origin: None,
        })
        .await
        .unwrap();
    assert_eq!(
        big_out.screenshot_png.as_ref().map(Vec::len),
        Some(big_bytes.len())
    );

    let _ = diag_stop_tx.send(true);
    diag_handle.await.unwrap().unwrap();
}

#[derive(Default)]
struct DummyBroker(FakeCapabilityBroker);
impl CapabilityBroker for DummyBroker {
    fn sync_capability_state(&self) -> BrokerBoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.0.sync_capability_state()
    }
    fn is_revoked(&self, cap_id: Uuid) -> BrokerBoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.0.is_revoked(cap_id)
    }
}
impl QaBrokerClient for DummyBroker {
    fn ping(&self) -> BrokerBoxFuture<'_, BrokerResult<BrokerPingStatus>> {
        Box::pin(async {
            Ok(BrokerPingStatus {
                status: "ok".to_owned(),
                generation: Uuid::new_v4(),
                role: "qa".to_owned(),
            })
        })
    }
    fn qa_token<'a>(&'a self, _: &'a str) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async {
            Ok(BrokerToken {
                token: SecretString::from("ghs_qa"),
                expires_at: "2030-01-01T00:00:00Z".to_owned(),
                cached: true,
                app_id: None,
                app_slug: None,
            })
        })
    }
    fn qa_evidence_token<'a>(
        &'a self,
        _: &'a str,
    ) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async {
            Ok(BrokerToken {
                token: SecretString::from("ghs_ev"),
                expires_at: "2030-01-01T00:00:00Z".to_owned(),
                cached: true,
                app_id: None,
                app_slug: None,
            })
        })
    }
    fn qa_evidence_read_token<'a>(
        &'a self,
        _: &'a str,
    ) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        Box::pin(async {
            Ok(BrokerToken {
                token: SecretString::from("ghs_ev_r"),
                expires_at: "2030-01-01T00:00:00Z".to_owned(),
                cached: true,
                app_id: None,
                app_slug: None,
            })
        })
    }
}

struct BlockingCapture {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}
impl CaptureExecutor for BlockingCapture {
    fn execute_capture<'a>(
        &'a self,
        _req: &'a CaptureRequest,
    ) -> QaBoxFuture<'a, QaResult<CaptureOutput>> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(CaptureOutput {
                exit_code: 0,
                timed_out: false,
                screenshot_png: None,
                measurements_json: None,
                stdout_summary: "released".to_owned(),
                artifacts_dir: None,
            })
        })
    }
}

async fn qad_rpc(sock: &Path, op: &str, params: Value) -> RpcResponse {
    let mut s = UnixStream::connect(sock).await.unwrap();
    write_json_frame(
        &mut s,
        &RpcRequest::new(op, params),
        MAX_ARTIFACT_FRAME_BYTES,
    )
    .await
    .unwrap();
    FrameReader::new()
        .read_json_frame(&mut s, MAX_ARTIFACT_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn qad_startup_crash_recovery_and_cancel_by_pr_work_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let lane_sock = tmp.path().join("qa-lane.sock");
    let founder_sock = tmp.path().join("qa-founder.sock");
    let my_uid = current_euid();

    let layer: SystemQaConfigLayer = serde_json::from_value(json!({
        "lane_socket_path": lane_sock,
        "founder_socket_path": founder_sock,
        "broker_socket_path": tmp.path().join("broker.sock"),
        "diag_socket_path": tmp.path().join("diag.sock"),
        "state_db_path": tmp.path().join("qad.db"),
        "api_base_url": "http://127.0.0.1:9",
        "evidence_repo": "acme/qa-evidence",
        "app_identities": APP_IDS
    }))
    .unwrap();
    let mut cfg = QadConfig::from_layers(layer, None, tmp.path()).unwrap();
    cfg.roles_path = tmp.path().join("roles.json");
    cfg.roles_owner_uid = my_uid;
    std::fs::write(
        &cfg.roles_path,
        json!({
            "version": 1, "revision": 1, "updated_at": "2026-12-15T00:00:00Z",
            "roles": { "qa": { "model": "sonnet" } }
        })
        .to_string(),
    )
    .unwrap();
    cfg.uid_map.insert(my_uid, PeerRole::Founder).unwrap();

    let store = Store::open_with_config(
        tmp.path().join("qad.db"),
        StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
    )
    .unwrap();

    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let base_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let claim_in = PrCheckClaimRequest {
        repo: "acme/app".to_owned(),
        pr: 42,
        head_sha: head_sha.to_owned(),
        name: "unit".to_owned(),
        round: 1,
        run_id: "stuck-run-1".to_owned(),
        config_commit: head_sha.to_owned(),
        config_digest: POLICY_DIGEST.to_owned(),
        dep_manifest_hash: Some("dep-1".to_owned()),
        started_at: 1_700_000_000,
    };
    assert!(matches!(
        store.claim_pr_check(claim_in.clone()).await.unwrap(),
        PrCheckClaimOutcome::Claimed(_)
    ));
    assert!(matches!(
        store.claim_pr_check(claim_in.clone()).await.unwrap(),
        PrCheckClaimOutcome::AlreadyRunning(_)
    ));

    store
        .upsert_qa_run(QaRunRecord {
            run_id: "stuck-qa-run-1".to_owned(),
            repo: "acme/app".to_owned(),
            pr: 42,
            head_sha: head_sha.to_owned(),
            base_sha: base_sha.to_owned(),
            review_id: REVIEW_ID.to_owned(),
            stable_id: REVIEW_ID.to_owned(),
            run_name: "qa-home".to_owned(),
            viewport_key: "desktop".to_owned(),
            dep_manifest_hash: "dep".to_owned(),
            recipe_revision: "rev-1".to_owned(),
            actual_screenshot_sha256:
                "0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
            reference_screenshot_sha256: None,
            stage: QaRunStage::Capture,
            verdict: None,
            reused_from_run: None,
            baseline_hit: false,
            evidence_commit: None,
            evidence_files_json: None,
            review_id_gh: None,
            review_url: None,
            gate_check_run_id: None,
            findings_json: "[]".to_owned(),
            result_json: None,
            started_at: 1_700_000_000,
            ended_at: None,
        })
        .await
        .unwrap();

    let orphan_dir = cfg.vision_tmp_dir.join("foreman-qa-vision-stale-123");
    fs::create_dir_all(&orphan_dir).unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gh = Arc::new(
        GitHubClient::builder()
            .api_base_url("http://127.0.0.1:9")
            .build()
            .unwrap(),
    );
    let svc = Arc::new(QadService::new(
        cfg,
        store.clone(),
        QadDependencies {
            broker: Arc::new(DummyBroker::default()),
            github: gh,
            executor: Arc::new(BlockingCapture {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            assessor: QaAssessor::Injected(Arc::new(NoopVision(AtomicUsize::new(0)))),
            clock: Arc::new(FixedClock(1_700_000_500)),
        },
    ));

    let rec = svc.recover_on_startup().await.unwrap();
    assert_eq!(rec.recovered_pr_checks, 1);
    assert_eq!(rec.recovered_qa_runs, 1);
    assert_eq!(rec.swept_vision_dirs, 1);
    assert!(!orphan_dir.exists());

    let mut claim2 = claim_in;
    claim2.run_id = "fresh-run-2".to_owned();
    assert!(matches!(
        store.claim_pr_check(claim2).await.unwrap(),
        PrCheckClaimOutcome::Claimed(_)
    ));

    let runs = store
        .list_qa_runs_for_pr_head("acme/app", 42, head_sha)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].stage, QaRunStage::Failed);
    assert_eq!(runs[0].verdict, Some(StoreVerdict::Inconclusive));
    assert_eq!(runs[0].ended_at, Some(1_700_000_500));

    let srv = QadServer::bind(
        &lane_sock,
        &founder_sock,
        Arc::clone(&svc),
        Arc::new(OsPeerAuthenticator),
        0o600,
    )
    .unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let srv_task = tokio::spawn(srv.serve(stop_rx));

    let tiny_png_b64 = B64.encode(make_png(4, 4, [1, 2, 3, 255]));
    let fnd_c = founder_sock.clone();
    let mut assess_task = tokio::spawn(async move {
        qad_rpc(
            &fnd_c,
            "qa.assess",
            json!({
                "repo": "acme/app",
                "pr": 42,
                "head_sha": head_sha,
                "base_sha": base_sha,
                "dep_manifest_hash": "dep",
                "recipe_revision": "rev-1",
                "policy_digest": POLICY_DIGEST,
                "screens": [{
                    "scenario_id": "home",
                    "review_id": REVIEW_ID,
                    "stable_id": REVIEW_ID,
                    "run_name": "qa-home",
                    "viewport_key": "desktop",
                    "capture_command": ["echo", "ok"],
                    "timeout_secs": 30,
                    "reference_png_b64": tiny_png_b64
                }]
            }),
        )
        .await
    });

    tokio::select! {
        res = &mut assess_task => {
            panic!("qa.assess exited before capture started: {res:?}");
        }
        _ = entered.notified() => {}
    }

    let lane_cancel = qad_rpc(
        &lane_sock,
        "qa.cancel",
        json!({ "repo": "acme/app", "pr": 42, "reason": "merge_conflict" }),
    )
    .await;
    assert_eq!(lane_cancel.error().unwrap().code, ERR_FORBIDDEN);

    let fnd_cancel = qad_rpc(
        &founder_sock,
        "qa.cancel",
        json!({ "repo": "acme/app", "pr": 42, "reason": "merge_conflict" }),
    )
    .await;
    let cancel_res = fnd_cancel.result().expect("founder qa.cancel must succeed");
    assert_eq!(cancel_res["cancelled"], json!(true));
    assert_eq!(cancel_res["count"], json!(1));

    let assess_resp = assess_task.await.unwrap();
    assert_eq!(assess_resp.error().unwrap().code, ERR_CANCELLED);

    release.notify_waiters();
    let _ = stop_tx.send(true);
    srv_task.await.unwrap().unwrap();
}
