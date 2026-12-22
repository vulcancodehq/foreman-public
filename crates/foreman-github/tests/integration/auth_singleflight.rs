use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::DateTime;
use common::{ManualClock, RecordingSleeper, test_rsa_keypair};
use foreman_github::{
    AppCredentials, AppJwtClaims, AppRole, AppTokenCache, ExposeSecret, GitHubClient,
    GovernorConfig, InstallationTokenScope, JWT_EXP_LIFETIME_SECS, JWT_IAT_SKEW_SECS,
    TokenCacheKey, mint_app_jwt,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::json;
use tokio::sync::Barrier;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[test]
fn mint_app_jwt_uses_injected_clock_and_verifies_with_rsa_public_key() {
    let kp = test_rsa_keypair();
    let now_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(now_ts);

    let jwt = mint_app_jwt(42_4242, &kp.private_pem, clock.as_ref()).expect("mint RS256 JWT");

    let decoding_key =
        DecodingKey::from_rsa_pem(kp.public_pem.as_bytes()).expect("valid RSA public key");
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false; // Claims checked explicitly against injected clock.

    let decoded =
        jsonwebtoken::decode::<AppJwtClaims>(jwt.expose_secret(), &decoding_key, &validation)
            .expect("JWT signature must verify with RSA public key");

    assert_eq!(decoded.header.alg, Algorithm::RS256);
    assert_eq!(decoded.claims.iss, 42_4242);
    assert_eq!(decoded.claims.iat, now_ts - JWT_IAT_SKEW_SECS);
    assert_eq!(decoded.claims.exp, now_ts + JWT_EXP_LIFETIME_SECS);
}

#[tokio::test]
async fn app_slug_caches_only_verified_responses_by_app_id() {
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    let key = test_rsa_keypair();
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
        .build()
        .unwrap();
    let cache = AppTokenCache::new(Arc::new(client));
    let pem = key.private_pem.expose_secret().as_bytes();

    for (app_id, status, id, slug, valid) in [
        (201, 200, 202, "other-app", false),
        (201, 200, 201, "qa_app", false),
        (201, 200, 201, "", false),
        (201, 503, 201, "example-qa", false),
        (201, 200, 201, "example-qa", true),
        (202, 200, 202, "other-app", true),
    ] {
        let jwt = mint_app_jwt(app_id, &key.private_pem, clock.as_ref()).unwrap();
        Mock::given(method("GET"))
            .and(path("/app"))
            .and(header(
                "authorization",
                format!("Bearer {}", jwt.expose_secret()),
            ))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(json!({ "id": id, "slug": slug })),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let result = cache.resolve_app_slug(app_id, pem).await;
        if valid {
            assert_eq!(result.unwrap(), slug);
        } else {
            assert!(
                result.is_err(),
                "accepted HTTP {status} App {id} slug {slug:?}"
            );
        }
    }
    assert_eq!(
        cache.resolve_app_slug(201, pem).await.unwrap(),
        "example-qa"
    );
    assert_eq!(cache.resolve_app_slug(202, pem).await.unwrap(), "other-app");
}

struct CountingTokenResponder {
    prefix: String,
    counter: Arc<AtomicUsize>,
    clock: Arc<ManualClock>,
    public_pem: String,
    expected_app_id: u64,
}

impl Respond for CountingTokenResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        // Verify Authorization: Bearer <valid RS256 App JWT> on every mint call.
        let auth = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .expect("missing Authorization header");
        let jwt = auth
            .strip_prefix("Bearer ")
            .expect("Authorization header must use Bearer scheme");

        let decoding_key =
            DecodingKey::from_rsa_pem(self.public_pem.as_bytes()).expect("valid RSA public key");
        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = false;
        let decoded = jsonwebtoken::decode::<AppJwtClaims>(jwt, &decoding_key, &validation)
            .expect("mint request must carry a valid RS256 App JWT");
        assert_eq!(decoded.claims.iss, self.expected_app_id);

        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let expires_at = self.clock.current() + chrono::Duration::hours(1);
        ResponseTemplate::new(201).set_body_json(json!({
            "token": format!("{}_v{n}", self.prefix),
            "expires_at": expires_at.to_rfc3339(),
        }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn singleflight_deduplicates_30_concurrent_callers_for_reviewer_and_lane_apps_and_refreshes()
{
    let kp = test_rsa_keypair();
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    let reviewer_mints = Arc::new(AtomicUsize::new(0));
    let lane_mints = Arc::new(AtomicUsize::new(0));

    Mock::given(method("POST"))
        .and(path("/app/installations/7001/access_tokens"))
        .respond_with(CountingTokenResponder {
            prefix: "ghs_reviewer_tok".to_owned(),
            counter: Arc::clone(&reviewer_mints),
            clock: Arc::clone(&clock),
            public_pem: kp.public_pem.clone(),
            expected_app_id: 101,
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/app/installations/7002/access_tokens"))
        .respond_with(CountingTokenResponder {
            prefix: "ghs_lane_tok".to_owned(),
            counter: Arc::clone(&lane_mints),
            clock: Arc::clone(&clock),
            public_pem: kp.public_pem.clone(),
            expected_app_id: 102,
        })
        .mount(&server)
        .await;

    let client = Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
            .sleeper(sleeper as Arc<dyn foreman_github::Sleeper>)
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..GovernorConfig::default()
            })
            .build()
            .expect("build client"),
    );

    let cache = Arc::new(AppTokenCache::new(Arc::clone(&client)));
    let reviewer_creds = Arc::new(AppCredentials::new(
        AppRole::Reviewer,
        101,
        kp.private_pem.clone(),
    ));
    let lane_creds = Arc::new(AppCredentials::new(
        AppRole::Lane,
        102,
        kp.private_pem.clone(),
    ));

    // 30 concurrent callers for reviewer_app AND 30 for lane_app simultaneously,
    // alternating repo ordering & casing to prove canonical key normalization.
    let barrier = Arc::new(Barrier::new(60));
    let mut handles = Vec::with_capacity(60);

    for i in 0..30 {
        let cache = Arc::clone(&cache);
        let creds = Arc::clone(&reviewer_creds);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let scope = if i % 2 == 0 {
                InstallationTokenScope::default()
                    .with_repositories(["foreman", "beta"])
                    .with_permissions([("pull_requests", "write"), ("checks", "write")])
            } else {
                InstallationTokenScope::default()
                    .with_repositories(["Beta", "FOREMAN"])
                    .with_permissions([("checks", "WRITE"), ("pull_requests", "write")])
            };
            barrier.wait().await;
            let tok = cache
                .get_secret(&creds, 7001, &scope)
                .await
                .expect("reviewer token");
            ("reviewer", tok.expose_secret().to_owned())
        }));
    }

    for i in 0..30 {
        let cache = Arc::clone(&cache);
        let creds = Arc::clone(&lane_creds);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let scope = if i % 2 == 0 {
                InstallationTokenScope::default()
                    .with_repositories(["foreman"])
                    .with_permissions([("contents", "write"), ("pull_requests", "write")])
            } else {
                InstallationTokenScope::default()
                    .with_repositories(["FOREMAN"])
                    .with_permissions([("pull_requests", "write"), ("contents", "write")])
            };
            barrier.wait().await;
            let tok = cache
                .get_secret(&creds, 7002, &scope)
                .await
                .expect("lane token");
            ("lane", tok.expose_secret().to_owned())
        }));
    }

    let mut reviewer_tokens = Vec::with_capacity(30);
    let mut lane_tokens = Vec::with_capacity(30);
    for h in handles {
        let (role, tok) = h.await.expect("task joined");
        if role == "reviewer" {
            reviewer_tokens.push(tok);
        } else {
            lane_tokens.push(tok);
        }
    }

    // Exactly 1 HTTP mint per app despite 30 concurrent callers each!
    assert_eq!(reviewer_mints.load(Ordering::SeqCst), 1);
    assert_eq!(lane_mints.load(Ordering::SeqCst), 1);
    assert!(reviewer_tokens.iter().all(|t| t == "ghs_reviewer_tok_v1"));
    assert!(lane_tokens.iter().all(|t| t == "ghs_lane_tok_v1"));

    // Subsequent call hits cache with ZERO additional network calls.
    let reviewer_scope = InstallationTokenScope::default()
        .with_repositories(["foreman", "beta"])
        .with_permissions([("pull_requests", "write"), ("checks", "write")]);
    let cached = cache
        .get_secret(&reviewer_creds, 7001, &reviewer_scope)
        .await
        .expect("cached reviewer token");
    assert_eq!(cached.expose_secret(), "ghs_reviewer_tok_v1");
    assert_eq!(reviewer_mints.load(Ordering::SeqCst), 1);

    // Advance clock to 299s before expiration (inside the default 300s proactive refresh margin).
    // 30 concurrent callers again trigger EXACTLY 1 refresh!
    clock.advance(Duration::from_secs(3600 - 299));
    let refresh_barrier = Arc::new(Barrier::new(30));
    let mut refresh_handles = Vec::with_capacity(30);
    for _ in 0..30 {
        let cache = Arc::clone(&cache);
        let creds = Arc::clone(&reviewer_creds);
        let scope = reviewer_scope.clone();
        let barrier = Arc::clone(&refresh_barrier);
        refresh_handles.push(tokio::spawn(async move {
            barrier.wait().await;
            cache
                .get_secret(&creds, 7001, &scope)
                .await
                .expect("refreshed token")
                .expose_secret()
                .to_owned()
        }));
    }

    for h in refresh_handles {
        assert_eq!(h.await.expect("join"), "ghs_reviewer_tok_v2");
    }
    assert_eq!(reviewer_mints.load(Ordering::SeqCst), 2);

    // Explicit invalidation on 401 retry: stale token mismatch must NOT evict v2,
    // while matching v2 DOES evict it and triggers v3.
    let key = TokenCacheKey::new(101, 7001, &reviewer_scope);
    cache.invalidate_if_matches(
        &key,
        &foreman_github::SecretString::from("ghs_reviewer_tok_v1"),
    );
    let still_v2 = cache
        .get_secret(&reviewer_creds, 7001, &reviewer_scope)
        .await
        .expect("still v2");
    assert_eq!(still_v2.expose_secret(), "ghs_reviewer_tok_v2");
    assert_eq!(reviewer_mints.load(Ordering::SeqCst), 2);

    cache.invalidate_if_matches(&key, &still_v2);
    let refreshed_v3 = cache
        .get_secret(&reviewer_creds, 7001, &reviewer_scope)
        .await
        .expect("re-minted v3 after 401 invalidation");
    assert_eq!(refreshed_v3.expose_secret(), "ghs_reviewer_tok_v3");
    assert_eq!(reviewer_mints.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn all_app_roles_including_foreman_qa_and_qa_evidence_are_cached() {
    let kp = test_rsa_keypair();
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);

    for (inst_id, prefix) in [(9001_u64, "foreman"), (9002, "qa"), (9003, "qa_evidence")] {
        let expires = (clock.current() + chrono::Duration::hours(1)).to_rfc3339();
        Mock::given(method("POST"))
            .and(path(format!("/app/installations/{inst_id}/access_tokens")))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "token": format!("ghs_{prefix}_1"),
                "expires_at": expires,
            })))
            .expect(1)
            .mount(&server)
            .await;
    }

    let client = Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
            .build()
            .expect("build client"),
    );
    let cache = AppTokenCache::new(client);

    for (role, app_id, inst_id, expected) in [
        (AppRole::Foreman, 201, 9001, "ghs_foreman_1"),
        (AppRole::Qa, 202, 9002, "ghs_qa_1"),
        (AppRole::QaEvidence, 203, 9003, "ghs_qa_evidence_1"),
    ] {
        let creds = AppCredentials::new(role, app_id, kp.private_pem.clone());
        let scope = InstallationTokenScope::default();
        let first = cache
            .get_token(&creds, inst_id, &scope)
            .await
            .expect("first mint");
        let second = cache
            .get_token(&creds, inst_id, &scope)
            .await
            .expect("cached hit");
        assert_eq!(first.token.expose_secret(), expected);
        assert_eq!(second.token.expose_secret(), expected);
        assert!(second.expires_at > DateTime::from_timestamp(1_800_000_000, 0).unwrap());
    }
    assert_eq!(cache.cached_len(), 3);
}

#[tokio::test]
async fn token_cache_reuses_recent_tokens_and_evicts_the_least_recently_used_scope() {
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    Mock::given(method("POST"))
        .and(path("/app/installations/9001/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "ghs_cached",
            "expires_at": clock.current() + chrono::Duration::hours(1),
        })))
        .expect(4)
        .mount(&server)
        .await;

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .build()
        .unwrap();
    let cache = AppTokenCache::with_capacity(Arc::new(client), 2);
    let creds = AppCredentials::new(AppRole::Lane, 201, test_rsa_keypair().private_pem.clone());
    for (repo, hit) in [
        ("a", false),
        ("b", false),
        ("A", true),
        ("c", false),
        ("a", true),
        ("b", false),
    ] {
        let scope = InstallationTokenScope::default().with_repositories([repo]);
        let (_, cached) = cache
            .get_token_with_status(&creds, 9001, &scope)
            .await
            .unwrap();
        assert_eq!(cached, hit, "repo={repo}");
        assert!(cache.cached_len() <= 2);
    }
}

#[tokio::test]
async fn singleflight_does_not_cache_transient_mint_errors_and_recovers_on_retry() {
    let kp = test_rsa_keypair();
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    let expires = (clock.current() + chrono::Duration::hours(1)).to_rfc3339();

    Mock::given(method("POST"))
        .and(path("/app/installations/8080/access_tokens"))
        .respond_with(ResponseTemplate::new(502).set_body_json(json!({ "message": "Bad Gateway" })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/app/installations/8080/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "ghs_recovered_token",
            "expires_at": expires,
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(clock)
            .build()
            .expect("build client"),
    );
    let cache = AppTokenCache::new(client);
    let creds = AppCredentials::new(AppRole::Reviewer, 505, kp.private_pem.clone());
    let scope = InstallationTokenScope::default();

    let first_err = cache
        .get_token(&creds, 8080, &scope)
        .await
        .expect_err("502 must propagate error");
    assert_eq!(first_err.status_code(), Some(502));
    assert_eq!(cache.cached_len(), 0);

    let recovered = cache
        .get_secret(&creds, 8080, &scope)
        .await
        .expect("subsequent call must retry and succeed");
    assert_eq!(recovered.expose_secret(), "ghs_recovered_token");
    assert_eq!(cache.cached_len(), 1);
}

#[tokio::test]
async fn app_token_mint_429_retry_after_persists_across_jwt_rotation() {
    let kp = test_rsa_keypair();
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    // First mint returns 429 Retry-After: 60.
    Mock::given(method("POST"))
        .and(path("/app/installations/8181/access_tokens"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "60")
                .set_body_json(json!({ "message": "You have exceeded a secondary rate limit." })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;

    // Second mint succeeds once the 59s remaining backoff has elapsed.
    let expires = (clock.current() + chrono::Duration::hours(2)).to_rfc3339();
    Mock::given(method("POST"))
        .and(path("/app/installations/8181/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "ghs_after_backoff",
            "expires_at": expires,
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
            .sleeper(Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>)
            .build()
            .expect("build client"),
    );
    let cache = AppTokenCache::new(client);
    let creds = AppCredentials::new(AppRole::Reviewer, 606, kp.private_pem.clone());
    let scope = InstallationTokenScope::default();

    let err = cache
        .get_token(&creds, 8181, &scope)
        .await
        .expect_err("429 must fail with SecondaryRateLimited");
    assert!(matches!(
        err.root_cause(),
        foreman_github::GitHubError::SecondaryRateLimited { retry_after, .. }
            if *retry_after == Duration::from_secs(60)
    ));

    // Advance clock by 1s so the second call signs a brand-new RS256 JWT with different iat/exp.
    clock.advance(Duration::from_secs(1));

    let tok = cache
        .get_secret(&creds, 8181, &scope)
        .await
        .expect("second call succeeds after honoring remaining 59s backoff");
    assert_eq!(tok.expose_secret(), "ghs_after_backoff");

    // Must have waited exactly 59s despite JWT rotation!
    assert_eq!(sleeper.recorded(), vec![Duration::from_secs(59)]);
}

#[tokio::test]
async fn app_jwt_is_signed_after_long_retry_after_wait_so_it_is_not_expired() {
    use foreman_github::{AuthScope, RateLimitBucket};

    let kp = test_rsa_keypair();
    let server = MockServer::start().await;
    let initial_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(initial_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    struct PostWaitJwtChecker {
        public_pem: String,
        expected_app_id: u64,
        clock: Arc<ManualClock>,
    }

    impl Respond for PostWaitJwtChecker {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let auth = request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .expect("Authorization header");
            let jwt = auth.strip_prefix("Bearer ").expect("Bearer scheme");
            let decoding_key =
                DecodingKey::from_rsa_pem(self.public_pem.as_bytes()).expect("public key");
            let mut validation = Validation::new(Algorithm::RS256);
            validation.validate_exp = false;
            let decoded = jsonwebtoken::decode::<AppJwtClaims>(jwt, &decoding_key, &validation)
                .expect("valid RS256 App JWT");

            let now_after_wait = self.clock.current().timestamp();
            assert_eq!(decoded.claims.iss, self.expected_app_id);
            assert!(
                decoded.claims.exp > now_after_wait,
                "JWT must be signed AFTER the 600s sleep (exp={} must exceed now={})",
                decoded.claims.exp,
                now_after_wait
            );
            assert_eq!(decoded.claims.iat, now_after_wait - JWT_IAT_SKEW_SECS);
            assert_eq!(decoded.claims.exp, now_after_wait + JWT_EXP_LIFETIME_SECS);

            let expires = (self.clock.current() + chrono::Duration::hours(1)).to_rfc3339();
            ResponseTemplate::new(201).set_body_json(json!({
                "token": "ghs_post_600s_wait",
                "expires_at": expires,
            }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/app/installations/8282/access_tokens"))
        .respond_with(PostWaitJwtChecker {
            public_pem: kp.public_pem.clone(),
            expected_app_id: 707,
            clock: Arc::clone(&clock),
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = Arc::new(
        GitHubClient::builder()
            .api_base_url(server.uri())
            .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
            .sleeper(Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>)
            .build()
            .expect("build client"),
    );

    // Seed a 600s App-scoped Retry-After gate (longer than the 540s JWT lifetime!).
    client.governor().record_secondary_limit(
        &AuthScope::from_app_id(707),
        RateLimitBucket::AppTokens,
        Some(Duration::from_secs(600)),
    );

    let cache = AppTokenCache::new(client);
    let creds = AppCredentials::new(AppRole::Reviewer, 707, kp.private_pem.clone());
    let inst_tok = cache
        .get_token(&creds, 8282, &InstallationTokenScope::default())
        .await
        .expect("token minted cleanly after 600s wait");

    assert_eq!(inst_tok.token.expose_secret(), "ghs_post_600s_wait");
    assert_eq!(inst_tok.installation_id, 8282);
    assert_eq!(
        inst_tok.quota_scope(),
        AuthScope::from_installation_id(8282)
    );
    assert_eq!(sleeper.recorded(), vec![Duration::from_secs(600)]);
    assert_eq!(clock.current().timestamp(), initial_ts + 600);
}
