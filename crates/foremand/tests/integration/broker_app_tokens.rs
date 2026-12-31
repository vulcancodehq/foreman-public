//! Control-plane credentials across sync, writes and private mirrors.
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use foreman_brokerd::config::{AppConfig, BrokerConfig, ControlPlaneAppConfig, LanesAppConfig};
use foreman_brokerd::policy::default_lane_permissions;
use foreman_brokerd::server::BrokerService;
use foreman_brokerd::test_support::{FakeTokenIssuer, TestBrokerHarness};
use foreman_brokerd::traits::InMemoryRateLimitReporter;
use foreman_git::{GitHttpAuth, RepoSlug};
use foreman_github::{ExposeSecret, GitHubClient, GovernorConfig, SecretString};
use foreman_test_support::{
    AtomicClock, SwitchPeerAuth, UID_FOUNDER, rpc_ok, test_rsa_keypair, test_uid_role_map,
};
use foremand::test_support::test_daemon_config;
use foremand::{
    ControlPlaneTokenProvider, DeltaFetchOutcome, ForemandBuilder, GitHubDeltaClient,
    GitHubTrackerWriteClient, InMemoryBrokerClient, MirrorAuthProvider, SidecarEndpoints,
    TrackerDeltaClient, TrackerWriteClient, UnixBrokerClient, WriteMethod,
};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct GitHubClock(Arc<AtomicClock>);

impl foreman_github::Clock for GitHubClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        foremand::Clock::now_utc(self.0.as_ref())
    }
}

fn github(server: &MockServer) -> Arc<GitHubClient> {
    github_with_clock(server, Arc::new(foreman_github::SystemClock))
}

fn github_with_clock(
    server: &MockServer,
    clock: Arc<dyn foreman_github::Clock>,
) -> Arc<GitHubClient> {
    Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(clock)
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..Default::default()
            })
            .build()
            .unwrap(),
    )
}

struct Broker {
    _server: TestBrokerHarness,
    dir: TempDir,
    clock: Arc<AtomicClock>,
    issuer: Arc<FakeTokenIssuer>,
    client: Arc<UnixBrokerClient>,
}

impl Broker {
    fn start() -> Self {
        Self::with_issuer(None, AtomicClock::arc(1_750_000_000))
    }

    fn with_issuer(github: Option<Arc<GitHubClient>>, clock: Arc<AtomicClock>) -> Self {
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("broker.sock");
        let app = |app_id| AppConfig {
            app_id,
            installation_ids: BTreeMap::from([("acme".into(), 71)]),
            key_path: dir.path().join(format!("{app_id}.pem")),
        };
        let cfg = BrokerConfig {
            socket_path: socket.clone(),
            repositories: vec!["acme/app".into(), "acme/api".into(), "other/app".into()],
            lanes_app: LanesAppConfig {
                app_id: 1,
                installation_ids: BTreeMap::new(),
                key_path: dir.path().join("lanes.pem"),
                permissions: default_lane_permissions(),
            },
            reviewer_app: app(2),
            control_plane_app: Some(ControlPlaneAppConfig {
                app_id: 3,
                installation_ids: BTreeMap::from([("acme".into(), 71)]),
                key_path: dir.path().join("3.pem"),
                organization_projects: None,
            }),
            qa_app: None,
            evidence_app: None,
            qa_evidence_repository: None,
            workflow_app: None,
            reviewer_credential_path: dir.path().join("review.json"),
            uid_map: test_uid_role_map(),
            token_cache_margin_secs: 60,
        }
        .validate()
        .unwrap();
        let pem = if github.is_some() {
            test_rsa_keypair().private_pem.expose_secret()
        } else {
            "fake-control-pem"
        };
        for (name, value) in [("lanes.pem", "lane"), ("2.pem", "review"), ("3.pem", pem)] {
            let path = dir.path().join(name);
            std::fs::write(&path, value).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let secrets = cfg.load_secrets(None, Some(dir.path())).unwrap();
        assert!(!format!("{secrets:?}").contains("fake-control-pem"));
        let token_clock = clock.clone();
        let issuer = Arc::new(FakeTokenIssuer::with_response(move |n, req| {
            assert_eq!(req.app_pem, b"fake-control-pem");
            let expiry =
                foremand::Clock::now_utc(token_clock.as_ref()) + chrono::Duration::hours(1);
            Ok(FakeTokenIssuer::issued_token(
                req,
                format!("test-token-{n}"),
                expiry,
            ))
        }));
        let service = match github {
            Some(client) => BrokerService::with_github(cfg, secrets, client),
            None => BrokerService::new(
                cfg,
                secrets,
                issuer.clone(),
                Arc::new(InMemoryRateLimitReporter::default()),
                clock.clone(),
            ),
        };
        let server =
            TestBrokerHarness::bind(&socket, Arc::new(service), SwitchPeerAuth::arc(UID_FOUNDER))
                .unwrap();
        Self {
            _server: server,
            dir,
            clock,
            issuer,
            client: Arc::new(UnixBrokerClient::new(socket, Duration::from_secs(5))),
        }
    }

    fn forced_count(&self) -> usize {
        self.issuer
            .requests()
            .iter()
            .filter(|req| req.force_refresh)
            .count()
    }

    async fn provider(&self, token: Option<SecretString>) -> Arc<ControlPlaneTokenProvider> {
        Arc::new(
            ControlPlaneTokenProvider::discover(self.client.clone(), token, self.clock.clone())
                .await
                .unwrap(),
        )
    }
}

#[tokio::test]
async fn sync_keeps_working_past_installation_expiry() {
    let server = MockServer::start().await;
    let broker = Broker::start();
    let provider = broker.provider(None).await;
    let gh = github(&server);
    let delta = GitHubDeltaClient::with_token_provider(gh.clone(), provider.clone());
    let writer = GitHubTrackerWriteClient::with_token_provider(gh, provider.clone());
    assert_eq!(writer.foreman_app_id(), Some(3));
    assert_eq!(writer.reviewer_app_id(), Some(2));
    let repo = RepoSlug::parse("acme/app").unwrap();
    for (elapsed, expected) in [(0, 1), (3299, 1), (1, 2), (3601, 3)] {
        broker.clock.advance(elapsed);
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues"))
            .and(header(
                "authorization",
                format!("Bearer test-token-{expected}"),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let (sync, auth) = tokio::join!(
            delta.fetch_issues_delta(&repo, None, None),
            provider.http_auth_for(&repo, "https://github.com/acme/app.git")
        );
        sync.unwrap();
        let auth = auth.unwrap().unwrap();
        assert!(!format!("{auth:?} {provider:?}").contains("test-token-"));
        let GitHttpAuth::Basic { username, password } = auth;
        assert_eq!(username, "x-access-token");
        assert_eq!(password, format!("test-token-{expected}"));
        assert_eq!(broker.issuer.call_count(), expected);
    }
    for endpoint in ["issues", "check-runs"] {
        let api = format!("/repos/acme/app/{endpoint}");
        Mock::given(method("POST"))
            .and(path(api.clone()))
            .and(header("authorization", "Bearer test-token-3"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 13})))
            .mount(&server)
            .await;
        assert_eq!(
            writer
                .rest_json("Acme/App", WriteMethod::Post, &api, Some(json!({})))
                .await
                .unwrap()["id"],
            13
        );
    }
    for url in [
        "http://github.com/acme/app",
        "https://github.com.invalid/acme/app",
        "https://a@github.com/acme/app",
    ] {
        assert!(provider.http_auth_for(&repo, url).await.unwrap().is_none());
    }

    // Exercise production wiring with a populated cache and no host sidecars.
    let socket = |name: &str| broker.dir.path().join(name);
    let mut cfg = test_daemon_config(broker.dir.path(), None);
    cfg.lane_socket_path = Some(socket("run/lane.sock"));
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(broker.client.clone())
        .with_sidecar_endpoints(SidecarEndpoints {
            broker: socket("broker.sock"),
            relay: socket("relay.sock"),
            reviewer: socket("reviewer.sock"),
            qa_lane: socket("qa-lane.sock"),
            qa_founder: socket("qa-founder.sock"),
            diag: socket("diag.sock"),
        })
        .with_github(github(&server), provider)
        .start()
        .await
        .unwrap();
    let status = rpc_ok(daemon.socket_path(), "status", json!({})).await;
    assert_eq!(status["github_sync_configured"], true);
    for secret in ["test-token-", "fake-control-pem"] {
        assert!(!status.to_string().contains(secret));
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unauthorized_refreshes_once_per_request_and_redacts_errors() {
    let server = MockServer::start().await;
    let broker = Broker::start();
    let provider = broker.provider(None).await;
    let gh = github(&server);
    let delta = GitHubDeltaClient::with_token_provider(gh.clone(), provider.clone());
    let writer = GitHubTrackerWriteClient::with_token_provider(gh, provider.clone());
    let repo = RepoSlug::parse("acme/app").unwrap();
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer test-token-2"))
        .and(header("if-none-match", "\"persisted\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer test-token-3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"ok":true}})))
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(|request: &wiremock::Request| {
            let body = json!({"message":request.headers["authorization"].to_str().unwrap()});
            ResponseTemplate::new(401).set_body_raw(
                body.to_string().replace("test-", r"test\u002d"),
                "application/json",
            )
        })
        .mount(&server)
        .await;
    assert!(matches!(
        delta
            .fetch_issues_delta(&repo, None, Some("\"persisted\""))
            .await
            .unwrap(),
        DeltaFetchOutcome::NotModified
    ));
    assert_eq!(
        writer
            .graphql_mutation("acme/app", "mutation { ok }", json!({}))
            .await
            .unwrap()["ok"],
        true
    );
    let err = writer
        .rest_get("acme/app", "/repos/acme/app/issues")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("401"));
    assert!(!format!("{err:?} {err}").contains("test-token-"));
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
    assert_eq!(broker.forced_count(), 3);
    // The failed retry must not leave the rejected credential available for Git.
    let GitHttpAuth::Basic { password, .. } = provider
        .http_auth_for(&repo, "https://github.com/acme/app.git")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(password, "test-token-5");
    assert_eq!(broker.forced_count(), 4);
}

#[tokio::test]
async fn override_precedes_app_and_missing_installations_are_repo_specific() {
    let broker = Broker::start();
    let server = MockServer::start().await;
    Mock::given(header("authorization", "Bearer static-override"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let provider = broker.provider(Some("static-override".into())).await;
    assert!(!format!("{provider:?}").contains("static-override"));
    assert_eq!(
        GitHubTrackerWriteClient::with_token_provider(github(&server), provider.clone())
            .reviewer_app_id(),
        None
    );
    let delta = GitHubDeltaClient::with_token_provider(github(&server), provider);
    for slug in ["acme/app", "other/app"] {
        delta
            .fetch_issues_delta(&RepoSlug::parse(slug).unwrap(), None, None)
            .await
            .unwrap();
    }
    assert_eq!(broker.issuer.call_count(), 0);
    let delta =
        GitHubDeltaClient::with_token_provider(github(&server), broker.provider(None).await);
    let err = delta
        .fetch_issues_delta(&RepoSlug::parse("other/app").unwrap(), None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("other/app"));
    assert!(err.to_string().contains("installation"));
    assert!(!format!("{err:?}").contains("fake-control-pem"));
    assert!(
        ControlPlaneTokenProvider::discover(
            Arc::new(InMemoryBrokerClient::new()),
            None,
            broker.clock.clone()
        )
        .await
        .is_none()
    );
    let missing = UnixBrokerClient::new(
        broker.dir.path().join("absent.sock"),
        Duration::from_secs(1),
    );
    assert!(
        ControlPlaneTokenProvider::discover(Arc::new(missing), None, broker.clock.clone())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn decoded_github_errors_never_reflect_bearer_credentials() {
    let server = MockServer::start().await;
    let gh = github(&server);
    let token = SecretString::from("ghs_example");
    for (status, body, graphql) in [
        (
            403,
            r#"{"message":"Bearer ghs\u005fexample","errors":[{"value":"ghs\u005fexample"}]}"#,
            false,
        ),
        (
            422,
            r#"{"message":"invalid","errors":[{"value":"ghs_example"}]}"#,
            false,
        ),
        (
            200,
            r#"{"errors":[{"message":"Bearer ghs\u005fexample"}]}"#,
            true,
        ),
        (
            200,
            r#"{"errors":[{"message":"invalid","type":"ghs\u005fexample","path":[{"field":"ghs\u005fexample"}]}]}"#,
            true,
        ),
        (
            200,
            r#"{"errors":[{"message":"invalid","path":"ghs\u005fexample"}]}"#,
            true,
        ),
        (200, r#""ghs\u005fexample""#, false),
    ] {
        server.reset().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let result: Result<u64, _> = if graphql {
            gh.graphql(
                &token,
                "query { viewer { login } }",
                &json!({}),
                Default::default(),
            )
            .await
        } else {
            gh.get(&token, "/repos/acme/app", Default::default()).await
        };
        let err = result.unwrap_err();
        for rendered in [err.to_string(), format!("{err:?}")] {
            assert!(!rendered.contains("ghs_example"));
            assert!(!rendered.contains("ghs\\\\u005fexample"));
        }
    }
}

#[tokio::test]
async fn stale_git_rejection_preserves_the_replacement_credential() {
    let broker = Broker::start();
    let provider = broker.provider(None).await;
    let repo = RepoSlug::parse("acme/app").unwrap();
    let auth = || provider.http_auth_for(&repo, "https://github.com/acme/app.git");
    let first = auth().await.unwrap().unwrap();
    assert!(provider.invalidate_auth(&repo, &first).await);
    let next = auth().await.unwrap().unwrap();
    assert_ne!(first, next);
    assert!(provider.invalidate_auth(&repo, &first).await);
    assert_eq!(auth().await.unwrap().unwrap(), next);
    assert_eq!(broker.forced_count(), 1);
}

#[tokio::test]
async fn late_sibling_rejection_reuses_or_refreshes_the_brokers_replacement() {
    for (elapsed, expected_mints) in [(0, 2), (3299, 3)] {
        let server = MockServer::start().await;
        let clock = AtomicClock::arc(1_750_000_000);
        let client = github_with_clock(&server, Arc::new(GitHubClock(clock.clone())));
        let broker = Broker::with_issuer(Some(client.clone()), clock.clone());
        let provider = broker.provider(None).await;
        let mint_clock = client.clock().clone();
        let mints = Arc::new(AtomicUsize::new(0));
        let count = mints.clone();
        Mock::given(method("POST"))
            .and(path("/app/installations/71/access_tokens"))
            .respond_with(move |_: &wiremock::Request| {
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                let expiry = (mint_clock.now() + chrono::Duration::hours(1)).to_rfc3339();
                ResponseTemplate::new(201)
                    .set_body_json(json!({"token":format!("shared-{n}"), "expires_at":expiry}))
            })
            .mount(&server)
            .await;
        let api = RepoSlug::parse("acme/api").unwrap();
        let auth = || provider.http_auth_for(&api, "https://github.com/acme/api.git");
        assert_eq!(
            auth().await.unwrap().unwrap(),
            GitHttpAuth::basic("x-access-token", "shared-1")
        );
        let delta = GitHubDeltaClient::with_token_provider(client, provider.clone());
        for (name, advance, replacement) in [("app", 0, 2), ("api", elapsed, expected_mints)] {
            clock.advance(advance);
            let endpoint = format!("/repos/acme/{name}/issues");
            let reply_clock = clock.clone();
            Mock::given(method("GET"))
                .and(path(endpoint.clone()))
                .and(header("authorization", "Bearer shared-1"))
                .respond_with(move |_: &wiremock::Request| {
                    // In the late case, T2 crosses the daemon's five-minute margin
                    // during the 401, but still clears the broker's one-minute margin.
                    if advance != 0 {
                        reply_clock.advance(2);
                    }
                    ResponseTemplate::new(401)
                })
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(endpoint))
                .and(header(
                    "authorization",
                    format!("Bearer shared-{replacement}"),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .expect(1)
                .mount(&server)
                .await;
            delta
                .fetch_issues_delta(&RepoSlug::new("acme", name).unwrap(), None, None)
                .await
                .unwrap();
            assert_eq!(mints.load(Ordering::SeqCst), replacement);
        }
        assert_eq!(
            auth().await.unwrap().unwrap(),
            GitHttpAuth::basic("x-access-token", format!("shared-{expected_mints}"))
        );
    }
}

#[tokio::test]
async fn delta_validation_does_not_echo_decoded_response_values() {
    let server = MockServer::start().await;
    let delta = GitHubDeltaClient::new(github(&server), "ghs_example".into());
    let slug = RepoSlug::parse("acme/app").unwrap();
    for (field, body) in [
        ("config", r#"{"sha":"ghs\u005fexample"}"#),
        (
            "config",
            r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","encoding":"ghs\u005fexample"}"#,
        ),
        ("ref", r#"{"object":{"sha":"ghs\u005fexample"}}"#),
        ("commits", r#"[{"sha":"ghs\u005fexample"}]"#),
    ] {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let err = match field {
            "ref" => delta
                .fetch_default_branch_sha(&slug, "main")
                .await
                .unwrap_err(),
            "commits" => delta
                .fetch_default_branch_commits(&slug, "main", 1)
                .await
                .unwrap_err(),
            _ => delta
                .fetch_repo_config(&slug, "main", None)
                .await
                .unwrap_err(),
        };
        assert!(!format!("{err} {err:?}").contains("ghs_example"), "{field}");
    }
}
