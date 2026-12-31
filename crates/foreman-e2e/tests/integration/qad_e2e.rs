//! Real end-to-end integration test exercising the real `pair` CLI binary against
//! a real in-process dual-socket `foreman-qad` (`QadServer`: `qa-lane.sock` + `qa-founder.sock`)
//! with real kernel peer authentication (`OsPeerAuthenticator`) and an in-process mock GitHub API.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use foreman_ipc::{IpcError, current_euid};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, PeerRole, WatchEvent};
use foreman_qa::test_support::{MockCapture, MockQaGitHub, MockQaGitHubSpec, MockVision};
use foreman_qad::broker::{
    BoxFuture as BrokerBoxFuture, BrokerClientError, BrokerPingStatus, BrokerResult, BrokerToken,
    CapabilityBroker, CapabilitySyncState, QaBrokerClient, RevocationCheck,
};
use foreman_qad::config::{QadConfig, SystemQaConfigLayer};
use foreman_qad::foreman_github::{GitHubClient, GovernorConfig};
use foreman_qad::foreman_qa::{AppIdentities, sha256_hex};
use foreman_qad::foreman_store::test_support::make_pull;
use foreman_qad::foreman_store::{SchemaProfile, Store, StoreConfig};
use foreman_qad::peer::OsPeerAuthenticator;
use foreman_qad::rpc::{ERR_BROKER_ERROR, ERR_FORBIDDEN};
use foreman_qad::secrecy::SecretString;
use foreman_qad::service::{QadServer, QadService};
use foreman_test_support::{FakeCapabilityBroker, FixedClock, make_seeded_png, rpc_ok};
use foremand::test_support::{MockTrackerClient, REVIEWER_APP_ID};
use foremand::{ForemandBuilder, InMemoryBrokerClient, SidecarEndpoints};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{pair_cmd, run_pair};

const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const EVIDENCE_COMMIT_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";
const POLICY_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const APP_IDS: AppIdentities = AppIdentities {
    qa_app_id: 3001,
    reviewer_app_id: 2001,
    foreman_app_id: 1001,
};

#[derive(Default)]
struct StaticBroker(FakeCapabilityBroker);
fn mk_tok(s: &'static str) -> BrokerBoxFuture<'static, BrokerResult<BrokerToken>> {
    Box::pin(async move {
        Ok(BrokerToken {
            token: SecretString::from(s),
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
            cached: true,
            app_id: None,
            app_slug: None,
        })
    })
}
impl CapabilityBroker for StaticBroker {
    fn sync_capability_state(&self) -> BrokerBoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.0.sync_capability_state()
    }
    fn is_revoked(&self, cap_id: Uuid) -> BrokerBoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.0.is_revoked(cap_id)
    }
}
impl QaBrokerClient for StaticBroker {
    fn ping(&self) -> BrokerBoxFuture<'_, BrokerResult<BrokerPingStatus>> {
        Box::pin(async {
            Ok(BrokerPingStatus {
                status: "ok".to_owned(),
                generation: Uuid::new_v4(),
                role: "qa".to_owned(),
                workflow_claims_supported: true,
            })
        })
    }
    fn qa_token<'a>(&'a self, repo: &'a str) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        match repo {
            "acme/no-qa-app" => Box::pin(async {
                Err(BrokerClientError::Rpc {
                    code: "token_issue_failed".into(),
                    message: "upstream GitHub token minting failed (status Some(422)): GitHub API error (HTTP 422): Repository not accessible".into(),
                })
            }),
            "acme/temporarily-unavailable" => Box::pin(async {
                Err(BrokerClientError::Io(
                    std::io::ErrorKind::ConnectionRefused.into(),
                ))
            }),
            _ => mk_tok("ghs_qa_e2e"),
        }
    }
    fn qa_evidence_token<'a>(
        &'a self,
        _: &'a str,
    ) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        mk_tok("ghs_ev_write_e2e")
    }
    fn qa_evidence_read_token<'a>(
        &'a self,
        _: &'a str,
    ) -> BrokerBoxFuture<'a, BrokerResult<BrokerToken>> {
        mk_tok("ghs_ev_read_e2e")
    }
}

fn parse_json_stdout(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&s).unwrap_or_else(|e| {
        panic!(
            "expected JSON stdout (status {:?}, stderr={}): {e}\nstdout={s}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn write_json(dir: &Path, name: &str, value: &Value) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, serde_json::to_vec(value).unwrap()).unwrap();
    p
}

#[test]
fn pair_cli_dual_socket_qad_e2e_covers_ping_status_assess_publish_and_gate() {
    let tmp = TempDir::new().unwrap();
    let lane_sock = tmp.path().join("qa-lane.sock");
    let founder_sock = tmp.path().join("qa-founder.sock");
    let rt = Runtime::new().unwrap();

    let (stop_tx, stop_rx) = watch::channel(false);
    let my_uid = current_euid();

    let big_png = make_seeded_png(600, 600, 12345);
    let big_png_b64 = STANDARD.encode(&big_png);
    assert!(big_png_b64.len() > 1024 * 1024);
    let small_png = make_seeded_png(16, 16, 42);
    let small_png_b64 = STANDARD.encode(&small_png);

    let rev_id = "2222222222222222222222222222222222222222222222222222222222222222";
    let extra_img_path = format!("acme/app/pr-7/{HEAD_SHA}/{rev_id}/qa-home/founder-extra.png");
    let att_json = json!({
        "head_sha": HEAD_SHA,
        "base_sha": BASE_SHA,
        "classification": "ui",
        "policy_digest": POLICY_DIGEST,
        "obligations": [rev_id]
    });
    let att_text = format!("<!-- foreman-visual-attest:v1 -->\n{att_json}");

    let (mock_gh, svc, server_task) = rt.block_on(async {
        let mock_gh = MockServer::start().await;
        MockQaGitHub::mount_dynamic(
            &mock_gh,
            MockQaGitHubSpec {
                evidence_repo: "acme/qa-evidence",
                product_repo: "acme/app",
                pr: 7,
                head_sha: HEAD_SHA,
                commit_ev: EVIDENCE_COMMIT_SHA,
                app_ids: APP_IDS,
                review_id_gh: 9001,
                gate_check_id: 8801,
            },
            Some(att_text),
        )
        .await;
        let gh_url = mock_gh.uri();

        let layer: SystemQaConfigLayer = serde_json::from_value(json!({
            "lane_socket_path": lane_sock,
            "founder_socket_path": founder_sock,
            "broker_socket_path": tmp.path().join("broker.sock"),
            "diag_socket_path": tmp.path().join("diag.sock"),
            "state_db_path": tmp.path().join("qad.db"),
            "api_base_url": gh_url,
            "evidence_repo": "acme/qa-evidence",
            "app_identities": APP_IDS,
            "capture_concurrency": 2,
            "vision_concurrency": 4,
            "upload_concurrency": 4
        }))
        .unwrap();
        let mut cfg = QadConfig::from_layers(layer, None, tmp.path()).unwrap();
        cfg.roles_path = tmp.path().join("roles.json");
        cfg.roles_owner_uid = my_uid;
        std::fs::write(
            &cfg.roles_path,
            json!({
                "version": 1, "revision": 1, "updated_at": "2026-12-15T00:00:00Z",
                "roles": { "qa": { "model": "sonnet" } }
            })
            .to_string(),
        )
        .unwrap();
        cfg.uid_map.insert(my_uid, PeerRole::Founder).unwrap();

        let store = Store::open_with_config(
            tmp.path().join("qad.db"),
            StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
        )
        .unwrap();
        let gh = Arc::new(
            GitHubClient::builder()
                .api_base_url(gh_url)
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::ZERO,
                    ..Default::default()
                })
                .build()
                .unwrap(),
        );
        let mut cap = MockCapture::new(BTreeMap::from([("home".to_owned(), big_png.clone())]));
        cap.measurements_json = "{\"lcp_ms\":42}".to_owned();
        let vis = MockVision::new(Vec::new(), Arc::clone(&cap.active_captures));
        let svc = Arc::new(QadService::new(
            cfg,
            store,
            foreman_qad::service::QadDependencies {
                broker: Arc::new(StaticBroker::default()),
                github: gh,
                executor: Arc::new(cap),
                assessor: foreman_qad::service::QaAssessor::Injected(Arc::new(vis)),
                clock: FixedClock::arc(1_700_000_200),
            },
        ));
        let srv = QadServer::bind(
            &lane_sock,
            &founder_sock,
            Arc::clone(&svc),
            Arc::new(OsPeerAuthenticator),
            0o600,
        )
        .unwrap();
        (mock_gh, svc, tokio::spawn(srv.serve(stop_rx)))
    });

    let lane_s = lane_sock.to_str().unwrap();
    let founder_s = founder_sock.to_str().unwrap();
    let uid_s = my_uid.to_string();
    let base_envs = [
        ("PAIR_QA_LANE_SOCKET", lane_s),
        ("PAIR_QA_FOUNDER_SOCKET", founder_s),
        ("PAIR_QA_UID", uid_s.as_str()),
    ];

    let ping_lane = run_pair(&["--json", "qa-ping"], &base_envs);
    assert_eq!(ping_lane.status.code(), Some(EXIT_OK));
    assert_eq!(parse_json_stdout(&ping_lane)["channel"], json!("lane"));

    let ping_fallback = run_pair(
        &["--json", "qa-ping"],
        &[("PAIR_QA_SOCKET", lane_s), ("PAIR_QA_UID", uid_s.as_str())],
    );
    assert_eq!(ping_fallback.status.code(), Some(EXIT_OK));
    assert_eq!(parse_json_stdout(&ping_fallback)["channel"], json!("lane"));

    let ping_founder = run_pair(&["--json", "qa-ping", "--founder"], &base_envs);
    assert_eq!(ping_founder.status.code(), Some(EXIT_OK));
    assert_eq!(
        parse_json_stdout(&ping_founder)["channel"],
        json!("founder")
    );

    let bad_short = run_pair(
        &[
            "status-qa",
            "--repo",
            "acme/app",
            "--pr",
            "7",
            "--head",
            "deadbeef",
            "--base",
            BASE_SHA,
        ],
        &base_envs,
    );
    assert_eq!(bad_short.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let missing_base = run_pair(
        &[
            "status-qa",
            "--repo",
            "acme/app",
            "--pr",
            "7",
            "--head",
            HEAD_SHA,
        ],
        &base_envs,
    );
    assert_ne!(missing_base.status.code(), Some(EXIT_OK));

    let status_ok = run_pair(
        &[
            "--json",
            "status-qa",
            "--repo",
            "acme/app",
            "--pr",
            "7",
            "--head",
            HEAD_SHA,
            "--base",
            BASE_SHA,
        ],
        &base_envs,
    );
    assert_eq!(
        status_ok.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&status_ok.stderr)
    );
    let status_val = parse_json_stdout(&status_ok);
    assert_eq!(status_val["repo"], json!("acme/app"));
    assert_eq!(status_val["head_sha"], json!(HEAD_SHA));
    assert_eq!(status_val["code"]["state"], "approved");
    assert_eq!(status_val["code"]["lacks"], json!([]));
    let status_args = |repo| {
        [
            "status-qa",
            "--repo",
            repo,
            "--pr",
            "7",
            "--head",
            HEAD_SHA,
            "--base",
            BASE_SHA,
        ]
    };
    let unconfigured_args = status_args("acme/no-qa-app");
    let unconfigured_json = run_pair(
        &[&["--json"], unconfigured_args.as_slice()].concat(),
        &base_envs,
    );
    assert_eq!(
        unconfigured_json.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&unconfigured_json.stderr)
    );
    let unconfigured = parse_json_stdout(&unconfigured_json);
    assert_eq!(unconfigured["checks_readable"], false);
    assert_eq!(unconfigured["unavailable_reason"], "qa_app_unconfigured");

    let unconfigured_human = run_pair(&unconfigured_args, &base_envs);
    assert_eq!(unconfigured_human.status.code(), Some(EXIT_OK));
    assert!(String::from_utf8_lossy(&unconfigured_human.stdout).contains("state=unconfigured"));

    let unavailable = run_pair(&status_args("acme/temporarily-unavailable"), &base_envs);
    assert_eq!(unavailable.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains(ERR_BROKER_ERROR));

    let big_assess_payload = json!({
        "repo": "acme/app",
        "pr": 7,
        "head_sha": HEAD_SHA,
        "base_sha": BASE_SHA,
        "dep_manifest_hash": "dep-v1",
        "recipe_revision": "v1",
        "policy_digest": POLICY_DIGEST,
        "screens": [{
            "scenario_id": "home",
            "review_id": rev_id,
            "stable_id": rev_id,
            "run_name": "qa-home",
            "viewport_key": "desktop",
            "capture_command": ["echo", "ok"],
            "timeout_secs": 30,
            "reference_png_b64": big_png_b64,
            "reference_is_passing_baseline": true,
            "acceptance_details": ["Header ok"]
        }]
    });
    let big_assess_file = write_json(tmp.path(), "big-assess.json", &big_assess_payload);
    assert!(
        fs::metadata(&big_assess_file).unwrap().len() > 1024 * 1024,
        "payload must exceed 1 MiB to prove H-7"
    );

    let assess_ok = run_pair(
        &[
            "--json",
            "qa-assess",
            "--input",
            big_assess_file.to_str().unwrap(),
        ],
        &base_envs,
    );
    assert_eq!(
        assess_ok.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&assess_ok.stderr)
    );
    let assess_val = parse_json_stdout(&assess_ok);
    assert_eq!(assess_val["screens"][0]["verdict"], json!("passed"));
    let receipt_sha = rt.block_on(async {
        let runs = svc
            .store()
            .list_qa_runs_for_pr_head("acme/app", 7, HEAD_SHA)
            .await
            .unwrap();
        let run0 = runs.iter().find(|r| r.run_name == "qa-home").unwrap();
        sha256_hex(run0.result_json.as_deref().unwrap().as_bytes())
    });

    let assess_on_lane = run_pair(
        &[
            "--json",
            "qa-assess",
            "--input",
            big_assess_file.to_str().unwrap(),
        ],
        &[
            ("PAIR_QA_FOUNDER_SOCKET", lane_s),
            ("PAIR_QA_UID", uid_s.as_str()),
        ],
    );
    assert_eq!(assess_on_lane.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let lane_err = String::from_utf8_lossy(&assess_on_lane.stderr);
    assert!(
        lane_err.contains(ERR_FORBIDDEN),
        "expected {ERR_FORBIDDEN}, got stderr={lane_err}"
    );

    let bad_assess = run_pair(
        &[
            "--json",
            "--qa-socket",
            lane_s,
            "qa-assess",
            "--input",
            big_assess_file.to_str().unwrap(),
        ],
        &base_envs,
    );
    assert_eq!(bad_assess.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(bad_assess.stdout.is_empty());

    let mut stdin_child = pair_cmd()
        .envs([
            ("PAIR_QA_SOCKET", lane_s),
            ("PAIR_QA_FOUNDER_SOCKET", founder_s),
            ("PAIR_QA_UID", uid_s.as_str()),
        ])
        .args(["--json", "qa-assess", "--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&serde_json::to_vec(&big_assess_payload).unwrap())
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert_eq!(stdin_out.status.code(), Some(EXIT_OK));
    assert_eq!(
        parse_json_stdout(&stdin_out)["screens"][0]["verdict"],
        json!("passed")
    );

    let publish_with_images = write_json(
        tmp.path(),
        "publish-images.json",
        &json!({
            "repo": "acme/app",
            "pr": 7,
            "head_sha": HEAD_SHA,
            "rounds": [{
                "receipt_sha256": receipt_sha,
                "review_id": rev_id,
                "run": "qa-home",
                "verdict": "passed"
            }],
            "findings": [],
            "images": [{
                "repo_path": extra_img_path,
                "png_b64": small_png_b64,
                "primary": true
            }]
        }),
    );
    let pub_lane = run_pair(
        &[
            "--json",
            "qa-publish",
            "--input",
            publish_with_images.to_str().unwrap(),
        ],
        &base_envs,
    );
    assert_eq!(pub_lane.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let pub_lane_err = String::from_utf8_lossy(&pub_lane.stderr);
    assert!(
        pub_lane_err.contains(ERR_FORBIDDEN),
        "H-1 lane image upload must fail with {ERR_FORBIDDEN}, got: {pub_lane_err}"
    );

    let pub_founder = run_pair(
        &[
            "--json",
            "qa-publish",
            "--founder",
            "--input",
            publish_with_images.to_str().unwrap(),
        ],
        &base_envs,
    );
    assert_eq!(
        pub_founder.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&pub_founder.stderr)
    );
    let pub_val = parse_json_stdout(&pub_founder);
    assert_eq!(pub_val["evidence"]["commit"], json!(EVIDENCE_COMMIT_SHA));
    assert_eq!(pub_val["review"]["verdict"], json!("passed"));

    let gate_file = write_json(
        tmp.path(),
        "gate.json",
        &json!({
            "repo": "acme/app",
            "pr": 7,
            "head_sha": HEAD_SHA,
            "base_sha": BASE_SHA,
            "evidence_commit": EVIDENCE_COMMIT_SHA
        }),
    );
    let gate_out = run_pair(
        &["--json", "qa-gate", "--input", gate_file.to_str().unwrap()],
        &base_envs,
    );
    assert_eq!(
        gate_out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&gate_out.stderr)
    );
    let gate_val = parse_json_stdout(&gate_out);
    assert_eq!(
        gate_val["evaluation"]["conclusion"],
        json!("success"),
        "gate_val={gate_val}"
    );
    rt.block_on(assert_gate_watch_round_trip(
        tmp.path(),
        &mock_gh,
        &founder_sock,
    ));

    let _ = stop_tx.send(true);
    rt.block_on(async { server_task.await.unwrap().unwrap() });
}

async fn assert_gate_watch_round_trip(root: &Path, mock_gh: &MockServer, founder_sock: &Path) {
    let now = 1_700_000_200;
    let cfg = foremand::test_support::test_daemon_config(&root.join("foremand"), None);
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(FixedClock::arc(now))
        .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
        .with_sidecar_endpoints(SidecarEndpoints {
            diag: root.join("diag.sock"),
            qa_founder: founder_sock.to_owned(),
            ..SidecarEndpoints::in_dir(root)
        })
        .start()
        .await
        .unwrap();
    rpc_ok(
        daemon.socket_path(),
        "repo.register",
        json!({"repo": "acme/app"}),
    )
    .await;
    let mut pull = make_pull("acme/app", 7, HEAD_SHA, BASE_SHA);
    pull.checks_json =
        json!([{"name": "Pair review", "state": "SUCCESS", "app_id": REVIEWER_APP_ID}]).to_string();
    daemon.core().store.upsert_pull(pull).await.unwrap();
    let initial = rpc_ok(founder_sock, "qa.watch_events", json!({})).await;
    let initial = initial.as_array().unwrap();
    assert!(
        initial
            .iter()
            .any(|row| row["state"] == "started" && row["pr"] == 7)
    );
    assert!(
        initial
            .iter()
            .any(|row| row["state"] == "result" && row["pr"] == 7 && row["status"] == "passed")
    );
    daemon.trigger_watch_tick().await.unwrap();

    for (delegated, conclusion) in [
        (None, "in_progress"),
        (Some(true), "success"),
        (Some(false), "action_required"),
    ] {
        mock_gh.reset().await;
        let attestation = delegated.map(|delegated| {
            let mut payload = json!({
                "version": 1, "reason": null,
                "head_sha": HEAD_SHA, "base_sha": BASE_SHA, "classification": "unknown",
                "policy_digest": POLICY_DIGEST, "obligations": [],
                "reasons": ["acceptance_inputs_changed"],
            });
            if delegated {
                payload["delegation"] =
                    json!({"grant": "role:acme", "revision": 1, "decision_id": POLICY_DIGEST});
            }
            format!("<!-- foreman-visual-attest:v1 -->\n{payload}")
        });
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state": "open", "head": {"sha": HEAD_SHA},
                "base": {"sha": BASE_SHA, "ref": "main", "repo": {"default_branch": "main"}},
            })))
            .with_priority(1)
            .mount(mock_gh)
            .await;
        MockQaGitHub::mount_dynamic(
            mock_gh,
            MockQaGitHubSpec {
                evidence_repo: "acme/qa-evidence",
                product_repo: "acme/app",
                pr: 7,
                head_sha: HEAD_SHA,
                commit_ev: EVIDENCE_COMMIT_SHA,
                app_ids: APP_IDS,
                review_id_gh: 9001,
                gate_check_id: 8801,
            },
            attestation,
        )
        .await;
        let gate = rpc_ok(
            founder_sock,
            "qa.gate",
            json!({"repo": "acme/app", "pr": 7,
            "head_sha": HEAD_SHA, "base_sha": BASE_SHA}),
        )
        .await;
        assert_eq!(gate["evaluation"]["conclusion"], conclusion);
        let observations = rpc_ok(founder_sock, "qa.watch_events", json!({})).await;
        let gates: Vec<_> = observations
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["state"] == "gate")
            .collect();
        let held = conclusion == "action_required";
        assert_eq!(gates.len(), usize::from(held), "{conclusion}");
        if held {
            assert_eq!(gates[0]["conclusion"], conclusion);
        }
        daemon.trigger_watch_tick().await.unwrap();
        let events: Vec<WatchEvent> = daemon
            .core()
            .store
            .query_events_since(Some("acme/app"), 0, 20)
            .await
            .unwrap()
            .into_iter()
            .map(|event| serde_json::from_str(&event.payload_json).unwrap())
            .collect();
        if held {
            assert!(
                matches!(events.as_slice(), [WatchEvent::AcceptanceGateHeld {
                pr_number: 7, head_sha, conclusion, reasons, ts_unix, ..
            }] if head_sha == HEAD_SHA && conclusion == "action_required" && reasons == &["visual_classification_unknown"] && *ts_unix == now),
                "{events:?}"
            );
        } else {
            assert!(events.is_empty(), "{events:?}");
        }
    }
    daemon.shutdown().await.unwrap();
}
