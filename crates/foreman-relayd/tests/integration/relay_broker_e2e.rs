use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use foreman_brokerd::server::BrokerService;
use foreman_brokerd::test_support::{TestBrokerHarness, test_config, test_secrets};
use foreman_brokerd::traits::GitHubTokenIssuer;
use foreman_github::{GitHubClient, GovernorConfig, RateLimitGovernor};
use foreman_ipc::{Clock, current_euid};
use foreman_protocol::PeerRole;
use foreman_relayd::broker_client::{DEFAULT_BROKER_RPC_TIMEOUT, UnixBrokerClient};
use foreman_relayd::config::{RelayConfig, default_protected_branches};
use foreman_relayd::server::{
    ERR_CAPABILITY_REVOKED, ERR_UNAUTHORIZED_CAPABILITY, RelayServer, RelayServerLimits,
    RelayService,
};
use foreman_test_support::{
    FixedClock, SwitchPeerAuth as SwitchablePeerAuth, UID_FOUNDER, UID_LANE_PRIMARY, UID_RELAY,
    rpc_call, test_rsa_keypair, test_uid_role_map,
};
use secrecy::ExposeSecret;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_REPO: &str = "vulcancodehq/foreman";
const ISSUE_QUERY: &str = r#"query { repository(owner: "vulcancodehq", name: "foreman") { issue(number: 42) { number } } }"#;
const COMMIT_MUTATION: &str = "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_relayd_and_brokerd_e2e_lifecycle_and_restart_rollover() {
    struct FixedGhClock(chrono::DateTime<chrono::Utc>);
    impl foreman_github::Clock for FixedGhClock {
        fn now(&self) -> chrono::DateTime<chrono::Utc> {
            self.0
        }
    }

    const BASE_TS: i64 = 1_800_000_000;
    let ipc_clock = FixedClock::arc(BASE_TS);
    let gh_clock = Arc::new(FixedGhClock(FixedClock::new(BASE_TS).now_utc()));

    let dir = TempDir::new().unwrap();
    let broker_sock = dir.path().join("broker.sock");
    let relay_sock = dir.path().join("relay.sock");
    let mock_gh = MockServer::start().await;
    let pem = test_rsa_keypair().private_pem.expose_secret();
    let expires_at = FixedClock::new(BASE_TS + 3600).now_utc().to_rfc3339();
    let live_token = "ghs_RealCrossCrateE2ELaneToken0123456789ABCD";

    let mint_calls = Arc::new(AtomicUsize::new(0));
    let mint_calls_ref = Arc::clone(&mint_calls);
    Mock::given(method("POST"))
        .and(path("/app/installations/7001/access_tokens"))
        .respond_with(move |_req: &wiremock::Request| {
            mint_calls_ref.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(201)
                .insert_header("x-ratelimit-resource", "app_tokens")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4999")
                .set_body_json(json!({
                    "token": live_token,
                    "expires_at": expires_at,
                }))
        })
        .mount(&mock_gh)
        .await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {live_token}")))
        .and(body_partial_json(json!({ "query": ISSUE_QUERY })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "repository": { "issue": { "number": 42 } } },
            "echo_secret": live_token,
        })))
        .mount(&mock_gh)
        .await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {live_token}")))
        .and(body_partial_json(json!({ "query": COMMIT_MUTATION })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "createCommitOnBranch": {
                    "commit": { "oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }
                }
            }
        })))
        .mount(&mock_gh)
        .await;

    let build_broker_svc = || {
        let gh = Arc::new(
            GitHubClient::builder()
                .api_base_url(mock_gh.uri())
                .clock(Arc::clone(&gh_clock) as Arc<dyn foreman_github::Clock>)
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::ZERO,
                    ..GovernorConfig::default()
                })
                .build()
                .unwrap(),
        );
        let cfg = test_config(broker_sock.clone(), TEST_REPO, None, test_uid_role_map()).unwrap();
        let secrets = test_secrets(&cfg, pem).unwrap();
        let margin = Duration::from_secs(u64::try_from(cfg.token_cache_margin_secs).unwrap_or(0));
        let issuer = Arc::new(GitHubTokenIssuer::new(gh, margin));
        let rl = issuer.rate_limit_reporter();
        Arc::new(BrokerService::new(
            cfg,
            secrets,
            issuer,
            rl,
            Arc::clone(&ipc_clock) as Arc<dyn Clock>,
        ))
    };

    let broker_auth = SwitchablePeerAuth::arc(UID_RELAY);
    let start_broker =
        || TestBrokerHarness::bind(&broker_sock, build_broker_svc(), broker_auth.clone()).unwrap();
    let broker_1 = start_broker();
    let gen_1 = broker_1.service().generation();

    let relay_auth = Arc::new(SwitchablePeerAuth::new(UID_LANE_PRIMARY));
    let mut relay_uid_map = foreman_relayd::peer::UidRoleMap::new();
    relay_uid_map
        .insert(UID_LANE_PRIMARY, PeerRole::LanePrimary)
        .unwrap();
    relay_uid_map
        .insert(UID_FOUNDER, PeerRole::Founder)
        .unwrap();
    let base_url = Url::parse(&mock_gh.uri()).unwrap();
    let relay_cfg = RelayConfig {
        socket_path: relay_sock.clone(),
        broker_socket_path: broker_sock.clone(),
        expected_broker_uid: Some(current_euid()),
        api_base_url: base_url,
        gh_bin: None,
        uid_map: relay_uid_map,
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: true,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let broker_client = Arc::new(UnixBrokerClient::with_options(
        &broker_sock,
        DEFAULT_BROKER_RPC_TIMEOUT,
        Some(current_euid()),
    ));
    let relay_governor = Arc::new(RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        },
        Arc::clone(&gh_clock) as Arc<dyn foreman_github::Clock>,
        Arc::new(foreman_github::TokioSleeper),
    ));
    let relay_svc = Arc::new(
        RelayService::with_limits_and_governor(
            relay_cfg,
            None,
            broker_client.clone(),
            Arc::clone(&ipc_clock) as Arc<dyn Clock>,
            (RelayServerLimits::default(), relay_governor),
        )
        .unwrap(),
    );

    assert_eq!(broker_client.ping().await.unwrap(), gen_1);
    assert_eq!(relay_svc.sync_from_broker().await.unwrap(), gen_1);

    let relay_srv = RelayServer::bind(
        &relay_sock,
        Arc::clone(&relay_svc),
        relay_auth.clone(),
        0o600,
    )
    .unwrap();
    let (r_stop_tx, r_stop_rx) = watch::channel(false);
    let r_task = tokio::spawn(async move { relay_srv.serve(r_stop_rx).await });

    broker_auth.set_uid(UID_FOUNDER);
    let attempt_id = Uuid::new_v4();
    let mint_resp = rpc_call(
        &broker_sock,
        "broker.capability.mint",
        json!({
            "repo": TEST_REPO,
            "issue": 42,
            "attempt_id": attempt_id,
            "account": "primary",
            "ttl_secs": 3600,
        }),
    )
    .await;
    assert!(mint_resp.is_ok());
    let cap_1 = mint_resp.result().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let cap_1_id: Uuid =
        serde_json::from_value(mint_resp.result().unwrap()["claims"]["cap_id"].clone()).unwrap();

    broker_auth.set_uid(UID_RELAY);
    relay_auth.set_uid(UID_LANE_PRIMARY);
    let query_issue = async |capability: &str| {
        rpc_call(
            &relay_sock,
            "relay.graphql",
            json!({
                "capability": capability,
                "repo": TEST_REPO,
                "issue": 42,
                "attempt_id": attempt_id,
                "query": ISSUE_QUERY,
            }),
        )
        .await
    };
    let query_response = query_issue(&cap_1).await;
    let body = &query_response.result().expect("GraphQL query must succeed")["body"];
    assert_eq!(body["data"]["repository"]["issue"]["number"], 42);
    assert_eq!(
        body["echo_secret"],
        json!("[REDACTED]"),
        "live installation token must be scrubbed before returning to lane"
    );

    let gql_resp = rpc_call(
        &relay_sock,
        "relay.graphql",
        json!({
            "capability": cap_1,
            "repo": TEST_REPO,
            "issue": 42,
            "attempt_id": attempt_id,
            "query": COMMIT_MUTATION,
            "variables": {
                "input": {
                    "branch": {
                        "repositoryNameWithOwner": TEST_REPO,
                        "branchName": "feat/42-e2e",
                    },
                    "expectedHeadOid": "1111111111111111111111111111111111111111",
                    "message": { "headline": "e2e commit" },
                    "fileChanges": { "additions": [{ "path": "src/lib.rs", "contents": "YWJj" }] },
                }
            }
        }),
    )
    .await;
    assert_eq!(
        gql_resp.result().expect("GraphQL mutation must succeed")["body"]["data"]["createCommitOnBranch"]
            ["commit"]["oid"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(
        mint_calls.load(Ordering::SeqCst),
        1,
        "broker AppTokenCache must reuse the single minted lane token across GraphQL requests"
    );

    broker_auth.set_uid(UID_FOUNDER);
    let rev_resp = rpc_call(
        &broker_sock,
        "broker.capability.revoke",
        json!({ "cap_id": cap_1_id }),
    )
    .await;
    assert!(rev_resp.is_ok());

    broker_auth.set_uid(UID_RELAY);
    let after_revoke = query_issue(&cap_1).await;
    assert_eq!(after_revoke.error().unwrap().code, ERR_CAPABILITY_REVOKED);

    broker_1.shutdown().await.unwrap();
    let broker_2 = start_broker();
    let gen_2 = broker_2.service().generation();
    assert_ne!(gen_1, gen_2);

    broker_auth.set_uid(UID_FOUNDER);
    let mint_2 = rpc_call(
        &broker_sock,
        "broker.capability.mint",
        json!({
            "repo": TEST_REPO,
            "issue": 42,
            "attempt_id": attempt_id,
            "account": "primary",
            "ttl_secs": 3600,
        }),
    )
    .await;
    assert!(mint_2.is_ok());
    let cap_2 = mint_2.result().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();

    broker_auth.set_uid(UID_RELAY);
    let res_cap_2 = query_issue(&cap_2).await;
    assert!(
        res_cap_2.is_ok(),
        "gen_2 cap must succeed: {:?}",
        res_cap_2.error()
    );
    assert_eq!(relay_svc.broker_generation(), Some(gen_2));

    let res_old_cap = query_issue(&cap_1).await;
    assert_eq!(
        res_old_cap.error().unwrap().code,
        ERR_UNAUTHORIZED_CAPABILITY
    );

    let _ = r_stop_tx.send(true);
    let _ = r_task.await;
    broker_2.shutdown().await.unwrap();
}
