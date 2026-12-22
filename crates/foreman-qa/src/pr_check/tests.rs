use std::sync::atomic::{AtomicU64, Ordering};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

struct TimedCapture<'a>(&'a AtomicU64);

impl CaptureExecutor for TimedCapture<'_> {
    fn execute_capture<'a>(
        &'a self,
        _: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>> {
        Box::pin(async move {
            self.0.store(2_345, Ordering::Relaxed);
            Ok(CaptureOutput {
                exit_code: 0,
                timed_out: false,
                screenshot_png: None,
                measurements_json: None,
                stdout_summary: String::new(),
                artifacts_dir: None,
            })
        })
    }
}

#[tokio::test]
async fn pr_check_persists_elapsed_time_after_capture() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("pr-check.db")).unwrap();
    let server = MockServer::start().await;
    let github = GitHubClient::builder()
        .api_base_url(server.uri())
        .governor_config(foreman_github::GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..Default::default()
        })
        .build()
        .unwrap();
    let head = "a".repeat(40);
    for (verb, endpoint, body) in [
        (
            "GET",
            "/repos/acme/app/pulls/42",
            serde_json::json!({"head": {"sha": head}}),
        ),
        (
            "POST",
            "/repos/acme/app/check-runs",
            serde_json::json!({"id": 5}),
        ),
        (
            "PATCH",
            "/repos/acme/app/check-runs/5",
            serde_json::json!({"id": 5}),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let time = AtomicU64::new(0);
    let req = PrCheckRequest {
        repo: "acme/app".into(),
        pr: 42,
        head_sha: head.clone(),
        check_name: "test".into(),
        round: 1,
        run_id: "run-1".into(),
        config_commit: "b".repeat(40),
        config_digest: "config".into(),
        dep_manifest_hash: None,
        command: vec!["check".into()],
        timeout_secs: 30,
        mode: PrCheckRunMode::Live,
        now_unix: 1_700_000_000,
    };
    let run = PrCheckRun {
        store: &store,
        github: &github,
        token: &SecretString::from("qa-token"),
        executor: &TimedCapture(&time),
        elapsed: &|| Duration::from_millis(time.load(Ordering::Relaxed)),
    };
    assert!(matches!(
        run.run(&req).await.unwrap(),
        PrCheckOutcome::Completed { verified: true, .. }
    ));
    let record = store
        .get_pr_check(&req.repo, req.pr, &head)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.ended_at, Some(record.started_at + 2));
    let result: serde_json::Value =
        serde_json::from_str(record.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["duration_ms"], 2_345);
    store.shutdown().await.unwrap();
}
