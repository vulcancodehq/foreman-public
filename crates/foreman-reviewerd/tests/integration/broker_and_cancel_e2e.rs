use foreman_reviewerd::ReviewerDependencies;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use foreman_brokerd::secrets::SecretBytes;
use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_github::{GitHubClient, GovernorConfig};
use foreman_ipc::{CapabilityVerifier, Clock, IpcError, RevocationPolicy, current_euid};
use foreman_protocol::{
    CapabilityAudience, ERR_CAPABILITY_REVOKED, ExpectedBinding, HarnessKind, LaneAccount,
    PeerRole, RpcRequest,
};
use foreman_reviewerd::backend::{
    BackendError, BoxFuture as BackendBoxFuture, ReviewBackend, ReviewBackendOutput,
    ReviewBackendRequest,
};
use foreman_reviewerd::broker::{
    BoxFuture as RevBrokerBoxFuture, BrokerClientError, BrokerPingStatus,
    BrokerReviewerCredentials, BrokerReviewerToken, CapabilityBroker, CapabilitySyncState,
    ReviewerBrokerClient, RevocationCheck, UnixReviewerBrokerClient,
};
use foreman_reviewerd::config::{ReviewMode, ReviewerConfig, ReviewerEffort, ReviewerProfile};
use foreman_reviewerd::peer::{OsPeerAuthenticator, UidRoleMap};
use foreman_reviewerd::service::{ReviewerServer, ReviewerServerLimits, ReviewerService};
use foreman_reviewerd::store::{JobState, ReviewerStore};
use foreman_reviewerd::workspace::ReviewerWorkspaceManager;
use foreman_test_support::{
    FakeCapabilityBroker, FixedClock, SwitchPeerAuth, TestGitRepo, UID_QA, UID_REVIEWER, rpc_call,
    test_uid_role_map,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Semaphore, watch};
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const APP_REPO: &str = "acme/app";
const BASE_TS: i64 = 1_800_000_000;

#[tokio::test]
async fn reviewerd_broker_client_talks_to_real_brokerd_with_caching_credentials_and_role_isolation()
{
    let my_uid = current_euid();
    let auth = SwitchPeerAuth::arc(UID_REVIEWER);
    let issuer = FakeTokenIssuer::formatted(FixedClock::new(BASE_TS + 3600).now_utc(), |n, req| {
        format!("ghs_rev_app{}_call{n}", req.app_id)
    })
    .with_cache();
    let broker =
        TestBrokerHarness::start(auth.clone(), FixedClock::arc(BASE_TS), issuer, |socket| {
            let config = test_config(socket, APP_REPO, None, test_uid_role_map()).unwrap();
            let mut secrets = test_secrets(&config, "TEST_PEM").unwrap();
            secrets.reviewer_credential_env.insert(
                "ANTHROPIC_API_KEY".to_owned(),
                SecretBytes::try_from_string("sk-ant-reviewerd-e2e-test".to_owned()).unwrap(),
            );
            (config, secrets)
        })
        .unwrap();
    let expected_gen = broker.service().generation();
    let broker_sock = broker.socket_path();

    let client =
        UnixReviewerBrokerClient::with_options(broker_sock, Duration::from_secs(10), Some(my_uid));

    let ping = client.ping().await.unwrap();
    assert_eq!(ping.status, "ok");
    assert_eq!(ping.generation, expected_gen);
    assert_eq!(ping.role, "reviewer");

    let t1 = client.reviewer_token(APP_REPO).await.unwrap();
    assert!(!t1.cached);
    assert!(t1.token.expose_secret().starts_with("ghs_rev_app102_"));
    let t2 = client.reviewer_token(APP_REPO).await.unwrap();
    assert!(t2.cached);
    assert_eq!(t1.token.expose_secret(), t2.token.expose_secret());
    assert_eq!(broker.issuer().unwrap().mint_count(), 1);

    let creds = client.reviewer_credential().await.unwrap();
    assert_eq!(
        creds
            .env
            .get("ANTHROPIC_API_KEY")
            .map(ExposeSecret::expose_secret),
        Some("sk-ant-reviewerd-e2e-test")
    );

    let mint = json!({
        "repo": APP_REPO, "issue": 12, "attempt_id": Uuid::new_v4(), "account": "primary",
        "ttl_secs": 3600
    });
    let founder = Some(PeerRole::Founder);
    let mint = RpcRequest::new("broker.capability.mint", mint);
    let minted = broker.service().handle_request(founder, mint).await;
    let minted = minted.result().unwrap();
    let capability = minted["token"].as_str().unwrap();
    let client = Arc::new(client);
    let verifier = CapabilityVerifier::new(
        client.clone(),
        FixedClock::arc(BASE_TS),
        RevocationPolicy::AskBroker,
    );
    let binding = ExpectedBinding::Peer {
        aud: CapabilityAudience::Relay,
        account: LaneAccount::Primary,
    };
    let claims = verifier.verify(capability, binding).await.unwrap();
    assert_eq!((claims.repo.as_str(), claims.issue), (APP_REPO, 12));
    let revoke = RpcRequest::new(
        "broker.capability.revoke",
        json!({ "cap_id": claims.cap_id }),
    );
    let revoked = broker.service().handle_request(founder, revoke).await;
    assert!(revoked.is_ok(), "{revoked:?}");
    let refused = verifier.verify(capability, binding).await.unwrap_err();
    assert_eq!(refused.code, ERR_CAPABILITY_REVOKED);

    auth.set_uid(UID_QA);
    let client_as_qa =
        UnixReviewerBrokerClient::with_options(broker_sock, Duration::from_secs(10), Some(my_uid));
    let tok_err = client_as_qa.reviewer_token(APP_REPO).await;
    assert!(
        matches!(tok_err, Err(BrokerClientError::Rpc { ref code, .. }) if code == "forbidden"),
        "expected forbidden for QA calling reviewer_token, got {tok_err:?}"
    );
    let cred_err = client_as_qa.reviewer_credential().await;
    assert!(
        matches!(cred_err, Err(BrokerClientError::Rpc { ref code, .. }) if code == "forbidden"),
        "expected forbidden for QA calling reviewer_credential, got {cred_err:?}"
    );

    broker.shutdown().await.unwrap();
}

struct DummyRevBroker(Arc<FakeCapabilityBroker>);
impl CapabilityBroker for DummyRevBroker {
    fn sync_capability_state(
        &self,
    ) -> RevBrokerBoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.0.sync_capability_state()
    }
    fn is_revoked(&self, id: Uuid) -> RevBrokerBoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.0.is_revoked(id)
    }
}
impl ReviewerBrokerClient for DummyRevBroker {
    fn ping(&self) -> RevBrokerBoxFuture<'_, Result<BrokerPingStatus, BrokerClientError>> {
        Box::pin(async {
            Ok(BrokerPingStatus {
                status: "ok".to_owned(),
                generation: Uuid::new_v4(),
                role: "reviewer".to_owned(),
                workflow_claims_supported: true,
            })
        })
    }
    fn reviewer_token<'a>(
        &'a self,
        _repo: &'a str,
    ) -> RevBrokerBoxFuture<'a, Result<BrokerReviewerToken, BrokerClientError>> {
        Box::pin(async {
            Ok(BrokerReviewerToken {
                token: SecretString::from("ghs_rev_cancel_test"),
                expires_at: "2030-01-01T00:00:00Z".to_owned(),
                cached: true,
            })
        })
    }
    fn reviewer_credential(
        &self,
    ) -> RevBrokerBoxFuture<'_, Result<BrokerReviewerCredentials, BrokerClientError>> {
        Box::pin(async {
            Ok(BrokerReviewerCredentials {
                env: HashMap::new(),
            })
        })
    }
}

/// Each session adds a permit to `entered` when it starts and to `cancelled` when it stops.
struct BlockingBackend {
    entered: Arc<Semaphore>,
    cancelled: Arc<Semaphore>,
}
impl ReviewBackend for BlockingBackend {
    fn execute<'a>(
        &'a self,
        _req: ReviewBackendRequest,
        mut cancel_rx: watch::Receiver<Option<String>>,
    ) -> BackendBoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        let entered = Arc::clone(&self.entered);
        let cancelled = Arc::clone(&self.cancelled);
        Box::pin(async move {
            entered.add_permits(1);
            loop {
                if cancel_rx.borrow().is_some() {
                    cancelled.add_permits(1);
                    return Err(BackendError::Cancelled);
                }
                if cancel_rx.changed().await.is_err() {
                    cancelled.add_permits(1);
                    return Err(BackendError::Cancelled);
                }
            }
        })
    }
}

#[tokio::test]
async fn reviewerd_cancel_by_pr_can_target_one_track_or_all_tracks() {
    let tmp = TempDir::new().unwrap();
    let owner = "vulcancodehq";
    let name = "cancel-pr";
    let (repo, base_sha, head_sha) = TestGitRepo::with_pr_branch(
        owner,
        name,
        "feat/cancel",
        &[("a.txt", b"base\n")],
        &[("a.txt", b"pr\n")],
    );
    let git_base_url = repo.git_base_url.clone();

    let gh_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "repository": { "pullRequest": {
                "title": "t", "body": "b",
                "closingIssuesReferences": { "totalCount": 0, "nodes": [] }
            } }
        } })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{owner}/{name}/pulls/42")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 42,
            "state": "open",
            "title": "Cancel by PR test",
            "body": "Testing cancel by pull request",
            "head": { "sha": head_sha, "ref": "feat/cancel" },
            "base": { "sha": base_sha, "ref": "main" }
        })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{owner}/{name}/pulls/42/files")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "filename": "a.txt",
            "status": "modified",
            "additions": 1,
            "deletions": 1
        }])))
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/repos/{owner}/{name}/check-runs")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 5001 })))
        .mount(&gh_mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path(format!("/repos/{owner}/{name}/check-runs/5001")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 5001 })))
        .mount(&gh_mock)
        .await;

    let my_uid = current_euid();
    let sock = tmp.path().join("reviewerd.sock");
    let mut uid_map = UidRoleMap::new();
    uid_map.insert(my_uid, PeerRole::Founder).unwrap();
    let state_dir = tmp.path().join("state");
    let active_limit = 2;
    let cfg = ReviewerConfig {
        secondary_panel: vec![ReviewerProfile {
            reviewer_id: "secondary".into(),
            backend: HarnessKind::Codex,
            model: "gpt-6.2-sol".into(),
            effort: ReviewerEffort::High,
        }],
        workflow_panel: Vec::new(),
        command_backend: HarnessKind::Claude,
        leftover_role_keys: Vec::new(),
        roles_path: tmp.path().join("roles.json"),
        roles_owner_uid: my_uid,
        max_rounds: 3,
        max_exchanges: 3,
        pr_job_allowance: None,
        pr_track_job_allowance: None,
        oscillation_hand_back_heads: None,
        bloat_hand_back_lines: None,
        max_concurrent_per_repo: active_limit as usize + 1,
        max_concurrent_total: 4,
        max_concurrent_sessions: active_limit as usize * 2,
        socket_path: sock.clone(),
        broker_socket_path: tmp.path().join("broker.sock"),
        expected_broker_uid: Some(my_uid),
        api_base_url: Url::parse(&gh_mock.uri()).unwrap(),
        git_base_url,
        state_dir: state_dir.clone(),
        reviewer_home: tmp.path().join("reviewer-home"),
        uid_map,
        performance_app_id: None,
        backend_timeout_secs: 60,
        backend_command: None,
        review_mode: ReviewMode::Split,
        split_min_lines: None,
        auto_split_risk_floors: true,
    };

    std::fs::write(
        &cfg.roles_path,
        json!({
            "version": 1, "revision": 1, "updated_at": "2026-12-15T00:00:00Z",
            "roles": { "reviewer": { "model": "sonnet", "effort": "medium" } }
        })
        .to_string(),
    )
    .unwrap();
    let db_path = cfg.db_path();
    let store = ReviewerStore::open(&db_path).unwrap();
    let workspaces = Arc::new(
        ReviewerWorkspaceManager::start(&cfg.state_dir, cfg.git_base_url.clone()).unwrap(),
    );
    let github = Arc::new(
        GitHubClient::builder()
            .api_base_url(gh_mock.uri())
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let entered = Arc::new(Semaphore::new(0));
    let cancelled = Arc::new(Semaphore::new(0));
    let backend = Arc::new(BlockingBackend {
        entered: Arc::clone(&entered),
        cancelled: Arc::clone(&cancelled),
    });
    let svc = Arc::new(ReviewerService::new(
        cfg,
        store,
        ReviewerDependencies {
            broker: Arc::new(DummyRevBroker(FakeCapabilityBroker::arc())),
            github,
            workspaces,
            backend,
            clock: Arc::new(FixedClock::new(1_700_000_000)),
        },
        ReviewerServerLimits::default(),
    ));
    let srv = ReviewerServer::bind(
        &sock,
        Arc::clone(&svc),
        Arc::new(OsPeerAuthenticator),
        0o600,
    )
    .unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let srv_handle = tokio::spawn(srv.serve(stop_rx));

    let review = json!({
        "repo": format!("{owner}/{name}"),
        "pr": 42,
        "scope": "full",
        "head_sha": head_sha,
        "base_sha": base_sha,
        "base_ref_name": "main"
    });
    let start_resp = rpc_call(&sock, "reviewer.review", review.clone()).await;
    let start_val = start_resp.result().expect("reviewer.review must succeed");
    let job_id = start_val["job_id"].as_str().unwrap().to_owned();

    entered.acquire_many(active_limit).await.unwrap().forget();

    let mut review = review;
    review["reviewer_id"] = json!("secondary");
    let start_secondary = rpc_call(&sock, "reviewer.review", review).await;
    let secondary = start_secondary.result().unwrap();
    assert_ne!(secondary["loop_id"], start_val["loop_id"]);
    assert_eq!(secondary["reviewer_id"], "secondary");
    let secondary_id = secondary["job_id"].as_str().unwrap();
    entered.acquire_many(active_limit).await.unwrap().forget();

    let scoped = rpc_call(
        &sock,
        "reviewer.cancel",
        json!({ "repo": format!("{owner}/{name}"), "pr": 42, "reviewer_id": "secondary", "reason": "merge_conflict" }),
    )
    .await;
    assert_eq!(
        scoped.result().unwrap()["cancelled_jobs"],
        json!([secondary_id])
    );
    cancelled.acquire_many(active_limit).await.unwrap().forget();
    let primary = rpc_call(&sock, "reviewer.status", json!({ "job_id": job_id })).await;
    assert_eq!(primary.result().unwrap()["state"], "running");
    assert_eq!(primary.result().unwrap()["reviewer_id"], "primary");
    assert_eq!(primary.result().unwrap()["check_run_id"], 5001);
    let secondary_status =
        rpc_call(&sock, "reviewer.status", json!({ "job_id": secondary_id })).await;
    assert_eq!(secondary_status.result().unwrap()["check_run_id"], 5001);
    let started = gh_mock.received_requests().await.unwrap();
    let checks: Vec<_> = started
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/check-runs"))
        .collect();
    assert_eq!(checks.len(), 1);
    let check = checks[0].body_json::<Value>().unwrap();
    assert_eq!(check["name"], "Pair review");
    assert_eq!(check["status"], "in_progress");
    assert!(check.get("conclusion").is_none());
    assert_eq!(check["external_id"], job_id);
    assert_eq!(check["head_sha"], head_sha);
    let summary = check["output"]["summary"].as_str().unwrap();
    for metadata in [
        job_id.as_str(),
        start_val["loop_id"].as_str().unwrap(),
        head_sha.as_str(),
        "Round 1",
        "full",
    ] {
        assert!(summary.contains(metadata), "{metadata}");
    }

    let cancel_resp = rpc_call(
        &sock,
        "reviewer.cancel",
        json!({
            "repo": format!("{owner}/{name}"),
            "pr": 42,
            "reason": "merge_conflict"
        }),
    )
    .await;
    let cancel_val = cancel_resp
        .result()
        .expect("reviewer.cancel by PR must succeed");
    assert_eq!(cancel_val["cancelled"], json!(true));
    assert_eq!(cancel_val["count"], json!(1));
    assert_eq!(cancel_val["cancelled_jobs"], json!([job_id]));
    let requests = gh_mock.received_requests().await.unwrap();
    let terminal: Vec<_> = requests
        .iter()
        .filter(|r| r.method.as_str() == "PATCH" && r.url.path().contains("/check-runs/"))
        .collect();
    assert_eq!(terminal.len(), 1);
    assert!(terminal[0].url.path().ends_with("/check-runs/5001"));
    let cancelled_check = terminal[0].body_json::<Value>().unwrap();
    assert_eq!(cancelled_check["status"], "completed");
    assert_eq!(cancelled_check["conclusion"], "failure");
    assert!(
        cancelled_check["output"]["summary"]
            .as_str()
            .unwrap()
            .contains("merge_conflict")
    );

    cancelled.acquire_many(active_limit).await.unwrap().forget();

    let _ = stop_tx.send(true);
    srv_handle.await.unwrap().unwrap();
    svc.shutdown().await;

    let reopened = ReviewerStore::open(&db_path).unwrap();
    let rec = reopened.get_job(&job_id).await.unwrap().unwrap();
    assert_eq!(rec.state, JobState::Cancelled);
    assert_eq!(rec.check_run_id, Some(5001));
    let rec = reopened.get_job(secondary_id).await.unwrap().unwrap();
    assert_eq!(
        (rec.state, rec.reviewer_id.as_str()),
        (JobState::Cancelled, "secondary")
    );
    assert_eq!(entered.available_permits(), 0);
    assert_eq!(cancelled.available_permits(), 0);
}
