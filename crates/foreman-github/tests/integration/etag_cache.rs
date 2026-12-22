use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::ManualClock;
use foreman_github::{
    AuthScope, CacheOutcome, EtagCache, EtagCacheKey, GitHubClient, RequestOptions, SecretString,
    normalize_path_and_query,
};
use serde::Deserialize;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct RepoPayload {
    name: String,
    stars: u32,
}

#[test]
fn normalize_path_and_query_canonicalizes_slashes_and_query_order() {
    assert_eq!(
        normalize_path_and_query("/repos/vulcancodehq/foreman?b=2&a=1"),
        normalize_path_and_query("repos//vulcancodehq/foreman?a=1&b=2")
    );
}

#[test]
fn etag_cache_evicts_least_recently_used_entry() {
    let cache = EtagCache::new(2, 1024);
    let scope = AuthScope::named("inst-1");
    let k1 = EtagCacheKey::new(scope.clone(), "/a");
    let k2 = EtagCacheKey::new(scope.clone(), "/b");
    let k3 = EtagCacheKey::new(scope, "/c");

    cache.insert(k1.clone(), "\"e1\"".to_owned(), b"one".to_vec());
    cache.insert(k2.clone(), "\"e2\"".to_owned(), b"two".to_vec());
    // Touch k1 so k2 becomes the LRU victim.
    assert!(cache.get(&k1).is_some());

    cache.insert(k3.clone(), "\"e3\"".to_owned(), b"three".to_vec());

    assert_eq!(cache.len(), 2);
    assert!(cache.get(&k1).is_some());
    assert!(cache.get(&k2).is_none(), "LRU entry k2 must be evicted");
    assert!(cache.get(&k3).is_some());
}

struct EtagScenarioResponder {
    step: Arc<AtomicUsize>,
}

impl Respond for EtagScenarioResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let auth = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let if_none_match = request
            .headers
            .get("if-none-match")
            .and_then(|v| v.to_str().ok());

        // Second token has its own isolated auth scope and must never send token A's ETag.
        if auth == "Bearer token_scope_b" {
            assert_eq!(
                if_none_match, None,
                "distinct auth scopes must never share cached ETags"
            );
            return ResponseTemplate::new(200)
                .insert_header("etag", "\"etag-b\"")
                .set_body_json(json!({ "name": "foreman-b", "stars": 99 }));
        }

        let current = self.step.fetch_add(1, Ordering::SeqCst);
        match current {
            0 => {
                assert_eq!(if_none_match, None);
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-v1\"")
                    .set_body_json(json!({ "name": "foreman", "stars": 10 }))
            }
            1 => {
                assert_eq!(if_none_match, Some("\"etag-v1\""));
                ResponseTemplate::new(304).insert_header("etag", "\"etag-v1\"")
            }
            2 => {
                assert_eq!(if_none_match, Some("\"etag-v1\""));
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-v2\"")
                    .set_body_json(json!({ "name": "foreman", "stars": 42 }))
            }
            3 => {
                assert_eq!(if_none_match, Some("\"etag-v2\""));
                ResponseTemplate::new(304).insert_header("etag", "\"etag-v2\"")
            }
            other => panic!("unexpected request step {other}"),
        }
    }
}

#[tokio::test]
async fn conditional_get_caches_etag_returns_304_updates_on_200_and_isolates_auth_scopes() {
    let server = MockServer::start().await;
    let step = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/repos/vulcancodehq/foreman"))
        .respond_with(EtagScenarioResponder {
            step: Arc::clone(&step),
        })
        .mount(&server)
        .await;

    let clock = ManualClock::at(1_800_000_000);
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .build()
        .expect("build client");

    let token_a = SecretString::from("token_scope_a");
    let token_b = SecretString::from("token_scope_b");

    let r1: CacheOutcome<RepoPayload> = client
        .get_conditional(
            &token_a,
            "/repos/vulcancodehq/foreman?page=1&state=open",
            RequestOptions::default(),
        )
        .await
        .expect("first GET");
    assert_eq!(
        r1,
        CacheOutcome::Fresh(RepoPayload {
            name: "foreman".to_owned(),
            stars: 10
        })
    );

    let r2: CacheOutcome<RepoPayload> = client
        .get_conditional(
            &token_a,
            "repos/vulcancodehq/foreman?state=open&page=1",
            RequestOptions::default(),
        )
        .await
        .expect("second GET (304)");
    assert_eq!(
        r2,
        CacheOutcome::NotModified(RepoPayload {
            name: "foreman".to_owned(),
            stars: 10
        })
    );

    let rb: CacheOutcome<RepoPayload> = client
        .get_conditional(
            &token_b,
            "/repos/vulcancodehq/foreman?page=1&state=open",
            RequestOptions::default(),
        )
        .await
        .expect("token_b GET");
    assert_eq!(
        rb,
        CacheOutcome::Fresh(RepoPayload {
            name: "foreman-b".to_owned(),
            stars: 99
        })
    );

    let r3: CacheOutcome<RepoPayload> = client
        .get_conditional(
            &token_a,
            "/repos/vulcancodehq/foreman?page=1&state=open",
            RequestOptions::default(),
        )
        .await
        .expect("third GET (200 update)");
    assert_eq!(
        r3,
        CacheOutcome::Fresh(RepoPayload {
            name: "foreman".to_owned(),
            stars: 42
        })
    );

    let r4: CacheOutcome<RepoPayload> = client
        .get_conditional(
            &token_a,
            "/repos/vulcancodehq/foreman?page=1&state=open",
            RequestOptions::default(),
        )
        .await
        .expect("fourth GET (304 v2)");
    assert_eq!(
        r4,
        CacheOutcome::NotModified(RepoPayload {
            name: "foreman".to_owned(),
            stars: 42
        })
    );
}
