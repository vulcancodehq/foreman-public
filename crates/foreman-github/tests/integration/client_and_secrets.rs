use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{ManualClock, RecordingSleeper};
use foreman_github::{
    AppCredentials, AppRole, AppTokenCache, AuthScope, Clock, CreateCommitInput,
    DEFAULT_API_VERSION, EtagCacheKey, FileAddition, GitHubClient, GitHubError, GovernorConfig,
    InstallationToken, RequestOptions, SecretString, derive_graphql_url,
};
use serde_json::{Value, json};
use url::Url;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn debug_and_display_never_leak_tokens_or_private_key_pems() {
    let raw_token = "ghs_SUPER_SECRET_BEARER_TOKEN_1234567890";
    let raw_pem = concat!(
        "-----BEGIN ",
        "PRIVATE KEY-----\nSUPER_SECRET_PEM_MATERIAL_XYZ\n-----END ",
        "PRIVATE KEY-----"
    );

    let secret_token = SecretString::from(raw_token);
    let secret_pem = SecretString::from(raw_pem);

    let creds = AppCredentials::new(AppRole::Reviewer, 999, secret_pem.clone());
    let inst_token = InstallationToken {
        token: secret_token.clone(),
        expires_at: ManualClock::at(1_800_000_000).now(),
        installation_id: 42,
    };
    let scope = AuthScope::from_token(&secret_token);
    let cache_key = EtagCacheKey::new(scope.clone(), "/repos/vulcancodehq/foreman");
    let client = Arc::new(GitHubClient::builder().build().expect("build client"));
    let token_cache = AppTokenCache::new(Arc::clone(&client));

    let outputs = [
        format!("{secret_token:?}"),
        format!("{secret_pem:?}"),
        format!("{creds:?}"),
        format!("{inst_token:?}"),
        format!("{scope:?}"),
        format!("{cache_key:?}"),
        format!("{client:?}"),
        format!("{token_cache:?}"),
    ];

    for rendered in &outputs {
        assert!(
            !rendered.contains(raw_token),
            "raw token leaked in debug output: {rendered}"
        );
        assert!(
            !rendered.contains("SUPER_SECRET_PEM_MATERIAL_XYZ"),
            "raw PEM leaked in debug output: {rendered}"
        );
    }

    assert!(format!("{creds:?}").contains("[REDACTED]"));
    assert!(format!("{inst_token:?}").contains("[REDACTED]"));
}

#[tokio::test]
async fn rest_verbs_headers_graphql_errors_and_ssrf_guard() {
    let server = MockServer::start().await;
    let clock = ManualClock::at(1_800_000_000);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    Mock::given(method("POST"))
        .and(path("/repos/vulcancodehq/foreman/issues"))
        .and(header("user-agent", "foreman-test/1.0"))
        .and(header("x-github-api-version", DEFAULT_API_VERSION))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("authorization", "Bearer ghs_rest_token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "number": 42 })))
        .mount(&server)
        .await;

    Mock::given(method("PATCH"))
        .and(path("/repos/vulcancodehq/foreman/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "state": "closed" })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/repos/vulcancodehq/foreman/pulls/42/merge"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "merged": true })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/repos/vulcancodehq/foreman/git/refs/heads/tmp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/repos/vulcancodehq/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "Not Found" })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({ "message": "Bad credentials" })),
        )
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "type": "FORBIDDEN", "message": "Resource not accessible by integration" }]
        })))
        .mount(&server)
        .await;

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .user_agent("foreman-test/1.0")
        .clock(clock)
        .sleeper(sleeper)
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build client");

    let token = SecretString::from("ghs_rest_token");

    let created: Value = client
        .post(
            &token,
            "/repos/vulcancodehq/foreman/issues",
            &json!({ "title": "hello" }),
            RequestOptions::default(),
        )
        .await
        .expect("POST");
    assert_eq!(created["number"], 42);

    let patched: Value = client
        .patch(
            &token,
            "/repos/vulcancodehq/foreman/issues/42",
            &json!({ "state": "closed" }),
            RequestOptions::default(),
        )
        .await
        .expect("PATCH");
    assert_eq!(patched["state"], "closed");

    let merged: Value = client
        .put(
            &token,
            "/repos/vulcancodehq/foreman/pulls/42/merge",
            &json!({ "merge_method": "squash" }),
            RequestOptions::default(),
        )
        .await
        .expect("PUT");
    assert_eq!(merged["merged"], true);

    client
        .delete(
            &token,
            "/repos/vulcancodehq/foreman/git/refs/heads/tmp",
            RequestOptions::default(),
        )
        .await
        .expect("DELETE 204");

    let not_found = client
        .get::<Value>(
            &token,
            "/repos/vulcancodehq/missing",
            RequestOptions::default(),
        )
        .await
        .expect_err("404");
    assert!(matches!(not_found, GitHubError::NotFound { .. }));
    assert_eq!(not_found.status_code(), Some(404));

    let unauth = client
        .get::<Value>(&token, "/user", RequestOptions::default())
        .await
        .expect_err("401");
    assert!(unauth.is_unauthorized());
    assert_eq!(unauth.status_code(), Some(401));
    assert!(!format!("{unauth}").contains("ghs_rest_token"));

    let gql_err = client
        .graphql::<_, Value>(
            &token,
            "query { viewer { login } }",
            &json!({}),
            RequestOptions::default(),
        )
        .await
        .expect_err("GraphQL errors[] must fail");
    assert!(matches!(gql_err, GitHubError::GraphQl { errors } if errors.len() == 1));
}

#[tokio::test]
async fn url_origin_and_userinfo_validation_blocks_uppercase_scheme_backslash_and_userinfo_before_network()
 {
    let server = MockServer::start().await;
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .build()
        .expect("build client");
    let token = SecretString::from("ghs_never_leak");

    let base_parsed = Url::parse(&server.uri()).expect("valid server uri");
    let userinfo_url = format!(
        "http://evil:creds@{}:{}/repos/vulcancodehq/foreman",
        base_parsed.host_str().unwrap(),
        base_parsed.port().unwrap()
    );

    let malicious_paths = [
        "https://evil.example.com/steal",
        "HTTPS://attacker.example/steal",
        "HTTP://attacker.example/steal",
        "\\\\attacker.example/steal",
        "//attacker.example/steal",
        "repos\\..\\..\\attacker.example",
        userinfo_url.as_str(),
    ];

    for bad_path in malicious_paths {
        let err = client
            .get::<Value>(&token, bad_path, RequestOptions::default())
            .await
            .expect_err(&format!("malicious path `{bad_path}` must be rejected"));
        assert!(
            matches!(err, GitHubError::InvalidUrl(_)),
            "expected InvalidUrl for `{bad_path}`, got {err:?}"
        );
    }

    // Zero network requests were issued.
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn redirects_preserve_post_method_and_body_on_301_302_and_reject_cross_origin_redirects() {
    let server = MockServer::start().await;
    let payload = json!({ "title": "renamed-repo-issue", "body": "preserved" });

    // 301 redirect chain: /repos/old/repo/issues -> 301 -> /repos/mid/repo/issues -> 302 -> /repos/new/repo/issues
    Mock::given(method("POST"))
        .and(path("/repos/old/repo/issues"))
        .and(body_json(&payload))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", "/repos/mid/repo/issues"),
        )
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/repos/mid/repo/issues"))
        .and(body_json(&payload))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!("{}/repos/new/repo/issues", server.uri()),
        ))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/repos/new/repo/issues"))
        .and(header("authorization", "Bearer ghs_redirect_tok"))
        .and(body_json(&payload))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "number": 77 })))
        .expect(1)
        .mount(&server)
        .await;

    // Cross-origin redirect MUST be rejected without sending token to foreign host.
    Mock::given(method("POST"))
        .and(path("/repos/evil/redirect"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "https://attacker.example/steal"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build client");
    let token = SecretString::from("ghs_redirect_tok");

    let created: Value = client
        .post(
            &token,
            "/repos/old/repo/issues",
            &payload,
            RequestOptions::default(),
        )
        .await
        .expect("301/302 redirect must preserve POST method and JSON body");
    assert_eq!(created["number"], 77);

    let err = client
        .post::<_, Value>(
            &token,
            "/repos/evil/redirect",
            &payload,
            RequestOptions::default(),
        )
        .await
        .expect_err("cross-origin redirect must be rejected");
    assert!(matches!(err, GitHubError::InvalidUrl(_)));
}

#[tokio::test]
async fn mutating_verbs_put_post_and_patch_accept_204_no_content_empty_bodies() {
    let server = MockServer::start().await;
    for (verb, uri, count) in [
        ("PUT", "/repos/vulcancodehq/foreman/issues/42/lock", 3),
        ("POST", "/repos/vulcancodehq/foreman/dispatches", 3),
        (
            "PATCH",
            "/repos/vulcancodehq/foreman/notifications/threads/1",
            1,
        ),
    ] {
        Mock::given(method(verb))
            .and(path(uri))
            .respond_with(ResponseTemplate::new(204))
            .expect(count)
            .mount(&server)
            .await;
    }

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build client");
    let token = SecretString::from("ghs_204_verbs");
    let opts = RequestOptions::default();

    let (): () = client
        .put(
            &token,
            "/repos/vulcancodehq/foreman/issues/42/lock",
            &json!({ "lock_reason": "resolved" }),
            opts.clone(),
        )
        .await
        .unwrap();
    client
        .put_no_content(
            &token,
            "/repos/vulcancodehq/foreman/issues/42/lock",
            &json!({ "lock_reason": "resolved" }),
            opts.clone(),
        )
        .await
        .unwrap();
    client
        .put_empty(
            &token,
            "/repos/vulcancodehq/foreman/issues/42/lock",
            opts.clone(),
        )
        .await
        .unwrap();

    let (): () = client
        .post(
            &token,
            "/repos/vulcancodehq/foreman/dispatches",
            &json!({ "event_type": "ci-trigger" }),
            opts.clone(),
        )
        .await
        .unwrap();
    let (): () = client
        .post_empty(
            &token,
            "/repos/vulcancodehq/foreman/dispatches",
            opts.clone(),
        )
        .await
        .unwrap();
    client
        .post_no_content(
            &token,
            "/repos/vulcancodehq/foreman/dispatches",
            &json!({ "event_type": "ci-trigger" }),
            opts.clone(),
        )
        .await
        .unwrap();
    let (): () = client
        .patch(
            &token,
            "/repos/vulcancodehq/foreman/notifications/threads/1",
            &json!({ "read": true }),
            opts,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn graphql_endpoint_derives_ghe_api_graphql_separate_from_rest_api_v3() {
    // Unit verification for dotcom vs GHE URL derivation.
    assert_eq!(
        derive_graphql_url(&Url::parse("https://api.github.com").unwrap()).as_str(),
        "https://api.github.com/graphql"
    );
    assert_eq!(
        derive_graphql_url(&Url::parse("https://ghe.example/api/v3").unwrap()).as_str(),
        "https://ghe.example/api/graphql"
    );
    assert_eq!(
        derive_graphql_url(&Url::parse("https://ghe.example/api/v3/").unwrap()).as_str(),
        "https://ghe.example/api/graphql"
    );

    // Wiremock verification: base URL ending in `/api/v3` sends REST to `/api/v3/...`
    // and GraphQL queries + mutations to `/api/graphql`.
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/v3/repos/vulcancodehq/foreman"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "name": "foreman" })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "createCommitOnBranch": {
                    "commit": { "oid": "1111111111111111111111111111111111111111" }
                }
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let ghe_base = format!("{}/api/v3", server.uri());
    let client = GitHubClient::builder()
        .api_base_url(ghe_base)
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build GHE client");

    assert_eq!(
        client.graphql_url().as_str(),
        format!("{}/api/graphql", server.uri())
    );

    let token = SecretString::from("ghs_ghe_tok");
    let repo: Value = client
        .get(
            &token,
            "/repos/vulcancodehq/foreman",
            RequestOptions::default(),
        )
        .await
        .expect("GHE REST GET");
    assert_eq!(repo["name"], "foreman");

    let oid = client
        .create_commit_on_branch(
            &token,
            &CreateCommitInput {
                repo: "vulcancodehq/foreman".to_owned(),
                branch: "main".to_owned(),
                expected_head_oid: "0000000000000000000000000000000000000000".to_owned(),
                headline: "chore: ghe commit".to_owned(),
                body: None,
                additions: vec![FileAddition::from_utf8("a.txt", "ok")],
                deletions: vec![],
            },
        )
        .await
        .expect("GHE GraphQL commit");
    assert_eq!(oid, "1111111111111111111111111111111111111111");
}

#[tokio::test]
async fn bucket_inference_uses_resolved_relative_path_for_dotcom_and_ghe_search_urls() {
    use foreman_github::{CacheOutcome, RateLimitBucket};

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"search-dotcom-1\"")
                .set_body_json(json!({ "total_count": 1 })),
        )
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v3/search/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"search-ghe-1\"")
                .set_body_json(json!({ "total_count": 2 })),
        )
        .expect(2)
        .mount(&server)
        .await;

    let token = SecretString::from("ghs_search_bucket_tok");
    let scope = AuthScope::from_token(&token);

    let dotcom = GitHubClient::builder()
        .api_base_url(server.uri())
        .build()
        .expect("build dotcom client");

    let abs_dotcom = format!("{}/search/issues?q=is:open", server.uri());
    let _: Value = dotcom
        .get(&token, &abs_dotcom, RequestOptions::default())
        .await
        .expect("dotcom absolute search GET");
    let cond: CacheOutcome<Value> = dotcom
        .get_conditional(&token, &abs_dotcom, RequestOptions::default())
        .await
        .expect("dotcom absolute search conditional GET");
    assert!(cond.is_fresh());

    let dotcom_snap = dotcom.rate_limit_snapshot_for(&scope);
    assert_eq!(
        dotcom_snap.buckets[&RateLimitBucket::Search].requests_allowed,
        2
    );
    assert_eq!(
        dotcom_snap.buckets[&RateLimitBucket::Core].requests_allowed,
        0,
        "Search requests must never mischarge Core"
    );

    let ghe_base = format!("{}/api/v3", server.uri());
    let ghe = GitHubClient::builder()
        .api_base_url(&ghe_base)
        .build()
        .expect("build ghe client");

    let abs_ghe = format!("{ghe_base}/search/issues?q=is:open");
    let _: Value = ghe
        .get(&token, &abs_ghe, RequestOptions::default())
        .await
        .expect("GHE absolute search GET");
    let ghe_cond: CacheOutcome<Value> = ghe
        .get_conditional(
            &token,
            "/search/issues?q=is:open",
            RequestOptions::default(),
        )
        .await
        .expect("GHE relative search conditional GET");
    assert!(ghe_cond.is_fresh());

    let ghe_snap = ghe.rate_limit_snapshot_for(&scope);
    assert_eq!(
        ghe_snap.buckets[&RateLimitBucket::Search].requests_allowed,
        2
    );
    assert_eq!(
        ghe_snap.buckets[&RateLimitBucket::Core].requests_allowed,
        0,
        "GHE /api/v3/search requests must classify into Search, not Core"
    );
}

#[tokio::test]
async fn response_body_exceeding_max_response_bytes_fails_closed_for_sized_and_chunked() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // 1. Sized response with Content-Length > max_response_bytes
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/vulcancodehq/foreman/oversized"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "blob": "x".repeat(4096) })))
        .expect(1)
        .mount(&server)
        .await;
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .max_response_bytes(256)
        .build()
        .unwrap();
    let err = client
        .get::<Value>(
            &SecretString::from("ghs_bounded_body_test"),
            "/repos/vulcancodehq/foreman/oversized",
            RequestOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        GitHubError::Api { status: 200, ref message, .. } if message.contains("exceeded maximum allowed size")
    ));

    // 2. Transfer-Encoding: chunked without Content-Length
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await;
        let payload = "x".repeat(512);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
            payload.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    });
    let chunked_client = GitHubClient::builder()
        .api_base_url(format!("http://{addr}"))
        .max_response_bytes(128)
        .build()
        .unwrap();
    let err2 = chunked_client
        .get::<Value>(
            &SecretString::from("ghs_chunked_bounded_test"),
            "/repos/vulcancodehq/foreman/chunked-oversized",
            RequestOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err2,
        GitHubError::Api { status: 200, ref message, .. } if message.contains("exceeded maximum allowed size")
    ));
    let _ = srv.await;
}
