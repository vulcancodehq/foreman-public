//! End-to-end integration test exercising the real `pair` CLI binary (`pair push`)
//! against a real in-process `foreman-relayd` (`RelayServer`), a real in-process
//! `foreman-brokerd` (`BrokerServer`), and an in-process mock GitHub GraphQL HTTP server.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_ipc::{Clock, current_euid};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, FOREMAN_LANE_CAP_ENV, PeerRole, RpcRequest};
use foreman_relayd::broker_client::{DEFAULT_BROKER_RPC_TIMEOUT, UnixBrokerClient};
use foreman_relayd::config::{RelayConfig, default_protected_branches};
use foreman_relayd::server::{RelayServer, RelayService};
use foreman_test_support::{FixedClock, SwitchPeerAuth, UID_RELAY, test_uid_role_map};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use uuid::Uuid;

use super::support::run_pair;

const TEST_REPO: &str = "vulcancodehq/foreman";
const FAKE_GH_TOKEN: &str = "ghs_PairPushE2ESecretToken0123456789ABCDEF";
const BASE_TS: i64 = 1_800_000_000;
const HEAD_SHA: &str = "1111111111111111111111111111111111111111";
const COMMIT_OID: &str = "2222222222222222222222222222222222222222";

#[derive(Default)]
struct MockGithubCapture {
    auth_headers: Vec<String>,
    bodies: Vec<String>,
}

async fn spawn_mock_github_graphql(
    capture: Arc<Mutex<MockGithubCapture>>,
    mut shutdown: watch::Receiver<bool>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => if *shutdown.borrow() { break; },
                res = listener.accept() => {
                    let Ok((mut s, _)) = res else { break };
                    let cap = Arc::clone(&capture);
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let mut header_end = None;
                        let mut content_len = 0usize;
                        loop {
                            let Ok(n) = s.read(&mut chunk).await else { return };
                            if n == 0 { break; }
                            raw.extend_from_slice(&chunk[..n]);
                            if header_end.is_none()
                                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let hdr_text = String::from_utf8_lossy(&raw[..pos]);
                                for line in hdr_text.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                        if k.eq_ignore_ascii_case("authorization") {
                                            cap.lock().unwrap().auth_headers.push(v.trim().to_owned());
                                        }
                                    }
                                }
                            }
                            if let Some(end) = header_end
                                && raw.len() >= end + content_len
                            {
                                let body_str = String::from_utf8_lossy(&raw[end..end + content_len]).into_owned();
                                cap.lock().unwrap().bodies.push(body_str);
                                break;
                            }
                        }

                        let resp_json = json!({
                            "data": {
                                "createCommitOnBranch": {
                                    "commit": {
                                        "oid": COMMIT_OID,
                                        "url": format!("https://github.com/{TEST_REPO}/commit/{COMMIT_OID}"),
                                        "debug_leak": FAKE_GH_TOKEN,
                                    }
                                }
                            }
                        })
                        .to_string();
                        let http_resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_json.len(),
                            resp_json
                        );
                        let _ = s.write_all(http_resp.as_bytes()).await;
                    });
                }
            }
        }
    });
    format!("http://{addr}")
}

struct E2eStack {
    relay_sock: PathBuf,
    broker: TestBrokerHarness,
    capture: Arc<Mutex<MockGithubCapture>>,
    stop_tx: watch::Sender<bool>,
    relay_task: tokio::task::JoinHandle<()>,
}

fn start_e2e_stack(rt: &Runtime, dir: &Path) -> E2eStack {
    let relay_sock = dir.join("relay.sock");
    let (stop_tx, stop_rx) = watch::channel(false);
    let capture = Arc::new(Mutex::new(MockGithubCapture::default()));

    let (broker, relay_task) = rt.block_on(async {
        let gh_uri = spawn_mock_github_graphql(Arc::clone(&capture), stop_rx.clone()).await;

        let my_uid = current_euid();
        let clock = FixedClock::arc(BASE_TS);
        let broker = TestBrokerHarness::start(
            SwitchPeerAuth::arc(UID_RELAY),
            clock.clone(),
            FakeTokenIssuer::static_token(FAKE_GH_TOKEN, FixedClock::new(BASE_TS + 3600).now_utc()),
            |socket| {
                let config = test_config(socket, TEST_REPO, None, test_uid_role_map()).unwrap();
                let secrets = test_secrets(&config, "TEST_PEM").unwrap();
                (config, secrets)
            },
        )
        .unwrap();
        let broker_sock = broker.socket_path();

        let mut relay_uids = foreman_relayd::peer::UidRoleMap::new();
        relay_uids.insert(my_uid, PeerRole::LanePrimary).unwrap();
        let relay_cfg = RelayConfig {
            socket_path: relay_sock.clone(),
            broker_socket_path: broker_sock.to_owned(),
            expected_broker_uid: Some(my_uid),
            api_base_url: gh_uri.parse().unwrap(),
            gh_bin: None,
            uid_map: relay_uids,
            protected_branches: default_protected_branches(),
            verify_revocation_with_broker: true,
            workflows: Default::default(),
        }
        .validate()
        .unwrap();
        let broker_client = Arc::new(UnixBrokerClient::with_options(
            broker_sock,
            DEFAULT_BROKER_RPC_TIMEOUT,
            Some(my_uid),
        ));
        let relay_svc = Arc::new(RelayService::new(relay_cfg, None, broker_client, clock).unwrap());
        relay_svc.sync_from_broker().await.unwrap();

        let relay_srv = RelayServer::bind_os(&relay_sock, relay_svc, 0o600).unwrap();
        let r_rx = stop_rx.clone();
        let r_handle = tokio::spawn(async move {
            let _ = relay_srv.serve(r_rx).await;
        });

        (broker, r_handle)
    });

    E2eStack {
        relay_sock,
        broker,
        capture,
        stop_tx,
        relay_task,
    }
}

#[test]
fn pair_push_executes_e2e_through_real_relayd_and_brokerd_and_blocks_workflows_git_and_revoked_caps()
 {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = TempDir::new().unwrap();
    let E2eStack {
        relay_sock,
        broker,
        capture,
        stop_tx,
        relay_task,
    } = start_e2e_stack(&rt, dir.path());
    let broker_svc = broker.service();

    let attempt_id = Uuid::new_v4();
    let mint_resp = rt.block_on(broker_svc.handle_request(
        Some(PeerRole::Founder),
        RpcRequest::new(
            "broker.capability.mint",
            json!({
                "repo": TEST_REPO,
                "issue": 55,
                "attempt_id": attempt_id,
                "account": "primary",
                "ttl_secs": 3600,
            }),
        ),
    ));
    assert!(mint_resp.is_ok());
    let cap_token = mint_resp.result().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let cap_id: Uuid =
        serde_json::from_value(mint_resp.result().unwrap()["claims"]["cap_id"].clone()).unwrap();

    let local_file = dir.path().join("hello.txt");
    fs::write(&local_file, b"hello from pair push e2e\n").unwrap();
    let add_arg = format!("src/hello.txt={}", local_file.display());
    let relay_sock_str = relay_sock.to_str().unwrap();
    let attempt_str = attempt_id.to_string();
    let uid_str = current_euid().to_string();
    let envs = [
        (FOREMAN_LANE_CAP_ENV, cap_token.as_str()),
        ("PAIR_RELAY_UID", uid_str.as_str()),
    ];

    let ok_out = run_pair(
        &[
            "--json",
            "--relay-socket",
            relay_sock_str,
            "push",
            "--repo",
            TEST_REPO,
            "--branch",
            "feat/55-e2e-push",
            "--expected-head",
            HEAD_SHA,
            "--message",
            "feat: e2e verified commit",
            "--add",
            &add_arg,
            "--issue",
            "55",
            "--attempt-id",
            &attempt_str,
        ],
        &envs,
    );
    let stdout = String::from_utf8_lossy(&ok_out.stdout);
    let stderr = String::from_utf8_lossy(&ok_out.stderr);
    assert_eq!(
        ok_out.status.code(),
        Some(EXIT_OK),
        "pair push failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains(FAKE_GH_TOKEN) && !stderr.contains(FAKE_GH_TOKEN),
        "GitHub installation token must never leak to pair CLI output"
    );
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["oid"], json!(COMMIT_OID));
    assert_eq!(parsed["branch"], json!("feat/55-e2e-push"));

    {
        let cap_guard = capture.lock().unwrap();
        assert_eq!(cap_guard.auth_headers.len(), 1);
        assert_eq!(cap_guard.auth_headers[0], format!("Bearer {FAKE_GH_TOKEN}"));
        assert!(cap_guard.bodies[0].contains("src/hello.txt"));
    }

    for forbidden in [".github/workflows/ci.yml", ".git/config"] {
        let bad_add = format!("{forbidden}={}", local_file.display());
        let bad_out = run_pair(
            &[
                "--json",
                "--relay-socket",
                relay_sock_str,
                "push",
                "--repo",
                TEST_REPO,
                "--branch",
                "feat/55-e2e-push",
                "--expected-head",
                HEAD_SHA,
                "--message",
                "blocked path",
                "--add",
                &bad_add,
                "--issue",
                "55",
                "--attempt-id",
                &attempt_str,
            ],
            &envs,
        );
        assert_eq!(
            bad_out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "forbidden path {forbidden} must be rejected"
        );
    }
    assert_eq!(
        capture.lock().unwrap().bodies.len(),
        1,
        "blocked paths must never reach upstream GitHub"
    );

    let rev_resp = rt.block_on(broker_svc.handle_request(
        Some(PeerRole::Founder),
        RpcRequest::new("broker.capability.revoke", json!({ "cap_id": cap_id })),
    ));
    assert!(rev_resp.is_ok());

    let revoked_out = run_pair(
        &[
            "--json",
            "--relay-socket",
            relay_sock_str,
            "push",
            "--repo",
            TEST_REPO,
            "--branch",
            "feat/55-e2e-push",
            "--expected-head",
            HEAD_SHA,
            "--message",
            "revoked push",
            "--add",
            &add_arg,
            "--issue",
            "55",
            "--attempt-id",
            &attempt_str,
        ],
        &envs,
    );
    assert_eq!(revoked_out.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let rev_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&revoked_out.stdout),
        String::from_utf8_lossy(&revoked_out.stderr)
    );
    assert!(
        rev_combined.contains("capability_revoked"),
        "expected capability_revoked error, got: {rev_combined}"
    );
    assert!(
        !rev_combined.contains(cap_token.as_str()),
        "capability token must never leak in error output"
    );
    assert_eq!(
        capture.lock().unwrap().bodies.len(),
        1,
        "revoked capability must never reach upstream GitHub"
    );

    let _ = stop_tx.send(true);
    rt.block_on(async {
        let _ = relay_task.await;
        broker.shutdown().await.unwrap();
    });
}
