use std::sync::Arc;

use base64::Engine as _;
use foreman_contract::schema::validate_watch_event_envelope;
use foreman_git::RepoSlug;
use foreman_github::GitHubClient;
use foreman_protocol::WatchEvent;
use foreman_store::test_support::make_repo;
use foreman_test_support::AtomicClock;
use foremand::test_support::{WhClient, test_daemon_config as test_config};
use foremand::{
    ForemandBuilder, GitHubDeltaClient, InMemoryBrokerClient, RepoConfigRead, TrackerDeltaClient,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use crate::harness::{
    BOOT_NOW, MockGh, TEST_CFG_YAML, dated, ingress_events, pr_ev, sync_watch_repo, workflow_entry,
};

#[tokio::test]
async fn github_config_and_status_reads_tell_an_absent_file_from_a_failed_read() {
    let gh = MockGh::start().await;
    let http = GitHubClient::builder().api_base_url(gh.0.uri());
    let client = GitHubDeltaClient::new(Arc::new(http.build().unwrap()), "ghp_test".into());
    let slug = RepoSlug::parse("acme/app").unwrap();
    let sha = "1".repeat(40);
    let content = base64::engine::general_purpose::STANDARD.encode(TEST_CFG_YAML);
    let file = json!({"sha": sha, "encoding": "base64", "content": content});
    let updated = RepoConfigRead::Updated {
        yaml: TEST_CFG_YAML.into(),
        sha: sha.clone(),
    };
    for (status, body, stored, expected) in [
        (200, file.clone(), None, Some(updated)),
        (200, file, Some(&*sha), Some(RepoConfigRead::Unchanged)),
        (200, json!({"sha": sha}), None, None),
        (404, json!({}), Some(&*sha), Some(RepoConfigRead::Deleted)),
        (403, json!({}), Some(&*sha), None),
        (422, json!({}), Some(&*sha), None),
    ] {
        gh.0.reset().await;
        Mock::given(path("/repos/acme/app/contents/.github/foreman.yml"))
            .respond_with(ResponseTemplate::new(status).set_body_json(&body))
            .mount(&gh.0)
            .await;
        let read = client.fetch_repo_config(&slug, "main", stored).await;
        assert_eq!(read.ok(), expected, "{status} {body}");
    }

    for (status, readable) in [(403, false), (404, true), (422, false)] {
        gh.0.reset().await;
        let commit = format!("/repos/acme/app/commits/{sha}");
        gh.get(&format!("{commit}/check-runs"), json!({"check_runs": []}))
            .await;
        Mock::given(path(format!("{commit}/status")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({})))
            .mount(&gh.0)
            .await;
        let checks = client.fetch_pull_checks(&slug, &sha).await;
        assert_eq!(checks.is_ok(), readable, "{status}");
    }
}

#[tokio::test]
async fn pull_checks_keep_the_app_of_a_check_run_and_the_creator_of_a_commit_status() {
    let gh = MockGh::start().await;
    let commit = "b".repeat(40);
    let runs = [
        json!({ "id": 5678, "slug": "pair" }),
        json!({ "id": 0, "slug": "pair" }),
        json!({ "slug": "pair" }),
        json!({ "slug": "", "name": "pair" }),
        Value::Null,
    ]
    .map(|app| {
        json!({ "id": 1, "name": "Pair review", "status": "completed",
            "conclusion": "success", "app": app })
    });
    gh.get(
        &format!("/repos/acme/app/commits/{commit}/check-runs"),
        json!({ "check_runs": runs }),
    )
    .await;
    gh.get(
        &format!("/repos/acme/app/commits/{commit}/status"),
        json!({ "statuses": [
            { "context": "deploy", "state": "success", "creator": { "login": "bot", "id": 5678 } },
        ] }),
    )
    .await;
    let slug = RepoSlug::parse("acme/app").unwrap();
    let checks = gh.delta_client().fetch_pull_checks(&slug, &commit).await;
    let checks = serde_json::to_value(checks.unwrap().unwrap()).unwrap();
    let unknown = json!({ "id": 1, "name": "Pair review", "state": "SUCCESS", "issuer": "pair" });
    let mut known = unknown.clone();
    known["app_id"] = json!(5678);
    assert_eq!(
        checks,
        json!([known, unknown, unknown, unknown,
            { "id": 1, "name": "Pair review", "state": "SUCCESS" },
            { "name": "deploy", "state": "SUCCESS", "issuer": "status:bot" }])
    );
}

#[tokio::test]
async fn github_supplies_workflows_and_where_each_main_check_ran() {
    let gh = MockGh::start().await;
    let commit = "b".repeat(40);
    let actions = "https://github.com/acme/app/actions/runs/7/job/70";
    let status = "https://github.com/acme/app/actions/runs/8";
    gh.get("/repos/acme/app/commits", json!([{ "sha": commit }]))
        .await;
    gh.get(
        &format!("/repos/acme/app/commits/{commit}/check-runs"),
        json!({ "check_runs": [
            { "id": 70, "name": "CI", "status": "completed", "conclusion": "failure",
              "html_url": "https://github.com/acme/app/runs/70", "details_url": actions },
            { "id": 71, "name": "lint", "status": "completed", "conclusion": "success",
              "html_url": "https://github.com/other/repo/actions/runs/7/job/71" }
        ] }),
    )
    .await;
    gh.get(
        &format!("/repos/acme/app/commits/{commit}/status"),
        json!({ "statuses": [{ "context": "deploy", "state": "error", "target_url": status }] }),
    )
    .await;
    let entries = json!([
        workflow_entry(
            "ci.yml",
            "blob",
            json!({ "text": "on: push", "isTruncated": false })
        ),
        workflow_entry(
            "README.md",
            "blob",
            json!({ "text": "docs", "isTruncated": true })
        ),
        workflow_entry("nested.yml", "tree", json!({})),
        workflow_entry("module.yml", "commit", Value::Null),
    ]);
    for object in [json!({ "entries": entries }), Value::Null] {
        gh.workflows_once(&commit, object).await;
    }
    let client = gh.delta_client();
    let slug = RepoSlug::parse("acme/app").unwrap();

    let commits = client.fetch_default_branch_commits(&slug, "main", 5).await;
    let located: Vec<_> = commits.unwrap().unwrap()[0]
        .checks
        .iter()
        .map(|check| (check.run, check.job, check.url.clone()))
        .collect();
    assert_eq!(
        located,
        [
            (Some(7), Some(70), Some(actions.to_owned())),
            (None, Some(71), None),
            (None, None, Some(status.to_owned())),
        ]
    );
    let files = client.fetch_workflow_files(&slug, &commit).await;
    let files = files.unwrap().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, ".github/workflows/ci.yml");
    assert_eq!(files[0].text, "on: push");
    let missing = client.fetch_workflow_files(&slug, &commit).await;
    assert!(missing.unwrap().unwrap().is_empty());
}

#[tokio::test]
async fn github_pull_files_include_rename_sources_and_tell_a_capped_list_from_a_broken_one() {
    let gh = MockGh::start().await;
    let client = GitHubDeltaClient::new(
        Arc::new(
            GitHubClient::builder()
                .api_base_url(gh.0.uri())
                .build()
                .unwrap(),
        ),
        SecretString::from("fixture"),
    );
    let repo = RepoSlug::parse("acme/app").unwrap();
    gh.get(
        "/repos/acme/app/pulls/1/files",
        json!([
            {"filename": "src/view.ts", "status": "renamed", "previous_filename": "ui/view.ts"}
        ]),
    )
    .await;
    gh.get(
        "/repos/acme/app/pulls/2/files",
        json!([
            {"filename": "src/view.ts", "status": "renamed"}
        ]),
    )
    .await;
    let capped_path = "/repos/acme/app/pulls/3/files";
    gh.paged(capped_path, "31", json!([])).await;
    gh.get(
        capped_path,
        json!(vec![json!({"filename": "src/view.ts"}); 100]),
    )
    .await;
    assert_eq!(
        client.fetch_pull_files(&repo, 1).await.unwrap(),
        Some(vec!["src/view.ts".to_owned(), "ui/view.ts".to_owned(),])
    );
    assert!(client.fetch_pull_files(&repo, 2).await.is_err());
    assert_eq!(client.fetch_pull_files(&repo, 3).await.unwrap(), None);
}

struct QuotaTestClock;

impl foreman_github::Clock for QuotaTestClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(BOOT_NOW, 0).unwrap()
    }
}

#[tokio::test]
async fn catchup_reports_low_github_quota_once_to_repository_streams() {
    let tmp = TempDir::new().unwrap();
    let gh = MockGh::start().await;
    let reset = BOOT_NOW + 300;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "core")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "249")
                .insert_header("x-ratelimit-reset", reset.to_string())
                .set_body_json(json!([])),
        )
        .mount(&gh.0)
        .await;
    let http = GitHubClient::builder()
        .api_base_url(gh.0.uri())
        .clock(Arc::new(QuotaTestClock))
        .build()
        .unwrap();
    let delta = Arc::new(GitHubDeltaClient::new(
        Arc::new(http),
        SecretString::from("fixture"),
    ));
    let daemon = ForemandBuilder::new(test_config(tmp.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
        .with_delta_client(delta)
        .start()
        .await
        .unwrap();
    let store = &daemon.core().store;
    store.upsert_repo(make_repo("acme/app")).await.unwrap();
    let mut live = daemon.core().subscribe_events();
    for _ in 0..2 {
        let outcome = daemon
            .delta_syncer()
            .unwrap()
            .sync_repo(daemon.sync_context().unwrap(), "acme/app")
            .await;
        assert!(outcome.is_err());
    }
    let events = ingress_events(&daemon).await;
    assert!(
        matches!(events.as_slice(), [WatchEvent::RateLimitAlert {
        resource, remaining: 249, reset_unix, ..
    }] if resource == "core" && *reset_unix == reset),
        "{events:?}"
    );
    let alert = live.try_recv().unwrap();
    assert_eq!(alert.repo, "_global");
    assert_eq!(alert.event, events[0]);
    validate_watch_event_envelope(&serde_json::to_value(&alert).unwrap()).unwrap();
    assert!(live.try_recv().is_err());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn strict_pr_behind_uses_matching_github_evidence_and_deduplicates_ingress_sources() {
    let tmp = TempDir::new().unwrap();
    let gh = MockGh::start().await;
    let repo = "acme/app";
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let branch = "feat/17-synthetic";
    let updated = chrono::DateTime::from_timestamp(BOOT_NOW, 0)
        .unwrap()
        .to_rfc3339();
    gh.get("/repos/acme/app/issues", json!([])).await;
    gh.get(
        "/repos/acme/app/pulls",
        json!([{
            "number": 17, "state": "open", "updated_at": updated,
            "head": { "sha": head, "ref": branch }, "base": { "sha": base, "ref": "release/1" }
        }]),
    )
    .await;
    gh.get("/repos/acme/app/pulls/17/files", json!([])).await;
    gh.get("/repos/acme/app/pulls/17/reviews", json!([])).await;
    gh.get(
        &format!("/repos/acme/app/commits/{head}/check-runs"),
        json!({"check_runs":[]}),
    )
    .await;
    gh.get(
        "/repos/acme/app/git/ref/heads/main",
        json!({"object":{"sha":base}}),
    )
    .await;
    gh.get("/repos/acme/app/commits", json!([])).await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("ForemanWorkflowFiles"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"repository": {"object": null}}})),
        )
        .mount(&gh.0)
        .await;
    for (state_head, status) in [
        (&head, "CLEAN"),
        (&"c".repeat(40), "BEHIND"),
        (&head, "BEHIND"),
    ] {
        Mock::given(method("POST")).and(path("/graphql")).and(body_string_contains("pullRequests")).respond_with(
            ResponseTemplate::new(200).set_body_json(json!({
                "data": {"repository": {"pullRequests": {
                    "nodes": [{
                        "number": 17, "headRefOid": state_head, "baseRefOid": base, "mergeStateStatus": status,
                    }],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }}}
            }))
        ).up_to_n_times(1).mount(&gh.0).await;
    }

    let http = GitHubClient::builder()
        .api_base_url(gh.0.uri())
        .graphql_url(format!("{}/graphql", gh.0.uri()))
        .build()
        .unwrap();
    let delta = Arc::new(GitHubDeltaClient::new(
        Arc::new(http),
        SecretString::from("fixture"),
    ));
    let daemon = ForemandBuilder::new(test_config(tmp.path(), Some("ingress-secret")))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(BOOT_NOW)))
        .with_delta_client(delta)
        .start()
        .await
        .unwrap();
    let mut record = make_repo(repo);
    record.config_yaml = Some(TEST_CFG_YAML.into());
    daemon.core().store.upsert_repo(record).await.unwrap();
    for _ in 0..2 {
        sync_watch_repo(&daemon).await;
        assert!(ingress_events(&daemon).await.is_empty());
    }
    sync_watch_repo(&daemon).await;
    let events = ingress_events(&daemon).await;
    assert!(
        matches!(events.as_slice(), [WatchEvent::PrBehind { pr_number: 17, head_sha, base_sha, .. }]
        if head_sha == &head && base_sha == &base),
        "{events:?}"
    );

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("ingress-secret"));
    let mut webhook = dated(pr_ev("edited", 17, (&head, &base), branch, false), BOOT_NOW);
    webhook["pull_request"]["base"]["ref"] = json!("release/1");
    webhook["pull_request"]["body"] = Value::Null;
    webhook["pull_request"]["mergeable_state"] = json!("behind");
    wh.ok("pull_request", "same-behind", webhook.clone()).await;
    assert_eq!(ingress_events(&daemon).await, events);

    webhook["pull_request"]["mergeable_state"] = json!("clean");
    wh.ok("pull_request", "clean", webhook.clone()).await;
    webhook["pull_request"]["mergeable_state"] = json!("BeHiNd");
    wh.ok("pull_request", "new-behind", webhook).await;
    assert_eq!(
        ingress_events(&daemon).await,
        [events[0].clone(), events[0].clone()]
    );
    daemon.shutdown().await.unwrap();
}
