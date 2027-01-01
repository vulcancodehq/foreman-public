mod observability;

use foreman_reviewerd::ReviewerDependencies;
use foreman_reviewerd::store::{
    AdmissionFacts, AdmittedReviewJob, FindingTarget, ReviewAdmission, ReviewTrackKey,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::future::Future;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_github::{GitHubClient, GovernorConfig};
use foreman_ipc::{IpcError, bind_unix_socket};
use foreman_protocol::events::ReviewLoopMetadata;
use foreman_protocol::{
    FrameReader, HarnessKind, MeasureDecisionBudget, MeasureIssueDecision,
    MeasureObligationDecision, MeasureObservedStats, MeasureParameterSetRef,
    MeasurePerformanceDecision, MeasureVerdictKind, PeerRole, RpcRequest, RpcResponse,
    write_json_frame,
};
use foreman_reviewerd::backend::{
    BackendError, BoxFuture as BackendBoxFuture, OsReviewBackend, Question, ReviewBackend,
    ReviewBackendOutput, ReviewBackendRequest, ReviewerAnswer, review_output_json_schema,
};
use foreman_reviewerd::broker::{
    BROKER_MAX_FRAME_BYTES, BoxFuture as BrokerBoxFuture, BrokerClientError, BrokerPingStatus,
    BrokerReviewerCredentials, BrokerReviewerToken, CapabilityBroker, CapabilitySyncState,
    ReviewerBrokerClient, RevocationCheck, UnixReviewerBrokerClient,
};
use foreman_reviewerd::comparison::{
    PERFORMANCE_DECISION_MARKER, PerformanceBlockReason, PerformanceGateOutcome,
    PerformanceIssueDeclaration,
};
use foreman_reviewerd::config::{ReviewMode, ReviewerConfig, ReviewerEffort, ReviewerProfile};
use foreman_reviewerd::context::ReviewContext;
use foreman_reviewerd::peer::Clock;
use foreman_reviewerd::rpc::{
    ERR_FORBIDDEN, ERR_FORBIDDEN_OVERRIDE, ERR_GITHUB_ERROR, ERR_INVALID_PARAMS, ERR_JOB_CONFLICT,
    ERR_STALE_PR, ERR_TIMEOUT, MergePlanResponse,
};
use foreman_reviewerd::service::{ReviewerServer, ReviewerServerLimits, ReviewerService};
use foreman_reviewerd::split::ReviewStrategy;
use foreman_reviewerd::store::{
    CandidateDecision, FindingCategory, FindingDisposition, FindingResolution, FindingSeverity,
    JobCompletionUpdate, JobPayload, JobState, PendingReply, PerformanceVerdict, ReviewFinding,
    ReviewRoundRecord, ReviewScope, ReviewVerdict, ReviewerStore, SettledFinding,
    VerifiedCandidate,
};
use foreman_reviewerd::triage::{RiskFloor, ShadowTier};
use foreman_reviewerd::workspace::ReviewerWorkspaceManager;
use foreman_test_support::{
    AtomicClock, FakeCapabilityBroker, SwitchPeerAuth, TestGitRepo, UID_BROKER, UID_DIAGNOSTIC,
    UID_FOUNDER, UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN,
    expect_connection_refused_as, rpc_call, rpc_call_as, rpc_ok, test_uid_role_map,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Barrier, Notify, oneshot, watch};
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn create_pr_repo(owner: &str, name: &str) -> (TestGitRepo, String, String) {
    TestGitRepo::with_pr_branch(
        owner,
        name,
        "feat/review",
        &[("feature.txt", b"v1\n"), ("other.txt", b"other-v1\n")],
        &[("feature.txt", b"v2-from-pr\n")],
    )
}

fn pull_context(title: &str, body: &str, total: usize, issues: Value) -> Value {
    json!({ "data": { "repository": { "pullRequest": {
        "title": title, "body": body,
        "closingIssuesReferences": { "totalCount": total, "nodes": issues }
    } } } })
}

async fn mount_pull_context(server: &MockServer, response: Value) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .mount(server)
        .await;
}

fn pull_evidence(head: &str, body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "head": { "sha": head }, "body": body }))
}

fn reviewed(
    verdict: ReviewVerdict,
    summary: &str,
    findings: Vec<ReviewFinding>,
) -> ReviewBackendOutput {
    ReviewBackendOutput {
        answer: ReviewerAnswer::Review {
            verdict,
            summary: summary.to_owned(),
            findings,
            resolutions: vec![],
        },
        session_id: None,
    }
}

fn discussed(disposition: FindingDisposition, reply: &str, session: &str) -> ReviewBackendOutput {
    ReviewBackendOutput {
        answer: ReviewerAnswer::Discussion {
            disposition,
            reply: reply.to_owned(),
        },
        session_id: Some(session.to_owned()),
    }
}

/// The one data block called `name`, between markers that carry the prompt's token.
fn block<'a>(prompt: &'a str, name: &str) -> &'a str {
    let (_, after) = prompt.split_once(&format!("\n[begin {name} ")).unwrap();
    let (token, text) = after.split_once("]\n").unwrap();
    text.split_once(&format!("\n[end {name} {token}]"))
        .unwrap()
        .0
}

const STUB_OPENAI_KEY: &str = "sk-test";

pub(super) struct StubBroker {
    cred_env: HashMap<String, String>,
    pub(super) capabilities: Arc<FakeCapabilityBroker>,
}
impl StubBroker {
    pub(super) fn with_openai() -> Self {
        Self {
            cred_env: HashMap::from([("OPENAI_API_KEY".into(), STUB_OPENAI_KEY.into())]),
            capabilities: FakeCapabilityBroker::arc(),
        }
    }
    fn empty() -> Self {
        Self {
            cred_env: HashMap::new(),
            capabilities: FakeCapabilityBroker::arc(),
        }
    }
}
impl CapabilityBroker for StubBroker {
    fn sync_capability_state(&self) -> BrokerBoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.capabilities.sync_capability_state()
    }
    fn is_revoked(&self, id: Uuid) -> BrokerBoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.capabilities.is_revoked(id)
    }
}
impl ReviewerBrokerClient for StubBroker {
    fn ping(&self) -> BrokerBoxFuture<'_, Result<BrokerPingStatus, BrokerClientError>> {
        Box::pin(async {
            Ok(BrokerPingStatus {
                status: "ok".into(),
                generation: Uuid::new_v4(),
                role: "reviewer".into(),
                workflow_claims_supported: true,
            })
        })
    }
    fn reviewer_token<'a>(
        &'a self,
        _: &'a str,
    ) -> BrokerBoxFuture<'a, Result<BrokerReviewerToken, BrokerClientError>> {
        Box::pin(async {
            Ok(BrokerReviewerToken {
                token: SecretString::from("ghs_test_token".to_owned()),
                expires_at: "2030-01-01T00:00:00Z".into(),
                cached: false,
            })
        })
    }
    fn reviewer_credential(
        &self,
    ) -> BrokerBoxFuture<'_, Result<BrokerReviewerCredentials, BrokerClientError>> {
        let env = self
            .cred_env
            .iter()
            .map(|(k, v)| (k.clone(), SecretString::from(v.clone())))
            .collect();
        Box::pin(async move { Ok(BrokerReviewerCredentials { env }) })
    }
}

pub(super) type BackendHook = Arc<
    dyn Fn(
            &ReviewBackendRequest,
            watch::Receiver<Option<String>>,
        ) -> BackendBoxFuture<'static, Result<ReviewBackendOutput, BackendError>>
        + Send
        + Sync,
>;
pub(super) struct ScriptedBackend(pub(super) BackendHook);
impl ReviewBackend for ScriptedBackend {
    fn execute<'a>(
        &'a self,
        req: ReviewBackendRequest,
        cancel_rx: watch::Receiver<Option<String>>,
    ) -> BackendBoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        Box::pin((self.0)(&req, cancel_rx))
    }
}

pub(super) fn build_service_with_config(
    cfg: ReviewerConfig,
    broker: Arc<dyn ReviewerBrokerClient>,
    backend: Arc<dyn ReviewBackend>,
    clock: Arc<dyn Clock>,
) -> Arc<ReviewerService> {
    static OPEN_FILE_LIMIT: std::sync::Once = std::sync::Once::new();
    OPEN_FILE_LIMIT.call_once(|| {
        let resource = nix::sys::resource::Resource::RLIMIT_NOFILE;
        let (soft, hard) = nix::sys::resource::getrlimit(resource).expect("read open-file limits");
        let target = hard;
        // Darwin setrlimit(2) documents OPEN_MAX as the compatible soft limit cap.
        #[cfg(target_os = "macos")]
        let target = target.min(10_240);
        if soft < target {
            nix::sys::resource::setrlimit(resource, target, hard)
                .expect("raise soft open-file limit");
        }
    });
    let store = ReviewerStore::open(cfg.db_path()).unwrap();
    let workspaces = Arc::new(
        ReviewerWorkspaceManager::start(&cfg.state_dir, cfg.git_base_url.clone()).unwrap(),
    );
    let github = Arc::new(
        GitHubClient::builder()
            .api_base_url(cfg.api_base_url.as_str())
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..GovernorConfig::default()
            })
            .build()
            .unwrap(),
    );
    Arc::new(ReviewerService::new(
        cfg,
        store,
        ReviewerDependencies {
            broker,
            github,
            workspaces,
            backend,
            clock,
        },
        ReviewerServerLimits::default(),
    ))
}

pub(super) fn test_config(
    state_dir: PathBuf,
    sock: PathBuf,
    broker_sock: PathBuf,
    api_url: Url,
    git_url: Url,
) -> ReviewerConfig {
    let reviewer_home = state_dir
        .parent()
        .unwrap_or(&state_dir)
        .join("reviewer-home");
    fs::create_dir_all(&reviewer_home).unwrap();
    fs::write(
        reviewer_home.join("roles.json"),
        reviewer_roles("gpt-6.2-sol", "high"),
    )
    .unwrap();
    ReviewerConfig {
        secondary_panel: Vec::new(),
        workflow_panel: Vec::new(),
        command_backend: HarnessKind::Codex,
        leftover_role_keys: Vec::new(),
        roles_path: reviewer_home.join("roles.json"),
        roles_owner_uid: foreman_ipc::current_euid(),
        max_rounds: 5,
        max_exchanges: 3,
        pr_job_allowance: None,
        pr_track_job_allowance: None,
        oscillation_hand_back_heads: None,
        bloat_hand_back_lines: None,
        max_concurrent_per_repo: 2,
        max_concurrent_total: 4,
        max_concurrent_sessions: 4,
        socket_path: sock,
        broker_socket_path: broker_sock,
        expected_broker_uid: None,
        api_base_url: api_url,
        git_base_url: git_url,
        state_dir,
        reviewer_home,
        uid_map: test_uid_role_map(),
        performance_app_id: Some(999),
        backend_timeout_secs: 60,
        backend_command: None,
        review_mode: ReviewMode::Single,
        split_min_lines: None,
        auto_split_risk_floors: true,
    }
}

async fn seed_approved_round(
    svc: &ReviewerService,
    (repo, pr): (&str, u64),
    head_sha: &str,
    base_sha: &str,
    now: i64,
) {
    let slug = RepoSlug::parse(repo).unwrap();
    svc.workspaces()
        .ensure_commit_in_mirror(&slug, pr, head_sha, None)
        .await
        .unwrap();
    let foreman_reviewerd::AdmitOutcome::Admitted(admitted) = svc
        .store()
        .admit_review_job(ReviewAdmission {
            track: ReviewTrackKey::primary(repo, pr),
            scope: ReviewScope::Full,
            loop_id: None,
            head_sha,
            base_sha,
            base_ref_name: "main",
            max_rounds: 5,
            now,
            origin: None,
            facts: Default::default(),
        })
        .await
        .unwrap()
    else {
        panic!("expected admitted review job");
    };
    svc.store()
        .complete_job(JobCompletionUpdate {
            job_id: admitted.job_id.clone(),
            state: JobState::Completed,
            verdict: Some(ReviewVerdict::Approve),
            summary: Some("ok".into()),
            review_url: None,
            check_run_id: None,
            error_code: None,
            error_message: None,
            payload_json: None,
            updated_at: now,
            completed_at: Some(now),
            timing: Default::default(),
        })
        .await
        .unwrap();
    svc.store()
        .insert_round(ReviewRoundRecord {
            loop_id: admitted.loop_id,
            round: admitted.round,
            job_id: admitted.job_id,
            head_sha: head_sha.into(),
            base_sha: base_sha.into(),
            base_ref_name: "main".into(),
            merge_base_sha: base_sha.into(),
            verdict: ReviewVerdict::Approve,
            findings: vec![],
            review_url: None,
            session_id: None,
            created_at: now,
        })
        .await
        .unwrap();
}

pub(super) fn passed_performance_issue(number: u64, block_digest: &str) -> MeasureIssueDecision {
    MeasureIssueDecision {
        number,
        block_digest: block_digest.into(),
        obligations: vec![MeasureObligationDecision {
            id: "startup".into(),
            workload: "cli-startup".into(),
            input_class: "warm".into(),
            verdict: MeasureVerdictKind::Passed,
            reasons: vec![],
            ticket: Some("ticket-1".into()),
            workload_digest: Some("e".repeat(64)),
            budget: Some(MeasureDecisionBudget {
                statistic: "p95".into(),
                ceiling: 5.0,
                unit: "ms".into(),
                samples: 30,
                warmup: 3,
                load: "quiet".into(),
            }),
            parameter_set: Some(MeasureParameterSetRef {
                id: "default".into(),
                version: 1,
                digest: None,
            }),
            staging_grant: None,
            observed: Some(MeasureObservedStats {
                low: 3.5,
                high: Some(4.25),
                ok: 30,
                censored: 0,
                invalid: 0,
            }),
            improvement: Some(0.125),
        }],
    }
}

pub(super) fn performance_decision(
    (repo, pr, head): (&str, u64, &str),
    declaration_identity: &str,
    verdict: MeasureVerdictKind,
    issues: Vec<MeasureIssueDecision>,
) -> MeasurePerformanceDecision {
    MeasurePerformanceDecision {
        version: 1,
        repo: repo.into(),
        pr,
        head: head.into(),
        decided_at: "2023-11-14T22:13:20Z".into(),
        declaration_identity: declaration_identity.into(),
        verdict,
        issues,
    }
}

pub(super) fn performance_decision_summary(decision: &MeasurePerformanceDecision) -> String {
    format!(
        "{PERFORMANCE_DECISION_MARKER}{}",
        serde_json::to_string(decision).unwrap()
    )
}

#[tokio::test]
async fn merge_performance_zero_commit_scan_sha_anchored_and_base_comparison_gate() {
    let (repo, base_sha, head_sha) = create_pr_repo("acme", "app");
    let gh_mock = MockServer::start().await;
    let tmp = TempDir::new().unwrap();
    let new_head = "cccccccccccccccccccccccccccccccccccccccc";
    let declaration = "contract: 2\nareas: [core]\n";
    let decl_id = foreman_contract::sha256::sha256_hex(declaration.as_bytes());
    let digest_a = "2222222222222222222222222222222222222222222222222222222222222222";

    let live_head = Arc::new(Mutex::new(head_sha.clone()));
    let shown_head = Arc::clone(&live_head);
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with(move |_: &wiremock::Request| pull_evidence(&shown_head.lock().unwrap(), ""))
        .mount(&gh_mock)
        .await;
    mount_pull_context(
        &gh_mock,
        json!({ "data": { "repository": { "object": { "text": declaration } } } }),
    )
    .await;

    let summary = performance_decision_summary(&performance_decision(
        ("acme/app", 7, &head_sha),
        &decl_id,
        MeasureVerdictKind::Passed,
        vec![passed_performance_issue(101, digest_a)],
    ));

    Mock::given(method("GET"))
        .and(path(format!(
            "/repos/acme/app/commits/{head_sha}/check-runs"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "check_runs": [{
                "id": 5001, "name": "Performance evidence", "head_sha": head_sha,
                "status": "completed", "conclusion": "success", "app": { "id": 999 },
                "output": { "summary": summary }
            }]
        })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repos/acme/app/commits/{new_head}/check-runs"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "total_count": 0, "check_runs": [] })),
        )
        .expect(1)
        .mount(&gh_mock)
        .await;

    let clock = Arc::new(AtomicClock::new(1_700_000_000));
    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewer.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        ),
        Arc::new(StubBroker::with_openai()),
        Arc::new(ScriptedBackend(Arc::new(|_, _| unreachable!()))),
        clock.clone(),
    );
    seed_approved_round(
        &svc,
        ("acme/app", 7),
        &head_sha,
        &base_sha,
        clock.now_unix(),
    )
    .await;

    clock.advance(7_200);
    let call_plan = |sha: String, bsha: String, bref: &'static str, digest: &'static str| {
        let (svc, decl_id) = (Arc::clone(&svc), decl_id.clone());
        async move {
            let req = RpcRequest::new(
                "reviewer.merge_plan",
                json!({
                    "repo": "acme/app", "pr": 7, "head_sha": sha, "base_sha": bsha,
                    "base_ref_name": bref, "default_branch": "main",
                    "declaration_identity": decl_id,
                    "issues": [PerformanceIssueDeclaration {
                        number: 101, block_digest: Some(digest.into()),
                        has_bullet: true, block_unreadable: false,
                    }]
                }),
            );
            serde_json::from_value::<MergePlanResponse>(
                svc.handle_request(Some(PeerRole::Founder), req)
                    .await
                    .result()
                    .unwrap()
                    .clone(),
            )
            .unwrap()
        }
    };

    let p1 = call_plan(head_sha.clone(), base_sha.clone(), "main", digest_a).await;
    assert!(p1.arm, "expected arm=true past +2h: {:?}", p1.reasons);
    assert!(matches!(
        p1.performance,
        PerformanceGateOutcome::Allowed {
            verdict: PerformanceVerdict::Passed,
            ..
        }
    ));

    let disjoint_base = repo.commit_on_branch("main", "other.txt", b"other-v2\n", "disjoint");
    assert!(
        call_plan(head_sha.clone(), disjoint_base, "main", digest_a)
            .await
            .arm
    );

    let conflict_base =
        repo.commit_on_branch("main", "feature.txt", b"conflict-from-main\n", "conflict");
    let p_conflict = call_plan(head_sha.clone(), conflict_base, "main", digest_a).await;
    assert!(
        !p_conflict.arm
            && p_conflict
                .reasons
                .iter()
                .any(|r| r == "review-comparison-stale")
    );

    let p_bref = call_plan(head_sha.clone(), base_sha.clone(), "release/v2", digest_a).await;
    assert!(
        !p_bref.arm
            && p_bref
                .reasons
                .iter()
                .any(|r| r == "review-base-ref-changed")
    );

    *live_head.lock().unwrap() = new_head.into();
    let p_head = call_plan(new_head.into(), base_sha, "main", digest_a).await;
    assert!(
        !p_head.arm
            && p_head.performance
                == PerformanceGateOutcome::Blocked {
                    reasons: vec![PerformanceBlockReason::NoDecision],
                }
    );
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn per_job_cow_isolation_concurrent_prs_and_same_pr_serialization() {
    let (repo, initial_base_sha, pr_head_sha) = create_pr_repo("acme", "parallel");
    let gh_mock = MockServer::start().await;
    let tmp = TempDir::new().unwrap();
    mount_pull_context(&gh_mock, pull_context("t", "b", 0, json!([]))).await;

    for pr in [21, 22] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/parallel/pulls/{pr}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "head": { "sha": pr_head_sha, "ref": "feat/review" },
                "base": { "sha": initial_base_sha, "ref": "main" }
            })))
            .mount(&gh_mock)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/repos/acme/parallel/pulls/{pr}/reviews")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "html_url": "https://gh/r" })),
            )
            .expect(1)
            .mount(&gh_mock)
            .await;
    }
    let check_ids = AtomicUsize::new(77);
    Mock::given(method("POST"))
        .and(path("/repos/acme/parallel/check-runs"))
        .respond_with(move |_: &wiremock::Request| {
            let id = check_ids.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(201).set_body_json(json!({ "id": id }))
        })
        .mount(&gh_mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(r"^/repos/acme/parallel/check-runs/\d+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&gh_mock)
        .await;

    let barrier = Arc::new(Barrier::new(2));
    let seen_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let (b_c, p_c) = (Arc::clone(&barrier), Arc::clone(&seen_paths));
    let backend = Arc::new(ScriptedBackend(Arc::new(move |req, _| {
        let (ws, b, p) = (
            req.workspace_dir.clone(),
            Arc::clone(&b_c),
            Arc::clone(&p_c),
        );
        Box::pin(async move {
            assert_eq!(
                fs::read_to_string(ws.join("feature.txt")).unwrap(),
                "v2-from-pr\n"
            );
            p.lock().unwrap().push(ws);
            b.wait().await;
            Ok(reviewed(ReviewVerdict::Approve, "concurrent ok", vec![]))
        })
    })));

    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewer.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        ),
        Arc::new(StubBroker::with_openai()),
        backend,
        Arc::new(AtomicClock::new(1_700_000_000)),
    );

    let start_job = |pr: u64| {
        RpcRequest::new(
            "reviewer.review",
            json!({
                "repo": "acme/parallel", "pr": pr, "scope": "full",
                "head_sha": pr_head_sha, "base_sha": initial_base_sha, "base_ref_name": "main"
            }),
        )
    };
    let j1 = svc
        .handle_request(Some(PeerRole::Founder), start_job(21))
        .await
        .result()
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        svc.handle_request(Some(PeerRole::Founder), start_job(21))
            .await
            .error()
            .unwrap()
            .code,
        ERR_JOB_CONFLICT
    );

    let j2 = svc
        .handle_request(Some(PeerRole::Founder), start_job(22))
        .await
        .result()
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (w1, w2) = tokio::join!(
        svc.handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("reviewer.wait", json!({ "job_id": j1 }))
        ),
        svc.handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("reviewer.wait", json!({ "job_id": j2 }))
        ),
    );
    assert_eq!(w1.result().unwrap()["state"], "completed");
    assert_eq!(w2.result().unwrap()["state"], "completed");

    svc.workspaces().reaper().drain().await.unwrap();
    let paths = seen_paths.lock().unwrap().clone();
    assert_eq!(paths.len(), 2);
    assert_ne!(paths[0], paths[1]);
    assert!(!paths[0].exists() && !paths[1].exists());

    let foreman_reviewerd::AdmitOutcome::Admitted(orphan) = svc
        .store()
        .admit_review_job(ReviewAdmission {
            track: ReviewTrackKey::primary("acme/parallel", 99),
            scope: ReviewScope::Full,
            loop_id: None,
            head_sha: &pr_head_sha,
            base_sha: &initial_base_sha,
            base_ref_name: "main",
            max_rounds: 5,
            now: 100,
            origin: None,
            facts: Default::default(),
        })
        .await
        .unwrap()
    else {
        panic!("expected admitted orphan job");
    };
    svc.store()
        .mark_job_running(
            &orphan.job_id,
            (&pr_head_sha, &initial_base_sha, &initial_base_sha),
            100,
        )
        .await
        .unwrap();
    rusqlite::Connection::open(svc.config().db_path())
        .unwrap()
        .execute(
            "UPDATE review_jobs SET check_run_id = 90 WHERE job_id = ?1",
            [&orphan.job_id],
        )
        .unwrap();
    let orphan_dir = svc
        .workspaces()
        .workspaces_root()
        .join(format!("job-{}", orphan.job_id));
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("stale.txt"), b"leftover").unwrap();
    assert!(orphan_dir.exists());

    let recovered = svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(recovered, 1);
    let recovered_job = svc.store().get_job(&orphan.job_id).await.unwrap().unwrap();
    assert_eq!(recovered_job.state, JobState::Failed);
    assert_eq!(
        recovered_job.error_code.as_deref(),
        Some("daemon_restarted")
    );
    assert_eq!(recovered_job.check_run_id, Some(90));
    let requests = gh_mock.received_requests().await.unwrap();
    let check = requests
        .iter()
        .find(|r| {
            r.method.as_str() == "PATCH" && r.url.path() == "/repos/acme/parallel/check-runs/90"
        })
        .expect("restart recovery must complete the orphaned check")
        .body_json::<Value>()
        .unwrap();
    assert_eq!(check["status"], "completed");
    assert_eq!(check["conclusion"], "failure");
    assert!(
        check["output"]["summary"]
            .as_str()
            .unwrap()
            .contains("daemon_restarted")
    );
    svc.workspaces().reaper().drain().await.unwrap();
    assert!(
        !orphan_dir.exists(),
        "recover_orphaned_jobs must sweep orphaned job directories under workspaces_root"
    );

    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn unix_socket_peer_auth_strict_ping_override_and_visual_qa_rejection() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("auth.sock");
    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            sock.clone(),
            tmp.path().join("broker.sock"),
            Url::parse("https://api.github.com").unwrap(),
            Url::parse("https://github.com").unwrap(),
        ),
        Arc::new(StubBroker::with_openai()),
        Arc::new(ScriptedBackend(Arc::new(|_, _| unreachable!()))),
        Arc::new(AtomicClock::new(1_700_000_000)),
    );
    let auth = Arc::new(SwitchPeerAuth::new(UID_LANE_PRIMARY));
    let server = ReviewerServer::bind(&sock, Arc::clone(&svc), auth.clone(), 0o600).unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let srv_task = tokio::spawn(async move { server.serve(stop_rx).await });

    for ok_uid in [UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_FOUNDER] {
        assert!(
            rpc_call_as(&auth, ok_uid, &sock, "reviewer.ping", Value::Null)
                .await
                .is_ok()
        );
    }
    for denied_uid in [
        UID_BROKER,
        UID_RELAY,
        UID_REVIEWER,
        UID_QA,
        UID_DIAGNOSTIC,
        UID_UNKNOWN,
    ] {
        expect_connection_refused_as(&auth, denied_uid, &sock, "reviewer.ping", Value::Null).await;
    }

    auth.set_uid(UID_LANE_PRIMARY);
    let mut bad_cases: Vec<(&str, Value, &str)> = vec![
        ("reviewer.ping", json!({ "extra": 1 }), ERR_INVALID_PARAMS),
        (
            "reviewer.ping",
            json!({ "reviewer_model": "x" }),
            ERR_FORBIDDEN_OVERRIDE,
        ),
        (
            "reviewer.review",
            json!({ "repo": "acme/app", "pr": 1, "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "base_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "base_ref_name": "main", "failed_check": "  Visual   QA " }),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.review",
            json!({ "repo": "acme/app", "pr": 1, "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "base_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "base_ref_name": "main", "prompt_path": "/etc/passwd" }),
            ERR_INVALID_PARAMS,
        ),
    ];
    for field in [
        "reviewer_model",
        "reviewer_effort",
        "post_as",
        "app_id",
        "private_key_path",
    ] {
        let mut body = json!({
            "repo": "acme/app", "pr": 1,
            "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "base_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "base_ref_name": "main"
        });
        body.as_object_mut()
            .unwrap()
            .insert(field.into(), json!("x"));
        bad_cases.push(("reviewer.review", body, ERR_FORBIDDEN_OVERRIDE));
    }
    bad_cases.push((
        "reviewer.restart",
        json!({}),
        foreman_reviewerd::rpc::ERR_FORBIDDEN,
    ));
    for (op, params, expected_code) in bad_cases {
        assert_eq!(
            rpc_call(&sock, op, params).await.error().unwrap().code,
            expected_code
        );
    }
    for (uid, params, expected_code) in [
        (
            UID_LANE_ROUTED,
            json!({}),
            foreman_reviewerd::rpc::ERR_FORBIDDEN,
        ),
        (UID_FOUNDER, json!({ "force": true }), ERR_INVALID_PARAMS),
    ] {
        let response = rpc_call_as(&auth, uid, &sock, "reviewer.restart", params).await;
        assert_eq!(response.error().unwrap().code, expected_code);
        let ping = rpc_call(&sock, "reviewer.ping", Value::Null).await;
        let ping = ping.result().unwrap();
        assert_eq!(ping["pid"], std::process::id());
        assert_eq!(ping["restart_supported"], true);
    }
    let ack = rpc_call(&sock, "reviewer.restart", Value::Null).await;
    assert_eq!(
        ack.result().unwrap(),
        &json!({"ok": true, "pid": std::process::id()})
    );
    srv_task.await.unwrap().unwrap();
    assert!(!sock.exists());
    let review = json!({
        "repo": "acme/app", "pr": 1, "head_sha": "a".repeat(40), "base_sha": "b".repeat(40),
        "base_ref_name": "main"
    });
    let late = svc
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("reviewer.review", review),
        )
        .await;
    assert_eq!(late.error().unwrap().code, "shutting_down");
    drop(stop_tx);
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn unix_socket_e2e_full_lifecycle_wait_timeout_discuss_stale_and_cancel() {
    let (repo, initial_base_sha, pr_head_sha) = create_pr_repo("acme", "e2e");
    let gh_mock = MockServer::start().await;
    let tmp = TempDir::new().unwrap();

    let broker_sock = tmp.path().join("broker.sock");
    let (broker_listener, _broker_cleanup) =
        bind_unix_socket(&broker_sock, 0o600, None, Some(0o755))
            .unwrap()
            .into_tokio_listener()
            .unwrap();
    let (b_stop_tx, mut b_stop_rx) = watch::channel(false);
    let broker_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = b_stop_rx.changed() => break,
                res = broker_listener.accept() => {
                    let Ok((mut s, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut fr = FrameReader::new();
                        while let Ok(Some(req)) = fr.read_json_frame::<RpcRequest, _>(&mut s, BROKER_MAX_FRAME_BYTES).await {
                            let resp = match req.op() {
                                Some("broker.ping") => RpcResponse::ok(req.id, json!({"status":"ok","generation":Uuid::new_v4(),"role":"reviewer"})),
                                Some("broker.reviewer_token") => RpcResponse::ok(req.id, json!({"token":"ghs_e2e","expires_at":"2030-01-01T00:00:00Z","cached":true})),
                                Some("broker.reviewer_credential") => RpcResponse::ok(req.id, json!({"env":{"OPENAI_API_KEY":"sk-e2e"}})),
                                _ => RpcResponse::err(req.id, foreman_protocol::RpcError::new("unknown_op","unknown")),
                            };
                            if write_json_frame(&mut s, &resp, BROKER_MAX_FRAME_BYTES).await.is_err() { break; }
                        }
                    });
                }
            }
        }
    });

    let broker_client = Arc::new(UnixReviewerBrokerClient::new(&broker_sock));
    assert_eq!(broker_client.ping().await.unwrap().status, "ok");

    let pr_state = Arc::new(Mutex::new((pr_head_sha.clone(), initial_base_sha.clone())));
    let pr_resp = Arc::clone(&pr_state);
    Mock::given(method("GET"))
        .and(path("/repos/acme/e2e/pulls/42"))
        .respond_with(move |_: &wiremock::Request| {
            let (head, base) = pr_resp.lock().unwrap().clone();
            ResponseTemplate::new(200).set_body_json(json!({
                "head": { "sha": head, "ref": "feat/review" },
                "base": { "sha": base, "ref": "main" }
            }))
        })
        .mount(&gh_mock)
        .await;
    let (compare_calls, pr_push) = (AtomicUsize::new(0), Arc::clone(&pr_state));
    Mock::given(method("GET"))
        .and(path(format!(
            "/repos/acme/e2e/compare/{initial_base_sha}...{pr_head_sha}"
        )))
        .respond_with(move |_: &wiremock::Request| {
            if compare_calls.fetch_add(1, Ordering::SeqCst) == 1 {
                pr_push.lock().unwrap().0 = "dddddddddddddddddddddddddddddddddddddddd".into();
            }
            ResponseTemplate::new(200).set_body_json(json!({ "files": [
                { "filename": "logo.png" },
                {
                    "filename": "feature.txt",
                    "patch": "@@ -6,2 +6,3 @@ fn context()\n keep\n-old\n+v2-from-pr\n+added\n\\ No newline at end of file"
                }
            ]}))
        })
        .expect(2)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/e2e/pulls/42/reviews"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "html_url": "https://gh/pr42#r1" })),
        )
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/e2e/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 888 })))
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/e2e/check-runs/888"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(5)
        .mount(&gh_mock)
        .await;

    mount_pull_context(
        &gh_mock,
        pull_context(
            "Change the feature",
            "Closes #7",
            1,
            json!([{
                "number": 7, "title": "Feature needs v2", "body": "## Goal\nOnly the first source",
                "repository": { "nameWithOwner": "acme/e2e" },
                "parent": null,
                "userContentEdits": { "nodes": [
                    { "diff": "## Goal\nOnly the first source", "editedAt": "2026-02-01T00:00:00Z" },
                    { "diff": "## Goal\nEvery source", "editedAt": "2026-01-01T00:00:00Z" }
                ] }
            }]),
        ),
    )
    .await;

    let disjoint_sha =
        repo.commit_on_branch("main", "other.txt", b"disjoint-mid-review\n", "disjoint");
    let first_prompt = Arc::new(Mutex::new(None));
    let prompt_h = Arc::clone(&first_prompt);
    let call_num = Arc::new(AtomicUsize::new(0));
    let cancel_started = Arc::new(Notify::new());
    let (ps_h, dj_h, cs_h, cn_h) = (
        Arc::clone(&pr_state),
        disjoint_sha.clone(),
        Arc::clone(&cancel_started),
        Arc::clone(&call_num),
    );
    let backend = Arc::new(ScriptedBackend(Arc::new(move |req, mut cancel_rx| {
        let (idx, ps, dj, cs, kind) = (
            cn_h.fetch_add(1, Ordering::SeqCst),
            Arc::clone(&ps_h),
            dj_h.clone(),
            Arc::clone(&cs_h),
            req.kind,
        );
        prompt_h.lock().unwrap().get_or_insert(req.prompt.clone());
        Box::pin(async move {
            match idx {
                0 => {
                    ps.lock().unwrap().1 = dj;
                    let findings = vec![
                        ReviewFinding {
                            id: "the model's own".into(),
                            category: FindingCategory::Divergence,
                            severity: FindingSeverity::High,
                            path: Some("feature.txt".into()),
                            line: Some(8),
                            title: "Clarify".into(),
                            body: "Clarify v2".into(),
                            previous: None,
                        },
                        ReviewFinding {
                            id: String::new(),
                            category: FindingCategory::Defect,
                            severity: FindingSeverity::Low,
                            path: Some("feature.txt".into()),
                            line: Some(9),
                            title: "Outside the diff".into(),
                            body: "Below the hunk".into(),
                            previous: None,
                        },
                        ReviewFinding {
                            id: String::new(),
                            category: FindingCategory::Defect,
                            severity: FindingSeverity::Medium,
                            path: None,
                            line: None,
                            title: "Oversized".into(),
                            body: "x".repeat(70_000),
                            previous: None,
                        },
                        ReviewFinding {
                            id: String::new(),
                            category: FindingCategory::Defect,
                            severity: FindingSeverity::High,
                            path: Some("a` @team `\n.rs".into()),
                            line: Some(1),
                            title: "After the oversized one".into(),
                            body: "Still listed".into(),
                            previous: None,
                        },
                    ];
                    let summary = "\u{1F6A8}".repeat(20_000);
                    Ok(ReviewBackendOutput {
                        session_id: Some("sess-1".into()),
                        ..reviewed(ReviewVerdict::Approve, &summary, findings)
                    })
                }
                1 => {
                    assert_eq!(kind, Question::Discussion);
                    Ok(discussed(
                        FindingDisposition::Withdrawn,
                        "Withdrawing 1.1",
                        "sess-1",
                    ))
                }
                2 => Ok(reviewed(
                    ReviewVerdict::Approve,
                    "stale",
                    vec![ReviewFinding {
                        id: String::new(),
                        category: FindingCategory::Defect,
                        severity: FindingSeverity::Medium,
                        path: Some("feature.txt".into()),
                        line: Some(8),
                        title: "Stale".into(),
                        body: "Must not post".into(),
                        previous: None,
                    }],
                )),
                _ => {
                    cs.notify_one();
                    let _ = cancel_rx.wait_for(|c| c.is_some()).await;
                    Err(BackendError::Cancelled)
                }
            }
        })
    })));

    let sock = tmp.path().join("reviewer.sock");
    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            sock.clone(),
            broker_sock.clone(),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        ),
        broker_client,
        backend,
        Arc::new(AtomicClock::new(1_700_000_000)),
    );
    let server = ReviewerServer::bind(
        &sock,
        Arc::clone(&svc),
        Arc::new(SwitchPeerAuth::new(UID_FOUNDER)),
        0o600,
    )
    .unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let srv_task = tokio::spawn(async move { server.serve(stop_rx).await });

    let rev = rpc_ok(
        &sock,
        "reviewer.review",
        json!({
            "repo": "acme/e2e", "pr": 42, "scope": "full",
            "head_sha": pr_head_sha, "base_sha": initial_base_sha, "base_ref_name": "main",
            "notes": "caller notes", "context_text": "caller context", "failed_check": "caller check"
        }),
    )
    .await;
    let job_id = rev["job_id"].as_str().unwrap().to_owned();
    let loop_id = rev["loop_id"].as_str().unwrap().to_owned();

    let waited = rpc_ok(&sock, "reviewer.wait", json!({ "job_id": job_id })).await;
    assert_eq!(waited["state"], "completed");
    assert_eq!(waited["verdict"], "request_changes");
    assert_eq!(waited["check_run_id"], 888);
    assert_eq!(
        rpc_ok(&sock, "reviewer.status", json!({ "job_id": job_id })).await["state"],
        "completed"
    );
    assert_eq!(
        rpc_ok(&sock, "reviewer.result", json!({ "job_id": job_id })).await["findings"][0]["id"],
        "1.1"
    );

    let posted = gh_mock.received_requests().await.unwrap();
    let posted = |path: &str| {
        let request = posted.iter().find(|r| r.url.path() == path).unwrap();
        request.body_json::<Value>().unwrap()
    };
    let check = posted("/repos/acme/e2e/check-runs/888");
    assert_eq!(check["status"], "completed");
    assert_eq!(check["conclusion"], "action_required");
    assert!(check["output"]["summary"].as_str().unwrap().len() <= 65_000);
    let review = posted("/repos/acme/e2e/pulls/42/reviews");
    assert_eq!(review["event"], "REQUEST_CHANGES");
    assert_eq!(
        review["comments"],
        json!([{
            "path": "feature.txt",
            "line": 8,
            "side": "RIGHT",
            "body": "<!-- pair-finding:1.1 -->\n**high: Divergence from filed intent: Clarify**\n\nClarify v2"
        }])
    );
    let body = review["body"].as_str().unwrap();
    assert!(!body.contains("1.1") && !body.contains("[1."));
    let (blocking, advisories) = body
        .split_once("\n\n### Advisories (non-blocking)\n\n")
        .unwrap();
    assert!(advisories.starts_with("- **low** (`feature.txt:9`): Outside the diff\n\n"));
    assert!(!blocking.contains("**low**") && !advisories.contains("**high**"));
    assert!(body.contains("- **medium**: Oversized"));
    assert!(
        body.contains("- **high** (`a? @team ??.rs:1`): After the oversized one\n\n  Still listed")
    );
    assert!(body.len() <= 65_000);
    let mode = "\n\nReview mode: single (configured, 2 changed lines).\n\nContext included: ";
    assert!(body.contains(mode));
    let footer = "\n\nReview performed by GPT-6.2-Sol, effort high\n\n<!-- pair-review-loop:v1 ";
    assert!(body.contains(footer));

    let prompt = first_prompt.lock().unwrap().take().unwrap();
    let rubric = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/pair/skills/review-rubric.md"
    );
    assert!(prompt.starts_with(&fs::read_to_string(rubric).unwrap()));
    let context: Value = serde_json::from_str(block(&prompt, "PR and linked issues")).unwrap();
    assert_eq!(context["title"], "Change the feature");
    assert_eq!(context["description"], "Closes #7");
    let issue = &context["linked_issues"][0];
    assert_eq!(issue["issue"], "#7");
    assert_eq!(issue["title"], "Feature needs v2");
    assert_eq!(issue["current_body"], "## Goal\nOnly the first source");
    assert_eq!(issue["filed"]["sections"]["goal"], "Every source");
    for (name, text) in [
        ("notes from the requester", "caller notes"),
        ("context from the requester", "caller context"),
        ("failed check", "caller check"),
        ("diff", "+v2-from-pr"),
    ] {
        assert!(block(&prompt, name).contains(text), "{name}");
        assert_eq!(prompt.matches(text).count(), 1, "{name}");
    }

    assert_eq!(
        rpc_ok(
            &sock,
            "reviewer.respond",
            json!({
                "repo": "acme/e2e", "pr": 42, "loop_id": loop_id, "round": 1,
                "finding_id": "1.1", "response": "intentional", "disposition": "discuss"
            }),
        )
        .await["recorded"],
        true
    );
    let disc_id = rpc_ok(
        &sock,
        "reviewer.discuss",
        json!({
            "repo": "acme/e2e", "pr": 42, "loop_id": loop_id, "round": 1,
            "finding_id": "1.1", "message": "confirm resolved?"
        }),
    )
    .await["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        rpc_ok(&sock, "reviewer.wait", json!({ "job_id": disc_id })).await["state"],
        "completed"
    );

    let stale_id = rpc_ok(
        &sock,
        "reviewer.review",
        json!({
            "repo": "acme/e2e", "pr": 42, "scope": "follow_up", "loop_id": loop_id,
            "head_sha": pr_head_sha, "base_sha": disjoint_sha, "base_ref_name": "main"
        }),
    )
    .await["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        rpc_call(&sock, "reviewer.wait", json!({ "job_id": stale_id }))
            .await
            .error()
            .unwrap()
            .code,
        ERR_STALE_PR
    );
    let stale = rpc_ok(&sock, "reviewer.result", json!({ "job_id": stale_id })).await;
    assert_eq!(stale["check_run_id"], 888);

    pr_state.lock().unwrap().0 = pr_head_sha.clone();
    let c_job = rpc_ok(
        &sock,
        "reviewer.review",
        json!({
            "repo": "acme/e2e", "pr": 42, "scope": "new_loop",
            "head_sha": pr_head_sha, "base_sha": disjoint_sha, "base_ref_name": "main"
        }),
    )
    .await["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    cancel_started.notified().await;

    assert_eq!(
        rpc_call(
            &sock,
            "reviewer.wait",
            json!({ "job_id": c_job, "timeout_ms": 1 }),
        )
        .await
        .error()
        .unwrap()
        .code,
        ERR_TIMEOUT
    );

    let wait_sock = sock.clone();
    let c_job_clone = c_job.clone();
    let wait_task = tokio::spawn(async move {
        rpc_call(
            &wait_sock,
            "reviewer.wait",
            json!({ "job_id": c_job_clone }),
        )
        .await
    });
    let cancel_resp = rpc_ok(
        &sock,
        "reviewer.cancel",
        json!({ "job_id": c_job, "reason": "superseded by new commit" }),
    )
    .await;
    assert_eq!(cancel_resp["cancelled"], true);
    assert_eq!(cancel_resp["state"], "cancelled");

    let wait_done = wait_task.await.unwrap();
    assert_eq!(wait_done.result().unwrap()["state"], "cancelled");
    assert_eq!(
        wait_done.result().unwrap()["error_message"],
        "superseded by new commit"
    );
    assert_eq!(wait_done.result().unwrap()["check_run_id"], 888);
    let requests = gh_mock.received_requests().await.unwrap();
    let updates: Vec<_> = requests
        .iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .map(|r| r.body_json::<Value>().unwrap())
        .collect();
    for (index, message) in [(2, "head moved"), (4, "superseded by new commit")] {
        assert_eq!(updates[index - 1]["status"], "in_progress");
        assert_eq!(updates[index]["status"], "completed");
        assert_eq!(updates[index]["conclusion"], "failure");
        let summary = updates[index]["output"]["summary"].as_str().unwrap();
        assert!(summary.contains(message), "{summary}");
    }

    let _ = stop_tx.send(true);
    srv_task.await.unwrap().unwrap();
    assert!(!sock.exists());
    let _ = b_stop_tx.send(true);
    let _ = broker_task.await;
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn merge_plan_fails_closed_when_performance_check_runs_pagination_truncates() {
    let (repo, base_sha, head_sha) = create_pr_repo("acme", "app");
    let gh_mock = MockServer::start().await;
    let check_path = format!("/repos/acme/app/commits/{head_sha}/check-runs");
    let full_page: Vec<Value> = (1..=100)
        .map(|i| {
            json!({
                "id": i,
                "name": "Performance evidence",
                "head_sha": head_sha,
                "status": "completed",
                "conclusion": "neutral",
                "app": { "id": 999999 },
                "output": { "summary": "" }
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(check_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "check_runs": full_page })))
        .expect(5)
        .mount(&gh_mock)
        .await;

    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(AtomicClock::new(1_700_000_000));
    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewerd.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        ),
        Arc::new(StubBroker::with_openai()),
        Arc::new(ScriptedBackend(Arc::new(|_, _| unreachable!()))),
        clock.clone(),
    );
    seed_approved_round(
        &svc,
        ("acme/app", 7),
        &head_sha,
        &base_sha,
        clock.now_unix(),
    )
    .await;

    let resp = svc
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new(
                "reviewer.merge_plan",
                json!({
                    "repo": "acme/app",
                    "pr": 7,
                    "head_sha": head_sha,
                    "base_sha": base_sha,
                    "base_ref_name": "main",
                    "default_branch": "main",
                    "declaration_identity": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "issues": [PerformanceIssueDeclaration {
                        number: 101,
                        block_digest: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
                        has_bullet: true,
                        block_unreadable: false,
                    }]
                }),
            ),
        )
        .await;
    let err = resp
        .error()
        .expect("truncated performance check-run pagination must fail closed");
    assert_eq!(err.code, ERR_GITHUB_ERROR);
    assert!(
        err.message.contains("exceeded"),
        "expected truncation detail, got: {}",
        err.message
    );
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn github_failures_stop_a_review_before_it_posts_and_degrade_what_is_optional() {
    let (repo, base_sha, head_sha) = create_pr_repo("acme", "degraded");
    let gh_mock = MockServer::start().await;
    let tmp = TempDir::new().unwrap();
    let linked = json!([null, {
        "number": 7, "title": "t", "body": "## Goal\nReadable",
        "repository": { "nameWithOwner": "acme/degraded" },
        "parent": null, "userContentEdits": { "nodes": [] }
    }]);
    for (kind, times) in [("INTERNAL", 1), ("FORBIDDEN", u64::MAX)] {
        let mut answer = pull_context("t", "b", 2, linked.clone());
        answer["errors"] = json!([{
            "type": kind, "message": "m",
            "path": ["repository", "pullRequest", "closingIssuesReferences", "nodes", 0]
        }]);
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .up_to_n_times(times)
            .mount(&gh_mock)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/degraded/pulls/5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": { "sha": head_sha, "ref": "feat/review" },
            "base": { "sha": base_sha, "ref": "main" }
        })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repos/acme/degraded/compare/{base_sha}...{head_sha}"
        )))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "gone" })))
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/degraded/pulls/5/reviews"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "html_url": "https://gh/pr5#r1" })),
        )
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/degraded/check-runs"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({ "message": "refused" })))
        .mount(&gh_mock)
        .await;

    let last_prompt = Arc::new(Mutex::new(String::new()));
    let prompt_h = Arc::clone(&last_prompt);
    let svc = build_service_with_config(
        test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewer.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        ),
        Arc::new(StubBroker::with_openai()),
        Arc::new(ScriptedBackend(Arc::new(move |req, _| {
            *prompt_h.lock().unwrap() = req.prompt.clone();
            Box::pin(async {
                Ok(reviewed(
                    ReviewVerdict::RequestChanges,
                    "One finding",
                    vec![ReviewFinding {
                        id: String::new(),
                        category: FindingCategory::Defect,
                        severity: FindingSeverity::High,
                        path: Some("feature.txt".into()),
                        line: Some(1),
                        title: "Clarify".into(),
                        body: "Clarify v2".into(),
                        previous: None,
                    }],
                ))
            })
        }))),
        Arc::new(AtomicClock::new(1_700_000_000)),
    );
    let review = async || {
        let params = json!({
            "repo": "acme/degraded", "pr": 5, "scope": "full",
            "head_sha": head_sha, "base_sha": base_sha, "base_ref_name": "main"
        });
        let call = async |op: &str, params| {
            let request = RpcRequest::new(op, params);
            let response = svc.handle_request(Some(PeerRole::Founder), request);
            response.await.result().unwrap().clone()
        };
        let job = call("reviewer.review", params).await;
        call("reviewer.wait", json!({ "job_id": job["job_id"] })).await
    };
    let failed = review().await;
    assert_eq!(failed["error_code"], "github_error");
    assert_eq!(failed["review_url"], Value::Null);

    let done = review().await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["check_run_id"], Value::Null);
    assert_eq!(done["review_url"], "https://gh/pr5#r1");

    let review = gh_mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.url.path().ends_with("/reviews"))
        .unwrap()
        .body_json::<Value>()
        .unwrap();
    assert_eq!(review["comments"], json!([]));
    assert!(
        review["body"]
            .as_str()
            .unwrap()
            .contains("- **high** (`feature.txt:1`): Clarify")
    );
    let prompt = last_prompt.lock().unwrap().clone();
    let context: Value = serde_json::from_str(block(&prompt, "PR and linked issues")).unwrap();
    assert_eq!(context["linked_issues"][0]["issue"], "#7");
    assert_eq!(context["unreadable_linked_issues"], 1);
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn unix_socket_e2e_agy_review_and_discuss_conversation_resume() {
    let (repo, initial_base_sha, pr_head_sha) = create_pr_repo("acme", "agy-e2e");
    let gh_mock = MockServer::start().await;
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();

    let reviewer_home = tmp.path().join("reviewer-home");
    fs::create_dir(&reviewer_home).unwrap();
    fs::set_permissions(&reviewer_home, fs::Permissions::from_mode(0o700)).unwrap();
    let log_dir = tmp.path().join("agy-calls");
    fs::create_dir(&log_dir).unwrap();
    let counter_file = tmp.path().join("call-count");
    fs::write(&counter_file, "0").unwrap();

    let fake_agy = tmp.path().join("fake-agy.sh");
    let script = format!(
        r#"#!/bin/sh
set -eu
count=$(cat "{counter}")
count=$((count + 1))
printf '%s' "$count" > "{counter}"
printf '%s\n' "$@" > "{logs}/args-$count.txt"
cat > "{logs}/stdin-$count.json"
if [ "$count" -eq 1 ]; then
  printf '{{"event":"init","conversation_id":"agy-conv-e2e-1"}}\n'
  printf '{{"event":"result","result":{{"conversation_id":"agy-conv-e2e-1","status":"SUCCESS","structured_output":{{"verdict":"request_changes","summary":"Needs clarification","findings":[{{"severity":"high","category":"defect","path":"feature.txt","line":1,"title":"Clarify","body":"Clarify v2 change","previous":null}}],"resolutions":[]}} }}}}\n'
else
  printf '{{"event":"init","conversation_id":"agy-conv-e2e-1"}}\n'
  printf '{{"event":"result","result":{{"conversation_id":"agy-conv-e2e-1","status":"SUCCESS","structured_output":{{"disposition":"withdrawn","reply":"Withdrawn after explanation"}} }}}}\n'
fi
"#,
        counter = counter_file.display(),
        logs = log_dir.display(),
    );
    fs::write(&fake_agy, script).unwrap();
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

    mount_pull_context(&gh_mock, pull_context("t", "b", 0, json!([]))).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/agy-e2e/pulls/9"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": { "sha": pr_head_sha, "ref": "feat/review" },
            "base": { "sha": initial_base_sha, "ref": "main" }
        })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/agy-e2e/pulls/9/reviews"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "html_url": "https://gh/pr9#r1" })),
        )
        .expect(2)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/agy-e2e/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 909 })))
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/agy-e2e/check-runs/909"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&gh_mock)
        .await;

    fs::write(
        reviewer_home.join("roles.json"),
        reviewer_roles("gemini-4-neon", "xhigh"),
    )
    .unwrap();
    let sock = tmp.path().join("reviewer-agy.sock");
    let cfg = ReviewerConfig {
        secondary_panel: Vec::new(),
        workflow_panel: Vec::new(),
        command_backend: HarnessKind::Agy,
        leftover_role_keys: Vec::new(),
        roles_path: reviewer_home.join("roles.json"),
        roles_owner_uid: foreman_ipc::current_euid(),
        max_rounds: 5,
        max_exchanges: 3,
        pr_job_allowance: None,
        pr_track_job_allowance: None,
        oscillation_hand_back_heads: None,
        bloat_hand_back_lines: None,
        max_concurrent_per_repo: 2,
        max_concurrent_total: 4,
        max_concurrent_sessions: 4,
        socket_path: sock.clone(),
        broker_socket_path: tmp.path().join("unused-broker.sock"),
        expected_broker_uid: None,
        api_base_url: Url::parse(&gh_mock.uri()).unwrap(),
        git_base_url: repo.git_base_url.clone(),
        state_dir: tmp.path().join("state"),
        reviewer_home,
        uid_map: test_uid_role_map(),
        performance_app_id: Some(999),
        backend_timeout_secs: 30,
        backend_command: Some(fake_agy),
        review_mode: ReviewMode::Single,
        split_min_lines: None,
        auto_split_risk_floors: true,
    }
    .validate()
    .unwrap();
    let svc = build_service_with_config(
        cfg,
        Arc::new(StubBroker::empty()),
        Arc::new(OsReviewBackend::new(Duration::from_millis(200))),
        Arc::new(AtomicClock::new(1_700_000_000)),
    );
    let server = ReviewerServer::bind(
        &sock,
        Arc::clone(&svc),
        Arc::new(SwitchPeerAuth::new(UID_FOUNDER)),
        0o600,
    )
    .unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let srv_task = tokio::spawn(async move { server.serve(stop_rx).await });

    let ping = rpc_ok(&sock, "reviewer.ping", Value::Null).await;
    assert_eq!(ping["backend"], "agy");
    assert_eq!(ping["model"], "gemini-4-neon");
    assert_eq!(ping["effort"], "xhigh");

    let rev = rpc_ok(
        &sock,
        "reviewer.review",
        json!({
            "repo": "acme/agy-e2e", "pr": 9, "scope": "full",
            "head_sha": pr_head_sha, "base_sha": initial_base_sha, "base_ref_name": "main"
        }),
    )
    .await;
    let job_id = rev["job_id"].as_str().unwrap().to_owned();
    let loop_id = rev["loop_id"].as_str().unwrap().to_owned();
    let waited = rpc_ok(
        &sock,
        "reviewer.wait",
        json!({ "job_id": job_id, "timeout_ms": 10_000 }),
    )
    .await;
    assert_eq!(waited["state"], "completed");
    assert_eq!(waited["verdict"], "request_changes");

    let persisted_round = svc
        .store()
        .latest_round_for_head(ReviewTrackKey::primary("acme/agy-e2e", 9), &pr_head_sha)
        .await
        .unwrap()
        .expect("expected persisted review round");
    assert_eq!(
        persisted_round.session_id.as_deref(),
        Some("agy-conv-e2e-1")
    );

    let args1_lines: Vec<String> = fs::read_to_string(log_dir.join("args-1.txt"))
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert!(!args1_lines.iter().any(|a| a == "--conversation"));
    let s1_idx = args1_lines.iter().position(|a| a == "--settings").unwrap();
    let s1: Value = serde_json::from_str(&args1_lines[s1_idx + 1]).unwrap();
    let canon_reviewer_home = fs::canonicalize(svc.config().reviewer_home.as_path()).unwrap();
    assert!(
        s1["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| {
                v.as_str()
                    == Some(&format!(
                        "read_file({}/.gemini)",
                        canon_reviewer_home.display()
                    ))
            })
    );
    let stdin1: Value = serde_json::from_str(
        fs::read_to_string(log_dir.join("stdin-1.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(stdin1["event"], "user");
    assert!(
        stdin1["message"]["content"]
            .as_str()
            .unwrap()
            .contains("+v2-from-pr")
    );

    let disc = rpc_ok(
        &sock,
        "reviewer.discuss",
        json!({
            "repo": "acme/agy-e2e", "pr": 9, "loop_id": loop_id,
            "round": 1, "finding_id": "1.1", "message": "v2-from-pr is intentional"
        }),
    )
    .await;
    let d_job = disc["job_id"].as_str().unwrap().to_owned();
    let d_wait = rpc_ok(
        &sock,
        "reviewer.wait",
        json!({ "job_id": d_job, "timeout_ms": 10_000 }),
    )
    .await;
    assert_eq!(d_wait["state"], "completed");
    assert_eq!(d_wait["verdict"], "approve");
    assert_eq!(
        d_wait["resolutions"],
        json!([{
            "finding": "1.1", "disposition": "withdrawn", "reply": "Withdrawn after explanation"
        }])
    );
    assert_eq!(d_wait["summary"], "Withdrawn after explanation");

    let history = svc
        .store()
        .loop_history(ReviewTrackKey::primary("acme/agy-e2e", 9), &loop_id)
        .await
        .unwrap();
    let turns = &history.rounds[0].turns;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].body, "Withdrawn after explanation");
    assert_eq!(turns[1].disposition, Some(FindingDisposition::Withdrawn));

    let args2_lines: Vec<String> = fs::read_to_string(log_dir.join("args-2.txt"))
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    for pair in [
        ["--conversation", "agy-conv-e2e-1"],
        [
            "--json-schema",
            review_output_json_schema(Question::Discussion),
        ],
    ] {
        assert!(
            args2_lines.windows(2).any(|w| w == pair),
            "expected {pair:?} in discuss args: {args2_lines:?}"
        );
    }
    let stdin2: Value = serde_json::from_str(
        fs::read_to_string(log_dir.join("stdin-2.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(stdin2["event"], "user");
    assert!(
        stdin2["message"]["content"]
            .as_str()
            .unwrap()
            .contains("v2-from-pr is intentional")
    );

    let _ = stop_tx.send(true);
    srv_task.await.unwrap().unwrap();
    svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_withheld_pr_is_read_again_without_its_linked_issues() {
    let withheld = json!({ "data": { "repository": { "pullRequest": {
        "title": "t", "body": "b", "closingIssuesReferences": null
    } } } });
    let refusal = json!([{
        "type": "FORBIDDEN", "message": "m",
        "path": ["repository", "pullRequest", "closingIssuesReferences"]
    }]);
    let with_refusal = |mut answer: Value| {
        answer["errors"] = refusal.clone();
        answer
    };
    for (name, first, unreadable) in [
        ("no data", with_refusal(json!({ "data": null })), Some(2)),
        ("no list", with_refusal(withheld.clone()), Some(2)),
        ("no list and no error", withheld.clone(), None),
    ] {
        let gh_mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first))
            .up_to_n_times(1)
            .mount(&gh_mock)
            .await;
        mount_pull_context(&gh_mock, pull_context("t", "b", 2, Value::Null)).await;
        let github = GitHubClient::builder()
            .api_base_url(gh_mock.uri())
            .build()
            .unwrap();
        let token = SecretString::from("ghs_test".to_owned());
        let context = ReviewContext::fetch(&github, &token, "acme/app", 5).await;
        let read = context.ok().map(|context| {
            let shown: Value = serde_json::from_str(&context.render()).unwrap();
            shown["unreadable_linked_issues"].as_u64().unwrap()
        });
        assert_eq!(read, unreadable, "{name}");
    }
}

struct BackendCall {
    job_id: String,
    profile: (HarnessKind, String, ReviewerEffort),
    backend_command: Option<PathBuf>,
    workspace: PathBuf,
    /// The session that the call resumed.
    session: Option<String>,
    prompt: String,
    cancel: watch::Receiver<Option<String>>,
}

/// The real service over a real repository, with scripted model answers.
struct LoopHarness {
    repo: TestGitRepo,
    svc: Arc<ReviewerService>,
    gh_mock: MockServer,
    /// The PR's head and base on GitHub.
    pull: Arc<Mutex<(String, String)>>,
    base_ref: Arc<Mutex<&'static str>>,
    /// Answers to the next reads of the PR, before `pull` applies again.
    next_pulls: Arc<Mutex<VecDeque<(String, String)>>>,
    answers: Arc<Mutex<VecDeque<Result<ReviewBackendOutput, BackendError>>>>,
    /// Answers for the sessions of a split review, by the suffix of their job ID.
    roles: Arc<Mutex<HashMap<&'static str, Result<ReviewBackendOutput, BackendError>>>>,
    labels: Arc<Mutex<Vec<&'static str>>>,
    calls: Arc<Mutex<Vec<BackendCall>>>,
    clock: Arc<AtomicClock>,
    _tmp: TempDir,
}

impl LoopHarness {
    async fn start() -> Self {
        Self::with_repo(create_pr_repo("acme", "loop")).await
    }

    async fn with_repo(repo: (TestGitRepo, String, String)) -> Self {
        Self::configured(repo, |_| {}).await
    }

    async fn configured(
        repo: (TestGitRepo, String, String),
        configure: impl FnOnce(&mut ReviewerConfig),
    ) -> Self {
        Self::with_backend_gate(repo, configure, |_| async {}).await
    }

    async fn with_backend_gate<F: Future<Output = ()> + Send + 'static>(
        (repo, base_sha, head_sha): (TestGitRepo, String, String),
        configure: impl FnOnce(&mut ReviewerConfig),
        gate: impl Fn(&ReviewBackendRequest) -> F + Send + Sync + 'static,
    ) -> Self {
        let pull = Arc::new(Mutex::new((head_sha, base_sha)));
        let gh_mock = MockServer::start().await;
        mount_pull_context(&gh_mock, pull_context("t", "b", 0, json!([]))).await;
        let base_ref = Arc::new(Mutex::new("main"));
        let next_pulls = Arc::new(Mutex::new(VecDeque::new()));
        let (shown, next_shown) = (Arc::clone(&pull), Arc::clone(&next_pulls));
        let shown_ref = Arc::clone(&base_ref);
        let labels = Arc::new(Mutex::new(Vec::new()));
        let shown_labels = Arc::clone(&labels);
        Mock::given(method("GET"))
            .and(path("/repos/acme/loop/pulls/5"))
            .respond_with(move |_: &wiremock::Request| {
                let next = next_shown.lock().unwrap().pop_front();
                let (head, base) = next.unwrap_or_else(|| shown.lock().unwrap().clone());
                let labels: Vec<_> = shown_labels
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|name| json!({ "name": name }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({
                    "head": { "sha": head, "ref": "feat/review" },
                    "base": { "sha": base, "ref": *shown_ref.lock().unwrap() },
                    "labels": labels
                }))
            })
            .mount(&gh_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/loop/pulls/5/reviews"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({ "html_url": "https://gh/r" })),
            )
            .mount(&gh_mock)
            .await;
        let check_ids = AtomicUsize::new(1);
        Mock::given(method("POST"))
            .and(path("/repos/acme/loop/check-runs"))
            .respond_with(move |_: &wiremock::Request| {
                let id = check_ids.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(201).set_body_json(json!({ "id": id }))
            })
            .mount(&gh_mock)
            .await;
        let completed = Mutex::new(HashSet::new());
        Mock::given(method("PATCH"))
            .and(path_regex(r"^/repos/acme/loop/check-runs/\d+$"))
            .respond_with(move |request: &wiremock::Request| {
                let run = request.url.path().to_owned();
                let mut completed = completed.lock().unwrap();
                if request.body_json::<Value>().unwrap()["status"] == "completed" {
                    completed.insert(run);
                } else if completed.contains(&run) {
                    return ResponseTemplate::new(422)
                        .set_body_json(json!({ "message": "completed" }));
                }
                ResponseTemplate::new(200).set_body_json(json!({}))
            })
            .mount(&gh_mock)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(
                "^/repos/acme/loop/commits/[0-9a-f]+/check-runs$",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "check_runs": [] })))
            .mount(&gh_mock)
            .await;
        let answers = Arc::new(Mutex::new(VecDeque::new()));
        let roles = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (next, by_role, seen) = (Arc::clone(&answers), Arc::clone(&roles), Arc::clone(&calls));
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let mut cfg = test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewer.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&gh_mock.uri()).unwrap(),
            repo.git_base_url.clone(),
        );
        configure(&mut cfg);
        let clock = Arc::new(AtomicClock::new(1_700_000_000));
        let svc = build_service_with_config(
            cfg,
            Arc::new(StubBroker::with_openai()),
            Arc::new(ScriptedBackend(Arc::new(move |req, cancel| {
                seen.lock().unwrap().push(BackendCall {
                    job_id: req.job_id.clone(),
                    profile: (req.backend, req.model.clone(), req.effort),
                    backend_command: req.backend_command.clone(),
                    workspace: req.workspace_dir.clone(),
                    session: req.resume_session_id.clone(),
                    prompt: req.prompt.clone(),
                    cancel,
                });
                let role = req.job_id.rsplit('-').next().unwrap();
                let scripted = by_role.lock().unwrap().remove(role);
                let answer = scripted.unwrap_or_else(|| {
                    next.lock().unwrap().pop_front().expect("a scripted answer")
                });
                let ready = gate(req);
                Box::pin(async move {
                    ready.await;
                    answer
                })
            }))),
            clock.clone(),
        );
        Self {
            repo,
            svc,
            gh_mock,
            pull,
            base_ref,
            next_pulls,
            answers,
            roles,
            labels,
            calls,
            clock,
            _tmp: tmp,
        }
    }

    async fn call(&self, op: &str, params: Value) -> Value {
        let request = RpcRequest::new(op, params);
        let response = self.svc.handle_request(Some(PeerRole::Founder), request);
        let response = response.await;
        response
            .result()
            .unwrap_or_else(|| panic!("{op} failed: {response:?}"))
            .clone()
    }

    /// Runs one job to its end with the given model answers.
    async fn job(
        &self,
        op: &str,
        params: Value,
        answers: Vec<Result<ReviewBackendOutput, BackendError>>,
    ) -> Value {
        self.answers.lock().unwrap().extend(answers);
        let job = self.call(op, params).await;
        let done = self
            .call("reviewer.wait", json!({ "job_id": job["job_id"] }))
            .await;
        if done["state"] != "completed" {
            eprintln!(
                "job {} ended in {} with {}: {}",
                done["job_id"], done["state"], done["error_code"], done["error_message"],
            );
            let resource = nix::sys::resource::Resource::RLIMIT_NOFILE;
            match nix::sys::resource::getrlimit(resource) {
                Ok((soft, hard)) => eprintln!("RLIMIT_NOFILE soft={soft} hard={hard}"),
                Err(error) => eprintln!("getrlimit(RLIMIT_NOFILE): {error}"),
            }
        }
        assert!(self.answers.lock().unwrap().is_empty(), "unused answer");
        assert!(self.roles.lock().unwrap().is_empty(), "unused answer");
        done
    }

    async fn review(&self, scope: &str, answer: Option<ReviewBackendOutput>) -> Value {
        let (head, base) = self.pull.lock().unwrap().clone();
        let mut params = json!({
            "repo": "acme/loop", "pr": 5, "scope": scope,
            "head_sha": head, "base_sha": base, "base_ref_name": *self.base_ref.lock().unwrap()
        });
        if scope == "ci_fix" {
            params["failed_check"] = json!("check");
            params["context_text"] = json!("the log");
        }
        self.job(
            "reviewer.review",
            params,
            answer.into_iter().map(Ok).collect(),
        )
        .await
    }

    async fn refuse_next_with_status(&self, verb: &str, route: &str, status: u16) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "message": "no" })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&self.gh_mock)
            .await;
    }

    /// Makes GitHub refuse the next POST to `route`.
    async fn refuse_next(&self, route: &str) {
        self.refuse_next_with_status("POST", route, 422).await;
    }

    fn last_prompt(&self) -> String {
        self.calls.lock().unwrap().last().unwrap().prompt.clone()
    }

    fn write_roles_file(&self, contents: &str, mode: u32) -> PathBuf {
        let home = &self.svc.config().reviewer_home;
        fs::create_dir_all(home).unwrap();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
        let replacement = tempfile::NamedTempFile::new_in(home).unwrap();
        fs::write(replacement.path(), contents).unwrap();
        replacement
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))
            .unwrap();
        let path = home.join("roles.json");
        replacement.persist(&path).unwrap();
        path
    }
}

fn reviewer_roles(model: &str, effort: &str) -> String {
    json!({
        "version": 1, "revision": 1, "updated_at": "2026-12-15T00:00:00Z",
        "roles": { "reviewer": { "model": model, "effort": effort } }
    })
    .to_string()
}

#[tokio::test]
async fn retired_role_settings_cannot_replace_the_roles_file_for_reviews_and_discussions() {
    let tmp = TempDir::new().unwrap();
    let system = tmp.path().join("reviewerd.json");
    let user = tmp.path().join("config.json");
    let uid = foreman_ipc::current_euid();
    fs::write(
        &system,
        r#"{"backend":"codex","model":"gpt-5.4","effort":"high"}"#,
    )
    .unwrap();
    fs::write(
        &user,
        r#"{"backend":"claude","model":null,"effort":"xhigh"}"#,
    )
    .unwrap();
    fs::set_permissions(&user, fs::Permissions::from_mode(0o600)).unwrap();
    let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
        let loaded = ReviewerConfig::load_from_paths(
            (&system, uid),
            Some((&user, uid)),
            &cfg.reviewer_home,
            (&cfg.roles_path, uid),
        )
        .unwrap();
        assert_eq!(loaded.command_backend, HarnessKind::Codex);
        cfg.leftover_role_keys = loaded.leftover_role_keys;
    })
    .await;
    let path = h.svc.config().roles_path.clone();
    fs::remove_file(&path).unwrap();
    let (head, base) = h.pull.lock().unwrap().clone();
    let review = json!({
        "repo": "acme/loop", "pr": 5, "scope": "follow_up", "loop_id": "absent",
        "head_sha": head, "base_sha": base, "base_ref_name": "main"
    });
    let discuss = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": "absent", "round": 1,
        "finding_id": "1.1", "message": "a reply"
    });
    for (file, state) in [
        (None, "missing"),
        (Some((reviewer_roles("opus", "xhigh"), 0o666)), "untrusted"),
        (Some(("{".to_owned(), 0o644)), "invalid"),
        (Some((json!({ "version": 1, "revision": 1, "updated_at": "2026-12-15T00:00:00Z", "roles": {} }).to_string(), 0o644)), "invalid"),
        (Some((reviewer_roles("opus", "low-effort"), 0o644)), "invalid"),
    ] {
        if let Some((contents, mode)) = file {
            h.write_roles_file(&contents, mode);
        }
        for (op, params) in [("reviewer.review", &review), ("reviewer.discuss", &discuss)] {
            let response = h.svc.handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new(op, params.clone()),
            ).await;
            let error = response.error().unwrap();
            assert_eq!(error.code, "roles_file", "{op}: {state}");
            assert!(error.message.contains(path.to_str().unwrap()));
            if state == "missing" {
                assert!(error.message.contains("foreman roles set"));
            }
            let mut disallowed = params.clone();
            disallowed["reviewer_effort"] = json!("low");
            let response = h.svc.handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new(op, disallowed),
            ).await;
            assert_eq!(response.error().unwrap().code, ERR_FORBIDDEN_OVERRIDE);
        }
        let ping = h.call("reviewer.ping", Value::Null).await;
        assert_eq!(ping["leftover_role_keys"], json!([
            {"path":system,"key":"model"}, {"path":system,"key":"effort"},
            {"path":user,"key":"backend"}, {"path":user,"key":"model"}, {"path":user,"key":"effort"}
        ]));
        assert_eq!(ping["status"], "ok");
        assert_eq!(ping["roles_file"]["path"], json!(path));
        assert_eq!(ping["roles_file"]["state"], state);
        assert!(ping["roles_file"]["error"].as_str().unwrap().contains(path.to_str().unwrap()));
        for field in ["backend", "model", "effort"] {
            assert_eq!(ping.get(field), Some(&Value::Null), "{field}");
        }
    }
    h.svc.shutdown().await;
}

/// The conclusion that a check write gives, or the status of an open check.
fn shown_by(write: &Value) -> String {
    let shown = write.get("conclusion").unwrap_or(&write["status"]);
    shown.as_str().unwrap().to_owned()
}

fn blocking(title: &str) -> ReviewFinding {
    ReviewFinding {
        id: String::new(),
        severity: FindingSeverity::High,
        category: FindingCategory::Defect,
        path: Some("feature.txt".into()),
        line: Some(1),
        title: title.into(),
        body: format!("{title} body"),
        previous: None,
    }
}

fn closing(verdict: ReviewVerdict, ids: &[&str]) -> ReviewBackendOutput {
    let mut output = reviewed(verdict, "s", vec![]);
    if let ReviewerAnswer::Review { resolutions, .. } = &mut output.answer {
        resolutions.extend(ids.iter().map(|id| FindingResolution {
            finding: (*id).to_owned(),
            disposition: FindingDisposition::Resolved,
            reply: format!("closing {id}"),
        }));
    }
    output
}

#[tokio::test]
async fn a_later_round_settles_the_open_findings_of_its_loop() {
    let h = LoopHarness::start().await;
    let findings = vec![blocking("First"), blocking("Second")];
    let first = h
        .review(
            "full",
            Some(reviewed(ReviewVerdict::RequestChanges, "s", findings)),
        )
        .await;
    for (finding, disposition) in [("1.1", "resolved"), ("1.2", "discuss")] {
        h.respond(&first, finding, disposition).await;
    }
    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");

    let second = h
        .review(
            "follow_up",
            Some(closing(ReviewVerdict::Comment, &["1.1", "9.9"])),
        )
        .await;
    assert_eq!(second["verdict"], "request_changes");
    assert_eq!(second["findings"][0]["id"], "2.1");
    assert_eq!(second["findings"][0]["previous"], "1.2");
    assert_eq!(second["resolutions"].as_array().unwrap().len(), 1);
    assert_eq!(second["resolutions"][0]["finding"], "1.1");
    let posted = h.gh_mock.received_requests().await.unwrap();
    let posted = posted
        .iter()
        .rfind(|r| r.url.path().ends_with("/reviews"))
        .unwrap();
    let body = posted.body_json::<Value>().unwrap()["body"].to_string();
    assert!(!body.contains("closing 1.1"), "{body}");

    let prompt = h.last_prompt();
    let history: Value = serde_json::from_str(block(&prompt, "earlier rounds")).unwrap();
    for (index, position) in [(0, "fixed"), (1, "disputed")] {
        let finding = &history["rounds"][0]["findings"][index];
        let answer = format!("answer to 1.{}", index + 1);
        assert_eq!(finding["status"], "open");
        assert_eq!(
            finding["exchanges"],
            json!([{ "from": "implementer", "position": position, "message": answer }])
        );
    }
    let range = block(&prompt, "changes since the last round");
    assert!(range.contains("+the-fix") && !range.contains("+v2-from-pr"));
    let whole = block(&prompt, "diff");
    assert!(whole.contains("+the-fix") && whole.contains("+v2-from-pr"));

    let third = h
        .review("follow_up", Some(closing(ReviewVerdict::Approve, &["2.1"])))
        .await;
    assert_eq!(third["verdict"], "approve");
    let checks = h.posted("/check-runs").await;
    assert_eq!(checks.len(), 3);
    for (index, (job, shown)) in [
        (&first, vec!["action_required"]),
        (&second, vec!["action_required", "in_progress"]),
        (&third, vec!["success"]),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(checks[index]["status"], "in_progress");
        assert_eq!(checks[index]["external_id"], job["job_id"]);
        assert_eq!(checks[index]["head_sha"], job["head_sha"]);
        assert_eq!(job["check_run_id"], index + 1);
        let updates = h.check_updates(&job["check_run_id"]).await;
        let updates: Vec<_> = updates.iter().map(shown_by).collect();
        assert_eq!(updates, shown);
    }
    let prompt = h.last_prompt();
    let history: Value = serde_json::from_str(block(&prompt, "earlier rounds")).unwrap();
    let status = |round: usize, finding: usize| {
        history["rounds"][round]["findings"][finding]["status"].clone()
    };
    assert_eq!(
        [status(0, 0), status(0, 1), status(1, 0)],
        ["settled", "settled", "open"]
    );
    assert!(!prompt.contains("[begin changes since the last round"));
    assert!(prompt.contains("Only settle the findings marked open"));
    assert!(!prompt.contains("Review those changes"));
    assert!(!prompt.contains("Review the whole diff again"));

    let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
    h.review("new_loop", approve()).await;
    assert!(!h.last_prompt().contains("[begin earlier rounds"));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_oscillation_warning_reaches_github_only_as_loop_metadata() {
    let h = LoopHarness::start().await;
    let answer = || reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("Again")]);
    let push = |content: &[u8]| {
        let head = h
            .repo
            .commit_on_branch("feat/review", "fix.txt", content, "fix");
        h.pull.lock().unwrap().0 = head;
    };
    let first = h.review("full", Some(answer())).await;
    let same_head = h.review("follow_up", Some(answer())).await;
    push(b"one\n");
    h.refuse_next("/repos/acme/loop/pulls/5/reviews").await;
    let refused = h.review("follow_up", Some(answer())).await;
    assert_eq!(refused["state"], "failed");
    let warned = h.review("follow_up", Some(answer())).await;

    for (job, warns) in [
        (&first, false),
        (&same_head, false),
        (&refused, false),
        (&warned, true),
    ] {
        let page = h
            .call(
                "reviewer.transcript",
                json!({"job_id": job["job_id"], "mode": "head", "max_lines": 100}),
            )
            .await;
        assert_eq!(page["has_more"], false);
        let events: Vec<_> = page["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .filter(|line| line.contains("oscillation_warning_shadow"))
            .collect();
        assert_eq!(events.len(), usize::from(warns), "{job}");
        assert!(events.iter().all(|event| !event.contains("feature.txt")));
        assert_eq!(
            job["loop"].get("oscillation_warning").is_some(),
            warns,
            "{job}"
        );
    }
    let warning = &warned["loop"]["oscillation_warning"];
    assert_eq!(warning["consecutive_heads"], 2);
    assert_eq!(warning["finding_ids"], json!([warned["findings"][0]["id"]]));
    assert_eq!(warning["paths"], json!(["feature.txt"]));
    assert_eq!(warned["loop"]["next"], "re_review");
    assert_eq!(warned["verdict"], "request_changes");
    let updates = h.check_updates(&warned["check_run_id"]).await;
    assert_eq!(shown_by(updates.last().unwrap()), "action_required");
    let posted = h.gh_mock.received_requests().await.unwrap();
    let metadata = ReviewLoopMetadata::parse(&h.last_review_body(&posted)).unwrap();
    assert!(metadata.changed_lines.is_some());
    assert_eq!(json!(metadata.diff_growth), warned["loop"]["diff_growth"]);
    assert_eq!(&json!(metadata.oscillation_warning), warning);
    for request in h.gh_mock.received_requests().await.unwrap() {
        let body = String::from_utf8_lossy(&request.body).to_lowercase();
        let is_review =
            request.method.as_str() == "POST" && request.url.path().ends_with("/reviews");
        assert!(is_review || !body.contains("oscillat"), "{body}");
        assert!(!request.url.path().contains("/labels"));
        assert!(!request.url.path().contains("/comments") || request.method.as_str() == "GET");
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn only_the_founder_starts_another_loop() {
    let h = LoopHarness::start().await;
    let answer = || reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("Again")]);
    let first = h.review("full", Some(answer())).await;
    let (head, base) = h.pull.lock().unwrap().clone();
    let as_lane = async |scope: &str| {
        let params = json!({
            "repo": "acme/loop", "pr": 5, "scope": scope,
            "head_sha": head, "base_sha": base, "base_ref_name": "main"
        });
        let request = RpcRequest::new("reviewer.review", params);
        let response = h.svc.handle_request(Some(PeerRole::LanePrimary), request);
        response.await.error().unwrap().code.clone()
    };
    assert_eq!(as_lane("new_loop").await, ERR_FORBIDDEN);
    assert_ne!(as_lane("full").await, ERR_FORBIDDEN);
    let second = h.review("new_loop", Some(answer())).await;
    assert_eq!(second["state"], "completed");
    assert_ne!(second["loop_id"], first["loop_id"]);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_oscillation_warning_follows_a_finding_through_a_review_that_failed_after_posting() {
    let h = LoopHarness::start().await;
    let raise = |path: &str, line, previous: Option<&str>| {
        let finding = ReviewFinding {
            path: Some(path.to_owned()),
            line,
            previous: previous.map(str::to_owned),
            ..blocking("Again")
        };
        Some(reviewed(ReviewVerdict::RequestChanges, "s", vec![finding]))
    };
    let push = |content: &[u8]| {
        let head = h
            .repo
            .commit_on_branch("feat/review", "fix.txt", content, "fix");
        h.pull.lock().unwrap().0 = head;
    };
    h.review("full", raise("a.txt", Some(1), None)).await;
    push(b"two\n");
    let second = h
        .review("follow_up", raise("b.txt", Some(1), Some("1.1")))
        .await;
    assert_eq!(
        second["loop"]["oscillation_warning"]["consecutive_heads"],
        2
    );
    push(b"three\n");
    rusqlite::Connection::open(h.svc.config().db_path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail BEFORE UPDATE OF review_url ON review_rounds WHEN NEW.round = 3
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let failed = h
        .review("follow_up", raise("c.txt", None, Some("2.1")))
        .await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["review_url"], "https://gh/r");
    push(b"four\n");
    let fourth = h
        .review("follow_up", raise("d.txt", None, Some("3.1")))
        .await;
    assert_eq!(fourth["findings"][0]["previous"], "3.1");
    let warning = &fourth["loop"]["oscillation_warning"];
    assert_eq!(warning["consecutive_heads"], 3);
    assert_eq!(warning["finding_ids"], json!(["4.1"]));
    assert_eq!(warning["paths"], json!(["d.txt"]));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_configured_oscillation_stop_hands_back_and_survives_the_result_size_limit() {
    let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
        cfg.oscillation_hand_back_heads = Some(3);
    })
    .await;
    let push = |content: &[u8]| {
        let head = h
            .repo
            .commit_on_branch("feat/review", "fix.txt", content, "fix");
        h.pull.lock().unwrap().0 = head;
    };
    let answer = |finding| Some(reviewed(ReviewVerdict::RequestChanges, "s", vec![finding]));
    h.review("full", answer(blocking("Again"))).await;
    push(b"two\n");
    let second = h.review("follow_up", answer(blocking("Again"))).await;
    push(b"three\n");
    let third = h.review("follow_up", answer(blocking("Again"))).await;
    push(b"four\n");
    let oversized = ReviewFinding {
        path: Some("p".repeat(100_000)),
        body: "b".repeat(850_000),
        previous: Some("3.1".to_owned()),
        ..blocking("Again")
    };
    let clipped = h.review("follow_up", answer(oversized)).await;

    let stop = json!("oscillation");
    for (job, next, cause, heads) in [
        (&second, "re_review", &Value::Null, json!(2)),
        (&third, "hand_back", &stop, json!(3)),
        (&clipped, "hand_back", &stop, Value::Null),
    ] {
        let decision = &job["loop"];
        assert_eq!(job["state"], "completed");
        assert_eq!(decision["next"], next);
        assert_eq!(&decision["stop_cause"], cause);
        assert_eq!(decision["oscillation_warning"]["consecutive_heads"], heads);
        assert_eq!(decision["diff_growth"].is_null(), heads.is_null());
        assert_ne!(decision["rounds_left"], 0);
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_oscillation_stop_never_replaces_another_decision_but_explains_the_last_round() {
    let raise = |findings| reviewed(ReviewVerdict::RequestChanges, "s", findings);
    let again = || raise(vec![blocking("Again")]);
    let diverging = ReviewFinding {
        category: FindingCategory::Divergence,
        ..blocking("Other intent")
    };
    let disputed = ReviewFinding {
        previous: Some("1.1".to_owned()),
        ..blocking("Again")
    };
    for (name, limit, max_rounds, disposition, answer, next, heads) in [
        (
            "off, last round",
            None,
            2,
            "resolved",
            again(),
            "hand_back",
            json!(2),
        ),
        (
            "last round",
            Some(2),
            2,
            "resolved",
            again(),
            "hand_back",
            json!(2),
        ),
        (
            "divergence",
            Some(2),
            5,
            "resolved",
            raise(vec![blocking("Again"), diverging]),
            "hand_back",
            json!(2),
        ),
        (
            "repeated dispute",
            Some(2),
            5,
            "discuss",
            raise(vec![disputed]),
            "ask_user",
            json!(2),
        ),
        (
            "approval",
            Some(2),
            5,
            "resolved",
            closing(ReviewVerdict::Approve, &["1.1"]),
            "stop",
            Value::Null,
        ),
    ] {
        let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
            cfg.oscillation_hand_back_heads = limit;
            cfg.max_rounds = max_rounds;
        })
        .await;
        let first = h.review("full", Some(again())).await;
        assert_eq!(first["loop"]["next"], "re_review", "{name}");
        h.respond(&first, "1.1", disposition).await;
        h.pull.lock().unwrap().0 =
            h.repo
                .commit_on_branch("feat/review", "fix.txt", b"two\n", "fix");
        let second = h.review("follow_up", Some(answer)).await;

        let decision = &second["loop"];
        assert_eq!(second["state"], "completed", "{name}");
        assert_eq!(decision["next"], next, "{name}");
        let cause = (name == "last round").then_some("oscillation");
        assert_eq!(decision["stop_cause"], json!(cause), "{name}");
        assert_eq!(decision["rounds_left"], max_rounds - 2, "{name}");
        assert_eq!(
            decision["oscillation_warning"]["consecutive_heads"], heads,
            "{name}"
        );
        h.svc.store().shutdown().await.unwrap();
    }
}

fn decided(id: &str, decision: CandidateDecision, merged_into: Option<u32>) -> VerifiedCandidate {
    VerifiedCandidate {
        id: id.to_owned(),
        decision,
        reason: format!("{id} checked"),
        merged_into,
    }
}

impl LoopHarness {
    fn last_review_body(&self, posted: &[wiremock::Request]) -> String {
        let review = posted.iter().rfind(|r| r.url.path().ends_with("/reviews"));
        let body = review.unwrap().body_json::<Value>().unwrap()["body"].clone();
        body.as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn reviewer_roles_file_keeps_one_profile_through_a_split_review() {
    let repo = TestGitRepo::with_pr_branch(
        "acme",
        "loop",
        "feat/review",
        &[("feature.txt", b"v1\n")],
        &[
            ("feature.txt", b"v2-from-pr\n"),
            (".pair.json", br#"{"review_mode":"single"}"#),
        ],
    );
    let command = PathBuf::from("/reviewer/host-command");
    let (started, first_session) = oneshot::channel();
    let started = Mutex::new(Some(started));
    let h = LoopHarness::with_backend_gate(
        repo,
        |cfg| {
            cfg.review_mode = ReviewMode::Auto;
            cfg.split_min_lines = NonZeroU64::new(4);
            cfg.max_concurrent_sessions = 1;
            cfg.backend_command = Some(command.clone());
        },
        move |_| {
            let started = started.lock().unwrap().take();
            async move {
                if let Some(started) = started {
                    let (release, wait) = oneshot::channel();
                    started.send(release).unwrap();
                    let _ = wait.await;
                }
            }
        },
    )
    .await;
    let path = h.write_roles_file(&reviewer_roles("opus", "xhigh"), 0o644);
    let ping = h.call("reviewer.ping", Value::Null).await;
    assert_eq!(
        (&ping["backend"], &ping["model"], &ping["effort"]),
        (&json!("claude"), &json!("opus"), &json!("xhigh"))
    );
    assert_eq!(
        ping["roles_file"],
        json!({ "path": path, "state": "ok", "error": null })
    );
    h.labels.lock().unwrap().push("complexity: high");
    let verified = ReviewBackendOutput {
        answer: ReviewerAnswer::Verification {
            summary: "verified".into(),
            findings: vec![blocking("Lost write")],
            verification: vec![
                decided("correctness.1", CandidateDecision::Kept, Some(1)),
                decided("compatibility.1", CandidateDecision::Duplicate, Some(1)),
                decided("compatibility.2", CandidateDecision::Rejected, None),
            ],
        },
        session_id: Some("verifier-session".into()),
    };
    let changes = ReviewVerdict::RequestChanges;
    let compatibility = vec![blocking("Write lost"), blocking("Token in log")];
    h.roles.lock().unwrap().extend([
        (
            "correctness",
            Ok(reviewed(changes, "c", vec![blocking("Lost write")])),
        ),
        ("compatibility", Ok(reviewed(changes, "s", compatibility))),
        ("verifier", Ok(verified)),
    ]);
    let first = h.review("full", None);
    tokio::pin!(first);
    let release = tokio::select! {
        started = first_session => started.unwrap(),
        done = &mut first => panic!("review ended before starting a session: {done}"),
    };
    h.write_roles_file("{", 0o644);
    release.send(()).unwrap();
    let first = first.await;
    assert_eq!(first["verdict"], "request_changes");
    assert_eq!(first["findings"].as_array().unwrap().len(), 1);
    assert_eq!(first["findings"][0]["id"], "1.1");
    assert_eq!(first["findings"][0]["title"], "Lost write");
    assert_eq!(
        first["review_mode"],
        json!({ "mode": "split", "by": "label", "label": "complexity: high", "lines": 3 })
    );
    assert_eq!(
        first["verification"],
        json!([
            { "id": "correctness.1", "decision": "kept", "reason": "correctness.1 checked", "merged_into": 1 },
            { "id": "compatibility.1", "decision": "duplicate", "reason": "compatibility.1 checked", "merged_into": 1 },
            { "id": "compatibility.2", "decision": "rejected", "reason": "compatibility.2 checked", "merged_into": null },
        ])
    );

    let calls = h.calls.lock().unwrap().split_off(0);
    for call in &calls {
        assert_eq!(
            call.profile,
            (
                HarnessKind::Claude,
                "opus".to_owned(),
                ReviewerEffort::Xhigh
            )
        );
        assert_eq!(call.backend_command, None);
    }
    let mut roles: Vec<_> = calls
        .iter()
        .map(|call| call.job_id.rsplit('-').next().unwrap())
        .collect();
    assert_eq!(roles.pop(), Some("verifier"));
    roles.sort_unstable();
    assert_eq!(roles, ["compatibility", "correctness"]);
    let workspaces: HashSet<_> = calls.iter().map(|call| &call.workspace).collect();
    assert_eq!(workspaces.len(), 3);
    let candidates: Value = serde_json::from_str(block(&calls[2].prompt, "candidates")).unwrap();
    let candidates: Vec<_> = candidates
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap(), c["concern"].as_str().unwrap()))
        .collect();
    assert_eq!(
        candidates,
        [
            ("correctness.1", "correctness"),
            ("compatibility.1", "compatibility"),
            ("compatibility.2", "compatibility")
        ]
    );
    let posted = h.gh_mock.received_requests().await.unwrap();
    let reviews = posted.iter().filter(|r| r.url.path().ends_with("/reviews"));
    assert_eq!(reviews.count(), 1);
    let body = h.last_review_body(&posted);
    assert!(body.contains("\n\nReview mode: split (human complexity: high label).\n\n"));
    assert!(
        body.contains("Review performed by Opus, effort xhigh\n\n<!-- pair-review-loop:v1 "),
        "{body}"
    );

    h.write_roles_file(&reviewer_roles("gpt-6.2-sol", "medium"), 0o644);
    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");
    let later = h
        .review("follow_up", Some(closing(ReviewVerdict::Approve, &["1.1"])))
        .await;
    assert_eq!(
        later["review_mode"],
        json!({ "mode": "single", "by": "later_review", "lines": 4 })
    );
    {
        let calls = h.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].profile,
            (
                HarnessKind::Codex,
                "gpt-6.2-sol".to_owned(),
                ReviewerEffort::Medium
            )
        );
        assert_eq!(calls[0].backend_command.as_ref(), Some(&command));
    }

    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn split_review_runs_two_concerns_and_admits_a_peer_review() {
    let (started, mut sessions) = unbounded_channel();
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |cfg| {
            cfg.review_mode = ReviewMode::Auto;
            cfg.max_concurrent_total = 8;
            cfg.max_concurrent_sessions = 8;
        },
        move |req| {
            let (release, wait) = oneshot::channel();
            started.send((req.job_id.clone(), release)).unwrap();
            async move {
                let _ = wait.await;
            }
        },
    )
    .await;
    h.labels.lock().unwrap().push("complexity: high");
    let approve = || Ok(reviewed(ReviewVerdict::Approve, "fine", vec![]));
    h.roles
        .lock()
        .unwrap()
        .extend(["correctness", "compatibility"].map(|role| (role, approve())));
    h.answers.lock().unwrap().push_back(approve());
    let (head, base) = h.pull.lock().unwrap().clone();
    Mock::given(method("GET"))
        .and(path("/repos/acme/loop/pulls/6"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": { "sha": head, "ref": "feat/review" },
            "base": { "sha": base, "ref": "main" },
            "labels": []
        })))
        .mount(&h.gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/loop/pulls/6/reviews"))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(json!({ "html_url": "https://gh/r" })),
        )
        .mount(&h.gh_mock)
        .await;
    let start_review = |pr| {
        h.call(
            "reviewer.review",
            json!({
                "repo": "acme/loop", "pr": pr, "scope": "full",
                "head_sha": head, "base_sha": base, "base_ref_name": "main"
            }),
        )
    };

    let split = start_review(5).await;
    let mut running = vec![
        sessions.recv().await.unwrap(),
        sessions.recv().await.unwrap(),
    ];
    let peer = start_review(6).await;
    running.push(sessions.recv().await.unwrap());
    let started: HashSet<_> = running.iter().map(|(id, _)| id.clone()).collect();
    let split_id = split["job_id"].as_str().unwrap();
    assert_eq!(
        started,
        HashSet::from([
            format!("{split_id}-correctness"),
            format!("{split_id}-compatibility"),
            peer["job_id"].as_str().unwrap().to_owned(),
        ])
    );

    for (_, release) in running {
        release.send(()).unwrap();
    }
    for job in [split, peer] {
        let done = h
            .call("reviewer.wait", json!({ "job_id": job["job_id"] }))
            .await;
        assert_eq!(done["verdict"], "approve", "{done}");
    }
    h.svc.shutdown().await;
}

type Scripted = Result<ReviewBackendOutput, BackendError>;

#[tokio::test]
async fn a_split_review_names_a_failed_reviewer_first_and_keeps_sanitized_diagnostics() {
    let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
        cfg.review_mode = ReviewMode::Split;
    })
    .await;
    let failed = |diagnostic, padding: &str| -> Scripted {
        Err(BackendError::NonZeroExit {
            status: Some(1),
            stderr: format!(
                "{padding}{diagnostic}: {STUB_OPENAI_KEY} ghs_fixture https://lane:fixture-password@example.test/path"
            ),
        })
    };
    let fine =
        |summary: &str| -> Scripted { Ok(reviewed(ReviewVerdict::Approve, summary, vec![])) };
    let long = "x".repeat(33_000);
    let changes = reviewed(
        ReviewVerdict::RequestChanges,
        "c",
        vec![blocking("Lost write")],
    );
    let failures = [
        (
            "a required split reviewer failed: compatibility",
            vec![
                ("correctness", fine(&long)),
                (
                    "compatibility",
                    failed("compatibility subprocess diagnostic", ""),
                ),
            ],
            &["compatibility subprocess diagnostic"][..],
        ),
        (
            "a required split reviewer failed: correctness",
            vec![
                (
                    "correctness",
                    failed("correctness subprocess diagnostic", ""),
                ),
                ("compatibility", Ok(changes.clone())),
            ],
            &["correctness subprocess diagnostic"],
        ),
        (
            "verifier",
            vec![
                ("correctness", Ok(changes)),
                ("compatibility", fine("s")),
                (
                    "verifier",
                    failed("verifier subprocess diagnostic", &"é".repeat(4_000)),
                ),
            ],
            &["verifier subprocess diagnostic"][..],
        ),
        (
            "every split reviewer",
            vec![
                (
                    "correctness",
                    failed("correctness subprocess diagnostic", ""),
                ),
                (
                    "compatibility",
                    Err(BackendError::InvalidOutput {
                        detail: format!(
                            "compatibility parser diagnostic: {STUB_OPENAI_KEY} ghs_fixture"
                        ),
                    }),
                ),
            ],
            &[
                "correctness subprocess diagnostic",
                "compatibility parser diagnostic",
            ],
        ),
    ];
    for (name, answers, diagnostics) in failures {
        h.roles.lock().unwrap().extend(answers);
        let done = h.review("new_loop", None).await;
        assert_eq!(done["state"], "failed", "{name}");
        assert_eq!(done["error_code"], "backend_error", "{name}");
        let result = h
            .call("reviewer.result", json!({ "job_id": done["job_id"] }))
            .await;
        let message = result["error_message"].as_str().unwrap();
        assert!(
            message.contains(name) && message.contains("backend_error"),
            "{message}"
        );
        assert!(
            diagnostics.iter().all(|detail| message.contains(detail)),
            "missing {name} backend diagnostics: {message}"
        );
        assert!(message.len() < 4_200, "{name}");
        for secret in [STUB_OPENAI_KEY, "ghs_fixture", "fixture-password"] {
            assert!(!message.contains(secret), "{name}");
        }
        let updates = h.check_updates(&done["check_run_id"]).await;
        let summary = updates[0]["output"]["summary"].as_str().unwrap();
        assert!(diagnostics.iter().all(|detail| !summary.contains(detail)));
        assert!(
            updates
                .iter()
                .all(|update| update["conclusion"] != "success"),
            "{name}"
        );
        assert!(h.posted("/pulls/5/reviews").await.is_empty(), "{name}");
        let plan = h.merge_plan().await;
        assert_eq!(plan["arm"], false, "{name}: {plan}");
        assert_eq!(plan["reasons"], json!(["review-failed-closed"]), "{name}");
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_empty_answer_that_does_not_approve_fails_the_review() {
    let empty = |verdict| Ok(reviewed(verdict, "I cannot help with that", vec![]));
    let (approve, comment, changes) = (
        ReviewVerdict::Approve,
        ReviewVerdict::Comment,
        ReviewVerdict::RequestChanges,
    );
    let found = Ok(reviewed(changes, "c", vec![blocking("Lost write")]));
    let failed = Err(BackendError::NonZeroExit {
        status: Some(1),
        stderr: "crashed".into(),
    });
    for (single, correctness, compatibility) in [
        (Some(empty(comment)), None, None),
        (Some(empty(changes)), None, None),
        (None, Some(empty(comment)), Some(empty(approve))),
        (None, Some(found), Some(empty(changes))),
        (None, Some(failed), Some(empty(comment))),
    ] {
        let split = single.is_none();
        let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
            if split {
                cfg.review_mode = ReviewMode::Split;
            }
        })
        .await;
        h.answers.lock().unwrap().extend(single);
        let roles = [
            ("correctness", correctness),
            ("compatibility", compatibility),
        ];
        let roles = roles
            .into_iter()
            .filter_map(|(role, answer)| Some((role, answer?)));
        h.roles.lock().unwrap().extend(roles);
        let done = h.review("full", None).await;
        assert_eq!(done["state"], "failed", "{done}");
        assert_eq!(done["error_code"], "incomplete_review", "{done}");
        let message = done["error_message"].as_str().unwrap();
        assert!(!message.contains("I cannot help"), "{message}");
        assert!(h.posted("/pulls/5/reviews").await.is_empty());
        let updates = h.check_updates(&done["check_run_id"]).await;
        assert!(updates.iter().all(|u| u["conclusion"] != "success"));
        assert_eq!(h.merge_plan().await["arm"], false);
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_split_review_cancelled_after_a_concern_failed_posts_no_review() {
    let (started, mut sessions) = unbounded_channel();
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |cfg| cfg.review_mode = ReviewMode::Split,
        move |req| {
            let (release, wait) = oneshot::channel();
            started.send((req.job_id.clone(), release)).unwrap();
            async move {
                let _ = wait.await;
            }
        },
    )
    .await;
    let fine = || Ok(reviewed(ReviewVerdict::Approve, "fine", vec![]));
    h.roles.lock().unwrap().extend([
        ("correctness", fine()),
        ("compatibility", Err(BackendError::Cancelled)),
    ]);
    let (head, base) = h.pull.lock().unwrap().clone();
    let job = h
        .call(
            "reviewer.review",
            json!({
                "repo": "acme/loop", "pr": 5, "scope": "full",
                "head_sha": head, "base_sha": base, "base_ref_name": "main"
            }),
        )
        .await;
    let mut running = Vec::new();
    for _ in 0..2 {
        running.push(sessions.recv().await.unwrap().1);
    }
    let id = json!({ "job_id": job["job_id"] });
    h.call("reviewer.cancel", id.clone()).await;
    for release in running {
        let _ = release.send(());
    }
    let done = h.call("reviewer.wait", id).await;
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(h.posted("/pulls/5/reviews").await.is_empty());
    assert!(!h.arms().await);
    h.svc.shutdown().await;
}

#[tokio::test]
async fn a_stale_full_review_keeps_its_mode_and_auto_runs_a_new_loop_single() {
    let approve = || reviewed(ReviewVerdict::Approve, "s", vec![]);
    for scope in ["full", "new_loop"] {
        let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
            cfg.review_mode = ReviewMode::Auto;
            cfg.split_min_lines = NonZeroU64::new(4);
        })
        .await;
        if scope == "new_loop" {
            h.review("full", Some(approve())).await;
        }
        let (head, base) = h.pull.lock().unwrap().clone();
        let pushed = ("d".repeat(40), base.clone());
        h.next_pulls
            .lock()
            .unwrap()
            .extend([(head.clone(), base.clone()), pushed]);
        h.answers.lock().unwrap().push_back(Ok(approve()));
        let params = json!({
            "repo": "acme/loop", "pr": 5, "scope": scope,
            "head_sha": head, "base_sha": base, "base_ref_name": "main"
        });
        let stale = h.call("reviewer.review", params).await;
        let request = RpcRequest::new("reviewer.wait", json!({ "job_id": stale["job_id"] }));
        let done = h.svc.handle_request(Some(PeerRole::Founder), request);
        assert_eq!(done.await.error().unwrap().code, ERR_STALE_PR, "{scope}");

        h.pull.lock().unwrap().0 =
            h.repo
                .commit_on_branch("feat/review", "contract/more.txt", b"a\nb\n", "more");
        let retry = h.review(scope, Some(approve())).await;
        let same_loop = retry["loop_id"] == stale["loop_id"];
        assert_eq!(same_loop, scope == "full", "{scope}");
        let later = json!({ "mode": "single", "by": "later_review", "lines": 4 });
        let expected = if scope == "full" {
            json!({ "mode": "single", "by": "lines", "threshold": 4, "lines": 2 })
        } else {
            later.clone()
        };
        assert_eq!(retry["review_mode"], expected, "{scope}");
        assert_eq!(recorded_lines(&h, &retry).await.last(), Some(&Some(4)));

        let (head, base) = h.pull.lock().unwrap().clone();
        let params = json!({
            "repo": "acme/loop", "pr": 5, "scope": "new_loop", "loop_id": retry["loop_id"],
            "head_sha": head, "base_sha": base, "base_ref_name": "main"
        });
        let request = RpcRequest::new("reviewer.review", params);
        let refused = h.svc.handle_request(Some(PeerRole::Founder), request);
        assert_eq!(refused.await.error().unwrap().code, ERR_INVALID_PARAMS);
        let fresh = h.review("new_loop", Some(approve())).await;
        assert_ne!(fresh["loop_id"], retry["loop_id"]);
        assert_eq!(fresh["review_mode"], later, "{scope}");
        h.svc.store().shutdown().await.unwrap();
    }
}

/// The changed lines that each round of the loop of `job` recorded.
async fn recorded_lines(h: &LoopHarness, job: &Value) -> Vec<Option<u64>> {
    let track = ReviewTrackKey::primary("acme/loop", 5);
    let loop_id = job["loop_id"].as_str().unwrap();
    let history = h.svc.store().loop_history(track, loop_id).await.unwrap();
    history.rounds.iter().map(|r| r.changed_lines).collect()
}

#[tokio::test]
async fn a_growing_pr_with_recurring_findings_keeps_its_follow_ups_incremental() {
    const BAN: &str = "do not reopen other code";
    let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
        cfg.review_mode = ReviewMode::Split;
    })
    .await;
    let raise = |path: &str| ReviewFinding {
        path: Some(path.to_owned()),
        ..blocking("Found")
    };
    let answer = |path| {
        let findings = vec![raise(path)];
        Some(reviewed(ReviewVerdict::RequestChanges, "s", findings))
    };
    let push = |content: &str| {
        let content = content.as_bytes();
        let pushed = h
            .repo
            .commit_on_branch("feat/review", "big.txt", content, "more");
        h.pull.lock().unwrap().0 = pushed;
    };
    let verified = ReviewBackendOutput {
        answer: ReviewerAnswer::Verification {
            summary: "verified".into(),
            findings: vec![raise("a.txt")],
            verification: vec![decided("correctness.1", CandidateDecision::Kept, Some(1))],
        },
        session_id: None,
    };
    let approve = || reviewed(ReviewVerdict::Approve, "fine", vec![]);
    h.roles.lock().unwrap().extend([
        ("correctness", Ok(answer("a.txt").unwrap())),
        ("compatibility", Ok(approve())),
        ("verifier", Ok(verified)),
    ]);
    let first = h.review("full", None).await;
    assert_eq!(first["review_mode"]["mode"], "split");
    push(&"line\n".repeat(500));
    let second = h.review("follow_up", answer("a.txt")).await;
    let warning = &second["loop"]["oscillation_warning"];
    assert_eq!(warning["consecutive_heads"], 2);
    assert!(h.last_prompt().contains(BAN));
    push(&"line\n".repeat(501));
    let third = h.review("follow_up", answer("c.txt")).await;
    let prompt = h.last_prompt();
    assert!(prompt.contains(BAN) && !prompt.contains("needs a boundary audit"));
    assert_eq!(
        recorded_lines(&h, &first).await,
        [Some(2), Some(502), Some(503)]
    );

    for (job, growth) in [
        (&first, Value::Null),
        (
            &second,
            json!({ "initial_lines": 2, "current_lines": 502, "delta_lines": 500, "growth_pct": 25_000 }),
        ),
        (
            &third,
            json!({ "initial_lines": 2, "current_lines": 503, "delta_lines": 501, "growth_pct": 25_050 }),
        ),
    ] {
        assert_eq!(job["loop"]["diff_growth"], growth);
        let params = json!({ "job_id": job["job_id"], "mode": "head", "max_lines": 100 });
        let page = h.call("reviewer.transcript", params).await;
        assert_eq!(page["has_more"], false);
        let mut events = page["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| serde_json::from_str::<Value>(line.as_str().unwrap()).unwrap())
            .filter(|record| record["event"] == "review_diff_growth");
        let event = events.next().unwrap_or_default();
        assert!(events.next().is_none());
        assert_eq!(event["round"].is_null(), growth.is_null());
        for field in [
            "initial_lines",
            "current_lines",
            "delta_lines",
            "growth_pct",
        ] {
            assert_eq!(event[field], growth[field], "{field}");
        }
        assert!(!event.to_string().contains(".txt"));
    }

    let db = rusqlite::Connection::open(h.svc.config().db_path()).unwrap();
    let set_payload = |job: &Value, payload: &str| {
        let sql = format!("UPDATE review_jobs SET payload_json = {payload} WHERE job_id = ?1");
        let changed = db.execute(&sql, (job["job_id"].as_str().unwrap(),));
        assert_eq!(changed.unwrap(), 1);
    };
    let with_mode = |size: &str| {
        format!(
            r#"'{{"findings":[],"resolutions":[],{size}"review_mode":{{"mode":"single","by":"later_review","lines":7}}}}'"#
        )
    };
    let (legacy, not_utf8) = (with_mode(""), "CAST(X'FF' AS TEXT)");
    for (payload, lines) in [
        (legacy.as_str(), Some(7)),
        (&with_mode(r#""changed_lines":9,"#), Some(9)),
        (&with_mode(r#""changed_lines":null,"#), None),
        (&with_mode(r#""changed_lines":"bad","#), None),
        (&with_mode(r#""changed_lines":-1,"#), None),
        (&with_mode(r#""changed_lines":1.5,"#), None),
        ("'[]'", None),
        ("NULL", None),
        ("X'FF'", None),
        (not_utf8, None),
        ("'{'", None),
    ] {
        set_payload(&first, payload);
        let recorded = recorded_lines(&h, &first).await;
        assert_eq!(recorded, [lines, Some(502), Some(503)], "{payload}");
    }
    let fourth = h.review("follow_up", answer("d.txt")).await;
    assert_eq!(fourth["state"], "completed");
    assert_eq!(fourth["loop"]["diff_growth"], Value::Null);

    db.execute(
        "UPDATE review_jobs SET state = 'stale' WHERE job_id = ?1",
        (fourth["job_id"].as_str().unwrap(),),
    )
    .unwrap();
    for (payload, lines) in [
        (legacy.as_str(), Some(7)),
        ("'{'", None),
        ("NULL", None),
        ("X'FF'", None),
        (not_utf8, None),
    ] {
        set_payload(&fourth, payload);
        let recorded = recorded_lines(&h, &first).await;
        assert_eq!(recorded, [None, Some(502), Some(503), lines], "{payload}");
        let track = ReviewTrackKey::primary("acme/loop", 5);
        let loop_id = first["loop_id"].as_str().unwrap();
        let history = h.svc.store().loop_history(track, loop_id).await.unwrap();
        let stale = history
            .stale_review
            .map(|(scope, mode)| (scope, mode.lines));
        let expected = lines.map(|lines| (ReviewScope::FollowUp, lines));
        assert_eq!(stale, expected, "{payload}");
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_docs_only_pr_too_large_to_show_stays_single() {
    let readme = format!("{}\n", "d".repeat(700)).repeat(900);
    let repo = TestGitRepo::with_pr_branch(
        "acme",
        "loop",
        "feat/review",
        &[("README.md", b"start\n")],
        &[("README.md", readme.as_bytes())],
    );
    let h = LoopHarness::configured(repo, |cfg| {
        cfg.review_mode = ReviewMode::Auto;
        cfg.split_min_lines = NonZeroU64::new(600);
    })
    .await;
    let done = h
        .review("full", Some(reviewed(ReviewVerdict::Approve, "s", vec![])))
        .await;
    assert!(h.last_prompt().contains("\n[begin cut diff "));
    assert_eq!(
        done["review_mode"],
        json!({ "mode": "single", "by": "docs", "lines": 901 })
    );
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn shadow_triage_records_each_head_locally_and_yields_to_a_label() {
    let repo = TestGitRepo::with_pr_branch(
        "acme",
        "loop",
        "feat/review",
        &[("contract/CONTRACT.md", b"start\n")],
        &[("contract/CONTRACT.md", b"changed\n")],
    );
    let h = LoopHarness::configured(repo, |cfg| cfg.review_mode = ReviewMode::Auto).await;
    h.labels.lock().unwrap().push("complexity: low");
    let request_changes = |finding: &str| {
        let findings = vec![blocking(finding)];
        Some(reviewed(ReviewVerdict::RequestChanges, "s", findings))
    };
    let first = h.review("full", request_changes("First")).await;
    assert_eq!(first["review_mode"]["by"], "label");
    assert_eq!(first["review_mode"]["mode"], "single");
    let store = h.svc.store();
    let rows = store.list_shadow_triage("Acme/Loop", 5).await.unwrap();
    let [row] = &rows[..] else {
        panic!("one record per head: {rows:?}")
    };
    let (head, base) = h.pull.lock().unwrap().clone();
    assert_eq!((&row.head_sha, &row.merge_base_sha), (&head, &base));
    assert_eq!(row.scope, ReviewScope::Full);
    assert_eq!(first["job_id"], row.job_id);
    assert_eq!(row.live_strategy, ReviewStrategy::Single);
    assert_eq!(
        serde_json::to_value(&row.assessment).unwrap(),
        json!({
            "policy_version": 1, "tier": "medium", "recommended_arm": "two_singles_or_second_read",
            "risk_floors": ["contract"], "changed_files_count": 1, "changed_lines": 2,
            "changed_crates_count": 1, "docs_only": true, "paths_truncated": false,
            "human_complexity_label": "complexity: low"
        })
    );

    let again = h.review("new_loop", request_changes("Second")).await;
    let rows = store.list_shadow_triage("acme/loop", 5).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(again["job_id"], rows[0].job_id);
    assert_eq!(rows[0].scope, ReviewScope::NewLoop);

    h.respond(&again, "1.1", "resolved").await;
    h.clock.set(1_700_000_100);
    let pushed =
        h.repo
            .commit_on_branch("feat/review", "crates/foreman-ipc/src/a.rs", b"a\n", "more");
    h.pull.lock().unwrap().0 = pushed.clone();
    let approve = || reviewed(ReviewVerdict::Approve, "s", vec![]);
    let later = h.review("follow_up", Some(approve())).await;
    assert_eq!(later["state"], "completed");
    let rows = store.list_shadow_triage("acme/loop", 5).await.unwrap();
    let heads: Vec<_> = rows.iter().map(|row| &row.head_sha).collect();
    assert_eq!(heads, [&head, &pushed]);
    assert_eq!(
        rows[1].assessment.risk_floors,
        [RiskFloor::Contract, RiskFloor::SecurityIsolation]
    );
    assert_eq!(rows[1].assessment.tier, ShadowTier::High);
    assert!(!rows[1].assessment.docs_only);

    rusqlite::Connection::open(h.svc.config().db_path())
        .unwrap()
        .execute_batch("DROP TABLE review_shadow_triage")
        .unwrap();
    let unrecorded = h.review("new_loop", Some(approve())).await;
    assert_eq!(unrecorded["state"], "completed");
    assert_eq!(unrecorded["verdict"], "approve");
    assert_eq!(unrecorded["review_mode"]["by"], "later_review");

    for request in h.gh_mock.received_requests().await.unwrap() {
        let (path, body) = (request.url.path(), String::from_utf8_lossy(&request.body));
        assert!(
            path == "/graphql"
                || request.method.as_str() == "GET"
                || path.ends_with("/reviews")
                || path.contains("/check-runs"),
            "{} {path}",
            request.method
        );
        assert!(!body.contains("shadow") && !body.contains("second_read"));
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_risk_floor_splits_only_the_first_review_of_a_loop_and_can_be_turned_off() {
    let approve = || reviewed(ReviewVerdict::Approve, "s", vec![]);
    for enabled in [true, false] {
        let repo = TestGitRepo::with_pr_branch(
            "acme",
            "loop",
            "feat/review",
            &[("contract/CONTRACT.md", b"start\n")],
            &[
                ("contract/CONTRACT.md", b"changed\n"),
                ("packaging/README.md", b"new\n"),
            ],
        );
        let h = LoopHarness::configured(repo, |cfg| {
            cfg.review_mode = ReviewMode::Auto;
            cfg.auto_split_risk_floors = enabled;
        })
        .await;
        let first = if enabled {
            let changes = reviewed(
                ReviewVerdict::RequestChanges,
                "s",
                vec![blocking("Lost write")],
            );
            let verified = ReviewBackendOutput {
                answer: ReviewerAnswer::Verification {
                    summary: "verified".into(),
                    findings: vec![blocking("Lost write")],
                    verification: vec![decided("correctness.1", CandidateDecision::Kept, Some(1))],
                },
                session_id: None,
            };
            h.roles.lock().unwrap().extend([
                ("correctness", Ok(changes)),
                ("compatibility", Ok(approve())),
                ("verifier", Ok(verified)),
            ]);
            h.review("full", None).await
        } else {
            let findings = vec![blocking("Lost write")];
            let changes = reviewed(ReviewVerdict::RequestChanges, "s", findings);
            h.review("full", Some(changes)).await
        };
        let (mode, expected) = if enabled {
            let floors = json!(["contract", "ci_release_infra"]);
            let expected =
                json!({ "mode": "split", "by": "risk_floor", "risk_floors": floors, "lines": 3 });
            let body = h.last_review_body(&h.gh_mock.received_requests().await.unwrap());
            assert!(body.contains(
                "Review mode: split (risk floor: contract, ci_release_infra; 3 changed lines)."
            ));
            ("split", expected)
        } else {
            let expected = json!({ "mode": "single", "by": "docs", "lines": 3 });
            ("single", expected)
        };
        assert_eq!(first["review_mode"], expected);
        let rows = h.svc.store().list_shadow_triage("acme/loop", 5).await;
        assert_eq!(rows.unwrap()[0].live_strategy.as_str(), mode);

        h.pull.lock().unwrap().0 =
            h.repo
                .commit_on_branch("feat/review", "contract/fix.md", b"fix\n", "fix");
        let later = h
            .review("follow_up", Some(closing(ReviewVerdict::Approve, &["1.1"])))
            .await;
        assert_eq!(
            later["review_mode"],
            json!({ "mode": "single", "by": "later_review", "lines": 4 })
        );
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_review_after_an_approval_sees_only_what_the_approval_does_not_cover() {
    let h = LoopHarness::start().await;
    let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
    h.review("full", approve()).await;

    h.pull.lock().unwrap().0 = h
        .repo
        .commit_on_branch("feat/review", "ci.txt", b"ci-fix\n", "ci");
    let (head, base) = h.pull.lock().unwrap().clone();
    for evidence in [
        json!({ "failed_check": "check" }),
        json!({ "context_text": "log" }),
        json!({ "failed_check": "check", "context_text": " \n" }),
    ] {
        let mut params = json!({
            "repo": "acme/loop", "pr": 5, "scope": "ci_fix",
            "head_sha": head, "base_sha": base, "base_ref_name": "main"
        });
        let evidence = evidence.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(evidence);
        let request = RpcRequest::new("reviewer.review", params);
        let refused = h.svc.handle_request(Some(PeerRole::Founder), request);
        assert_eq!(refused.await.error().unwrap().code, ERR_INVALID_PARAMS);
    }
    assert_eq!(h.review("ci_fix", approve()).await["verdict"], "approve");
    let prompt = h.last_prompt();
    let diff = block(&prompt, "diff");
    assert!(diff.contains("+ci-fix") && !diff.contains("+v2-from-pr"));

    let approved = h.pull.lock().unwrap().0.clone();
    let old_base = h.pull.lock().unwrap().1.clone();
    let base = h
        .repo
        .commit_on_branch("main", "other.txt", b"new-base\n", "base");
    let git = |args: &[&str]| h.repo.git(args);
    let head = || git(&["rev-parse", "HEAD"]);
    git(&["checkout", "--detach", &approved]);
    git(&["merge", "--no-edit", "main"]);
    let merged = head();
    git(&["checkout", "--detach", &approved]);
    git(&["commit", "--amend", "-m", "amended"]);
    let amended = head();
    h.repo.checkout("feat/review");
    git(&["rebase", "main"]);
    let rebased = head();
    let changed = h
        .repo
        .commit_file("feature.txt", b"not-reviewed\n", "sneak");
    for (index, sha) in [&merged, &amended, &rebased, &changed].iter().enumerate() {
        h.repo.push_ref(&format!("{sha}:refs/heads/pushed-{index}"));
    }
    let calls = h.calls.lock().unwrap().len();
    for (name, scope, head, base) in [
        ("a rebase that changes the PR", "rebase", &changed, &base),
        ("a CI fix that merges the base", "ci_fix", &merged, &base),
        (
            "a CI fix that rewrites the approval",
            "ci_fix",
            &amended,
            &old_base,
        ),
    ] {
        *h.pull.lock().unwrap() = (head.clone(), base.clone());
        let refused = h.review(scope, None).await;
        assert_eq!(refused["error_code"], "scope_mismatch", "{name}");
    }
    *h.pull.lock().unwrap() = (rebased, base);
    assert_eq!(h.calls.lock().unwrap().len(), calls);

    let rebase = h.review("rebase", approve()).await;
    assert_eq!(rebase["verdict"], "approve");
    assert_eq!(recorded_lines(&h, &rebase).await, [Some(2), None, None]);
    let prompt = h.last_prompt();
    assert!(block(&prompt, "approved diff").contains("+v2-from-pr"));
    let base_changes = block(&prompt, "base changes");
    assert!(base_changes.contains("+new-base") && !base_changes.contains("+v2-from-pr"));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_discussion_falls_back_to_a_fresh_session_with_the_whole_context() {
    let unavailable = || {
        Err(BackendError::NonZeroExit {
            status: Some(1),
            stderr: "no rollout found".into(),
        })
    };
    let answer = |session: &str| {
        Ok(discussed(
            FindingDisposition::Maintained,
            "still wrong",
            session,
        ))
    };
    let killed = || {
        Err(BackendError::NonZeroExit {
            status: None,
            stderr: "killed".into(),
        })
    };
    for (name, session, answers, resumed, state) in [
        (
            "same session",
            Some("s-1"),
            vec![answer("s-1")],
            vec![Some("s-1")],
            "completed",
        ),
        (
            "lost session",
            Some("s-1"),
            vec![unavailable(), answer("s-2")],
            vec![Some("s-1"), None],
            "completed",
        ),
        (
            "another session",
            Some("s-1"),
            vec![answer("s-9"), answer("s-2")],
            vec![Some("s-1"), None],
            "completed",
        ),
        (
            "no session",
            None,
            vec![answer("s-2")],
            vec![None],
            "completed",
        ),
        (
            "killed",
            Some("s-1"),
            vec![killed()],
            vec![Some("s-1")],
            "failed",
        ),
        (
            "timeout",
            Some("s-1"),
            vec![Err(BackendError::Timeout(Duration::ZERO))],
            vec![Some("s-1")],
            "failed",
        ),
    ] {
        let h = LoopHarness::start().await;
        let round = ReviewBackendOutput {
            session_id: session.map(str::to_owned),
            ..reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")])
        };
        let review = h.review("full", Some(round)).await;
        let params = json!({
            "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
            "finding_id": "1.1", "message": "it is intentional"
        });
        let done = h.job("reviewer.discuss", params, answers).await;
        assert_eq!(done["state"], state, "{name}");
        if state == "completed" {
            assert_eq!(
                done["resolutions"][0]["disposition"], "maintained",
                "{name}"
            );
        }
        let calls = h.calls.lock().unwrap().split_off(1);
        let sessions: Vec<_> = calls.iter().map(|call| call.session.as_deref()).collect();
        assert_eq!(sessions, resumed, "{name}");
        for BackendCall {
            session, prompt, ..
        } in &calls
        {
            let finding: Value = serde_json::from_str(block(prompt, "finding")).unwrap();
            assert_eq!(finding["body"], "First body", "{name}");
            let message = block(prompt, "answer from the implementer");
            assert_eq!(message, "it is intentional", "{name}");
            assert_eq!(prompt.contains("+v2-from-pr"), session.is_none(), "{name}");
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_rebase_that_moves_the_change_to_another_place_is_not_the_approved_one() {
    let file = |testing: &str, production: &str| {
        let body = |line: &str| format!("  a\n  b\n  c\n  {line}\n  d\n  e\n  f\n");
        format!(
            "fn testing\n{}fn production\n{}",
            body(testing),
            body(production)
        )
    };
    let (base, approved, moved) = (file("old", "old"), file("new", "old"), file("old", "new"));
    let h = LoopHarness::with_repo(TestGitRepo::with_pr_branch(
        "acme",
        "loop",
        "feat/review",
        &[("code.txt", base.as_bytes())],
        &[("code.txt", approved.as_bytes())],
    ))
    .await;
    let approve = reviewed(ReviewVerdict::Approve, "s", vec![]);
    h.review("full", Some(approve)).await;
    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "code.txt", moved.as_bytes(), "move");
    let refused = h.review("rebase", None).await;
    assert_eq!(refused["error_code"], "scope_mismatch");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_publication_keeps_the_findings_that_the_author_may_have_seen() {
    let refusal = || {
        let findings = vec![blocking("First")];
        Some(reviewed(ReviewVerdict::RequestChanges, "s", findings))
    };
    for (name, status, kept) in [
        ("review refused (422)", 422, false),
        ("review gateway error (502)", 502, true),
    ] {
        let h = LoopHarness::start().await;
        h.refuse_next_with_status("POST", "/repos/acme/loop/pulls/5/reviews", status)
            .await;
        let failed = h.review("full", refusal()).await;
        assert_eq!(failed["state"], "failed", "{name}");
        assert_eq!(failed["check_run_id"], 1, "{name}");
        let updates = h.check_updates(&failed["check_run_id"]).await;
        let terminal = updates.last().unwrap();
        assert_eq!(terminal["status"], "completed", "{name}");
        assert_eq!(terminal["conclusion"], "failure", "{name}");
        assert!(
            terminal["output"]["summary"]
                .as_str()
                .unwrap()
                .contains("github_error"),
            "{name}"
        );
        let next = h
            .review("follow_up", Some(closing(ReviewVerdict::Approve, &[])))
            .await;
        let shown = h.last_prompt().contains("[begin earlier rounds");
        assert_eq!(shown, kept, "{name}");
        let verdict = if kept { "request_changes" } else { "approve" };
        assert_eq!(next["verdict"], verdict, "{name}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_push_while_the_new_base_is_fetched_stops_the_review() {
    let h = LoopHarness::start().await;
    let (head, base) = h.pull.lock().unwrap().clone();
    let new_base = h
        .repo
        .commit_on_branch("main", "other.txt", b"new-base\n", "base");
    h.next_pulls.lock().unwrap().extend([
        (head.clone(), base),
        (head, new_base.clone()),
        ("d".repeat(40), new_base),
    ]);
    let approve = reviewed(ReviewVerdict::Approve, "s", vec![]);
    let (head, base) = h.pull.lock().unwrap().clone();
    h.answers.lock().unwrap().push_back(Ok(approve));
    let params = json!({
        "repo": "acme/loop", "pr": 5, "scope": "full",
        "head_sha": head, "base_sha": base, "base_ref_name": "main"
    });
    let job = h.call("reviewer.review", params).await;
    let request = RpcRequest::new("reviewer.wait", json!({ "job_id": job["job_id"] }));
    let done = h.svc.handle_request(Some(PeerRole::Founder), request);
    assert_eq!(done.await.error().unwrap().code, ERR_STALE_PR);
    let requests = h.gh_mock.received_requests().await.unwrap();
    assert!(!requests.iter().any(|r| r.url.path().ends_with("/reviews")));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn changes_too_large_to_show_are_reviewed_with_the_whole_diff() {
    let h = LoopHarness::start().await;
    let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
    h.review("full", approve()).await;
    let large = "x\n".repeat(60_000);
    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "large.txt", large.as_bytes(), "large");
    h.review("follow_up", approve()).await;
    let prompt = h.last_prompt();
    assert!(!prompt.contains("[begin changes since the last round"));
    assert!(block(&prompt, "diff").len() > large.len());
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_retargeted_pr_is_reviewed_whole_even_on_the_same_merge_base() {
    for pushed in [false, true] {
        let h = LoopHarness::start().await;
        let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
        let first = h.review("full", approve()).await;
        let base = h.pull.lock().unwrap().1.clone();
        h.retarget(&("release", base));
        if pushed {
            h.pull.lock().unwrap().0 =
                h.repo
                    .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");
        }

        let second = h.review("follow_up", approve()).await;
        assert_eq!(second["loop_id"], first["loop_id"]);
        let prompt = h.last_prompt();
        assert!(
            prompt.contains("Review the whole diff again"),
            "pushed: {pushed}"
        );
        assert!(!prompt.contains("[begin changes since the last round"));
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_follow_up_after_a_ruling_reads_the_current_issue_and_keeps_an_unanswered_divergence() {
    let decision = "### Decision, 2026-02-01 (founder)\nOnly the first source";
    let issue = json!({
        "number": 7, "title": "Every source", "body": decision,
        "repository": { "nameWithOwner": "acme/loop" }, "parent": null,
        "userContentEdits": { "nodes": [] }
    });
    for (name, nodes, body) in [
        ("readable", json!([issue]), json!(decision)),
        ("unreadable", json!([null]), Value::Null),
    ] {
        let h = LoopHarness::start().await;
        let diverging = ReviewFinding {
            category: FindingCategory::Divergence,
            severity: FindingSeverity::Medium,
            ..blocking("Other intent")
        };
        let raised = reviewed(ReviewVerdict::RequestChanges, "s", vec![diverging]);
        let first = h.review("full", Some(raised)).await;
        assert_eq!(first["loop"]["divergence"], json!(["1.1"]), "{name}");
        h.respond(&first, "1.1", "maintained").await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pull_context("t", "b", 1, nodes)),
            )
            .with_priority(1)
            .mount(&h.gh_mock)
            .await;

        for (open, pushed) in [("2.1", false), ("3.1", true)] {
            if pushed {
                h.pull.lock().unwrap().0 =
                    h.repo
                        .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");
            }
            let unanswered = closing(ReviewVerdict::Approve, &[]);
            let job = h.review("follow_up", Some(unanswered)).await;
            assert_eq!(job["verdict"], "request_changes", "{name}");
            assert_eq!(job["findings"][0]["severity"], "medium", "{name}");
            assert_eq!(job["loop"]["next"], "hand_back", "{name}");
            assert_eq!(job["loop"]["divergence"], json!([open]), "{name}");

            let prompt = h.last_prompt();
            let context = block(&prompt, "PR and linked issues");
            let context: Value = serde_json::from_str(context).unwrap();
            assert_eq!(context["linked_issues"][0]["current_body"], body, "{name}");
            let range = prompt.contains("[begin changes since the last round");
            assert_eq!(range, pushed, "{name}");
            for guidance in [
                "current linked-issue Decisions",
                "Keep a deferred scope divergence open",
            ] {
                assert!(prompt.contains(guidance), "{name}: {guidance}");
            }
            assert!(!prompt.contains("Review the whole diff again"), "{name}");
        }

        let settled = closing(ReviewVerdict::Approve, &["3.1"]);
        let settled = h.review("follow_up", Some(settled)).await;
        assert_eq!(settled["loop"]["next"], "stop", "{name}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_review_that_left_no_round_makes_the_next_one_whole() {
    let h = LoopHarness::start().await;
    let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
    let first = h.review("full", approve()).await;
    let (head, base) = h.pull.lock().unwrap().clone();
    let store = h.svc.store();
    let lost = store.admit_review_job(ReviewAdmission {
        track: ReviewTrackKey::primary("acme/loop", 5),
        scope: ReviewScope::FollowUp,
        loop_id: None,
        head_sha: &head,
        base_sha: &base,
        base_ref_name: "main",
        max_rounds: 5,
        now: 1_700_000_000,
        origin: None,
        facts: Default::default(),
    });
    let foreman_reviewerd::AdmitOutcome::Admitted(lost) = lost.await.unwrap() else {
        panic!("expected admission");
    };
    assert_eq!(first["loop_id"], lost.loop_id);
    let failed = JobCompletionUpdate {
        job_id: lost.job_id,
        state: JobState::Failed,
        verdict: None,
        summary: None,
        review_url: Some("https://gh/lost".into()),
        check_run_id: None,
        error_code: Some("github_error".into()),
        error_message: None,
        payload_json: None,
        updated_at: 1_700_000_000,
        completed_at: Some(1_700_000_000),
        timing: Default::default(),
    };
    store.complete_job(failed).await.unwrap();

    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");
    h.review("follow_up", approve()).await;
    let prompt = h.last_prompt();
    assert!(!prompt.contains("[begin changes since the last round"));
    assert!(block(&prompt, "diff").contains("+v2-from-pr"));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_that_cannot_be_recorded_fails_its_check() {
    let h = LoopHarness::start().await;
    let database = rusqlite::Connection::open(h.svc.config().db_path()).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail BEFORE UPDATE OF review_url ON review_rounds
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let approve = reviewed(ReviewVerdict::Approve, "s", vec![]);
    let failed = h.review("full", Some(approve)).await;
    assert_eq!(failed["error_code"], "internal_error");
    assert_eq!(failed["review_url"], "https://gh/r");
    assert!(
        failed["error_message"]
            .as_str()
            .unwrap()
            .contains("disk full")
    );
    let updates = h.check_updates(&failed["check_run_id"]).await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["status"], "completed");
    assert_eq!(updates[0]["conclusion"], "failure");
    let summary = updates[0]["output"]["summary"].as_str().unwrap();
    assert!(summary.contains("internal_error"));
    assert!(!summary.contains("disk full"));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_publishes_its_verdict_even_if_check_start_fails() {
    let h = LoopHarness::start().await;
    h.refuse_next_with_status("POST", "/repos/acme/loop/check-runs", 502)
        .await;
    let approve = reviewed(ReviewVerdict::Approve, "Approved", vec![]);
    let done = h.review("full", Some(approve)).await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["check_run_id"], 1);
    let checks = h.posted("/check-runs").await;
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["status"], "in_progress");
    assert_eq!(checks[1]["status"], "completed");
    assert_eq!(checks[1]["conclusion"], "success");
    let summary = checks[1]["output"]["summary"].as_str().unwrap();
    assert!(summary.ends_with("Approved"), "{summary}");
    let polled = json!({ "job_id": done["job_id"] });
    assert_eq!(h.call("reviewer.result", polled).await["check_run_id"], 1);
    assert!(h.check_updates(&done["check_run_id"]).await.is_empty());
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_updates_its_check_even_if_the_id_could_not_be_recorded_at_start() {
    let h = LoopHarness::start().await;
    rusqlite::Connection::open(h.svc.config().db_path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail BEFORE UPDATE OF check_run_id ON review_jobs
             WHEN NEW.state = 'running'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let approve = reviewed(ReviewVerdict::Approve, "Approved", vec![]);
    let done = h.review("full", Some(approve)).await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["check_run_id"], 1);
    assert_eq!(h.posted("/check-runs").await.len(), 1);
    let updates = h.check_updates(&done["check_run_id"]).await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["status"], "completed");
    assert_eq!(updates[0]["conclusion"], "success");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn ignored_findings_pile_up_only_as_far_as_the_result_can_be_read() {
    let h = LoopHarness::start().await;
    for round in 1..=4 {
        let findings = (0..60).map(|n| ReviewFinding {
            body: "b".repeat(4_000),
            ..blocking(&format!("Round {round}, finding {n}"))
        });
        let answer = reviewed(ReviewVerdict::RequestChanges, "s", findings.collect());
        let result = h.review("follow_up", Some(answer)).await;
        assert_eq!(result["state"], "completed");
        assert_eq!(result["findings"].as_array().unwrap().len(), 60 * round);
        assert!(result.to_string().len() < 512 * 1024, "round {round}");
    }
    let huge = ReviewFinding {
        body: "\u{1b}".repeat(170_000),
        ..blocking("Huge")
    };
    let answer = reviewed(ReviewVerdict::RequestChanges, "s", vec![huge]);
    let failed = h.review("follow_up", Some(answer)).await;
    assert_eq!(failed["error_code"], "backend_error");
    assert_eq!(failed["review_url"], Value::Null);
    h.svc.store().shutdown().await.unwrap();
}

impl LoopHarness {
    async fn discuss(
        &self,
        review: &Value,
        finding: &str,
        disposition: FindingDisposition,
    ) -> Value {
        let params = json!({
            "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"],
            "round": review["round"], "finding_id": finding, "message": "it is intentional",
            "reviewer_id": review["reviewer_id"]
        });
        let answer = discussed(disposition, &format!("about {finding}"), "s");
        self.job("reviewer.discuss", params, vec![Ok(answer)]).await
    }

    /// Records the implementer's position on a finding of round 1, as `pair respond` does.
    async fn respond(&self, review: &Value, finding: &str, disposition: &str) {
        let params = json!({
            "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
            "finding_id": finding, "response": format!("answer to {finding}"),
            "disposition": disposition, "reviewer_id": review["reviewer_id"]
        });
        self.call("reviewer.respond", params).await;
    }

    fn merge_plan_params(&self) -> Value {
        let (head, base) = self.pull.lock().unwrap().clone();
        json!({
            "repo": "acme/loop", "pr": 5, "head_sha": head, "base_sha": base,
            "base_ref_name": *self.base_ref.lock().unwrap(), "default_branch": "main",
            "declaration_identity": "1".repeat(64), "issues": []
        })
    }

    async fn merge_plan(&self) -> Value {
        self.call("reviewer.merge_plan", self.merge_plan_params())
            .await
    }

    /// Whether `pair merge-plan` lets the current head be armed.
    async fn arms(&self) -> bool {
        self.merge_plan().await["arm"].as_bool().unwrap()
    }

    /// The first reason that `pair merge-plan` gives against the current head.
    async fn refusal(&self) -> String {
        let plan = self.merge_plan().await;
        assert_eq!(plan["arm"], false, "{plan}");
        plan["reasons"][0].as_str().unwrap().to_owned()
    }

    /// Every write to a check run, as its ID and the state it shows.
    async fn check_writes(&self) -> Vec<String> {
        let mut created = 0;
        let requests = self.gh_mock.received_requests().await.unwrap();
        let writes = requests.iter().filter_map(|r| {
            let (_, id) = r.url.path().split_once("/loop/check-runs")?;
            let id = id.trim_start_matches('/').parse().unwrap_or_else(|_| {
                created += 1;
                created
            });
            Some(format!("{id} {}", shown_by(&r.body_json().unwrap())))
        });
        writes.collect()
    }

    /// The bodies POSTed to routes that end with `suffix`.
    async fn posted(&self, suffix: &str) -> Vec<Value> {
        let requests = self.gh_mock.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with(suffix))
            .map(|r| r.body_json().unwrap())
            .collect()
    }

    async fn check_updates(&self, id: &Value) -> Vec<Value> {
        let path = format!("/repos/acme/loop/check-runs/{id}");
        self.gh_mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PATCH" && r.url.path() == path)
            .map(|r| r.body_json().unwrap())
            .collect()
    }
}

#[tokio::test]
async fn merge_plan_requires_failed_pr_evidence_to_be_cleared() {
    let h = LoopHarness::start().await;
    let (head, base) = h.pull.lock().unwrap().clone();
    seed_approved_round(&h.svc, ("acme/loop", 5), &head, &base, 1_700_000_000).await;
    let failure = format!("## Checks\nEvidence result: fail {head} cargo test red");
    let covered = format!(
        "{failure}\nEvidence result: pass {head} cargo test all\nEvidence covers: {head} cargo test all => cargo test red"
    );
    let superseded = format!("{failure}\nEvidence result: pass {head} cargo test red");
    let earlier = format!("## Checks\nEvidence result: fail {base} cargo test red");
    let blocked = Ok(Some("evidence result failed: cargo test red"));
    let merge_plan = |params| {
        h.svc.handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("reviewer.merge_plan", params),
        )
    };
    let cases = [
        (pull_evidence(&head, &failure), None, blocked),
        (pull_evidence(&head, &covered), None, Ok(None)),
        (pull_evidence(&head, &superseded), None, Ok(None)),
        (pull_evidence(&head, &earlier), None, Ok(None)),
        (pull_evidence(&head, &earlier), Some("once-per-pr"), blocked),
        (pull_evidence(&base, ""), None, Err(ERR_STALE_PR)),
        (ResponseTemplate::new(404), None, Err(ERR_GITHUB_ERROR)),
    ];
    let responses = Mutex::new(
        cases
            .iter()
            .map(|(live, _, _)| live.clone())
            .collect::<VecDeque<_>>(),
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/loop/pulls/5"))
        .respond_with(move |_: &wiremock::Request| {
            responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ResponseTemplate::new(400))
        })
        .with_priority(1)
        .expect(cases.len() as u64)
        .mount(&h.gh_mock)
        .await;
    for (_, policy, expected) in cases {
        let mut params = h.merge_plan_params();
        if let Some(policy) = policy {
            params["evidence_repeat"] = json!(policy);
        }
        let result = merge_plan(params).await;
        match expected {
            Ok(reason) => {
                let plan = result.result().unwrap_or_else(|| panic!("{result:?}"));
                assert_eq!(plan["arm"], reason.is_none(), "{plan}");
                assert_eq!(plan["reasons"], json!(reason.as_slice()), "{plan}");
            }
            Err(code) => assert_eq!(result.error().unwrap().code, code),
        }
    }
    let mut params = h.merge_plan_params();
    params["pr_body"] = json!("caller-supplied fixture");
    assert_eq!(
        merge_plan(params).await.error().unwrap().code,
        ERR_INVALID_PARAMS
    );
    h.svc.store().shutdown().await.unwrap();
}

struct PlanEvidence {
    body: Value,
    commits: ResponseTemplate,
}

async fn harness_with_plan_evidence(
    repo: (TestGitRepo, String, String),
) -> (LoopHarness, Arc<Mutex<PlanEvidence>>) {
    let h = LoopHarness::with_repo(repo).await;
    let (head, base) = h.pull.lock().unwrap().clone();
    seed_approved_round(&h.svc, ("acme/loop", 5), &head, &base, 1_700_000_000).await;
    let evidence = Arc::new(Mutex::new(PlanEvidence {
        body: Value::Null,
        commits: ResponseTemplate::new(500),
    }));
    let shown = Arc::clone(&evidence);
    Mock::given(method("GET"))
        .and(path("/repos/acme/loop/pulls/5"))
        .respond_with(move |_: &wiremock::Request| {
            let body = shown.lock().unwrap().body.clone();
            ResponseTemplate::new(200)
                .set_body_json(json!({ "head": { "sha": head }, "body": body }))
        })
        .with_priority(1)
        .mount(&h.gh_mock)
        .await;
    let shown = Arc::clone(&evidence);
    Mock::given(method("GET"))
        .and(path("/repos/acme/loop/pulls/5/commits"))
        .respond_with(move |_: &wiremock::Request| shown.lock().unwrap().commits.clone())
        .mount(&h.gh_mock)
        .await;
    (h, evidence)
}

fn assert_plan(plan: &Value, expected: Option<&str>, name: &str) {
    assert_eq!(plan["arm"], expected.is_none(), "{name}: {plan}");
    let reasons = plan["reasons"].as_array().unwrap();
    assert_eq!(
        reasons.len(),
        usize::from(expected.is_some()),
        "{name}: {plan}"
    );
    if let Some(expected) = expected {
        assert!(
            reasons[0].as_str().unwrap().contains(expected),
            "{name}: {plan}"
        );
    }
}

#[tokio::test]
async fn merge_plan_verifies_the_red_commit_against_the_pr_history() {
    let (repo, base, red) = TestGitRepo::with_pr_branch(
        "acme",
        "loop",
        "feat/review",
        &[("src/lib.rs", b"v1\n")],
        &[("tests/bug.rs", b"fails\n")],
    );
    let fix = repo.commit_on_branch("feat/review", "src/lib.rs", b"v2\n", "fix");
    repo.git(&["mv", "src/lib.rs", "tests/lib.rs"]);
    let moved = repo.commit_all("move code into tests");
    let late = repo.commit_on_branch("feat/review", "tests/late.rs", b"late\n", "late test");
    let (h, evidence) = harness_with_plan_evidence((repo, base.clone(), late.clone())).await;

    let history = [(&red, &base), (&fix, &red), (&moved, &fix), (&late, &moved)]
        .map(|(sha, parent)| json!({ "sha": sha, "parents": [{ "sha": parent }] }));
    let complete = ResponseTemplate::new(200).set_body_json(&history);
    let names = |sha: &str| json!(format!("## Checks\nRed commit: {sha}"));
    let unreadable = Some("could not read the complete PR commit history");
    for (name, required, body, commits, expected) in [
        ("red first", true, names(&red), &complete, None),
        ("short red", false, names(&red[..10]), &complete, None),
        (
            "test commit after the fix",
            false,
            names(&late),
            &complete,
            Some("a commit before the red commit touches a non-test path"),
        ),
        (
            "fix named as red",
            true,
            names(&fix),
            &complete,
            Some("red commit touches a non-test path"),
        ),
        (
            "commit outside the PR",
            true,
            names(&base),
            &complete,
            Some("absent from PR history"),
        ),
        ("not required", false, Value::Null, &complete, None),
        (
            "missing marker",
            true,
            Value::Null,
            &complete,
            Some("no `Red commit:` line"),
        ),
        (
            "unreadable history",
            true,
            names(&red),
            &ResponseTemplate::new(404),
            unreadable,
        ),
        (
            "history that ends before the head",
            true,
            names(&red),
            &ResponseTemplate::new(200).set_body_json(&history[..2]),
            unreadable,
        ),
        (
            "history that never ends",
            true,
            names(&red),
            &ResponseTemplate::new(200).set_body_json(vec![&history[0]; 100]),
            unreadable,
        ),
        (
            "parent missing from the mirror",
            true,
            names(&red),
            &ResponseTemplate::new(200).set_body_json([
                json!({ "sha": red, "parents": [{ "sha": "9".repeat(40) }] }),
                history[3].clone(),
            ]),
            unreadable,
        ),
    ] {
        *evidence.lock().unwrap() = PlanEvidence {
            body,
            commits: commits.clone(),
        };
        let mut params = h.merge_plan_params();
        if required {
            params["red_commit_required"] = json!(true);
        }
        let plan = h.call("reviewer.merge_plan", params).await;
        assert_plan(&plan, expected, name);
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn merge_plan_verifies_screens_when_the_caller_requires_them() {
    let (h, evidence) = harness_with_plan_evidence(create_pr_repo("acme", "loop")).await;
    let screen = |label: &str| {
        json!(format!(
            "## Screens\n{label}\n![Home](https://github.com/Acme/Loop/blob/{}/fix/home.png?raw=true)",
            "a".repeat(40)
        ))
    };
    let before = screen("**Before** · main · 1440 px");
    let regression = json!({ "regression-only": ["qa/home.json"] });
    for (name, screens, body, expected) in [
        ("omitted", Value::Null, Value::Null, None),
        ("not required", json!("not-required"), Value::Null, None),
        ("labelled image", json!("required"), before.clone(), None),
        (
            "missing section",
            json!("required"),
            Value::Null,
            Some("https://github.com/acme/loop/blob/<40-hex commit sha>"),
        ),
        (
            "optional regression image",
            regression.clone(),
            Value::Null,
            None,
        ),
        (
            "regression image",
            regression.clone(),
            screen("**Regression check** · qa/home.json · 1440 px"),
            None,
        ),
        (
            "regression image labelled Before",
            regression,
            before,
            Some("starting **Regression check**"),
        ),
    ] {
        evidence.lock().unwrap().body = body;
        let mut params = h.merge_plan_params();
        if !screens.is_null() {
            params["screens"] = screens;
        }
        let plan = h.call("reviewer.merge_plan", params).await;
        assert_plan(&plan, expected, name);
    }
    for paths in [json!([]), json!(["qa/a b.json"]), json!([""])] {
        let mut params = h.merge_plan_params();
        params["screens"] = json!({ "regression-only": paths });
        let request = RpcRequest::new("reviewer.merge_plan", params);
        let refused = h.svc.handle_request(Some(PeerRole::Founder), request).await;
        assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn reviewer_roles_file_supplies_the_discussion_and_closing_approval_profile() {
    use FindingDisposition::{Maintained, Resolved, Withdrawn};
    let h = LoopHarness::start().await;
    let head = h.pull.lock().unwrap().0.clone();
    let findings = vec![blocking("First"), blocking("Second")];
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", findings);
    let review = h.review("full", Some(refusal)).await;
    assert_eq!(
        review["loop"],
        json!({
            "next": "re_review", "reason": "findings remain",
            "round": 1, "max_rounds": 5, "rounds_left": 4
        })
    );

    for (finding, disposition) in [("1.1", Withdrawn), ("1.2", Maintained)] {
        let kept = h.discuss(&review, finding, disposition).await;
        assert_eq!(kept["verdict"], "request_changes", "{finding}");
        assert_eq!(kept["review_url"], Value::Null, "{finding}");
    }
    assert_eq!(h.posted("/reviews").await.len(), 1);
    assert_eq!(h.posted("/check-runs").await.len(), 1);
    assert!(!h.arms().await);

    h.write_roles_file("{", 0o644);
    assert_eq!(h.refusal().await, "review-policy-unavailable");
    h.write_roles_file(&reviewer_roles("opus", "xhigh"), 0o644);
    assert_eq!(h.refusal().await, "review-policy-changed");
    let settled = h.discuss(&review, "1.2", Resolved).await;
    assert_eq!(settled["loop"]["next"], "stop");
    assert_eq!(settled["verdict"], "approve");
    assert_eq!(settled["review_url"], "https://gh/r");
    let approval = h.posted("/reviews").await.pop().unwrap();
    assert_eq!(approval["event"], "APPROVE");
    assert_eq!(approval["commit_id"], json!(head));
    let body = approval["body"].as_str().unwrap();
    assert_eq!(
        h.calls.lock().unwrap().last().unwrap().profile,
        (
            HarnessKind::Claude,
            "opus".to_owned(),
            ReviewerEffort::Xhigh
        )
    );
    assert!(
        body.ends_with("Review performed by Opus, effort xhigh"),
        "{body}"
    );
    assert!(
        !body.contains("First") && !body.contains("Second"),
        "{body}"
    );
    assert_eq!(h.refusal().await, "review-failed-closed");
    assert!(!h.check_writes().await.contains(&"1 success".to_owned()));

    let approve = || Some(reviewed(ReviewVerdict::Approve, "s", vec![]));
    h.review("new_loop", approve()).await;
    let writes = h.check_writes().await;
    assert_eq!(writes.last().unwrap(), "2 success");
    let plan = h.merge_plan().await;
    assert_eq!(plan["arm"], true);
    assert!(plan.get("panel").is_none());

    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.2", "message": "one more thing"
    });
    let request = RpcRequest::new("reviewer.discuss", params);
    let refused = h.svc.handle_request(Some(PeerRole::Founder), request);
    assert_eq!(refused.await.error().unwrap().code, ERR_INVALID_PARAMS);
    assert_eq!(h.posted("/check-runs").await.len(), 2);

    h.pull.lock().unwrap().0 = h
        .repo
        .commit_on_branch("feat/review", "ci.txt", b"ci-fix\n", "ci");
    assert!(!h.arms().await);
    let fixed = h.review("ci_fix", approve()).await;
    assert_eq!(fixed["loop"]["next"], "stop");
    assert_eq!(fixed["loop"]["rounds_left"], 4);
    assert_eq!(fixed["loop"]["ci_fix"], 1);
    assert_eq!(fixed["loop"]["max_ci_fixes"], 2);
    let prompt = h.last_prompt();
    assert!(!block(&prompt, "diff").contains("+v2-from-pr"));
    assert!(h.arms().await);

    let earlier = json!({ "job_id": review["job_id"] });
    assert_eq!(h.call("reviewer.result", earlier).await, review);
    h.svc.store().shutdown().await.unwrap();
}

const TRACKS: [&str; 2] = ["primary", "secondary"];

fn secondary_profile() -> ReviewerProfile {
    ReviewerProfile {
        reviewer_id: "secondary".into(),
        backend: HarnessKind::Claude,
        model: "opus".into(),
        effort: ReviewerEffort::Medium,
    }
}

fn approval() -> Result<ReviewBackendOutput, BackendError> {
    Ok(reviewed(ReviewVerdict::Approve, "s", vec![]))
}

fn advisory() -> ReviewFinding {
    ReviewFinding {
        severity: FindingSeverity::Low,
        ..blocking("Advice")
    }
}

fn advice() -> Result<ReviewBackendOutput, BackendError> {
    Ok(reviewed(ReviewVerdict::Comment, "s", vec![advisory()]))
}

fn changes_and_advice() -> Result<ReviewBackendOutput, BackendError> {
    let findings = vec![blocking("Must fix"), advisory()];
    Ok(reviewed(ReviewVerdict::RequestChanges, "s", findings))
}

fn request_for_changes() -> Result<ReviewBackendOutput, BackendError> {
    let findings = vec![blocking("Finding")];
    Ok(reviewed(ReviewVerdict::RequestChanges, "s", findings))
}

impl LoopHarness {
    /// Requires the primary reviewer and `secondary`.
    async fn with_panel(configure: impl FnOnce(&mut ReviewerConfig)) -> Self {
        Self::configured(create_pr_repo("acme", "loop"), |cfg| {
            cfg.secondary_panel.push(secondary_profile());
            configure(cfg);
        })
        .await
    }

    fn track_params(&self, reviewer: &str) -> Value {
        let (head, base) = self.pull.lock().unwrap().clone();
        json!({
            "repo": "acme/loop", "pr": 5, "reviewer_id": reviewer,
            "head_sha": head, "base_sha": base, "base_ref_name": *self.base_ref.lock().unwrap()
        })
    }

    async fn track(
        &self,
        reviewer: &str,
        answer: Result<ReviewBackendOutput, BackendError>,
    ) -> Value {
        let params = self.track_params(reviewer);
        self.job("reviewer.review", params, vec![answer]).await
    }

    /// Admits a review of `reviewer` that the service does not run.
    async fn admit(&self, reviewer: &str) -> AdmittedReviewJob {
        let (head, base) = self.pull.lock().unwrap().clone();
        let (harness, model, effort) = match reviewer {
            "primary" => (HarnessKind::Codex, "gpt-6.2-sol", "high"),
            _ => (HarnessKind::Claude, "opus", "medium"),
        };
        let admitted = self.svc.store().admit_review_job(ReviewAdmission {
            track: ReviewTrackKey {
                repo: "acme/loop",
                pr_number: 5,
                reviewer_id: reviewer,
            },
            scope: ReviewScope::Full,
            loop_id: None,
            head_sha: &head,
            base_sha: &base,
            base_ref_name: "main",
            max_rounds: 5,
            now: 1_700_000_000,
            origin: None,
            facts: AdmissionFacts {
                harness: Some(harness),
                model: Some(model.to_owned()),
                effort: Some(effort.to_owned()),
                ..AdmissionFacts::default()
            },
        });
        let foreman_reviewerd::AdmitOutcome::Admitted(job) = admitted.await.unwrap() else {
            panic!("expected admission");
        };
        job
    }

    /// Leaves a review of `reviewer` running, as a daemon that died would.
    async fn abandon_review(&self, reviewer: &str) -> AdmittedReviewJob {
        let job = self.admit(reviewer).await;
        let (head, base) = self.pull.lock().unwrap().clone();
        let shas = (head.as_str(), base.as_str(), base.as_str());
        let store = self.svc.store();
        let running = store.mark_job_running(&job.job_id, shas, 1_700_000_000);
        assert!(running.await.unwrap());
        job
    }

    /// Stores the end of a job, as a daemon that died right after it would.
    async fn store_end(&self, job: &AdmittedReviewJob, state: JobState) {
        let ended = self.svc.store().complete_job(JobCompletionUpdate {
            job_id: job.job_id.clone(),
            state,
            verdict: None,
            summary: None,
            review_url: None,
            check_run_id: None,
            error_code: None,
            error_message: None,
            payload_json: None,
            updated_at: 1_700_000_000,
            completed_at: Some(1_700_000_000),
            timing: Default::default(),
        });
        assert!(ended.await.unwrap());
    }

    async fn lagging(&self) -> Vec<String> {
        let panels = self.svc.store().list_unreconciled_panel_heads().await;
        let heads = panels.unwrap().into_iter();
        heads.map(|panel| panel.anchor.merge_base_sha).collect()
    }

    /// Makes the database refuse the changes of a panel's check run that match `when`.
    fn refuse_run_changes(&self, when: Option<&str>) {
        let database = rusqlite::Connection::open(self.svc.config().db_path()).unwrap();
        let trigger = when.map_or("DROP TRIGGER refuse_run".to_owned(), |when| {
            format!(
                "CREATE TRIGGER refuse_run BEFORE UPDATE OF check_run_id ON review_panel_heads
                 WHEN {when} BEGIN SELECT RAISE(ABORT, 'disk full'); END"
            )
        });
        database.execute_batch(&trigger).unwrap();
    }

    /// Puts a second commit on the PR. The first becomes `release`, so the PR has another merge base
    /// there than on `main`. Returns both bases.
    async fn with_release_branch(&self) -> [(&'static str, String); 2] {
        let (first, main) = self.pull.lock().unwrap().clone();
        let head = self
            .repo
            .commit_on_branch("feat/review", "second.txt", b"2\n", "second");
        self.pull.lock().unwrap().0 = head;
        [("main", main), ("release", first)]
    }

    fn retarget(&self, (branch, base): &(&'static str, String)) {
        *self.base_ref.lock().unwrap() = branch;
        self.pull.lock().unwrap().1.clone_from(base);
    }
}

#[tokio::test]
async fn the_check_succeeds_only_after_every_required_reviewer_approved_the_head() {
    for order in [TRACKS, ["secondary", "primary"]] {
        let h = LoopHarness::with_panel(|_| {}).await;
        for (id, answer) in [(1, approval as fn() -> _), (2, advice)] {
            let first = h.track(order[0], answer()).await;
            assert_eq!(first["loop"]["next"], "stop", "{order:?}");
            assert_eq!(first["check_run_id"], id, "{order:?}");
            assert_eq!(h.refusal().await, "review-pending", "{order:?}");
            let second = h.track(order[1], answer()).await;
            assert_eq!(second["check_run_id"], id, "{order:?}");
            assert_eq!(second["verdict"], "approve", "{order:?}");
            assert!(h.arms().await, "{order:?}");
            let writes = h.check_writes().await;
            let expected = [format!("{id} in_progress"), format!("{id} success")];
            assert_eq!(writes[writes.len() - 2..], expected, "{order:?}");

            h.svc.recover_orphaned_jobs().await.unwrap();
            assert_eq!(h.check_writes().await.len(), 2 * id, "{order:?}");

            h.pull.lock().unwrap().0 =
                h.repo
                    .commit_on_branch("feat/review", "next.txt", &[b'0' + id as u8], "next");
            assert_eq!(h.refusal().await, "review-missing", "{order:?}");
        }
        for (post, reviewer) in h.posted("/reviews").await.iter().zip(order.iter().cycle()) {
            let event = if *reviewer == "secondary" {
                "COMMENT"
            } else {
                "APPROVE"
            };
            assert_eq!(post["event"], event, "{order:?}");
            assert_eq!(post["comments"], json!([]), "{order:?}");
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

/// A PR that changes a workflow, whose directory only GitHub's case-insensitive rules match.
fn workflow_pr() -> (TestGitRepo, String, String) {
    let files: [(&str, &[u8]); 1] = [(".GITHUB/WORKFLOWS/ci.yml", b"on: push\n")];
    TestGitRepo::with_pr_branch("acme", "loop", "feat/review", &[("a", b"a")], &files)
}

fn workflow_profile(id: &str) -> ReviewerProfile {
    ReviewerProfile {
        reviewer_id: id.into(),
        ..secondary_profile()
    }
}

impl LoopHarness {
    /// Restarts the daemon on its state with another configuration. No model may run afterwards.
    async fn reconfigure(&mut self, configure: impl FnOnce(&mut ReviewerConfig)) {
        self.svc.store().shutdown().await.unwrap();
        let mut config = self.svc.config().clone();
        configure(&mut config);
        self.svc = build_service_with_config(
            config,
            Arc::new(StubBroker::with_openai()),
            Arc::new(ScriptedBackend(Arc::new(|_, _| unreachable!()))),
            self.clock.clone(),
        );
        self.svc.recover_orphaned_jobs().await.unwrap();
    }
}

#[tokio::test]
async fn a_workflow_change_needs_every_workflow_reviewer_through_restarts_and_retargets() {
    const CHECKLIST_TRIGGER: &str = "pull_request_target";
    let mut h = LoopHarness::configured(workflow_pr(), |cfg| {
        cfg.secondary_panel.push(secondary_profile());
        cfg.workflow_panel = ["wf-a", "wf-b"].map(workflow_profile).to_vec();
    })
    .await;
    let ping = h.call("reviewer.ping", Value::Null).await;
    assert_eq!(ping["workflow_panel_tracks"], 3);
    let success = async |h: &LoopHarness| {
        let writes = h.check_writes().await;
        writes.iter().any(|write| write.ends_with(" success"))
    };
    let [main, release] = h.with_release_branch().await;

    h.retarget(&release);
    for reviewer in TRACKS {
        h.track(reviewer, approval()).await;
        assert!(!h.last_prompt().contains(CHECKLIST_TRIGGER), "{reviewer}");
    }
    assert!(h.arms().await);

    h.retarget(&main);
    let plan = h.merge_plan().await;
    assert_eq!(plan["reasons"], json!(["review-missing"]));
    assert!(plan.get("review_verdict").is_none(), "{plan}");
    let unreviewed =
        ["primary", "wf-a", "wf-b"].map(|id| json!({"reviewer_id": id, "verdict": null}));
    let expected = json!({ "tracks": unreviewed, "approvals": 0 });
    assert_eq!(plan["panel"], expected);
    let before = h.check_writes().await.len();
    for reviewer in ["primary", "wf-a"] {
        h.track(reviewer, approval()).await;
        assert!(h.last_prompt().contains(CHECKLIST_TRIGGER), "{reviewer}");
        h.svc.recover_orphaned_jobs().await.unwrap();
        assert_eq!(h.refusal().await, "review-pending", "{reviewer}");
    }
    let writes = h.check_writes().await.split_off(before);
    assert!(
        writes.iter().all(|write| write == "2 in_progress"),
        "{writes:?}"
    );

    h.refuse_next_with_status("PATCH", "/repos/acme/loop/check-runs/2", 422)
        .await;
    h.track("wf-b", approval()).await;
    assert_eq!(h.refusal().await, "review-check-unreconciled");
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert!(success(&h).await);
    let plan = h.merge_plan().await;
    assert_eq!(plan["arm"], true, "{plan}");
    let tracks = plan["panel"]["tracks"].as_array().unwrap().iter();
    let tracks: Vec<_> = tracks.map(|track| &track["reviewer_id"]).collect();
    assert_eq!(tracks, ["primary", "wf-a", "wf-b"]);

    h.reconfigure(|cfg| cfg.workflow_panel.truncate(1)).await;
    assert_eq!(h.refusal().await, "review-policy-changed");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reviewer_that_the_comparison_does_not_require_spends_no_allowance() {
    for (repo, unneeded, required) in [
        (create_pr_repo("acme", "loop"), "wf", "secondary"),
        (workflow_pr(), "secondary", "wf"),
    ] {
        let h = LoopHarness::configured(repo, |cfg| {
            cfg.secondary_panel.push(secondary_profile());
            cfg.workflow_panel.push(workflow_profile("wf"));
            cfg.pr_job_allowance = Some(2);
        })
        .await;
        let discussion = json!({
            "repo": "acme/loop", "pr": 5, "loop_id": "loop", "round": 1, "finding_id": "1.1",
            "message": "why", "reviewer_id": unneeded
        });
        for (op, params) in [
            ("reviewer.review", h.track_params(unneeded)),
            ("reviewer.discuss", discussion),
        ] {
            let request = RpcRequest::new(op, params);
            let refused = h.svc.handle_request(Some(PeerRole::Founder), request).await;
            let error = refused.error().unwrap();
            assert_eq!(error.code, ERR_INVALID_PARAMS, "{op}");
        }
        if required == "wf" {
            let [_, release] = h.with_release_branch().await;
            let head = h.pull.lock().unwrap().0.clone();
            h.next_pulls.lock().unwrap().push_back((head, release.1));
            let params = h.track_params(unneeded);
            let retargeted = h.job("reviewer.review", params, vec![]).await;
            assert_eq!(retargeted["error_code"], ERR_INVALID_PARAMS);
        }
        for reviewer in ["primary", required] {
            let done = h.track(reviewer, approval()).await;
            assert_eq!(done["state"], "completed", "{reviewer}");
        }
        assert!(h.arms().await, "{required}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_incomplete_file_list_leaves_a_configured_workflow_panel_undecided() {
    let dir = ["d".repeat(200), "e".repeat(200), "f".repeat(200)].join("/");
    let paths: Vec<_> = (0..1800).map(|n| format!("{dir}/{n}")).collect();
    let files: Vec<_> = paths.iter().map(|p| (p.as_str(), &b"x"[..])).collect();
    let repo = TestGitRepo::with_pr_branch("acme", "loop", "feat/review", &[("a", b"a")], &files);
    let mut h = LoopHarness::with_repo(repo).await;
    h.track("primary", approval()).await;
    assert!(h.arms().await);

    let written = h.check_writes().await;
    h.reconfigure(|cfg| cfg.workflow_panel.push(workflow_profile("wf-a")))
        .await;
    assert_eq!(h.refusal().await, "review-comparison-unverified");
    let params = h.track_params("primary");
    let undecided = h.job("reviewer.review", params, vec![]).await;
    assert_eq!(undecided["state"], "failed");
    assert_eq!(undecided["error_code"], "workspace_error");
    assert_eq!(h.refusal().await, "review-comparison-unverified");
    let after = h.check_writes().await.split_off(written.len());
    assert!(!after.iter().any(|w| w.ends_with(" success")), "{after:?}");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_approval_from_before_panels_counts_only_while_one_reviewer_is_required() {
    let workflow_panel =
        |cfg: &mut ReviewerConfig| cfg.workflow_panel = vec![workflow_profile("wf")];
    let ordinary = create_pr_repo("acme", "loop");
    for (h, reason) in [
        (LoopHarness::start().await, None),
        (
            LoopHarness::configured(ordinary, workflow_panel).await,
            None,
        ),
        (
            LoopHarness::with_repo(workflow_pr()).await,
            Some("review-missing"),
        ),
        (
            LoopHarness::configured(workflow_pr(), workflow_panel).await,
            Some("review-missing"),
        ),
        (
            LoopHarness::with_panel(|_| {}).await,
            Some("review-missing"),
        ),
    ] {
        let (head, base) = h.pull.lock().unwrap().clone();
        seed_approved_round(&h.svc, ("acme/loop", 5), &head, &base, 1_700_000_000).await;
        assert_plan(&h.merge_plan().await, reason, "before panels");
        if reason.is_none() {
            for state in [JobState::Failed, JobState::Cancelled, JobState::Stale] {
                let newer = h.admit("primary").await;
                assert_eq!(h.refusal().await, "review-pending", "{state:?}");
                h.store_end(&newer, state).await;
                assert_eq!(h.refusal().await, "review-failed-closed", "{state:?}");
            }
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_new_review_of_an_approved_head_continues_on_a_check_run_that_github_lets_it_open() {
    let h = LoopHarness::with_panel(|_| {}).await;
    for reviewer in TRACKS {
        h.track(reviewer, approval()).await;
    }
    assert!(h.arms().await);

    let broken = Err(BackendError::InvalidParameter("broken".into()));
    let failed = h.track("secondary", broken).await;
    assert_eq!(failed["check_run_id"], 2);
    assert_eq!(h.refusal().await, "review-failed-closed");
    let again = h.track("secondary", approval()).await;
    assert_eq!(again["check_run_id"], 3);
    assert!(h.arms().await);
    assert_eq!(
        h.check_writes().await,
        [
            "1 in_progress",
            "1 success",
            "1 in_progress",
            "2 in_progress",
            "2 failure",
            "2 in_progress",
            "3 in_progress",
            "3 success",
        ]
    );
    let lagging = h.svc.store().list_unreconciled_panel_heads().await.unwrap();
    assert_eq!(lagging, []);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn an_approval_beside_any_other_outcome_fails_closed() {
    let broken = || Err(BackendError::InvalidParameter("broken".into()));
    for (name, other, shown, reason) in [
        (
            "changes requested",
            request_for_changes as fn() -> _,
            "1 action_required",
            "review-changes-requested",
        ),
        ("failed", broken, "1 failure", "review-failed-closed"),
    ] {
        for approves_first in [true, false] {
            let h = LoopHarness::with_panel(|_| {}).await;
            let answers = if approves_first {
                [approval(), other()]
            } else {
                [other(), approval()]
            };
            for (reviewer, answer) in TRACKS.into_iter().zip(answers) {
                h.track(reviewer, answer).await;
            }
            let writes = h.check_writes().await;
            assert_eq!(writes, ["1 in_progress", shown], "{name} {approves_first}");
            assert_eq!(h.refusal().await, reason, "{name} {approves_first}");
            h.svc.store().shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn reviewers_that_start_and_finish_together_share_one_check_run_even_after_a_role_change() {
    let together = Arc::new(Barrier::new(2));
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |cfg| cfg.secondary_panel.push(secondary_profile()),
        move |_| {
            let together = Arc::clone(&together);
            async move {
                together.wait().await;
            }
        },
    )
    .await;
    for (model, check) in [("gpt-6.2-sol", 1), ("opus", 2)] {
        h.write_roles_file(&reviewer_roles(model, "high"), 0o644);
        if check == 2 {
            assert_eq!(h.refusal().await, "review-policy-changed");
        }
        h.answers.lock().unwrap().extend([approval(), approval()]);
        let start = |reviewer| h.call("reviewer.review", h.track_params(reviewer));
        let (one, other) = tokio::join!(start("primary"), start("secondary"));
        for job in [one, other] {
            let wait = json!({ "job_id": job["job_id"] });
            let done = h.call("reviewer.wait", wait).await;
            assert_eq!(done["state"], "completed", "{model}");
            assert_eq!(done["check_run_id"], check, "{model}");
        }
        assert!(h.arms().await, "{model}");
    }
    assert_eq!(
        h.check_writes().await,
        [
            "1 in_progress",
            "1 success",
            "1 in_progress",
            "2 in_progress",
            "2 success"
        ]
    );
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_publishes_the_check_that_github_refused() {
    const CHECK: &str = "/repos/acme/loop/check-runs/1";
    let h = LoopHarness::with_panel(|_| {}).await;
    let blocked = h.track("secondary", request_for_changes()).await;
    h.track("primary", approval()).await;
    h.refuse_next_with_status("PATCH", CHECK, 422).await;
    let settled = h
        .discuss(&blocked, "1.1", FindingDisposition::Resolved)
        .await;
    assert_eq!(settled["state"], "completed");
    assert_eq!(h.refusal().await, "review-check-unreconciled");

    h.refuse_next_with_status("PATCH", CHECK, 422).await;
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(h.refusal().await, "review-check-unreconciled");
    let lagging = h.svc.store().list_unreconciled_panel_heads().await.unwrap();
    assert_eq!(lagging.len(), 1);

    h.svc.recover_orphaned_jobs().await.unwrap();
    assert!(h.arms().await);
    let lagging = h.svc.store().list_unreconciled_panel_heads().await.unwrap();
    assert_eq!(lagging, []);

    h.abandon_review("secondary").await;
    assert_eq!(h.refusal().await, "review-pending");
    assert_eq!(h.svc.recover_orphaned_jobs().await.unwrap(), 1);
    assert_eq!(h.refusal().await, "review-failed-closed");
    let updates = h.check_updates(&json!(1)).await;
    let failure = updates.last().unwrap();
    assert_eq!(failure["conclusion"], "failure");
    let summary = failure["output"]["summary"].as_str().unwrap();
    assert!(summary.contains("daemon_restarted"), "{summary}");
    assert_eq!(h.posted("/check-runs").await.len(), 1);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_publishes_an_outcome_that_was_stored_right_before_a_crash() {
    for (state, shown) in [
        (JobState::Completed, "1 success"),
        (JobState::Failed, "1 failure"),
    ] {
        let h = LoopHarness::with_panel(|_| {}).await;
        h.track("primary", approval()).await;
        let (head, base) = h.pull.lock().unwrap().clone();
        let last = h.abandon_review("secondary").await;
        assert!(h.lagging().await.is_empty(), "{state:?}");
        let round = ReviewRoundRecord {
            loop_id: last.loop_id.clone(),
            round: last.round,
            job_id: last.job_id.clone(),
            head_sha: head,
            base_sha: base.clone(),
            base_ref_name: "main".into(),
            merge_base_sha: base.clone(),
            verdict: ReviewVerdict::Approve,
            findings: vec![],
            review_url: None,
            session_id: None,
            created_at: 1_700_000_000,
        };
        h.svc.store().insert_round(round).await.unwrap();
        h.store_end(&last, state).await;
        assert_eq!(h.lagging().await, [base], "{state:?}");
        assert!(!h.arms().await, "{state:?}");

        assert_eq!(h.svc.recover_orphaned_jobs().await.unwrap(), 0);
        assert_eq!(h.check_writes().await, ["1 in_progress", shown]);
        assert_eq!(h.arms().await, state == JobState::Completed, "{state:?}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn merge_plan_and_restart_follow_the_comparison_that_the_pr_has_now() {
    let h = LoopHarness::with_panel(|_| {}).await;
    let [main, release] = h.with_release_branch().await;
    for _ in 0..2 {
        h.refuse_next("/repos/acme/loop/check-runs").await;
    }
    h.track("primary", request_for_changes()).await;
    assert_eq!(h.lagging().await, [main.1.as_str()]);

    h.retarget(&release);
    assert!(!h.arms().await);
    h.track("secondary", approval()).await;
    let settled = closing(ReviewVerdict::Approve, &["1.1"]);
    h.track("primary", Ok(settled)).await;
    assert!(h.arms().await);
    let written = h.check_writes().await;
    assert!(written.last().unwrap().ends_with("success"));
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(h.check_writes().await, written);
    assert!(h.arms().await);

    h.retarget(&main);
    assert_eq!(h.refusal().await, "review-changes-requested");
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(h.check_writes().await.len(), written.len() + 1);
    assert_eq!(h.lagging().await, [release.1.as_str()]);
    h.retarget(&release);
    assert_eq!(h.refusal().await, "review-check-unreconciled");
    h.svc.recover_orphaned_jobs().await.unwrap();
    let republished = h.check_writes().await;
    assert_eq!(republished.len(), written.len() + 2);
    assert!(republished.last().unwrap().ends_with("success"));
    assert!(h.arms().await);

    let unrelated = h
        .repo
        .commit_on_branch("feat/review", "third.txt", b"3\n", "third");
    let head = h.pull.lock().unwrap().0.clone();
    h.retarget(&("release", head));
    assert_eq!(h.refusal().await, "review-missing");
    h.pull.lock().unwrap().0 = unrelated;
    assert_eq!(h.refusal().await, "review-missing");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_after_a_retarget_back_decides_the_newest_check_run_of_the_head() {
    for refused in [false, true] {
        let h = LoopHarness::with_panel(|_| {}).await;
        let [main, release] = h.with_release_branch().await;
        h.track("primary", approval()).await;
        h.retarget(&release);
        for reviewer in TRACKS {
            h.track(reviewer, approval()).await;
        }
        assert!(h.arms().await);
        let mut expected = vec!["1 in_progress", "2 in_progress", "2 success"];
        assert_eq!(h.check_writes().await, expected);

        h.retarget(&main);
        assert_eq!(h.refusal().await, "review-pending");
        if refused {
            for _ in 0..2 {
                h.refuse_next("/repos/acme/loop/check-runs").await;
            }
            h.track("primary", approval()).await;
            expected.extend(["3 in_progress", "4 in_progress"]);
            assert_eq!(h.check_writes().await, expected);
            expected.push("5 in_progress");
        } else {
            let done = h.track("secondary", request_for_changes()).await;
            assert_eq!(done["check_run_id"], 3);
            assert_eq!(h.refusal().await, "review-changes-requested");
            expected.extend(["3 in_progress", "3 action_required"]);
        }
        for _ in 0..2 {
            h.svc.recover_orphaned_jobs().await.unwrap();
            assert_eq!(h.check_writes().await, expected);
            assert_eq!(h.lagging().await, [release.1.as_str()]);
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_failed_handover_leaves_no_comparison_with_an_outranked_check_run() {
    for (fails, handover, review) in [
        (
            "OLD.check_run_id = 3 AND NEW.check_run_id IS NULL",
            &[][..],
            &["3 action_required"][..],
        ),
        (
            "NEW.check_run_id = 4",
            &["4 success"],
            &["5 in_progress", "5 action_required"],
        ),
    ] {
        let h = LoopHarness::with_panel(|_| {}).await;
        let [main, release] = h.with_release_branch().await;
        h.track("primary", approval()).await;
        h.retarget(&release);
        for reviewer in TRACKS {
            h.track(reviewer, approval()).await;
        }
        h.retarget(&main);
        h.svc.recover_orphaned_jobs().await.unwrap();
        let mut expected = vec!["1 in_progress", "2 in_progress", "2 success"];
        expected.push("3 in_progress");
        assert_eq!(h.check_writes().await, expected, "{fails}");

        h.retarget(&release);
        h.refuse_run_changes(Some(fails));
        h.svc.recover_orphaned_jobs().await.unwrap();
        h.refuse_run_changes(None);
        expected.extend(handover);
        assert_eq!(h.check_writes().await, expected, "{fails}");
        assert_eq!(h.refusal().await, "review-check-unreconciled", "{fails}");

        h.retarget(&main);
        h.track("secondary", request_for_changes()).await;
        assert_eq!(h.refusal().await, "review-changes-requested", "{fails}");
        expected.extend(review);
        h.svc.recover_orphaned_jobs().await.unwrap();
        assert_eq!(h.check_writes().await, expected, "{fails}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_reopened_check_that_was_not_stored_is_followed_by_a_newer_run() {
    let h = LoopHarness::with_panel(|_| {}).await;
    for reviewer in TRACKS {
        h.track(reviewer, approval()).await;
    }
    h.refuse_run_changes(Some("NEW.check_run_id = 2"));
    let again = h.track("secondary", approval()).await;
    assert_eq!(again["check_run_id"], 3);
    assert!(h.arms().await);
    assert_eq!(
        h.check_writes().await,
        [
            "1 in_progress",
            "1 success",
            "1 in_progress",
            "2 in_progress",
            "3 success"
        ]
    );
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_that_outlived_its_comparison_opens_no_check_run() {
    let retargeted = Arc::new(Barrier::new(2));
    let running = Arc::clone(&retargeted);
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |_| {},
        move |_| {
            let running = Arc::clone(&running);
            async move {
                running.wait().await;
                running.wait().await;
            }
        },
    )
    .await;
    let [_, release] = h.with_release_branch().await;
    h.refuse_next("/repos/acme/loop/check-runs").await;
    h.answers.lock().unwrap().push_back(approval());
    let job = h.call("reviewer.review", h.track_params("primary")).await;
    retargeted.wait().await;
    h.retarget(&release);
    retargeted.wait().await;
    let job = json!({ "job_id": job["job_id"] });
    let request = RpcRequest::new("reviewer.wait", job.clone());
    h.svc.handle_request(Some(PeerRole::Founder), request).await;
    assert_eq!(h.call("reviewer.result", job).await["state"], "stale");
    assert_eq!(h.check_writes().await.len(), 1);
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(h.check_writes().await.len(), 1);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_leaves_superseded_heads_and_older_policies_alone() {
    const CHECK: &str = "/repos/acme/loop/check-runs/";
    let h = LoopHarness::start().await;
    let old = h.pull.lock().unwrap().0.clone();
    h.refuse_next_with_status("PATCH", &format!("{CHECK}1"), 422)
        .await;
    h.track("primary", approval()).await;
    let new = h
        .repo
        .commit_on_branch("feat/review", "next.txt", b"n\n", "next");
    h.pull.lock().unwrap().0 = new.clone();
    h.refuse_next_with_status("PATCH", &format!("{CHECK}2"), 422)
        .await;
    h.track("primary", request_for_changes()).await;
    assert_eq!(h.lagging().await.len(), 1);

    let reads = async || h.gh_mock.received_requests().await.unwrap().len();
    let before = reads().await;
    h.write_roles_file(&reviewer_roles("opus", "high"), 0o644);
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(reads().await, before);
    assert_eq!(h.refusal().await, "review-policy-changed");

    h.write_roles_file(&reviewer_roles("gpt-6.2-sol", "high"), 0o644);
    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "unreviewed.txt", b"u\n", "unreviewed");
    let written = h.check_writes().await;
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(h.check_writes().await, written);
    assert_eq!(h.lagging().await.len(), 1);

    h.pull.lock().unwrap().0 = new;
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(
        h.check_writes().await[written.len()..],
        ["2 action_required"]
    );
    assert_eq!(h.refusal().await, "review-changes-requested");
    let before = reads().await;
    h.svc.recover_orphaned_jobs().await.unwrap();
    assert_eq!(reads().await, before);
    h.pull.lock().unwrap().0 = old;
    assert_eq!(h.refusal().await, "review-check-unreconciled");
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn no_success_is_published_for_a_pr_that_moved_or_a_policy_that_changed_after_the_review() {
    for moved in ["head", "retargeted", "conflict", "policy"] {
        let h = LoopHarness::start().await;
        let base = h
            .repo
            .commit_on_branch("main", "feature.txt", b"base\n", "base");
        let (pull, shown_ref) = (Arc::clone(&h.pull), Arc::clone(&h.base_ref));
        let roles = h.svc.config().roles_path.clone();
        Mock::given(method("POST"))
            .and(path("/repos/acme/loop/pulls/5/reviews"))
            .respond_with(move |_: &wiremock::Request| {
                match moved {
                    "head" => pull.lock().unwrap().0 = "d".repeat(40),
                    "retargeted" => *shown_ref.lock().unwrap() = "release",
                    "conflict" => pull.lock().unwrap().1 = base.clone(),
                    _ => fs::write(&roles, reviewer_roles("opus", "high")).unwrap(),
                }
                ResponseTemplate::new(201).set_body_json(json!({ "html_url": "https://gh/r" }))
            })
            .with_priority(1)
            .mount(&h.gh_mock)
            .await;
        let before = h.pull.lock().unwrap().clone();
        let done = h.track("primary", approval()).await;
        assert_eq!(done["state"], "completed", "{moved}");
        h.svc.recover_orphaned_jobs().await.unwrap();
        assert_eq!(h.check_writes().await, ["1 in_progress"], "{moved}");
        *h.pull.lock().unwrap() = before;
        let reason = if moved == "policy" {
            "review-policy-changed"
        } else {
            "review-check-unreconciled"
        };
        assert_eq!(h.refusal().await, reason, "{moved}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_discussion_flips_the_check_once_no_required_reviewer_blocks() {
    let profile = secondary_profile();
    for order in [TRACKS, ["secondary", "primary"]] {
        let h = LoopHarness::with_panel(|_| {}).await;
        let mut reviews = HashMap::new();
        for reviewer in order {
            let review = h.track(reviewer, changes_and_advice()).await;
            assert_eq!(review["verdict"], "request_changes");
            reviews.insert(reviewer, review);
        }
        for (settled, reviewer) in order.into_iter().enumerate() {
            let approved = h
                .discuss(&reviews[reviewer], "1.1", FindingDisposition::Resolved)
                .await;
            assert_eq!(approved["verdict"], "approve");
            assert_eq!(approved["review_url"], "https://gh/r");
            assert_eq!(approved["check_run_id"], 1);
            let plan = h.merge_plan().await;
            assert_eq!(plan["arm"], settled == 1, "{plan}");
            assert_eq!(plan["panel"]["approvals"], settled + 1);
            let shown = ["1 in_progress", "1 action_required", "1 success"];
            assert_eq!(h.check_writes().await, shown[..2 + settled], "{order:?}");
        }

        let attribution = foreman_host_config::models::reviewer_attribution(
            &profile.model,
            profile.effort.as_str(),
        );
        let posts = h.posted("/reviews").await;
        assert_eq!(posts.len(), 4);
        for (post, reviewer) in posts.iter().zip(order.into_iter().cycle()) {
            let body = post["body"].as_str().unwrap();
            let secondary = reviewer == "secondary";
            assert_eq!(post["event"] == "COMMENT", secondary);
            assert_eq!(body.starts_with("Pair review [secondary]"), secondary);
            assert_eq!(body.contains(&attribution), secondary);
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn each_reviewer_spends_its_own_allowance_within_that_of_the_pull_request() {
    for (per_pr, reviews, spent) in [
        (None, 4, "pr_track_job_allowance"),
        (Some(3), 3, "pr_job_allowance"),
    ] {
        let h = LoopHarness::with_panel(|cfg| {
            cfg.pr_job_allowance = per_pr;
            cfg.pr_track_job_allowance = Some(2);
        })
        .await;
        for reviewer in TRACKS.into_iter().cycle().take(reviews) {
            assert_eq!(h.track(reviewer, approval()).await["state"], "completed");
        }
        for reviewer in TRACKS {
            let request = RpcRequest::new("reviewer.review", h.track_params(reviewer));
            let refused = h.svc.handle_request(Some(PeerRole::Founder), request).await;
            let message = &refused.error().unwrap().message;
            assert!(message.contains(&format!("({spent})")), "{message}");
        }
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_closing_approval_that_is_not_fully_published_does_not_count() {
    const REVIEWS: &str = "/repos/acme/loop/pulls/5/reviews";
    for (name, route, posted) in [
        ("review refused", Some(REVIEWS), false),
        ("review not recorded", None, true),
    ] {
        let h = LoopHarness::start().await;
        let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
        let review = h.review("full", Some(refusal)).await;
        if let Some(route) = route {
            h.refuse_next(route).await;
        } else {
            let database = rusqlite::Connection::open(h.svc.config().db_path()).unwrap();
            database
                .execute_batch(
                    "CREATE TRIGGER fail BEFORE UPDATE OF base_sha ON review_jobs
                     WHEN NEW.kind = 'discuss' AND NEW.review_url IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }
        let failed = h
            .discuss(&review, "1.1", FindingDisposition::Withdrawn)
            .await;
        assert_eq!(failed["state"], "failed", "{name}");
        assert_eq!(failed["loop"], Value::Null, "{name}");
        assert_eq!(failed["review_url"].is_string(), posted, "{name}");
        assert_eq!(
            failed["resolutions"][0]["disposition"], "withdrawn",
            "{name}"
        );
        let writes = h.check_writes().await;
        assert_eq!(
            writes,
            ["1 in_progress", "1 action_required", "1 failure"],
            "{name}"
        );
        assert_eq!(h.refusal().await, "review-failed-closed", "{name}");

        let approve = reviewed(ReviewVerdict::Approve, "s", vec![]);
        let next = h.review("follow_up", Some(approve)).await;
        assert_eq!(next["verdict"], "approve", "{name}");
        assert!(h.arms().await, "{name}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_change_while_the_closing_approval_is_posted_gets_no_check() {
    for (name, file, base_ref, state) in [
        ("retargeted", None, "release", "stale"),
        ("base conflicts", Some("feature.txt"), "main", "stale"),
        (
            "base moves elsewhere",
            Some("other.txt"),
            "main",
            "completed",
        ),
    ] {
        let h = LoopHarness::start().await;
        let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
        let review = h.review("full", Some(refusal)).await;
        let base = match file {
            Some(file) => h.repo.commit_on_branch("main", file, b"base\n", "base"),
            None => h.pull.lock().unwrap().1.clone(),
        };
        let (pull, shown_ref) = (Arc::clone(&h.pull), Arc::clone(&h.base_ref));
        Mock::given(method("POST"))
            .and(path("/repos/acme/loop/pulls/5/reviews"))
            .respond_with(move |_: &wiremock::Request| {
                pull.lock().unwrap().1 = base.clone();
                *shown_ref.lock().unwrap() = base_ref;
                let url = json!({ "html_url": "https://gh/closing" });
                ResponseTemplate::new(201).set_body_json(url)
            })
            .with_priority(1)
            .mount(&h.gh_mock)
            .await;
        let answer = discussed(FindingDisposition::Withdrawn, "right", "s");
        h.answers.lock().unwrap().push_back(Ok(answer));
        let params = json!({
            "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
            "finding_id": "1.1", "message": "it is intentional"
        });
        let job = h.call("reviewer.discuss", params).await;
        let job = json!({ "job_id": job["job_id"] });
        let request = RpcRequest::new("reviewer.wait", job.clone());
        h.svc.handle_request(Some(PeerRole::Founder), request).await;

        let result = h.call("reviewer.result", job).await;
        let approved = state == "completed";
        assert_eq!(result["state"], state, "{name}");
        assert_eq!(result["review_url"], "https://gh/closing", "{name}");
        assert_eq!(
            result["resolutions"][0]["disposition"], "withdrawn",
            "{name}"
        );
        assert_eq!(result["loop"].is_null(), !approved, "{name}");
        let shown = if approved { "1 success" } else { "1 failure" };
        assert_eq!(h.check_writes().await[2..], [shown], "{name}");
        *h.base_ref.lock().unwrap() = "main";
        assert_eq!(h.arms().await, approved, "{name}");
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_discussion_whose_result_no_one_could_read_records_nothing() {
    let h = LoopHarness::start().await;
    let findings = (0..6_000).map(|_| ReviewFinding {
        path: None,
        line: None,
        body: "b".into(),
        ..blocking("t")
    });
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", findings.collect());
    let review = h.review("full", Some(refusal)).await;
    assert_eq!(review["state"], "completed");
    let database = rusqlite::Connection::open(h.svc.config().db_path()).unwrap();
    database
        .execute_batch(
            "INSERT INTO review_discussions
             SELECT r.loop_id || f.key || x.value, r.loop_id, 1, f.value ->> 'id', x.value,
                    'reviewer', 'no', 'maintained', 0
             FROM review_rounds r, json_each(r.findings_json) f, json_each('[1,2,3]') x
             WHERE f.key > 0 OR x.value < 3;",
        )
        .unwrap();
    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.1", "message": "it is intentional"
    });
    let reply = "r".repeat(240_000);
    let answer = discussed(FindingDisposition::Maintained, &reply, "s");
    let failed = h.job("reviewer.discuss", params, vec![Ok(answer)]).await;
    assert_eq!(failed["error_code"], "backend_error");
    assert_eq!(failed["resolutions"], json!([]));
    let loop_id = review["loop_id"].as_str().unwrap();
    let history = h
        .svc
        .store()
        .loop_history(ReviewTrackKey::primary("acme/loop", 5), loop_id)
        .await;
    let turns = &history.unwrap().rounds[0].turns;
    assert_eq!(turns.iter().filter(|t| t.finding_id == "1.1").count(), 2);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_push_during_a_discussion_leaves_no_decision_and_no_approval() {
    let h = LoopHarness::start().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    let (head, base) = h.pull.lock().unwrap().clone();
    h.next_pulls
        .lock()
        .unwrap()
        .extend([(head, base.clone()), ("d".repeat(40), base)]);
    let answer = discussed(FindingDisposition::Withdrawn, "right", "s");
    h.answers.lock().unwrap().push_back(Ok(answer));
    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.1", "message": "it is intentional"
    });
    let job = h.call("reviewer.discuss", params).await;
    let request = RpcRequest::new("reviewer.wait", json!({ "job_id": job["job_id"] }));
    let done = h.svc.handle_request(Some(PeerRole::Founder), request);
    assert_eq!(done.await.error().unwrap().code, ERR_STALE_PR);
    assert_eq!(h.posted("/reviews").await.len(), 1);
    assert_eq!(h.posted("/check-runs").await.len(), 1);
    let loop_id = review["loop_id"].as_str().unwrap();
    let history = h
        .svc
        .store()
        .loop_history(ReviewTrackKey::primary("acme/loop", 5), loop_id)
        .await;
    assert!(history.unwrap().rounds[0].turns.is_empty());
    h.svc.store().shutdown().await.unwrap();
}

const FILLER: &str = "something else";

type Gate = (UnboundedSender<()>, mpsc::Receiver<()>);

#[derive(Clone, Default)]
struct PrComment {
    id: u64,
    body: String,
    /// The review that posted it inline.
    review: Option<u64>,
    reply_to: Option<u64>,
}

/// The comments of PR 5, which GitHub keeps across the daemon's requests.
#[derive(Clone, Default)]
struct PrComments {
    all: Arc<Mutex<Vec<PrComment>>>,
    reviews: Arc<AtomicUsize>,
    /// What the next replies get instead of an answer: a status, and whether the reply was posted.
    failures: Arc<Mutex<VecDeque<(u16, bool)>>>,
    /// Comments that the author deletes after the next read of a first page.
    deletions: Arc<AtomicUsize>,
    /// Told about each reply that GitHub received. GitHub then does nothing until the other end is
    /// dropped, and the reply appears only with [`Self::appear`].
    gate: Arc<Mutex<Option<Gate>>>,
    late: Arc<Mutex<Vec<PrComment>>>,
}

impl PrComments {
    fn add(&self, comment: PrComment) -> u64 {
        let mut all = self.all.lock().unwrap();
        let id = 100 + all.len() as u64;
        all.push(PrComment { id, ..comment });
        id
    }

    fn list(
        &self,
        request: &wiremock::Request,
        shown: impl Fn(&PrComment) -> bool,
    ) -> ResponseTemplate {
        let page = request.url.query_pairs().find(|(name, _)| name == "page");
        let page: usize = page.unwrap().1.parse().unwrap();
        let mut all = self.all.lock().unwrap();
        let shown: Vec<_> = all
            .iter()
            .filter(|c| shown(c))
            .skip(100 * (page - 1))
            .take(100)
            .map(|c| json!({ "id": c.id, "body": c.body, "in_reply_to_id": c.reply_to }))
            .collect();
        if page == 1 && shown.len() == 100 && self.deletions.load(Ordering::SeqCst) > 0 {
            self.deletions.fetch_sub(1, Ordering::SeqCst);
            let filler = all.iter().position(|c| c.body == FILLER).unwrap();
            all.remove(filler);
        }
        ResponseTemplate::new(200).set_body_json(shown)
    }

    fn appear(&self) {
        for comment in self.late.lock().unwrap().drain(..) {
            self.add(comment);
        }
    }

    fn reply(&self, request: &wiremock::Request, reply_to: Option<u64>) -> ResponseTemplate {
        let body = request.body_json::<Value>().unwrap()["body"].clone();
        let comment = PrComment {
            body: body.as_str().unwrap().to_owned(),
            reply_to,
            ..PrComment::default()
        };
        if let Some((received, released)) = &*self.gate.lock().unwrap() {
            self.late.lock().unwrap().push(comment);
            received.send(()).unwrap();
            let _ = released.recv();
            return ResponseTemplate::new(201).set_body_json(json!({ "id": 1 }));
        }
        let failure = self.failures.lock().unwrap().pop_front();
        if failure.is_none_or(|(_, posted)| posted) {
            self.add(comment);
        }
        let status = failure.map_or(201, |(status, _)| status);
        ResponseTemplate::new(status).set_body_json(json!({ "id": 1, "message": "no" }))
    }

    /// Every reply as the text of the comment it answers, if any, and its own text.
    fn replies(&self) -> Vec<(Option<String>, String)> {
        let all = self.all.lock().unwrap();
        let parent = |id| all.iter().find(|c| c.id == id).unwrap().body.clone();
        all.iter()
            .filter(|c| c.review.is_none() && c.body != FILLER)
            .map(|c| (c.reply_to.map(parent), c.body.clone()))
            .collect()
    }
}

impl LoopHarness {
    /// Makes GitHub keep comments and accept an inline one on line 1 of `feature.txt`.
    async fn with_comments(self) -> (Self, PrComments) {
        const PULL: &str = "/repos/acme/loop/pulls/5";
        let comments = PrComments::default();
        let mount = async |verb: &str, route: &str, answer: Box<dyn wiremock::Respond>| {
            let route = path_regex(format!("^{route}$"));
            let mock = Mock::given(method(verb)).and(route);
            let mock = mock.respond_with(Answer(answer)).with_priority(2);
            mock.mount(&self.gh_mock).await;
        };
        let patch = "@@ -1 +1 @@\n-v1\n+v2-from-pr";
        let diff = json!({ "files": [{ "filename": "feature.txt", "patch": patch }] });
        let diff = ResponseTemplate::new(200).set_body_json(diff);
        mount("GET", "/repos/acme/loop/compare/.*", Box::new(diff)).await;
        let last_number = |request: &wiremock::Request| {
            let parts = request.url.path().split('/');
            parts
                .filter_map(|p| p.parse::<u64>().ok())
                .next_back()
                .unwrap()
        };
        let c = comments.clone();
        let post_review = move |request: &wiremock::Request| {
            let review = 1 + c.reviews.fetch_add(1, Ordering::SeqCst) as u64;
            let body: Value = request.body_json().unwrap();
            for inline in body["comments"].as_array().unwrap() {
                c.add(PrComment {
                    body: inline["body"].as_str().unwrap().to_owned(),
                    review: Some(review),
                    ..PrComment::default()
                });
            }
            let url = format!("https://gh/acme/loop/pull/5#pullrequestreview-{review}");
            ResponseTemplate::new(200).set_body_json(json!({ "html_url": url }))
        };
        mount("POST", &format!("{PULL}/reviews"), Box::new(post_review)).await;
        let c = comments.clone();
        let of_review = move |request: &wiremock::Request| {
            let review = last_number(request);
            c.list(request, |comment| comment.review == Some(review))
        };
        let route = format!("{PULL}/reviews/[0-9]+/comments");
        mount("GET", &route, Box::new(of_review)).await;
        let c = comments.clone();
        let threads = move |request: &wiremock::Request| {
            c.list(request, |c| c.review.is_some() || c.reply_to.is_some())
        };
        mount("GET", &format!("{PULL}/comments"), Box::new(threads)).await;
        let c = comments.clone();
        let conversation = move |request: &wiremock::Request| {
            c.list(request, |c| c.review.is_none() && c.reply_to.is_none())
        };
        let issue = "/repos/acme/loop/issues/5/comments";
        mount("GET", issue, Box::new(conversation)).await;
        let c = comments.clone();
        let in_thread = move |request: &wiremock::Request| {
            let comment = last_number(request);
            c.reply(request, Some(comment))
        };
        let route = format!("{PULL}/comments/[0-9]+/replies");
        mount("POST", &route, Box::new(in_thread)).await;
        let c = comments.clone();
        let on_pr = move |request: &wiremock::Request| c.reply(request, None);
        mount("POST", issue, Box::new(on_pr)).await;
        (self, comments)
    }
}

struct Answer(Box<dyn wiremock::Respond>);

impl wiremock::Respond for Answer {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        self.0.respond(request)
    }
}

#[tokio::test]
async fn each_decision_is_posted_once_where_its_finding_is() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = |title: &str| {
        let unplaced = ReviewFinding {
            line: None,
            ..blocking("Unplaced")
        };
        let findings = vec![
            blocking(title),
            unplaced,
            blocking("Deferred"),
            blocking("Fixed"),
        ];
        Some(reviewed(ReviewVerdict::RequestChanges, "s", findings))
    };
    h.review("full", refusal("Old loop")).await;
    let review = h.review("new_loop", refusal("New loop")).await;
    for (finding, disposition) in [
        ("1.1", "discuss"),
        ("1.2", "resolved"),
        ("1.3", "maintained"),
        ("1.4", "discuss"),
        ("1.4", "resolved"),
    ] {
        h.respond(&review, finding, disposition).await;
    }
    let kept = h
        .discuss(&review, "1.1", FindingDisposition::Maintained)
        .await;
    assert_eq!(kept["pending_replies"], Value::Null);

    h.pull.lock().unwrap().0 =
        h.repo
            .commit_on_branch("feat/review", "fix.txt", b"the-fix\n", "fix");
    let all = ["1.1", "1.2", "1.3", "1.4"];
    let second = h
        .review("follow_up", Some(closing(ReviewVerdict::Approve, &all)))
        .await;
    assert_eq!(second["pending_replies"], Value::Null);
    assert_eq!(second["resolutions"].as_array().unwrap().len(), all.len());
    h.review(
        "follow_up",
        Some(reviewed(ReviewVerdict::Approve, "s", vec![])),
    )
    .await;

    let replies = comments.replies();
    for ((parent, text), (thread, decision, reason)) in replies.iter().zip([
        ("New loop", "resolution: **maintained**", "about 1.1"),
        ("New loop", "resolution: **resolved**", "closing 1.1"),
        ("Deferred", "resolution: **resolved**", "closing 1.3"),
    ]) {
        assert!(text.contains(decision) && text.contains(reason), "{text}");
        assert!(parent.as_ref().unwrap().contains(thread), "{text}");
    }
    assert_eq!(replies.len(), 3);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_reply_costs_nothing_else_and_is_posted_later() {
    const THREADS: &str = "/repos/acme/loop/pulls/5/comments";
    const INLINE: &str = "/repos/acme/loop/pulls/5/reviews/1/comments";
    let (refused, lost, dropped) = (Some((422, false)), Some((502, true)), Some((502, false)));
    for (name, failure, unreadable, fillers, deletions, tries, should_clear) in [
        ("refused", refused, None, 0, 0, 1, true),
        ("never sent", None, Some(INLINE), 0, 0, 1, true),
        ("answer lost", lost, None, 0, 0, 1, true),
        (
            "not posted, after a full page",
            dropped,
            None,
            100,
            0,
            1,
            true,
        ),
        ("search fails", lost, Some(THREADS), 0, 0, 2, true),
        ("on page eleven", lost, None, 1_000, 0, 1, true),
        ("moved by a deletion", lost, None, 100, 1, 1, true),
        ("beyond the page limit", lost, None, 2_000, 0, 1, false),
    ] {
        let (h, comments) = LoopHarness::start().await.with_comments().await;
        let unplaced = ReviewFinding {
            line: None,
            ..blocking("First")
        };
        let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![unplaced]);
        let review = h.review("full", Some(refusal)).await;
        for _ in 0..fillers {
            comments.add(PrComment {
                body: FILLER.into(),
                ..PrComment::default()
            });
        }
        comments.failures.lock().unwrap().extend(failure);
        comments.deletions.store(deletions, Ordering::SeqCst);
        if let Some(route) = unreadable {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&h.gh_mock)
                .await;
        }
        let settled = h
            .discuss(&review, "1.1", FindingDisposition::Withdrawn)
            .await;
        assert_eq!(settled["state"], "completed", "{name}");
        assert_eq!(settled["loop"]["next"], "stop", "{name}");
        assert!(h.arms().await, "{name}");
        let shown = &settled["pending_replies"][0];
        assert_eq!(shown["finding"], "1.1", "{name}");
        assert!(shown["error"].as_str().unwrap().contains("HTTP"), "{name}");

        for left in (0..tries).rev() {
            let approve = reviewed(ReviewVerdict::Approve, "s", vec![]);
            h.review("follow_up", Some(approve)).await;
            let job = json!({ "job_id": settled["job_id"] });
            let later = h.call("reviewer.result", job).await;
            assert_eq!(
                later["pending_replies"].is_null(),
                left == 0 && should_clear,
                "{name}"
            );
        }
        assert_eq!(comments.replies().len(), 1, "{name}");
        let requests = h.gh_mock.received_requests().await.unwrap();
        let mut searches = requests.iter().filter(|r| r.url.path() == THREADS);
        let unclear = failure.is_some_and(|(status, _)| status == 502);
        assert_eq!(searches.clone().next().is_some(), unclear, "{name}");
        let since = "since=2023-11-14T21:13:20Z";
        assert!(
            searches.all(|r| r.url.query().unwrap().contains(since)),
            "{name}"
        );
        h.svc.store().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_reply_whose_inline_comment_was_deleted_goes_to_the_pr() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    comments.failures.lock().unwrap().push_back((404, false));
    let settled = h
        .discuss(&review, "1.1", FindingDisposition::Withdrawn)
        .await;
    assert_eq!(settled["pending_replies"], Value::Null);
    let replies = comments.replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, None);
    assert!(
        replies[0]
            .1
            .starts_with("Reviewer resolution for “First”: **withdrawn**.")
    );
    h.svc.store().shutdown().await.unwrap();
}

/// v0.277.5 to v0.277.7 named the finding at the start of its comment and had no marker.
#[tokio::test]
async fn a_reply_finds_the_thread_of_a_comment_that_showed_its_id() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    for comment in comments.all.lock().unwrap().iter_mut() {
        comment.body = "**[1.1] blocking: First**\n\nbody".to_owned();
    }
    h.discuss(&review, "1.1", FindingDisposition::Withdrawn)
        .await;
    let replies = comments.replies();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].0.as_ref().unwrap().starts_with("**[1.1] "));
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn nobody_waits_for_or_repeats_a_reply_that_github_is_still_taking() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    let (received, mut replies) = unbounded_channel();
    let (gate, released) = mpsc::channel();
    *comments.gate.lock().unwrap() = Some((received, released));
    let answer = discussed(FindingDisposition::Withdrawn, "right", "s");
    h.answers.lock().unwrap().push_back(Ok(answer));
    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.1", "message": "it is intentional"
    });
    let job = h.call("reviewer.discuss", params).await;
    replies.recv().await.unwrap();

    let wait = json!({ "job_id": job["job_id"], "timeout_ms": 1 });
    let done = h.call("reviewer.wait", wait).await;
    assert_eq!(done["loop"]["next"], "stop");
    let cancel = json!({ "job_id": job["job_id"] });
    let cancelled = h.call("reviewer.cancel", cancel).await;
    assert_eq!(cancelled["state"], "completed");
    tokio::join!(h.svc.post_pending_replies(None), async { drop(gate) });
    comments.appear();
    h.svc.shutdown_active_jobs().await;
    assert!(comments.late.lock().unwrap().is_empty());
    assert_eq!(comments.replies().len(), 1);
    let result = json!({ "job_id": job["job_id"] });
    let result = h.call("reviewer.result", result).await;
    assert_eq!(result["pending_replies"], Value::Null);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reply_too_long_for_github_says_so_and_keeps_its_end() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.1", "message": "it is intentional"
    });
    for body in ["é".repeat(40_000), "a".repeat(63985)] {
        let reply = format!("The author says: {body} But that is wrong.");
        let answer = discussed(FindingDisposition::Maintained, &reply, "s");
        let job = h
            .job("reviewer.discuss", params.clone(), vec![Ok(answer)])
            .await;
        let (_, text) = comments.replies().pop().unwrap();
        assert!(text.len() <= 65_000);
        assert!(text.contains("But that is wrong."));
        assert!(text.contains(job["job_id"].as_str().unwrap()));
        assert!(text.ends_with(" -->"));
    }
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_whose_check_fails_still_answers_the_findings_it_settled() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    h.respond(&review, "1.1", "discuss").await;
    h.refuse_next_with_status("PATCH", "/repos/acme/loop/check-runs/2", 422)
        .await;
    let done = h
        .review("follow_up", Some(closing(ReviewVerdict::Approve, &["1.1"])))
        .await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["loop"]["next"], "stop");
    assert_eq!(done["resolutions"][0]["finding"], "1.1");
    assert_eq!(h.refusal().await, "review-check-unreconciled");
    assert_eq!(comments.replies().len(), 1);
    h.svc.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_posts_the_replies_that_were_recorded_once() {
    let (h, comments) = LoopHarness::start().await.with_comments().await;
    let refusal = reviewed(ReviewVerdict::RequestChanges, "s", vec![blocking("First")]);
    let review = h.review("full", Some(refusal)).await;
    let loop_id = review["loop_id"].as_str().unwrap();
    let store = h.svc.store();
    let admitted = store.admit_discuss_job(
        FindingTarget::primary("acme/loop", 5, loop_id, 1, "1.1"),
        None,
        3,
        (1_700_000_000, Default::default()),
    );
    let foreman_reviewerd::AdmitOutcome::Admitted(job) = admitted.await.unwrap() else {
        panic!("expected admission");
    };
    let settled = SettledFinding {
        round: 1,
        finding_id: "1.1".into(),
        resolution: FindingResolution {
            finding: "1.1".into(),
            disposition: FindingDisposition::Withdrawn,
            reply: "right".into(),
        },
        turn_id: Uuid::new_v4().to_string(),
    };
    let payload = JobPayload {
        resolutions: vec![settled.resolution.clone()],
        pending_replies: vec![PendingReply::of(&settled)],
        ..JobPayload::default()
    };
    let payload = serde_json::to_string(&payload).unwrap();
    store
        .record_discuss_exchange(
            (&job.job_id, loop_id),
            payload,
            ("why", settled),
            1_700_000_000,
        )
        .await
        .unwrap();
    h.svc.post_pending_replies(None).await;
    assert_eq!(comments.replies().len(), 0);
    h.svc.recover_orphaned_jobs().await.unwrap();
    tokio::join!(
        h.svc.post_pending_replies(None),
        h.svc.post_pending_replies(Some(("acme/loop", 5)))
    );
    assert_eq!(comments.replies().len(), 1);
    let result = h
        .call("reviewer.result", json!({ "job_id": job.job_id }))
        .await;
    assert_eq!(result["error_code"], "daemon_restarted");
    assert_eq!(result["resolutions"][0]["disposition"], "withdrawn");
    assert_eq!(result["pending_replies"], Value::Null);
    h.svc.store().shutdown().await.unwrap();
}
