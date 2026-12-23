//! Runs the two loopback hosts as processes. The kernel authenticates this test as their only peer,
//! so the configuration decides which role it has.

use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use foreman_ipc::peer::resolve_user_uid;
use foreman_ipc::{IpcError, SyncRpcConfig, SyncUnixRpcClient, current_euid};
use foreman_protocol::{ERR_FORBIDDEN, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::ChildGuard;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::support::run_cli;

const REPO: &str = "acme/foreman-e2e-fixture";
const API: &str = "/repos/acme/foreman-e2e-fixture";
const MAIN: &str = "1111111111111111111111111111111111111111";
const CONTRACT: &str = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [CI]\n";

fn user_name() -> String {
    let output = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Existing accounts other than this one, which the broker needs for the peers that never connect.
fn other_users() -> Vec<&'static str> {
    let mut taken = vec![current_euid()];
    ["daemon", "nobody", "root", "bin", "_www", "sys"]
        .into_iter()
        .filter(|name| {
            resolve_user_uid(name).ok().flatten().is_some_and(|uid| {
                let is_free = !taken.contains(&uid);
                taken.push(uid);
                is_free
            })
        })
        .collect()
}

fn private_file(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Starts a host and returns once it names its socket, which already accepts connections. A thread
/// reads what follows, because the host fails when nothing reads its error output.
fn start(command: &mut Command) -> ChildGuard {
    let child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = ChildGuard::new(child);
    let mut stderr = BufReader::new(child.as_mut().unwrap().stderr.take().unwrap());
    let mut output = String::new();
    while !output.contains(": listening on ") {
        let read = stderr.read_line(&mut output).unwrap();
        assert_ne!(read, 0, "the host ended before it was ready: {output}");
    }
    thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
    child
}

struct Host {
    root: TempDir,
}

impl Host {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("run/broker")).unwrap();
        Self { root }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(relative)
    }

    fn broker_socket(&self) -> PathBuf {
        self.path("run/broker/broker.sock")
    }

    /// Starts the broker with this account in `role`, or in none of them.
    fn start_broker(&self, role: Option<&str>) -> ChildGuard {
        let app = |app_id| {
            json!({
                "app_id": app_id,
                "installation_ids": { "acme": 1 },
                "key_path": self.path("absent.pem"),
            })
        };
        let mut lanes = app(2);
        lanes["permissions"] = json!({ "contents": "write" });
        let mut config = json!({
            "repositories": [REPO],
            "control_plane_app": app(1),
            "lanes_app": lanes,
            "reviewer_app": app(3),
            "reviewer_credential_path": self.path("absent.json"),
        });
        let mut others = other_users().into_iter();
        for key in ["founder_user", "lane_user", "relay_user", "reviewer_user"] {
            config[key] = if role == Some(key) {
                json!(user_name())
            } else {
                json!(others.next().expect("the host needs more accounts"))
            };
        }
        private_file(&self.path("brokerd.json"), &config.to_string());
        let socket = self.broker_socket();
        start(
            Command::new(env!("CARGO_BIN_EXE_foreman-e2e-brokerd"))
                .args(["--config".as_ref(), self.path("brokerd.json").as_os_str()])
                .args(["--home".as_ref(), self.path("").as_os_str()])
                .args(["--socket".as_ref(), socket.as_os_str()]),
        )
    }

    fn call(&self, op: &str, params: Value) -> Result<Value, IpcError> {
        let config = SyncRpcConfig {
            expected_peer_uid: Some(current_euid()),
            ..SyncRpcConfig::default()
        };
        SyncUnixRpcClient::connect(&self.broker_socket(), config)?.call(op, params)
    }

    fn start_foremand(&self, api: &str) -> (ChildGuard, PathBuf) {
        let mut others = other_users().into_iter();
        let config = json!({
            "socket_path": self.path("state/foremand.sock"),
            "db_path": self.path("state/state.db"),
            "broker_socket_path": self.broker_socket(),
            "expected_broker_uid": current_euid(),
            "mirrors_root": self.path("git"),
            "bases_root": self.path("git"),
            "workspaces_root": self.path("workspaces"),
            "trash_root": self.path("trash"),
            "pair_system_config_path": self.path("absent/system.json"),
            "pair_user_config_path": self.path("absent/user.json"),
            "lane_identity": {
                "mode": "restricted_users",
                "primary_user": others.next().unwrap(),
                "routed_user": others.next().unwrap(),
            },
            "sync_tick_secs": 1,
        });
        private_file(&self.path("foremand.yaml"), &config.to_string());
        let child = start(
            Command::new(env!("CARGO_BIN_EXE_foreman-e2e-foremand"))
                .args(["--config".as_ref(), self.path("foremand.yaml").as_os_str()])
                .args(["--github-api-base", api])
                .env("HOME", self.path("")),
        );
        (child, self.path("state/foremand.sock"))
    }
}

/// The server drops an unknown peer without a reply. The kernel reports that as an end of file or,
/// when the request was still unread, as a reset connection or a broken pipe.
fn is_hangup(error: &IpcError) -> bool {
    match error {
        IpcError::UnexpectedEof => true,
        IpcError::Io(source) => matches!(
            source.kind(),
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
        ),
        _ => false,
    }
}

fn is_forbidden(result: Result<Value, IpcError>) -> bool {
    matches!(result, Err(IpcError::Remote { code, .. }) if code == ERR_FORBIDDEN)
}

#[test]
fn the_broker_host_serves_only_the_operations_of_the_kernel_authenticated_role() {
    let host = Host::new();
    let mut broker = host.start_broker(Some("founder_user"));
    let ping = host.call("broker.ping", json!({})).unwrap();
    assert_eq!(ping["control_plane_app_configured"], true);
    assert_eq!(ping["control_plane_app_id"], 1);
    assert_eq!(ping["pid"], broker.as_mut().unwrap().id());
    let repo = json!({ "repo": REPO });
    let issued = host
        .call("broker.control_plane_token", repo.clone())
        .unwrap();
    assert_eq!(issued["token"], "foreman-e2e-control_plane_token");
    assert!(is_forbidden(host.call("broker.lane_token", repo)));

    host.call("broker.restart", json!({})).unwrap();
    assert_eq!(broker.wait().unwrap().code(), Some(EXIT_OK));
}

#[test]
fn the_broker_host_refuses_an_account_without_a_role() {
    let host = Host::new();
    let mut broker = host.start_broker(None);
    let refusal = host.call("broker.ping", json!({})).unwrap_err();
    assert!(is_hangup(&refusal), "{refusal:?}");
    assert!(broker.as_mut().unwrap().try_wait().unwrap().is_none());
    UnixStream::connect(host.broker_socket()).unwrap();
}

/// Notifies `synced` when a sync asks for the issues, which is its first request.
async fn fake_github(synced: Arc<Notify>) -> MockServer {
    let server = MockServer::start().await;
    let issue = json!({
        "number": 7,
        "state": "open",
        "title": "Synced from loopback",
        "body": "",
        "labels": [],
        "updated_at": "2026-01-01T00:00:00Z",
    });
    let contract = json!({
        "sha": "2".repeat(40),
        "encoding": "base64",
        "content": STANDARD.encode(CONTRACT),
    });
    let merge_states = json!({ "data": { "repository": { "pullRequests": {
        "nodes": [],
        "pageInfo": { "hasNextPage": false, "endCursor": null },
    } } } });
    for (verb, route, body) in [
        ("GET", "/pulls", json!([])),
        ("GET", "/commits", json!([])),
        ("GET", "/issues/7/sub_issues", json!([])),
        ("GET", "/issues/7/dependencies/blocked_by", json!([])),
        (
            "GET",
            "/git/ref/heads/main",
            json!({ "object": { "sha": MAIN } }),
        ),
        ("GET", "/contents/.github/foreman.yml", contract),
    ] {
        Mock::given(method(verb))
            .and(path(format!("{API}{route}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(format!("{API}/issues")))
        .respond_with(move |_: &Request| {
            synced.notify_one();
            ResponseTemplate::new(200).set_body_json(json!([issue]))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(merge_states))
        .mount(&server)
        .await;
    server
}

#[test]
fn the_foremand_host_syncs_a_repository_from_its_loopback_api() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let synced = Arc::new(Notify::new());
    let github = runtime.block_on(fake_github(synced.clone()));
    let host = Host::new();
    let _broker = host.start_broker(Some("founder_user"));
    let (_foremand, socket) = host.start_foremand(&github.uri());
    let cli = |args: &[&str]| {
        let (code, stdout, stderr) = run_cli(Some(&socket), args);
        assert_eq!(code, EXIT_OK, "{args:?}: {stderr}");
        serde_json::from_str::<Value>(&stdout).unwrap()
    };
    assert_eq!(cli(&["status", "--json"])["github_sync_configured"], true);
    cli(&["register", REPO, "--json"]);
    runtime.block_on(synced.notified());
    // `verify` takes the lock that a sync holds from its first request until it stored everything.
    cli(&["verify", REPO, "--json"]);
    let status = cli(&["status", "--json"]);
    let repo = &status["repos"][0];
    assert_eq!(
        (&repo["repo"], &repo["default_sha"]),
        (&json!(REPO), &json!(MAIN))
    );

    let requests = runtime.block_on(github.received_requests()).unwrap();
    assert!(!requests.is_empty());
    for request in requests {
        let token = request.headers.get("authorization").unwrap();
        assert_eq!(token, "Bearer foreman-e2e-control_plane_token");
    }
}

#[test]
fn the_foremand_host_exits_before_it_reads_a_configuration_for_an_external_api() {
    let output = Command::new(env!("CARGO_BIN_EXE_foreman-e2e-foremand"))
        .args(["--config", "/nonexistent/foremand.yaml"])
        .args(["--github-api-base", "https://api.github.com"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("http://127.0.0.1:<port>"), "{stderr}");
}
