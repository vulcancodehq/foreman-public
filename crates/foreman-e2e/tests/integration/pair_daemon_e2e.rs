//! End-to-end integration tests for the `pair` CLI binary against:
//! - Real in-process `foreman-reviewerd` (`ReviewerServer`)
//! - Real in-process `foremand` (`ForemandBuilder`)
//!
//! Zero fixed sleeps: all async synchronization uses deterministic channels and notifications.

use std::fs;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_contract::schema::validate_watch_event_envelope;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient, current_euid};
use foreman_protocol::{
    ERR_FORBIDDEN, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, FOREMAN_LANE_CAP_ENV, PeerRole,
    PrAttentionReason, RpcError, WatchEvent,
};
use foreman_qad::foreman_github::{GitHubClient, GovernorConfig};
use foreman_reviewerd::backend::{
    BackendError, BoxFuture as BackendBoxFuture, Question, ReviewBackend, ReviewBackendOutput,
    ReviewBackendRequest, ReviewerAnswer,
};
use foreman_reviewerd::broker::UnixReviewerBrokerClient;
use foreman_reviewerd::config::{PairConfigLayer, ReviewerConfig};
use foreman_reviewerd::peer::{OsPeerAuthenticator, SystemClock, UidRoleMap};
use foreman_reviewerd::service::{
    ReviewerDependencies, ReviewerServer, ReviewerServerLimits, ReviewerService,
};
use foreman_reviewerd::store::{
    FindingCategory, FindingDisposition, FindingSeverity, ReviewFinding, ReviewVerdict,
    ReviewerStore,
};
use foreman_reviewerd::workspace::ReviewerWorkspaceManager;
use foreman_test_support::{
    FifoRendezvous, MockUnixRpcServer as MockRpcServer, TestGitRepo, wait_for_condition,
};
use foremand::RegisterRepoInput;
use foremand::test_support::{InProcessForemand, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::copy_bidirectional;
use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, watch};
use uuid::Uuid;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::support::run_pair;

fn test_rt() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn run_pair_json(cmdline: &str, extra: &[&str], envs: &[(&str, &str)]) -> (i32, Value, String) {
    let args: Vec<_> = cmdline
        .split_whitespace()
        .chain(extra.iter().copied())
        .collect();
    parse_pair_json(cmdline, run_pair(&args, envs))
}

fn parse_pair_json(cmdline: &str, out: Output) -> (i32, Value, String) {
    let code = out.status.code().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for `{cmdline}` (exit={code}): {e}\nstdout={}\nstderr={stderr}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    (code, val, stderr)
}

type MockGithubState = Arc<Mutex<(String, String)>>;

async fn mock_github_http(state: MockGithubState) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/app/pulls/[0-9]+$"))
        .respond_with(move |_: &Request| {
            let (head, base) = &*state.lock().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "head": {"sha": head, "ref": "feat/pr"},
                "base": {"sha": base, "ref": "main"},
            }))
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/app/commits/[^/]+/check-runs$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"check_runs": []})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"repository": {"pullRequest": {
                "title": "t",
                "body": "b",
                "closingIssuesReferences": {"totalCount": 0, "nodes": []},
            }}},
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/repos/acme/app/pulls/[0-9]+/reviews$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 101, "html_url": "https://github.com/acme/app/pull/7#r101",
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 202})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/app/check-runs/202"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    server
}

enum BackendBehavior {
    RequestChanges,
    MutateHeadToStale(String),
    BlockUntilCancel(Arc<Notify>),
}

struct TestReviewBackend {
    behavior: Mutex<BackendBehavior>,
    github: MockGithubState,
    captured_prompts: Arc<Mutex<Vec<String>>>,
}

impl ReviewBackend for TestReviewBackend {
    fn execute<'a>(
        &'a self,
        request: ReviewBackendRequest,
        mut cancel: watch::Receiver<Option<String>>,
    ) -> BackendBoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        let kind = request.kind;
        self.captured_prompts.lock().unwrap().push(request.prompt);
        let block = match &*self.behavior.lock().unwrap() {
            BackendBehavior::RequestChanges => false,
            BackendBehavior::MutateHeadToStale(new_sha) => {
                self.github.lock().unwrap().0 = new_sha.clone();
                false
            }
            BackendBehavior::BlockUntilCancel(started) => {
                started.notify_one();
                true
            }
        };
        Box::pin(async move {
            if block {
                loop {
                    if cancel.borrow().is_some() || cancel.changed().await.is_err() {
                        return Err(BackendError::Cancelled);
                    }
                }
            }
            let answer = match kind {
                Question::Review | Question::Verification => ReviewerAnswer::Review {
                    verdict: ReviewVerdict::RequestChanges,
                    summary: "One defect".into(),
                    findings: vec![ReviewFinding {
                        id: String::new(),
                        category: FindingCategory::Defect,
                        severity: FindingSeverity::Medium,
                        path: Some("app.txt".into()),
                        line: Some(1),
                        title: "Unclear".into(),
                        body: "Consider a comment".into(),
                        previous: None,
                    }],
                    resolutions: vec![],
                },
                Question::Discussion => ReviewerAnswer::Discussion {
                    disposition: FindingDisposition::Resolved,
                    reply: "Agreed".into(),
                },
            };
            Ok(ReviewBackendOutput {
                answer,
                session_id: Some("sess-1".into()),
            })
        })
    }
}

struct InProcessReviewer {
    _tmp: TempDir,
    _git: TestGitRepo,
    _broker: MockRpcServer,
    _github_http: MockServer,
    rt: Runtime,
    socket_path: PathBuf,
    base_sha: String,
    head_sha: String,
    backend: Arc<TestReviewBackend>,
    github: MockGithubState,
    shutdown_tx: watch::Sender<bool>,
    server_task: Option<tokio::task::JoinHandle<()>>,
}

impl InProcessReviewer {
    fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let (git, base_sha, head_sha) = TestGitRepo::with_pr_branch(
            "acme",
            "app",
            "feat/pr",
            &[("app.txt", b"v1\n")],
            &[("app.txt", b"v2\n")],
        );
        let socket_path = tmp.path().join("reviewer.sock");
        let (state_dir, home_dir) = (tmp.path().join("state"), tmp.path().join("home"));
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        fs::write(
            home_dir.join("roles.json"),
            br#"{"version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z","roles":{"reviewer":{"model":"gpt-6.2-sol","effort":"high"}}}"#,
        )
        .unwrap();

        let generation = Uuid::new_v4();
        let mock_broker = MockRpcServer::start("broker.sock", move |op, _| match op {
            "broker.ping" => {
                Ok(json!({"status": "ok", "generation": generation, "role": "reviewer"}))
            }
            "broker.reviewer_token" => Ok(
                json!({"token": "ghs_test", "expires_at": "2030-01-01T00:00:00Z", "cached": false}),
            ),
            "broker.reviewer_credential" => Ok(json!({"env": {"OPENAI_API_KEY": "sk-test"}})),
            other => Err(RpcError::new("unknown_op", format!("unexpected {other}"))),
        });
        let broker_sock = mock_broker.socket_path.clone();

        let github: MockGithubState = Arc::new(Mutex::new((head_sha.clone(), base_sha.clone())));
        let backend = Arc::new(TestReviewBackend {
            behavior: Mutex::new(BackendBehavior::RequestChanges),
            github: github.clone(),
            captured_prompts: Arc::new(Mutex::new(Vec::new())),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let rt = test_rt();
        let (srv, github_http) = rt.block_on(async {
            let github_http = mock_github_http(Arc::clone(&github)).await;
            let layer = PairConfigLayer {
                socket_path: Some(socket_path.clone()),
                broker_socket_path: Some(broker_sock.clone()),
                api_base_url: Some(github_http.uri()),
                git_base_url: Some(git.base_url_str()),
                state_dir: Some(state_dir),
                ..Default::default()
            };
            let mut cfg = ReviewerConfig::from_layers(layer, None, &home_dir).unwrap();
            let mut uid_map = UidRoleMap::new();
            uid_map.insert(current_euid(), PeerRole::Founder).unwrap();
            cfg.uid_map = uid_map;
            let broker = Arc::new(UnixReviewerBrokerClient::new(broker_sock));
            let store = ReviewerStore::open(cfg.db_path()).unwrap();
            let workspaces = Arc::new(
                ReviewerWorkspaceManager::start(&cfg.state_dir, cfg.git_base_url.clone()).unwrap(),
            );
            let reviewer_github = Arc::new(
                GitHubClient::builder()
                    .api_base_url(cfg.api_base_url.as_str())
                    .governor_config(GovernorConfig {
                        mutation_spacing: Duration::ZERO,
                        ..GovernorConfig::default()
                    })
                    .build()
                    .unwrap(),
            );
            let svc = Arc::new(ReviewerService::new(
                cfg,
                store,
                ReviewerDependencies {
                    broker,
                    github: reviewer_github,
                    workspaces,
                    backend: Arc::clone(&backend) as _,
                    clock: Arc::new(SystemClock),
                },
                ReviewerServerLimits::default(),
            ));
            let srv = ReviewerServer::bind(&socket_path, svc, Arc::new(OsPeerAuthenticator), 0o600)
                .unwrap();
            (srv, github_http)
        });
        let server_task = rt.spawn(async move {
            let _ = srv.serve(shutdown_rx).await;
        });
        Self {
            _tmp: tmp,
            _git: git,
            _broker: mock_broker,
            _github_http: github_http,
            rt,
            socket_path,
            base_sha,
            head_sha,
            backend,
            github,
            shutdown_tx,
            server_task: Some(server_task),
        }
    }
}

impl Drop for InProcessReviewer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.server_task.take() {
            let _ = self.rt.block_on(h);
        }
    }
}

#[test]
fn reviewer_ops_end_to_end_against_real_reviewerd() {
    let srv = InProcessReviewer::start();
    let env = [("PAIR_REVIEWER_SOCKET", srv.socket_path.to_str().unwrap())];
    let pj = |cmd: &str, extra: &[&str]| run_pair_json(cmd, extra, &env);
    let (h, b) = (srv.head_sha.as_str(), srv.base_sha.as_str());

    let (code, ping, _) = pj("--json ping", &[]);
    assert_eq!((code, ping["status"].as_str()), (EXIT_OK, Some("ok")));
    assert_eq!(ping["max_concurrent_sessions"], 8);

    // Mismatched PAIR_REVIEWER_UID must fail closed on LOCAL_PEERCRED verification.
    let bad_uid = current_euid().wrapping_add(1).to_string();
    let bad_uid_out = run_pair(
        &["--json", "ping"],
        &[
            ("PAIR_REVIEWER_SOCKET", srv.socket_path.to_str().unwrap()),
            ("PAIR_REVIEWER_UID", bad_uid.as_str()),
        ],
    );
    assert_eq!(bad_uid_out.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let bad_uid_stderr = String::from_utf8_lossy(&bad_uid_out.stderr);
    assert!(
        bad_uid_stderr.contains("peer UID mismatch"),
        "stderr={bad_uid_stderr}"
    );

    let ctx_tmp = TempDir::new().unwrap();
    let ctx_file = ctx_tmp.path().join("ctx.txt");
    fs::write(&ctx_file, "inline review context payload").unwrap();

    let (c, rev, err) = pj(
        &format!(
            "--json review --repo acme/app --pr 7 --head {h} --base {b} --base-ref main --scope full --wait --timeout-ms 10000"
        ),
        &[
            "--notes",
            "first pass",
            "--context-file",
            ctx_file.to_str().unwrap(),
        ],
    );
    assert_eq!(
        (c, rev["state"].as_str(), rev["verdict"].as_str()),
        (EXIT_OK, Some("completed"), Some("request_changes")),
        "err={err}"
    );
    assert_eq!(rev["loop"]["next"], "re_review");
    let job_id = rev["job_id"].as_str().unwrap().to_owned();
    let loop_id = rev["loop_id"].as_str().unwrap().to_owned();
    assert!(
        srv.backend.captured_prompts.lock().unwrap()[0].contains("inline review context payload")
    );

    assert_eq!(
        pj(&format!("--json status --job {job_id}"), &[]).1["state"],
        "completed"
    );
    assert_eq!(
        pj(&format!("--json result --job {job_id}"), &[]).1,
        rev,
        "wait and result print the same"
    );
    assert_eq!(rev["findings"][0]["id"], "1.1");

    let resp_file = ctx_tmp.path().join("response.txt");
    fs::write(&resp_file, "Added clarifying comment in app.txt").unwrap();
    let (c, rj, err) = pj(
        &format!(
            "--json respond --repo acme/app --pr 7 --loop-id {loop_id} --round 1 --finding 1.1 --disposition accepted"
        ),
        &["--input", resp_file.to_str().unwrap()],
    );
    assert_eq!(
        (c, rj["recorded"].as_bool()),
        (EXIT_OK, Some(true)),
        "err={err}"
    );

    let (c, dj, err) = pj(
        &format!(
            "--json discuss --repo acme/app --pr 7 --loop-id {loop_id} --round 1 --finding 1.1 --wait --timeout-ms 10000"
        ),
        &["--message", "Can we resolve this finding?"],
    );
    assert_eq!(
        (c, dj["state"].as_str(), dj["verdict"].as_str()),
        (EXIT_OK, Some("completed"), Some("approve")),
        "err={err}"
    );
    assert_eq!(dj["loop"]["next"], "stop");
    // This GitHub has no comments to reply to, which costs the approval nothing and stays visible.
    assert_eq!(dj["pending_replies"][0]["finding"], "1.1");

    let decl = "b".repeat(64);
    let (c, mp, err) = pj(
        &format!(
            "--json merge-plan --repo acme/app --pr 7 --head {h} --base {b} --base-ref main --default-branch main --declaration-identity {decl}"
        ),
        &[],
    );
    assert_eq!((c, mp["arm"].as_bool()), (EXIT_OK, Some(true)), "err={err}");

    let digest = "c".repeat(64);
    let (c, mp_issues, err) = pj(
        &format!(
            "--json merge-plan --repo acme/app --pr 7 --head {h} --base {b} --base-ref main --default-branch main --declaration-identity {decl} --issue 42:unreadable --issue 43:{digest}:no-bullet"
        ),
        &[],
    );
    assert_eq!(
        (c, mp_issues["arm"].as_bool()),
        (EXIT_OK, Some(false)),
        "err={err}"
    );

    // cancel + wait timeout (deterministic gate via Notify, zero sleeps!)
    let started = Arc::new(Notify::new());
    *srv.backend.behavior.lock().unwrap() = BackendBehavior::BlockUntilCancel(Arc::clone(&started));
    let (c, qj, _) = pj(
        &format!("--json review --repo acme/app --pr 8 --head {h} --base {b} --base-ref main"),
        &[],
    );
    assert_eq!(c, EXIT_OK);
    let cancel_job = qj["job_id"].as_str().unwrap().to_owned();
    srv.rt.block_on(started.notified());
    let (c, running, err) = pj(&format!("--json status --job {cancel_job}"), &[]);
    assert_eq!(c, EXIT_OK, "err={err}");
    assert_eq!(running["state"], "running");
    assert_eq!(running["check_run_id"], 202);

    let (c, to, _) = pj(
        &format!("--json wait --job {cancel_job} --timeout-ms 50"),
        &[],
    );
    assert_eq!(
        (c, to["code"].as_str()),
        (EXIT_USAGE_OR_ERROR, Some("timeout"))
    );
    assert_eq!(
        pj(
            &format!("--json cancel --job {cancel_job} --reason superseded"),
            &[]
        )
        .0,
        EXIT_OK
    );

    // wait exit code 3 on stale_pr!
    srv.github.lock().unwrap().0 = srv.head_sha.clone();
    *srv.backend.behavior.lock().unwrap() = BackendBehavior::MutateHeadToStale("f".repeat(40));
    let (c, sq, _) = pj(
        &format!("--json review --repo acme/app --pr 9 --head {h} --base {b} --base-ref main"),
        &[],
    );
    assert_eq!(c, EXIT_OK);
    let stale_job = sq["job_id"].as_str().unwrap().to_owned();

    let (c, sj, err) = pj(
        &format!("--json wait --job {stale_job} --timeout-ms 10000"),
        &[],
    );
    assert_eq!(
        (c, sj["code"].as_str(), sj["exit"].as_i64()),
        (3, Some("stale_pr"), Some(3)),
        "err={err}"
    );
}

#[test]
fn land_event_driven_exit_codes_wait_checks_and_park_armed_against_real_foremand() {
    let f = InProcessForemand::start_with_tracker_write(MockTrackerClient::with_armed_pulls());
    let d = f.daemon();
    let env = [("FOREMAN_SOCKET", f.socket_path.to_str().unwrap())];
    let now = f.now_unix();

    f.block_on(async {
        d.core()
            .register_repo(RegisterRepoInput {
                repo: "acme/app".into(),
                checkout_path: None,
                default_branch: Some("main".into()),
                default_sha: Some("a".repeat(40)),
                config_yaml: Some("contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 2\n  max_running: 2\n".into()),
                config_sha: None,
            })
            .await
            .unwrap();
        for ev in [
            WatchEvent::PrMerged { repo: "acme/app".into(), issue: Some(1), pr_number: 101, merge_sha: Some("a".repeat(40)), ts_unix: now },
            WatchEvent::PrConflictDetected { repo: "acme/app".into(), pr_number: 102, base_sha: "b".repeat(40), head_sha: "c".repeat(40), ts_unix: now + 1 },
            WatchEvent::CheckFailed { repo: "acme/app".into(), pr_number: Some(103), check_name: "ci/unit".into(), head_sha: "d".repeat(40), gates: Vec::new(), ts_unix: now + 2 },
            WatchEvent::PrAttentionChanged { repo: "acme/app".into(), pr_number: 104, reason: Some(PrAttentionReason::Disarmed), evidence: Default::default(), ts_unix: now + 3 },
        ] {
            d.core().emit_event(ev).await.unwrap();
        }
    });

    let lp = |cmd: &str| run_pair_json(cmd, &[], &env);
    for &(pr, exp_code, exp_out) in &[
        (101u64, EXIT_OK, "merged"),
        (102, 3, "conflicting"),
        (103, 5, "checks_failed"),
        (104, 7, "disarmed"),
    ] {
        let (code, val, err) = lp(&format!(
            "--json land --repo acme/app --pr {pr} --since-seq 0 --timeout-secs 10"
        ));
        assert_eq!(
            (code, val["outcome"].as_str()),
            (exp_code, Some(exp_out)),
            "pr={pr} err={err}"
        );
    }

    let d40 = "d".repeat(40);
    assert_eq!(
        lp("--json wait-checks --repo acme/app --pr 101 --since-seq 0 --timeout-secs 10").0,
        EXIT_OK
    );
    assert_eq!(
        lp(&format!(
            "--json wait-checks --repo acme/app --pr 103 --head {d40} --since-seq 0 --timeout-secs 10"
        ))
        .0,
        EXIT_FINDINGS
    );

    // Decoupled Lane Exit: `pair land --park-armed --attempt-id <uuid>` and `--issue <N>`!
    f.seed_ready_issue("acme/app", 42);
    f.seed_ready_issue("acme/app", 43);
    let aid = f.block_on(async {
        d.try_lifecycle()
            .unwrap()
            .launch_batch(foremand::LaunchRequest {
                repo: "acme/app".into(),
                issues: vec![42, 43],
                account: foreman_protocol::LaneAccount::Primary,
                route: "default".into(),
                dry_run: false,
                command: None,
                args: None,
                base_sha: None,
                env: Default::default(),
                goal: None,
            })
            .await
            .unwrap()
            .launched[0]
            .attempt_id
    });
    let (code, park, err) = lp(&format!(
        "--json land --repo acme/app --pr 101 --park-armed --attempt-id {aid}"
    ));
    assert_eq!(
        (code, park["state"].as_str(), park["pr_number"].as_u64()),
        (EXIT_OK, Some("parked_armed"), Some(101)),
        "err={err}"
    );
    let (code, park2, err) = lp("--json land --repo acme/app --pr 102 --park-armed --issue 43");
    assert_eq!(
        (code, park2["state"].as_str(), park2["pr_number"].as_u64()),
        (EXIT_OK, Some("parked_armed"), Some(102)),
        "err={err}"
    );
}

#[test]
fn pair_watch_consumes_typed_gates_from_webhooks() {
    let f = InProcessForemand::start_with_github_sync();
    let d = f.daemon();
    let repo = "acme/app";
    let pr = 105;
    let head = "e".repeat(40);
    let base = "a".repeat(40);
    let gates = |state| {
        json!([{
            "gate_id": "visual_qa", "check_name": "Visual QA", "head_sha": head,
            "state": state, "lacks": [], "artifacts_url": null,
        }])
    };
    let injected = f.block_on(async {
        d.core()
            .register_repo(RegisterRepoInput {
                repo: repo.into(),
                default_branch: Some("main".into()),
                default_sha: Some(base.clone()),
                config_yaml: Some(
                    "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Visual QA]\n".into(),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        d.delta_syncer()
            .unwrap()
            .sync_repo(d.sync_context().unwrap(), repo)
            .await
            .unwrap();
        d.core()
            .emit_event(
                serde_json::from_value(json!({
                    "type": "checks_passed", "repo": repo, "pr_number": pr, "head_sha": head,
                    "ts_unix": f.now_unix(), "gates": gates("pending"),
                }))
                .unwrap(),
            )
            .await
            .unwrap()
    });

    f.send_signed_webhook(
        "pull_request",
        &json!({
            "action": "opened", "repository": { "full_name": repo },
            "pull_request": {
                "number": pr, "state": "open", "head": { "ref": "feat/visual", "sha": head },
                "base": { "ref": "main", "sha": base },
                "updated_at": d.core().clock.now_utc().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            },
        }),
    );
    for conclusion in ["failure", "neutral"] {
        f.send_signed_webhook("check_run", &json!({
            "action": "completed", "repository": { "full_name": repo },
            "check_run": { "name": "Visual QA", "head_sha": head, "status": "completed",
                "conclusion": conclusion, "app": { "slug": "qa" }, "pull_requests": [{ "number": pr }] },
        }));
    }

    let config = SyncRpcConfig {
        read_timeout: Some(std::time::Duration::from_secs(5)),
        expected_peer_uid: Some(current_euid()),
        ..Default::default()
    };
    let mut client = SyncUnixRpcClient::connect(&f.socket_path, config).unwrap();
    let mut check_events = Vec::new();
    client
        .subscribe(
            "events.subscribe",
            json!({"repo": repo, "since_seq": injected.seq}),
            |chunk| {
                let event = &chunk["event"];
                if event["pr_number"] == pr
                    && matches!(
                        event["type"].as_str(),
                        Some("check_failed" | "checks_passed")
                    )
                {
                    check_events.push(chunk);
                }
                if check_events.len() == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .unwrap();
    let [failed, passed] = check_events.as_slice() else {
        panic!("expected two check events, got {check_events:?}");
    };
    for (chunk, kind, state) in [
        (failed, "check_failed", "failed"),
        (passed, "checks_passed", "waived"),
    ] {
        validate_watch_event_envelope(chunk).unwrap();
        assert_eq!(chunk["event"]["type"], kind);
        assert_eq!(chunk["event"]["gates"], gates(state));
    }

    let env = [("FOREMAN_SOCKET", f.socket_path.to_str().unwrap())];
    for (sub, since, terminal, expected) in [
        ("land", 0, failed, (11, "qa_outstanding")),
        ("wait-checks", 0, failed, (EXIT_FINDINGS, "checks_failed")),
        (
            "wait-checks",
            failed["seq"].as_i64().unwrap(),
            passed,
            (EXIT_OK, "passed"),
        ),
    ] {
        let (code, value, err) = run_pair_json(
            &format!(
                "--json {sub} --repo {repo} --pr {pr} --head {head} --since-seq {since} --timeout-secs 5"
            ),
            &[],
            &env,
        );
        assert_eq!(
            (code, value["outcome"].as_str()),
            (expected.0, Some(expected.1)),
            "{err}"
        );
        assert_eq!(value["seq"], terminal["seq"]);
    }
}

fn launch_pair_lane(f: &InProcessForemand, head: &str) -> (Uuid, String) {
    let d = f.daemon();
    f.block_on(async {
        d.core()
            .register_repo(RegisterRepoInput {
                repo: "acme/app".into(),
                checkout_path: None,
                default_branch: Some("main".into()),
                default_sha: Some(head.into()),
                config_yaml: Some(
                    "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 2\n  max_running: 2\n"
                        .into(),
                ),
                config_sha: None,
            })
            .await
            .unwrap();
    });

    f.seed_ready_issue("acme/app", 51);
    let cap_tmp = TempDir::new().unwrap();
    let mut cap_fifo = FifoRendezvous::open(cap_tmp.path().join("lane.cap.fifo")).unwrap();
    let script = format!(
        "printf '%s\\n' \"$FOREMAN_LANE_CAP\" > '{}' && exec sleep 60",
        cap_fifo.path().display()
    );
    let aid = f.block_on(async {
        d.try_lifecycle()
            .unwrap()
            .launch_batch(foremand::LaunchRequest {
                repo: "acme/app".into(),
                issues: vec![51],
                account: foreman_protocol::LaneAccount::Primary,
                route: "default".into(),
                dry_run: false,
                command: Some(PathBuf::from("/bin/sh")),
                args: Some(vec!["-c".into(), script]),
                base_sha: None,
                env: Default::default(),
                goal: None,
            })
            .await
            .unwrap()
            .launched[0]
            .attempt_id
    });
    let lane_cap = cap_fifo
        .read_line(Duration::from_secs(5))
        .expect("timed out waiting for lane to write FOREMAN_LANE_CAP");
    assert!(!lane_cap.is_empty());
    (aid, lane_cap)
}

fn emit_watch_events(f: &InProcessForemand, events: impl IntoIterator<Item = WatchEvent>) {
    f.block_on(async {
        for ev in events {
            f.daemon().core().emit_event(ev).await.unwrap();
        }
    });
}

fn seed_pair_replay_events(f: &InProcessForemand, head: &str, new_head: &str) {
    let now = f.now_unix();
    emit_watch_events(
        f,
        [
            WatchEvent::ChecksPassed {
                repo: "acme/app".into(),
                pr_number: 201,
                head_sha: head.into(),
                gates: Vec::new(),
                ts_unix: now,
            },
            WatchEvent::PrClosed {
                repo: "acme/app".into(),
                pr_number: 202,
                head_sha: head.into(),
                ts_unix: now + 1,
            },
            WatchEvent::PrHeadChanged {
                repo: "acme/app".into(),
                pr_number: 203,
                previous_head_sha: head.into(),
                head_sha: new_head.into(),
                ts_unix: now + 2,
            },
            WatchEvent::PrBaseChanged {
                repo: "acme/app".into(),
                pr_number: 204,
                base_ref: "release/v2".into(),
                ts_unix: now + 3,
            },
            WatchEvent::PrBehind {
                repo: "acme/app".into(),
                pr_number: 205,
                head_sha: head.into(),
                base_sha: "c".repeat(40),
                ts_unix: now + 4,
            },
            WatchEvent::CheckFailed {
                repo: "acme/app".into(),
                pr_number: Some(250),
                check_name: "ci/stale".into(),
                head_sha: head.into(),
                gates: Vec::new(),
                ts_unix: now + 5,
            },
        ],
    );
}

fn assert_pair_event_replay(head: &str, lane_env: &[(&str, &str)]) {
    for &(sub, pr, exp_code, exp_out) in &[
        ("wait-checks", 201u64, EXIT_OK, "passed"),
        ("wait-checks", 203, 3, "head_changed"),
        ("land", 202, 9, "closed"),
        ("land", 203, 6, "head_changed"),
        ("land", 204, 10, "base_changed"),
        ("land", 205, 4, "behind"),
    ] {
        let (code, val, err) = run_pair_json(
            &format!(
                "--json {sub} --repo acme/app --pr {pr} --head {head} --since-seq 0 --timeout-secs 10"
            ),
            &[],
            lane_env,
        );
        assert_eq!(
            (code, val["outcome"].as_str()),
            (exp_code, Some(exp_out)),
            "sub={sub} pr={pr} err={err}"
        );
    }
}

fn run_pair_with_live_events(
    f: &InProcessForemand,
    cmdline: &str,
    lane_env: &[(&str, &str)],
    events: impl IntoIterator<Item = WatchEvent>,
) -> (i32, Value, String) {
    let core = f.daemon().core();
    let subscribe_timeout = Duration::from_secs(15);
    wait_for_condition(subscribe_timeout, || {
        (core.event_subscriber_count() == 0).then_some(())
    })
    .expect("previous Pair event streams did not close");

    std::thread::scope(|scope| {
        let args: Vec<_> = cmdline.split_whitespace().collect();
        let pair_thread = scope.spawn(move || run_pair(&args, lane_env));
        let failure = match wait_for_condition(subscribe_timeout, || {
            if pair_thread.is_finished() {
                return Some(false);
            }
            (core.event_subscriber_count() > 0).then_some(true)
        }) {
            Ok(true) => {
                emit_watch_events(f, events);
                None
            }
            Ok(false) => Some("exited before subscribing"),
            Err(_) => Some("timed out waiting to subscribe to foremand"),
        };

        let out = pair_thread
            .join()
            .unwrap_or_else(|err| std::panic::resume_unwind(err));
        if let Some(reason) = failure {
            panic!(
                "`pair {cmdline}` {reason} (exit={:?})\nstdout={}\nstderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        parse_pair_json(cmdline, out)
    })
}

fn assert_land_cursor_anchored(
    f: &InProcessForemand,
    head: &str,
    new_head: &str,
    lane_env: &[(&str, &str)],
) {
    let now = f.now_unix();
    let old_head = "0".repeat(40);
    let (code, anchored, err) = run_pair_with_live_events(
        f,
        &format!("--json land --repo acme/app --pr 250 --head {head} --timeout-secs 20"),
        lane_env,
        [
            WatchEvent::PrOpened {
                repo: "acme/app".into(),
                issue: Some(51),
                pr_number: 250,
                issues: vec![51],
                branch: None,
                armed: false,
                head_sha: old_head.clone(),
                ts_unix: now + 6,
            },
            WatchEvent::PrConflictDetected {
                repo: "acme/app".into(),
                pr_number: 250,
                base_sha: old_head.clone(),
                head_sha: old_head.clone(),
                ts_unix: now + 7,
            },
            WatchEvent::CheckFailed {
                repo: "acme/app".into(),
                pr_number: Some(250),
                check_name: "ci/old-head".into(),
                head_sha: old_head,
                gates: Vec::new(),
                ts_unix: now + 8,
            },
            WatchEvent::PrMerged {
                repo: "acme/app".into(),
                issue: Some(51),
                pr_number: 250,
                merge_sha: Some(new_head.into()),
                ts_unix: now + 9,
            },
        ],
    );
    assert_eq!(
        (code, anchored["outcome"].as_str()),
        (EXIT_OK, Some("merged")),
        "cursor-anchored land should ignore pre-cursor and stale-head events; err={err}"
    );
}

fn assert_wait_checks_cursor_anchored(
    f: &InProcessForemand,
    head: &str,
    lane_env: &[(&str, &str)],
) {
    let now = f.now_unix();
    emit_watch_events(
        f,
        [WatchEvent::CheckFailed {
            repo: "acme/app".into(),
            pr_number: Some(251),
            check_name: "ci/pre-cursor".into(),
            head_sha: head.into(),
            gates: Vec::new(),
            ts_unix: now + 10,
        }],
    );
    let (code, anchored, err) = run_pair_with_live_events(
        f,
        &format!("--json wait-checks --repo acme/app --pr 251 --head {head} --timeout-secs 20"),
        lane_env,
        [WatchEvent::ChecksPassed {
            repo: "acme/app".into(),
            pr_number: 251,
            head_sha: head.into(),
            gates: Vec::new(),
            ts_unix: now + 11,
        }],
    );
    assert_eq!(
        (code, anchored["outcome"].as_str()),
        (EXIT_OK, Some("passed")),
        "cursor-anchored wait-checks should ignore pre-cursor CheckFailed; err={err}"
    );
}

#[test]
fn land_cursor_anchoring_typed_events_and_lane_socket_against_real_foremand() {
    let f = InProcessForemand::start_with_tracker_write(MockTrackerClient::with_armed_pulls());
    let head = "a".repeat(40);
    let new_head = "b".repeat(40);
    let (aid, lane_cap) = launch_pair_lane(&f, &head);
    seed_pair_replay_events(&f, &head, &new_head);

    let lane_sock = f.lane_socket_path.to_str().unwrap();
    let uid = current_euid().to_string();
    let park = format!("--json land --repo acme/app --pr 250 --park-armed --attempt-id {aid}");
    let park_args: Vec<_> = park.split_whitespace().collect();
    let missing_uid_out = run_pair(
        &park_args,
        &[
            ("FOREMAN_SOCKET", lane_sock),
            (FOREMAN_LANE_CAP_ENV, &lane_cap),
        ],
    );
    assert_eq!(missing_uid_out.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let lane_env = [
        ("FOREMAN_SOCKET", lane_sock),
        (FOREMAN_LANE_CAP_ENV, lane_cap.as_str()),
        ("FOREMAN_DAEMON_UID", uid.as_str()),
    ];
    assert_pair_event_replay(&head, &lane_env);
    assert_land_cursor_anchored(&f, &head, &new_head, &lane_env);
    assert_wait_checks_cursor_anchored(&f, &head, &lane_env);

    for action in ["initial park", "same-attempt same-PR retry"] {
        let (code, parked, err) = run_pair_json(&park, &[], &lane_env);
        assert_eq!(
            (
                code,
                parked["state"].as_str(),
                parked["pr_number"].as_u64(),
                parked["capability_revoked"].as_bool(),
            ),
            (EXIT_OK, Some("parked_armed"), Some(250), Some(true)),
            "{action}: {err}"
        );
    }

    for cmdline in [
        format!("--json land --repo acme/app --pr 251 --park-armed --attempt-id {aid}"),
        format!("--json land --repo acme/app --pr 250 --head {head} --timeout-secs 2"),
    ] {
        let (code, value, err) = run_pair_json(&cmdline, &[], &lane_env);
        assert_eq!(
            (code, value["code"].as_str()),
            (EXIT_USAGE_OR_ERROR, Some(ERR_FORBIDDEN)),
            "`pair {cmdline}`: {err}"
        );
    }
}

fn seed_pull(f: &InProcessForemand, number: u64, state: &str, head: &str, checks: &Value) {
    let pull = serde_json::from_value(json!({
        "repo": "acme/app", "number": number, "head_sha": head, "base_sha": "b".repeat(40),
        "merge_base_sha": null, "branch": format!("fix/{number}"), "state": state,
        "draft": false, "auto_merge": false, "mergeable_local": "unknown",
        "conflicting_files": null, "checks_json": checks.to_string(), "reviews_json": "[]",
        "closing_issues": [], "updated_at": f.now_unix(),
    }))
    .unwrap();
    f.block_on(f.daemon().core().store.upsert_pull(pull))
        .unwrap();
}

fn register_repo_requiring_ci(f: &InProcessForemand) {
    f.block_on(f.daemon().core().register_repo(RegisterRepoInput {
        repo: "acme/app".into(),
        default_branch: Some("main".into()),
        default_sha: Some("b".repeat(40)),
        config_yaml: Some("contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n".into()),
        ..Default::default()
    }))
    .unwrap();
}

#[test]
fn watch_without_since_seq_exits_immediately_when_the_head_is_already_settled() {
    let f = InProcessForemand::start();
    register_repo_requiring_ci(&f);
    let head = "a".repeat(40);
    let merge_sha = "c".repeat(40);
    let ci = |state: &str| json!([{ "name": "CI", "state": state }]);
    seed_pull(&f, 301, "open", &head, &ci("SUCCESS"));
    seed_pull(&f, 302, "open", &head, &ci("FAILURE"));
    seed_pull(&f, 303, "merged", &head, &ci("SUCCESS"));
    seed_pull(&f, 304, "closed", &head, &ci("SUCCESS"));
    seed_pull(&f, 305, "merged", &"d".repeat(40), &ci("SUCCESS"));
    seed_pull(&f, 306, "open", &head, &json!([{ "name": "CI" }]));
    seed_pull(&f, 307, "merged", &head, &ci("SUCCESS"));
    emit_watch_events(
        &f,
        [(303, merge_sha.clone()), (307, head.to_uppercase())].map(|(pr_number, sha)| {
            WatchEvent::PrMerged {
                repo: "acme/app".into(),
                issue: None,
                pr_number,
                merge_sha: Some(sha),
                ts_unix: f.now_unix(),
            }
        }),
    );
    let env = [("FOREMAN_SOCKET", f.socket_path.to_str().unwrap())];
    let merged = Some(merge_sha.as_str());
    let failures: Vec<_> = [
        ("wait-checks", 301, EXIT_OK, "passed", None),
        ("wait-checks", 302, EXIT_FINDINGS, "checks_failed", None),
        ("wait-checks", 303, EXIT_OK, "passed", merged),
        ("wait-checks", 304, 9, "closed", None),
        ("wait-checks", 305, 3, "head_changed", None),
        ("wait-checks", 306, EXIT_USAGE_OR_ERROR, "", None),
        ("land", 302, 5, "checks_failed", None),
        ("land", 303, EXIT_OK, "merged", merged),
        ("land", 304, 9, "closed", None),
        ("land", 305, 6, "head_changed", None),
        ("land", 307, EXIT_OK, "merged", None),
    ]
    .into_iter()
    .filter_map(|(sub, pr, exit, outcome, merge_sha)| {
        let cmdline =
            format!("--json {sub} --repo acme/app --pr {pr} --head {head} --timeout-secs 1");
        let (code, value, err) = run_pair_json(&cmdline, &[], &env);
        let reported = value["outcome"].as_str().unwrap_or_default();
        let settled = (code, reported, value["merge_sha"].as_str()) == (exit, outcome, merge_sha);
        (!settled).then(|| format!("{sub} #{pr}: exit={code} {value} {err}"))
    })
    .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn watch_replays_a_transition_between_the_state_read_and_the_subscription() {
    let f = InProcessForemand::start();
    register_repo_requiring_ci(&f);
    let head = "a".repeat(40);
    let pending = json!([{ "name": "CI", "state": "PENDING" }]);
    let tmp = TempDir::new().unwrap();
    let transitions = [
        (
            "wait-checks",
            311,
            WatchEvent::ChecksPassed {
                repo: "acme/app".into(),
                pr_number: 311,
                head_sha: head.clone(),
                gates: Vec::new(),
                ts_unix: f.now_unix(),
            },
            "passed",
        ),
        (
            "land",
            312,
            WatchEvent::PrMerged {
                repo: "acme/app".into(),
                issue: None,
                pr_number: 312,
                merge_sha: None,
                ts_unix: f.now_unix(),
            },
            "merged",
        ),
    ];
    for (sub, pr, transition, outcome) in transitions {
        seed_pull(&f, pr, "open", &head, &pending);
        let proxy_path = tmp.path().join(format!("{pr}.sock"));
        let cmdline =
            format!("--json {sub} --repo acme/app --pr {pr} --head {head} --timeout-secs 10");
        let out = f.block_on(async {
            let listener = UnixListener::bind(&proxy_path).unwrap();
            let proxy = async {
                let mut transition = Some(transition);
                for subscribing in [false, true] {
                    let (mut client, _) = listener.accept().await.unwrap();
                    if subscribing && let Some(event) = transition.take() {
                        f.daemon().core().emit_event(event).await.unwrap();
                    }
                    let mut daemon = UnixStream::connect(&f.socket_path).await.unwrap();
                    let _ = copy_bidirectional(&mut client, &mut daemon).await;
                }
                std::future::pending().await
            };
            let args = cmdline.clone();
            let socket = proxy_path.to_str().unwrap().to_owned();
            let pair = tokio::task::spawn_blocking(move || {
                let args: Vec<_> = args.split_whitespace().collect();
                run_pair(&args, &[("FOREMAN_SOCKET", &socket)])
            });
            tokio::select! {
                out = pair => out.unwrap(),
                () = proxy => unreachable!(),
            }
        });
        let (code, value, err) = parse_pair_json(&cmdline, out);
        assert_eq!(
            (code, value["outcome"].as_str()),
            (EXIT_OK, Some(outcome)),
            "{sub}: {value} {err}"
        );
    }
}

#[test]
fn explicit_since_seq_replays_only_later_events_despite_settled_state() {
    let f = InProcessForemand::start();
    register_repo_requiring_ci(&f);
    let head = "a".repeat(40);
    seed_pull(
        &f,
        321,
        "open",
        &head,
        &json!([{ "name": "CI", "state": "FAILURE" }]),
    );
    let failed = WatchEvent::CheckFailed {
        repo: "acme/app".into(),
        pr_number: Some(321),
        check_name: "CI".into(),
        head_sha: head.clone(),
        gates: Vec::new(),
        ts_unix: f.now_unix(),
    };
    let seq = f
        .block_on(f.daemon().core().emit_event(failed))
        .unwrap()
        .seq;
    let env = [("FOREMAN_SOCKET", f.socket_path.to_str().unwrap())];
    let (code, value, err) = run_pair_with_live_events(
        &f,
        &format!(
            "--json wait-checks --repo acme/app --pr 321 --head {head} --since-seq {seq} --timeout-secs 20"
        ),
        &env,
        [WatchEvent::ChecksPassed {
            repo: "acme/app".into(),
            pr_number: 321,
            head_sha: head.clone(),
            gates: Vec::new(),
            ts_unix: f.now_unix(),
        }],
    );
    assert_eq!(
        (code, value["outcome"].as_str()),
        (EXIT_OK, Some("passed")),
        "{err}"
    );
}

#[test]
fn watch_never_subscribes_after_a_failed_or_malformed_state_read() {
    for (sub, response) in [
        ("wait-checks", Err(RpcError::new(ERR_FORBIDDEN, "refused"))),
        ("land", Ok(json!({}))),
    ] {
        let server = MockRpcServer::start("foremand.sock", move |_, _| response.clone());
        let env = [("FOREMAN_SOCKET", server.socket_path.to_str().unwrap())];
        let cmdline = format!("--json {sub} --repo acme/app --pr 7 --timeout-secs 5");
        let (code, value, err) = run_pair_json(&cmdline, &[], &env);
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{sub}: {value} {err}");
        let ops: Vec<_> = (server.captured.lock().unwrap().iter())
            .map(|(op, _)| op.clone())
            .collect();
        assert_eq!(ops, ["pr.status"], "{sub}");
    }
}
