use crate::common;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::{ManualClock, RecordingSleeper};
use foreman_github::{
    CreateCommitInput, DEFAULT_API_VERSION, FileAddition, GitHubClient, GitHubError,
    GovernorConfig, SecretString,
};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

struct CommitAssertionResponder {
    expected_b64_text: String,
    expected_b64_bin: String,
}

impl Respond for CommitAssertionResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("valid GraphQL JSON body");
        let query = body["query"].as_str().expect("query string");
        assert!(query.contains("createCommitOnBranch"));

        let input = &body["variables"]["input"];
        assert_eq!(
            input["branch"]["repositoryNameWithOwner"],
            "vulcancodehq/foreman"
        );
        assert_eq!(input["branch"]["branchName"], "feat/rust-github-client");
        assert_eq!(
            input["expectedHeadOid"],
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(input["message"]["headline"], "chore(github): signed commit");
        assert_eq!(input["message"]["body"], "Published via GraphQL.");

        let additions = input["fileChanges"]["additions"]
            .as_array()
            .expect("additions array");
        assert_eq!(additions.len(), 2);
        assert_eq!(additions[0]["path"], "README.md");
        assert_eq!(additions[0]["contents"], self.expected_b64_text);
        assert_eq!(additions[1]["path"], "assets/icon.bin");
        assert_eq!(additions[1]["contents"], self.expected_b64_bin);

        let deletions = input["fileChanges"]["deletions"]
            .as_array()
            .expect("deletions array");
        assert_eq!(deletions.len(), 1);
        assert_eq!(deletions[0]["path"], "legacy/old.txt");

        ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "createCommitOnBranch": {
                    "commit": {
                        "oid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    }
                }
            }
        }))
    }
}

#[tokio::test]
async fn create_commit_on_branch_sends_base64_payload_and_returns_oid_in_single_roundtrip() {
    let server = MockServer::start().await;
    let binary_bytes = vec![0x00, 0xff, 0x89, 0x50, 0x4e, 0x47];

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("x-github-api-version", DEFAULT_API_VERSION))
        .and(header("authorization", "Bearer ghs_commit_token"))
        .respond_with(CommitAssertionResponder {
            expected_b64_text: BASE64_STANDARD.encode("hello verified world\n"),
            expected_b64_bin: BASE64_STANDARD.encode(&binary_bytes),
        })
        .expect(1)
        .mount(&server)
        .await;

    let clock = ManualClock::at(1_800_000_000);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .sleeper(sleeper)
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build client");

    let input = CreateCommitInput {
        repo: "vulcancodehq/foreman".to_owned(),
        branch: "feat/rust-github-client".to_owned(),
        expected_head_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        headline: "chore(github): signed commit".to_owned(),
        body: Some("Published via GraphQL.".to_owned()),
        additions: vec![
            FileAddition::from_utf8("README.md", "hello verified world\n"),
            FileAddition::new("assets/icon.bin", binary_bytes),
        ],
        deletions: vec!["legacy/old.txt".to_owned()],
    };

    let oid = client
        .create_commit_on_branch(&SecretString::from("ghs_commit_token"), &input)
        .await
        .expect("commit created");

    assert_eq!(oid, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(server.received_requests().await.expect("requests").len(), 1);
}

#[tokio::test]
async fn create_commit_on_branch_maps_stale_head_oid_to_typed_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "createCommitOnBranch": null },
            "errors": [{
                "type": "UNPROCESSABLE",
                "message": "Expected branch to point to \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" but it did not."
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let clock = ManualClock::at(1_800_000_000);
    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .expect("build client");

    let input = CreateCommitInput {
        repo: "vulcancodehq/foreman".to_owned(),
        branch: "feat/rust-github-client".to_owned(),
        expected_head_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        headline: "chore: update".to_owned(),
        body: None,
        additions: vec![FileAddition::from_utf8("a.txt", "data")],
        deletions: vec![],
    };

    let err = client
        .create_commit_on_branch(&SecretString::from("ghs_commit_token"), &input)
        .await
        .expect_err("stale head OID must fail");

    match err {
        GitHubError::HeadOidMismatch {
            repo,
            branch,
            expected_head_oid,
            message,
        } => {
            assert_eq!(repo, "vulcancodehq/foreman");
            assert_eq!(branch, "feat/rust-github-client");
            assert_eq!(
                expected_head_oid,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert!(message.contains("Expected branch to point to"));
        }
        other => panic!("expected HeadOidMismatch, got {other:?}"),
    }
}

#[tokio::test]
async fn installation_quota_and_pacing_are_shared_while_etag_cache_stays_isolated_across_explicit_and_minted_scopes()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use common::test_rsa_keypair;
    use foreman_github::{
        AppCredentials, AppRole, AppTokenCache, AuthScope, CacheOutcome, InstallationTokenScope,
        Priority, RateLimitBucket, RateLimitReason, RequestOptions,
    };

    struct MintPairResponder {
        seq: AtomicUsize,
        expires_at: String,
    }
    impl Respond for MintPairResponder {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let tok = if self.seq.fetch_add(1, Ordering::SeqCst) == 0 {
                "ghs_inst42_repo_a"
            } else {
                "ghs_inst42_repo_b"
            };
            ResponseTemplate::new(201)
                .set_body_json(json!({ "token": tok, "expires_at": self.expires_at }))
        }
    }

    struct RepoCheckResponder {
        reset_ts: i64,
    }
    impl Respond for RepoCheckResponder {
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
            if auth == "Bearer ghs_inst42_repo_a" {
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-a\"")
                    .insert_header("x-ratelimit-resource", "core")
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("x-ratelimit-remaining", "200")
                    .insert_header("x-ratelimit-reset", format!("{}", self.reset_ts))
                    .set_body_json(json!({ "repo": "repo-a" }))
            } else {
                assert_eq!(
                    if_none_match, None,
                    "EtagCache must stay isolated per bearer token even when installation quota is shared"
                );
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-b\"")
                    .insert_header("x-ratelimit-resource", "core")
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("x-ratelimit-remaining", "199")
                    .insert_header("x-ratelimit-reset", format!("{}", self.reset_ts))
                    .set_body_json(json!({ "repo": "repo-b" }))
            }
        }
    }

    let kp = test_rsa_keypair();
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 3600;

    for explicit_scope in [true, false] {
        let server = MockServer::start().await;
        let clock = ManualClock::at(now_ts);
        let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

        Mock::given(method("GET"))
            .and(path("/repos/vulcancodehq/shared"))
            .respond_with(RepoCheckResponder { reset_ts })
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/vulcancodehq/repo-a/dispatches"))
            .respond_with(ResponseTemplate::new(204))
            .expect(if explicit_scope { 2 } else { 1 })
            .mount(&server)
            .await;

        let client = Arc::new(
            GitHubClient::builder()
                .api_base_url(server.uri())
                .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
                .sleeper(Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>)
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::from_secs(1),
                    ..GovernorConfig::default()
                })
                .build()
                .expect("build client"),
        );

        let (token_a, token_b, opts_norm, opts_crit) = if explicit_scope {
            let scope = AuthScope::from_installation_id(42);
            (
                SecretString::from("ghs_inst42_repo_a"),
                SecretString::from("ghs_inst42_repo_b"),
                RequestOptions::with_priority(Priority::Normal).quota_scope(scope.clone()),
                RequestOptions::with_priority(Priority::Critical).quota_scope(scope),
            )
        } else {
            Mock::given(method("POST"))
                .and(path("/app/installations/42/access_tokens"))
                .respond_with(MintPairResponder {
                    seq: AtomicUsize::new(0),
                    expires_at: (clock.current() + chrono::Duration::hours(1)).to_rfc3339(),
                })
                .expect(2)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "createCommitOnBranch": { "commit": { "oid": "cccccccccccccccccccccccccccccccccccccccc" } } }
                })))
                .expect(1)
                .mount(&server)
                .await;

            let cache = AppTokenCache::new(Arc::clone(&client));
            let creds = AppCredentials::new(AppRole::Lane, 303, kp.private_pem.clone());
            let ta = cache
                .get_token(
                    &creds,
                    42,
                    &InstallationTokenScope::default().with_repositories(["repo-a"]),
                )
                .await
                .unwrap()
                .token;
            let tb = cache
                .get_token(
                    &creds,
                    42,
                    &InstallationTokenScope::default().with_repositories(["repo-b"]),
                )
                .await
                .unwrap()
                .token;
            (
                ta,
                tb,
                RequestOptions::default(),
                RequestOptions::with_priority(Priority::Critical),
            )
        };

        let first: CacheOutcome<Value> = client
            .get_conditional(&token_a, "/repos/vulcancodehq/shared", opts_norm.clone())
            .await
            .unwrap();
        assert_eq!(first, CacheOutcome::Fresh(json!({ "repo": "repo-a" })));

        let err = client
            .get_conditional::<Value>(&token_b, "/repos/vulcancodehq/shared", opts_norm)
            .await
            .expect_err("token B must share installation 42 primary quota");
        assert!(matches!(
            err,
            GitHubError::RateLimited {
                bucket: RateLimitBucket::Core,
                priority: Priority::Normal,
                reason: RateLimitReason::ReserveThreshold {
                    remaining: 200,
                    reserve: 250
                },
                ..
            }
        ));

        let second: CacheOutcome<Value> = client
            .get_conditional(&token_b, "/repos/vulcancodehq/shared", opts_crit.clone())
            .await
            .unwrap();
        assert_eq!(second, CacheOutcome::Fresh(json!({ "repo": "repo-b" })));

        client
            .post_no_content(
                &token_a,
                "/repos/vulcancodehq/repo-a/dispatches",
                &json!({ "event_type": "a" }),
                opts_crit.clone(),
            )
            .await
            .unwrap();

        if explicit_scope {
            client
                .post_no_content(
                    &token_b,
                    "/repos/vulcancodehq/repo-a/dispatches",
                    &json!({ "event_type": "b" }),
                    opts_crit,
                )
                .await
                .unwrap();
        } else {
            let oid = client
                .create_commit_on_branch(
                    &token_b,
                    &CreateCommitInput {
                        repo: "vulcancodehq/repo-b".to_owned(),
                        branch: "feat/auto-scope".to_owned(),
                        expected_head_oid: "a".repeat(40),
                        headline: "chore: verify shared mutation pacing".to_owned(),
                        body: None,
                        additions: vec![FileAddition::from_utf8("f.txt", "ok")],
                        deletions: vec![],
                    },
                )
                .await
                .unwrap();
            assert_eq!(oid, "cccccccccccccccccccccccccccccccccccccccc");
        }
        assert_eq!(
            sleeper.recorded(),
            vec![Duration::from_secs(1)],
            "explicit_scope={explicit_scope}"
        );
    }
}
