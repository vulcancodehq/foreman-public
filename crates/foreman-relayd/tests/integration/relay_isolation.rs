use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use std::{fs, io};

use base64::{
    Engine as _, engine::general_purpose::STANDARD as BASE64_STD,
    engine::general_purpose::URL_SAFE_NO_PAD,
};
use foreman_github::{GovernorConfig, RateLimitGovernor};
use foreman_ipc::{CapabilityBroker, IpcError};
use foreman_protocol::relay::{
    ERR_BRANCH_NOT_FOUND, RELAY_CLASSIFY_WORKFLOW_PR_OP, RELAY_POLICY_OP, RELAY_POLICY_VERSION,
    RELAY_WORKFLOW_COMMIT_OP, RELAY_WORKFLOW_LAND_OP,
};
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, ERR_INVALID_REQUEST, ERR_UNSUPPORTED_VERSION,
    FrameReader, LaneAccount, MAX_CONTROL_FRAME_BYTES, PeerRole, RpcRequest, RpcResponse,
    WorkflowFileGrant, WorkflowTier, capability::CAPABILITY_SECRET_LEN, sign_capability,
    write_frame, write_json_frame,
};
use foreman_relayd::broker_client::{
    BoxFuture, BrokerClientError, BrokerLaneToken, BrokerTokenClient, CapabilitySyncState,
    RevocationCheck, UnixBrokerClient,
};
use foreman_relayd::config::{RelayConfig, RelayWorkflowsConfig, default_protected_branches};
use foreman_relayd::gh_exec::{GhOutput, GhRunError, GhRunner};
use foreman_relayd::peer::{Clock, UidRoleMap};
use foreman_relayd::server::{
    ERR_CAPABILITY_REVOKED, ERR_DISALLOWED_OPERATION, ERR_FORBIDDEN, ERR_INVALID_PARAMS,
    ERR_PAYLOAD_TOO_LARGE, ERR_UNAUTHORIZED_CAPABILITY, ERR_UNKNOWN_OP, ERR_UPSTREAM_ERROR,
    RelayServer, RelayServerLimits, RelayService,
};
use foreman_test_support::{
    AtomicClock, FixedClock, SwitchPeerAuth as AtomicPeerAuth, UID_BROKER, UID_DIAGNOSTIC,
    UID_FOUNDER, UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN,
    expect_connection_refused_as, rpc_call_as, rpc_call_on, test_uid_role_map as build_uid_map,
    wait_until_async,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BOUND_REPO: &str = "vulcancodehq/foreman";
const REPO_QUERY: &str = r#"query { repository(owner: "vulcancodehq", name: "foreman") { id } }"#;
const UPSTREAM_TOKEN: &str = "ghs_SuperSecretLaneInstallToken0123456789ABCDEF";
const WORKFLOW_TOKEN: &str = "ghs_SyntheticWorkflowPushToken0123456789ABCD";
const GH_TEST_TOKEN: &str = "synthetic-installation-exact-token";
const CREATE_REF_QUERY: &str =
    "mutation CreateBranch($input: CreateRefInput!) { createRef(input: $input) { ref { name } } }";

type GhCall = (Vec<String>, String);
struct FakeGhRunner<F>(F);

impl<F> GhRunner for FakeGhRunner<F>
where
    F: Fn(&[String], Vec<u8>, &SecretString) -> GhOutput + Send + Sync,
{
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        stdin: Vec<u8>,
        token: &'a SecretString,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<GhOutput, GhRunError>> {
        Box::pin(std::future::ready(Ok((self.0)(argv, stdin, token))))
    }
}

struct FakeBrokerClient {
    generation: RwLock<Uuid>,
    secret: RwLock<CapabilitySecret>,
    token: String,
    revoked: RwLock<HashSet<Uuid>>,
    token_fetches: AtomicUsize,
    workflow_token_fetches: AtomicUsize,
}

impl FakeBrokerClient {
    fn new(generation: Uuid, secret: CapabilitySecret, token: impl Into<String>) -> Self {
        Self {
            generation: RwLock::new(generation),
            secret: RwLock::new(secret),
            token: token.into(),
            revoked: RwLock::new(HashSet::new()),
            token_fetches: AtomicUsize::new(0),
            workflow_token_fetches: AtomicUsize::new(0),
        }
    }

    fn revoke(&self, cap_id: Uuid) {
        self.revoked.write().unwrap().insert(cap_id);
    }

    fn token_fetch_count(&self) -> usize {
        self.token_fetches.load(Ordering::SeqCst)
    }
}

fn installation_token<'a>(
    token: &str,
    installation_id: u64,
) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
    Box::pin(std::future::ready(Ok(BrokerLaneToken {
        token: SecretString::from(token),
        expires_at: "2026-12-31T23:59:59Z".to_owned(),
        installation_id: Some(installation_id),
    })))
}

impl BrokerTokenClient for FakeBrokerClient {
    fn fetch_lane_token<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        self.token_fetches.fetch_add(1, Ordering::SeqCst);
        installation_token(&self.token, 7001)
    }

    fn fetch_workflow_push_token<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        self.workflow_token_fetches.fetch_add(1, Ordering::SeqCst);
        installation_token(WORKFLOW_TOKEN, 7002)
    }

    fn fetch_workflow_merge_token<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<BrokerLaneToken, BrokerClientError>> {
        self.workflow_token_fetches.fetch_add(1, Ordering::SeqCst);
        installation_token(WORKFLOW_TOKEN, 7002)
    }
}

impl CapabilityBroker for FakeBrokerClient {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        let generation = *self.generation.read().unwrap();
        let secret = self.secret.read().unwrap().clone();
        let ids: Vec<Uuid> = self.revoked.read().unwrap().iter().copied().collect();
        Box::pin(async move {
            Ok(CapabilitySyncState {
                generation,
                secret,
                revoked_cap_ids: ids,
            })
        })
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        let generation = *self.generation.read().unwrap();
        let revoked = self.revoked.read().unwrap().contains(&cap_id);
        Box::pin(async move {
            Ok(RevocationCheck {
                generation,
                revoked,
            })
        })
    }
}

fn mint_cap(
    secret: &CapabilitySecret,
    aud: CapabilityAudience,
    (issue, attempt_id): (u64, Uuid),
    account: LaneAccount,
    exp_unix: i64,
) -> (String, CapClaims) {
    let claims = CapClaims {
        cap_id: Uuid::new_v4(),
        aud,
        repo: BOUND_REPO.to_owned(),
        issue,
        attempt_id,
        account,
        exp_unix,
        workflow_grants: Vec::new(),
    };
    let token = sign_capability(secret, &claims).unwrap();
    (token, claims)
}

struct TestRelayHarness {
    _dir: TempDir,
    socket_path: PathBuf,
    auth: Arc<AtomicPeerAuth>,
    clock: Arc<AtomicClock>,
    secret: CapabilitySecret,
    broker: Arc<FakeBrokerClient>,
    service: Arc<RelayService>,
    mock_github: MockServer,
    gh_calls: Arc<Mutex<Vec<GhCall>>>,
    shutdown_tx: watch::Sender<bool>,
    server_task: tokio::task::JoinHandle<io::Result<()>>,
}

impl TestRelayHarness {
    async fn start() -> Self {
        Self::start_with(RelayServerLimits::default(), true).await
    }

    async fn start_with(limits: RelayServerLimits, verify_revocation: bool) -> Self {
        Self::start_service(limits, verify_revocation, |service| service).await
    }

    async fn start_service(
        limits: RelayServerLimits,
        verify_revocation: bool,
        configure: impl FnOnce(RelayService) -> RelayService,
    ) -> Self {
        Self::start_configured((limits, verify_revocation), Default::default(), configure).await
    }

    async fn start_configured(
        (limits, verify_revocation): (RelayServerLimits, bool),
        workflows: RelayWorkflowsConfig,
        configure: impl FnOnce(RelayService) -> RelayService,
    ) -> Self {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("relay.sock");
        let mock_github = MockServer::start().await;
        let base_url = Url::parse(&mock_github.uri()).unwrap();

        let generation = Uuid::new_v4();
        let secret = CapabilitySecret::new([0x5A; CAPABILITY_SECRET_LEN]);
        let auth = Arc::new(AtomicPeerAuth::new(UID_LANE_PRIMARY));
        let clock = Arc::new(AtomicClock::new(1_750_000_000));
        let broker = Arc::new(FakeBrokerClient::new(
            generation,
            secret.clone(),
            UPSTREAM_TOKEN,
        ));

        let config = RelayConfig {
            socket_path: socket_path.clone(),
            broker_socket_path: dir.path().join("unused-broker.sock"),
            expected_broker_uid: None,
            api_base_url: base_url,
            gh_bin: None,
            uid_map: build_uid_map(),
            protected_branches: default_protected_branches(),
            verify_revocation_with_broker: verify_revocation,
            workflows,
        }
        .validate()
        .unwrap();

        let governor = Arc::new(RateLimitGovernor::new(
            GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..GovernorConfig::default()
            },
            Arc::new(foreman_github::SystemClock),
            Arc::new(foreman_github::TokioSleeper),
        ));
        let gh_calls = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&gh_calls);
        let gh_runner = FakeGhRunner(move |argv: &[String], _, token: &SecretString| {
            let token = token.expose_secret().to_owned();
            calls.lock().unwrap().push((argv.to_vec(), token.clone()));
            GhOutput {
                exit_code: 0,
                stdout: token.clone().into_bytes(),
                stderr: token.into_bytes(),
            }
        });
        let service = Arc::new(
            RelayService::with_limits_and_governor(
                config,
                Some((secret.clone(), Some(generation))),
                broker.clone(),
                clock.clone(),
                (limits, governor),
            )
            .map(|service| configure(service.with_gh_runner(Arc::new(gh_runner))))
            .unwrap(),
        );
        let server =
            RelayServer::bind(&socket_path, Arc::clone(&service), auth.clone(), 0o600).unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_task = tokio::spawn(async move { server.serve(shutdown_rx).await });

        Self {
            _dir: dir,
            socket_path,
            auth,
            clock,
            secret,
            broker,
            service,
            mock_github,
            gh_calls,
            shutdown_tx,
            server_task,
        }
    }

    fn take_gh_calls(&self) -> Vec<GhCall> {
        std::mem::take(&mut *self.gh_calls.lock().unwrap())
    }

    fn workflow_token_fetch_count(&self) -> usize {
        self.broker.workflow_token_fetches.load(Ordering::SeqCst)
    }

    /// The bearer token and input of each mutation that a lane sent and the relay forwarded.
    async fn forwarded_mutations(&self) -> Vec<(String, Value)> {
        let requests = self.mock_github.received_requests().await.unwrap();
        let forwarded = requests.iter().filter_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).ok()?;
            let token = request.headers["authorization"].to_str().unwrap();
            let token = token.strip_prefix("Bearer ").unwrap().to_owned();
            body["operationName"]
                .is_null()
                .then(|| (token, body["variables"]["input"].clone()))
        });
        forwarded.collect()
    }

    fn mint_primary(&self, issue: u64) -> String {
        mint_cap(
            &self.secret,
            CapabilityAudience::Relay,
            (issue, Uuid::new_v4()),
            LaneAccount::Primary,
            self.clock.now_unix() + 3600,
        )
        .0
    }

    async fn graphql(&self, cap: &str, query: &str, variables: Value) -> RpcResponse {
        self.call_as(
            UID_LANE_PRIMARY,
            "relay.graphql",
            json!({ "capability": cap, "repo": BOUND_REPO, "query": query, "variables": variables }),
        )
        .await
    }

    async fn call_as(&self, uid: u32, op: &str, params: Value) -> RpcResponse {
        rpc_call_as(&self.auth, uid, &self.socket_path, op, params).await
    }

    async fn expect_connection_refused_as(&self, uid: u32) {
        expect_connection_refused_as(
            &self.auth,
            uid,
            &self.socket_path,
            "relay.ping",
            Value::Null,
        )
        .await;
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.server_task.await;
    }
}

#[tokio::test]
async fn refuses_every_non_lane_peer_uid_and_allows_primary_and_routed_only() {
    let harness = TestRelayHarness::start().await;

    let primary_ping = harness
        .call_as(UID_LANE_PRIMARY, "relay.ping", Value::Null)
        .await;
    assert!(primary_ping.is_ok());
    assert_eq!(primary_ping.result().unwrap()["account"], json!("primary"));
    assert_eq!(
        primary_ping.result().unwrap()["workflow_claims_supported"],
        true
    );

    let routed_ping = harness
        .call_as(UID_LANE_ROUTED, "relay.ping", Value::Null)
        .await;
    assert!(routed_ping.is_ok());
    assert_eq!(routed_ping.result().unwrap()["account"], json!("routed"));

    let founder_ping = harness
        .call_as(UID_FOUNDER, "relay.ping", Value::Null)
        .await;
    assert!(founder_ping.is_ok(), "Founder relay.ping must succeed");
    let founder_ping = founder_ping.result().unwrap();
    assert_eq!(founder_ping["pid"], std::process::id());
    assert_eq!(founder_ping["restart_supported"], true);
    assert_eq!(founder_ping["workflow_claims_supported"], true);
    assert_eq!(founder_ping["role"], json!("founder"));
    assert!(founder_ping.get("account").is_none());

    for (op, params) in [
        (
            "relay.graphql",
            json!({ "capability": harness.mint_primary(1), "repo": BOUND_REPO, "query": REPO_QUERY }),
        ),
        (
            "relay.gh",
            json!({ "capability": harness.mint_primary(1), "argv": ["pr", "view", "1"] }),
        ),
    ] {
        let response = harness.call_as(UID_FOUNDER, op, params).await;
        assert_eq!(response.error().unwrap().code, ERR_FORBIDDEN);
    }

    for (uid, role_opt) in [
        (UID_REVIEWER, Some(PeerRole::Reviewer)),
        (UID_QA, Some(PeerRole::Qa)),
        (UID_RELAY, Some(PeerRole::Relay)),
        (UID_BROKER, Some(PeerRole::Broker)),
        (UID_DIAGNOSTIC, Some(PeerRole::Diagnostic)),
        (UID_UNKNOWN, None),
    ] {
        harness.expect_connection_refused_as(uid).await;

        for op in ["relay.ping", "relay.restart"] {
            let direct = harness
                .service
                .handle_request(role_opt, RpcRequest::new(op, Value::Null))
                .await;
            assert_eq!(
                direct.error().expect("non-lane role must fail").code,
                ERR_FORBIDDEN
            );
        }
    }

    harness.stop().await;
}

#[tokio::test]
async fn only_a_parameterless_founder_restart_stops_the_relay() {
    let harness = TestRelayHarness::start().await;
    for (uid, params, code) in [
        (UID_LANE_PRIMARY, json!({}), ERR_FORBIDDEN),
        (UID_LANE_ROUTED, json!({}), ERR_FORBIDDEN),
        (UID_FOUNDER, json!({"force": true}), ERR_INVALID_PARAMS),
    ] {
        let response = harness.call_as(uid, "relay.restart", params).await;
        assert_eq!(response.error().unwrap().code, code, "{uid}");
        let ping = harness.call_as(uid, "relay.ping", Value::Null).await;
        assert!(ping.is_ok(), "{uid}");
    }

    let ack = harness
        .call_as(UID_FOUNDER, "relay.restart", Value::Null)
        .await;

    assert_eq!(
        ack.result().unwrap(),
        &json!({"ok": true, "pid": std::process::id()})
    );
    harness.server_task.await.unwrap().unwrap();
    assert!(!harness.socket_path.exists());
}

#[tokio::test]
async fn rejects_all_invalid_capability_tokens_before_touching_broker_or_upstream() {
    let harness = TestRelayHarness::start().await;
    let now = harness.clock.now_unix();
    let attempt_id = Uuid::new_v4();

    let (valid_primary, valid_primary_claims) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (12, attempt_id),
        LaneAccount::Primary,
        now + 3600,
    );
    let (valid_routed, _) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (12, attempt_id),
        LaneAccount::Routed,
        now + 3600,
    );
    let wrong_secret = CapabilitySecret::new([0x99; CAPABILITY_SECRET_LEN]);
    let (wrong_sig, _) = mint_cap(
        &wrong_secret,
        CapabilityAudience::Relay,
        (12, attempt_id),
        LaneAccount::Primary,
        now + 3600,
    );
    let parts: Vec<&str> = valid_primary.split('.').collect();
    let mut tampered_claims = valid_primary_claims.clone();
    tampered_claims.repo = "other/repo".to_owned();
    let tampered_tok = format!(
        "{}.{}.{}",
        parts[0],
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&tampered_claims).unwrap()),
        parts[2]
    );
    let (short_lived_tok, _) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (12, attempt_id),
        LaneAccount::Primary,
        now + 60,
    );
    let (revoked_tok, revoked_claims) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (12, attempt_id),
        LaneAccount::Primary,
        now + 3600,
    );
    harness.broker.revoke(revoked_claims.cap_id);

    let graphql =
        |cap: &str, repo: &str| json!({ "capability": cap, "repo": repo, "query": REPO_QUERY });

    type CapRpcCase = (&'static str, u32, Option<i64>, Value, Option<&'static str>);
    let mut cases: Vec<CapRpcCase> = vec![
        (
            "empty_cap",
            UID_LANE_PRIMARY,
            None,
            graphql("", BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "wrong_sig",
            UID_LANE_PRIMARY,
            None,
            graphql(&wrong_sig, BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "tampered",
            UID_LANE_PRIMARY,
            None,
            graphql(&tampered_tok, "other/repo"),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "expired_boundary",
            UID_LANE_PRIMARY,
            Some(now + 60),
            graphql(&short_lived_tok, BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "revoked",
            UID_LANE_PRIMARY,
            None,
            graphql(&revoked_tok, BOUND_REPO),
            Some(ERR_CAPABILITY_REVOKED),
        ),
        (
            "primary_on_routed",
            UID_LANE_ROUTED,
            None,
            graphql(&valid_primary, BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "routed_on_primary",
            UID_LANE_PRIMARY,
            None,
            graphql(&valid_routed, BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "wrong_repo",
            UID_LANE_PRIMARY,
            None,
            graphql(&valid_primary, "other/repo"),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "traversal_repo",
            UID_LANE_PRIMARY,
            None,
            graphql(&valid_primary, "../other/repo"),
            None,
        ),
        (
            "wrong_issue",
            UID_LANE_PRIMARY,
            None,
            json!({ "capability": valid_primary, "repo": BOUND_REPO, "issue": 999, "attempt_id": attempt_id, "query": REPO_QUERY }),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
        (
            "wrong_attempt",
            UID_LANE_PRIMARY,
            None,
            json!({ "capability": valid_primary, "repo": BOUND_REPO, "issue": 12, "attempt_id": Uuid::new_v4(), "query": REPO_QUERY }),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ),
    ];
    for wrong_aud in [
        CapabilityAudience::Broker,
        CapabilityAudience::Qa,
        CapabilityAudience::Reviewer,
        CapabilityAudience::Diagnostic,
    ] {
        let (tok, _) = mint_cap(
            &harness.secret,
            wrong_aud,
            (12, attempt_id),
            LaneAccount::Primary,
            now + 3600,
        );
        cases.push((
            "wrong_aud",
            UID_LANE_PRIMARY,
            None,
            graphql(&tok, BOUND_REPO),
            Some(ERR_UNAUTHORIZED_CAPABILITY),
        ));
    }

    for (name, uid, clock_ov, params, expected_code) in cases {
        if let Some(ts) = clock_ov {
            harness.clock.set(ts);
        }
        let resp = harness.call_as(uid, "relay.graphql", params).await;
        if clock_ov.is_some() {
            harness.clock.set(now);
        }
        if let Some(code) = expected_code {
            assert_eq!(resp.error().expect(name).code, code, "case {name}");
        } else {
            assert!(!resp.is_ok(), "case {name} must fail");
        }
    }

    assert_eq!(harness.broker.token_fetch_count(), 0);
    assert!(
        harness
            .mock_github
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );
    harness.stop().await;
}

#[tokio::test]
async fn rejects_disallowed_graphql_operations_fail_closed() {
    let harness = TestRelayHarness::start().await;
    let now = harness.clock.now_unix();
    let (cap, _) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (55, Uuid::new_v4()),
        LaneAccount::Primary,
        now + 3600,
    );
    let (issue_zero_cap, _) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (0, Uuid::new_v4()),
        LaneAccount::Primary,
        now + 3600,
    );

    let disallowed_gql: [(&str, Value, Option<&str>); 9] = [
        (
            "mutation { deleteRepository(input: { repositoryId: \"R_1\" }) { clientMutationId } }",
            Value::Null,
            None,
        ),
        (
            "mutation { sneaky: mergePullRequest(input: { pullRequestId: \"PR_1\" }) { clientMutationId } }",
            Value::Null,
            None,
        ),
        ("query { viewer { login } }", Value::Null, None),
        (
            "query { repository(owner: \"other\", name: \"repo\") { id } }",
            Value::Null,
            None,
        ),
        (
            "query Safe { repository(owner: \"vulcancodehq\", name: \"foreman\") { id } } #\rmutation Evil { deleteRepository(input: { repositoryId: \"R_1\" }) { clientMutationId } }",
            Value::Null,
            None,
        ),
        (
            "query Safe { repository(owner: \"vulcancodehq\", name: \"foreman\") { id } } #\rmutation Evil { deleteRepository(input: { repositoryId: \"R_1\" }) { clientMutationId } }",
            Value::Null,
            Some("Evil"),
        ),
        (
            "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
            json!({ "input": { "branch": { "repositoryNameWithOwner": "other/repo", "branchName": "feat/55-test" } } }),
            None,
        ),
        (
            "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
            json!({ "input": { "branch": { "repositoryNameWithOwner": BOUND_REPO, "branchName": "main" } } }),
            None,
        ),
        (
            "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
            json!({
                "input": {
                    "branch": { "repositoryNameWithOwner": BOUND_REPO, "branchName": "feat/55-test" },
                    "fileChanges": { "additions": [{ "path": ".github/workflows/evil.yml", "contents": "eA==" }] }
                }
            }),
            None,
        ),
    ];

    for (q, vars, op_name) in disallowed_gql {
        let mut params = json!({
            "capability": cap, "repo": BOUND_REPO, "query": q, "variables": vars,
        });
        if let Some(name) = op_name {
            params["operation_name"] = json!(name);
        }
        let resp = harness
            .call_as(UID_LANE_PRIMARY, "relay.graphql", params)
            .await;
        assert_eq!(
            resp.error()
                .unwrap_or_else(|| panic!("expected GraphQL refusal for {q}"))
                .code,
            ERR_DISALLOWED_OPERATION
        );
    }

    let mark_ready = |pull_request_id: &str| {
        format!(
            "mutation {{ markPullRequestReadyForReview(input: {{ pullRequestId: \"{pull_request_id}\" }}) {{ pullRequest {{ id isDraft }} }} }}"
        )
    };
    for (label, capability, query) in [
        (
            "bound issue foreign PR",
            cap.as_str(),
            mark_ready("PR_other_issue"),
        ),
        (
            "bound issue unresolvable PR",
            cap.as_str(),
            mark_ready("PR_unresolvable"),
        ),
        (
            "issue zero foreign PR",
            issue_zero_cap.as_str(),
            mark_ready("PR_other_issue"),
        ),
    ] {
        let response = harness
            .call_as(
                UID_LANE_PRIMARY,
                "relay.graphql",
                json!({
                    "capability": capability,
                    "repo": BOUND_REPO,
                    "query": query,
                    "variables": Value::Null,
                }),
            )
            .await;
        assert_eq!(
            response
                .error()
                .unwrap_or_else(|| panic!("expected GraphQL refusal for {label}"))
                .code,
            ERR_DISALLOWED_OPERATION,
            "{label}"
        );
    }

    let response = harness
        .call_as(
            UID_LANE_PRIMARY,
            "relay.graphql",
            json!({
                "capability": cap,
                "repo": BOUND_REPO,
                "query": REPO_QUERY,
                "headers": { "Authorization": "Bearer caller-provided" },
            }),
        )
        .await;
    assert_eq!(response.error().unwrap().code, ERR_INVALID_PARAMS);
    assert_eq!(harness.broker.token_fetch_count(), 0);
    assert!(
        harness
            .mock_github
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );

    harness.stop().await;
}

#[tokio::test]
async fn pr_only_relay_advertises_its_policy_and_forwards_no_merge_or_arming_request() {
    const DISABLE: &str = "mutation { disablePullRequestAutoMerge(input: { pullRequestId: \"PR_1\" }) { clientMutationId } }";
    let input = json!({ "input": { "pullRequestId": "PR_2" } });
    for pr_only in [false, true] {
        let harness =
            TestRelayHarness::start_service(RelayServerLimits::default(), true, |service| {
                service.with_pr_only(pr_only)
            })
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(landing_upstream)
            .mount(&harness.mock_github)
            .await;
        let cap = harness.mint_primary(55);

        let policy = harness
            .call_as(UID_FOUNDER, RELAY_POLICY_OP, Value::Null)
            .await;
        assert_eq!(
            policy.result().unwrap(),
            &json!({ "policy_version": RELAY_POLICY_VERSION, "pr_only": pr_only })
        );
        let lane = harness
            .call_as(UID_LANE_PRIMARY, RELAY_POLICY_OP, Value::Null)
            .await;
        assert_eq!(lane.error().unwrap().code, ERR_FORBIDDEN);

        let armed = harness.graphql(&cap, ARM, input.clone()).await;
        assert_eq!(armed.is_ok(), !pr_only);
        for smuggled in [
            "mutation { ok: enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
            "mutation { a: disablePullRequestAutoMerge(input: { pullRequestId: \"PR_1\" }) { clientMutationId } b: enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
            "mutation A { disablePullRequestAutoMerge(input: { pullRequestId: \"PR_1\" }) { clientMutationId } } mutation B { enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
            "mutation { ...F } fragment F on Mutation { enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
            "mutation { mergePullRequest(input: { pullRequestId: \"PR_1\" }) { clientMutationId } }",
        ] {
            let refused = harness.graphql(&cap, smuggled, input.clone()).await;
            assert_eq!(
                refused.error().unwrap().code,
                ERR_DISALLOWED_OPERATION,
                "{smuggled}"
            );
        }
        let batched = "mutation { disablePullRequestAutoMerge(input: { pullRequestId: \"PR_1\" }) { clientMutationId } enablePullRequestAutoMerge(input: $input) { clientMutationId } }";
        let batched = harness.graphql(&cap, batched, input.clone()).await;
        assert_eq!(batched.is_ok(), !pr_only);
        assert!(harness.graphql(&cap, DISABLE, Value::Null).await.is_ok());

        let gh = async |args: &[&str]| {
            let params = json!({ "capability": cap, "repo": BOUND_REPO, "argv": args });
            harness.call_as(UID_LANE_PRIMARY, "relay.gh", params).await
        };
        for args in [
            &["pr", "merge", "2", "--auto", "--squash"][..],
            &["pr", "merge", "2", "--squash"],
            &["pr", "merge", "2", "--disable-auto", "--squash"],
            &["pr", "merge", "2", "--disable-auto=false"],
        ] {
            assert_eq!(gh(args).await.is_ok(), !pr_only, "{args:?}");
        }
        assert!(gh(&["pr", "merge", "2", "--disable-auto"]).await.is_ok());

        let requests = harness.mock_github.received_requests().await.unwrap();
        let armed = requests
            .iter()
            .filter(|request| {
                String::from_utf8_lossy(&request.body).contains("enablePullRequestAutoMerge")
            })
            .count();
        assert_eq!(armed, if pr_only { 0 } else { 2 });
        let ran = harness.take_gh_calls();
        assert_eq!(ran.len(), if pr_only { 1 } else { 5 });
        assert!(ran.last().unwrap().0.contains(&"--disable-auto".to_owned()));
        harness.stop().await;
    }
}

#[tokio::test]
async fn proxies_allowlisted_graphql_while_scrubbing_all_tokens() {
    let harness = TestRelayHarness::start().await;
    let now = harness.clock.now_unix();
    let attempt_id = Uuid::new_v4();
    let (cap, _) = mint_cap(
        &harness.secret,
        CapabilityAudience::Relay,
        (88, attempt_id),
        LaneAccount::Primary,
        now + 3600,
    );

    let expected_bearer = format!("Bearer {UPSTREAM_TOKEN}");
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", expected_bearer.as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "gh_sess=secret_cookie")
                .insert_header("authorization", expected_bearer.as_str())
                .insert_header("proxy-authenticate", "Basic realm=secret")
                .insert_header("x-echo-leak", UPSTREAM_TOKEN)
                .set_body_json(json!({
                    "data": { "createCommitOnBranch": { "commit": { "oid": "abcdef1234567890" } } },
                    "leaked": UPSTREAM_TOKEN,
                    "extra_ghs": "ghs_AnotherLeakedToken9876543210abcdef",
                })),
        )
        .mount(&harness.mock_github)
        .await;

    let gql_resp = harness
        .call_as(
            UID_LANE_PRIMARY,
            "relay.graphql",
            json!({
                "capability": cap,
                "repo": BOUND_REPO,
                "issue": 88,
                "attempt_id": attempt_id,
                "query": "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
                "variables": {
                    "input": {
                        "branch": {
                            "repositoryNameWithOwner": BOUND_REPO,
                            "branchName": "feat/88-broker-relay"
                        },
                        "fileChanges": {
                            "additions": [{ "path": "crates/foreman-brokerd/src/lib.rs", "contents": "Ly8gb2s=" }]
                        }
                    }
                }
            }),
        )
        .await;
    assert!(
        gql_resp.is_ok(),
        "expected GraphQL ok, got {:?}",
        gql_resp.error()
    );
    let gql_val = gql_resp.result().unwrap();
    assert_eq!(
        gql_val["body"]["data"]["createCommitOnBranch"]["commit"]["oid"],
        json!("abcdef1234567890")
    );
    let serialized = serde_json::to_string(gql_val).unwrap();
    for secret in [UPSTREAM_TOKEN, "ghs_AnotherLeakedToken", "secret_cookie"] {
        assert!(!serialized.contains(secret));
    }
    for header in ["set-cookie", "authorization", "proxy-authenticate"] {
        assert!(gql_val["headers"].get(header).is_none());
    }
    assert_eq!(gql_val["headers"]["x-echo-leak"], "[REDACTED]");

    harness.stop().await;
}

struct MockBrokerState {
    generation: Uuid,
    secret: CapabilitySecret,
    revoked: Vec<Uuid>,
    rotate_on_first_page: Option<Uuid>,
    page_calls: AtomicUsize,
}

fn spawn_mock_broker_unix(
    sock: &std::path::Path,
    state: Arc<RwLock<MockBrokerState>>,
    max_frame_bytes: usize,
) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let listener = UnixListener::bind(sock).unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                Ok((mut stream, _)) = listener.accept() => {
                    let st = Arc::clone(&state);
                    tokio::spawn(async move {
                        let mut fr = FrameReader::new();
                        while let Ok(Some(req)) = fr.read_json_frame::<RpcRequest, _>(&mut stream, max_frame_bytes).await {
                            let resp = {
                                let g = st.read().unwrap();
                                match req.op() {
                                    Some("broker.capability.sync_secret") => {
                                        let active_gen = match g.rotate_on_first_page {
                                            Some(next) if g.page_calls.load(Ordering::SeqCst) > 0 => next,
                                            _ => g.generation,
                                        };
                                        RpcResponse::ok(req.id, json!({
                                            "generation": active_gen,
                                            "secret_b64": URL_SAFE_NO_PAD.encode(g.secret.as_bytes()),
                                            "revocation_version": g.revoked.len(),
                                        }))
                                    }
                                    Some("broker.capability.revocations") => {
                                        let call = g.page_calls.fetch_add(1, Ordering::SeqCst);
                                        if let Some(next) = g.rotate_on_first_page && call == 0 {
                                            RpcResponse::ok(req.id, json!({
                                                "generation": next, "revocation_version": g.revoked.len(),
                                                "revocations": [], "next_cursor": null,
                                            }))
                                        } else {
                                            let cursor = req.params.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
                                            let limit = (req.params.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize).min(500);
                                            let end = cursor.saturating_add(limit).min(g.revoked.len());
                                            let page = if cursor < g.revoked.len() { g.revoked[cursor..end].to_vec() } else { Vec::new() };
                                            let next_cursor = (end < g.revoked.len()).then_some(end);
                                            let active_gen = g.rotate_on_first_page.unwrap_or(g.generation);
                                            RpcResponse::ok(req.id, json!({
                                                "generation": active_gen, "revocation_version": g.revoked.len(),
                                                "revocations": page, "next_cursor": next_cursor,
                                            }))
                                        }
                                    }
                                    Some("broker.capability.is_revoked") => {
                                        let cap_id: Uuid = serde_json::from_value(req.params["cap_id"].clone()).unwrap();
                                        RpcResponse::ok(req.id, json!({
                                            "generation": g.generation, "cap_id": cap_id,
                                            "revoked": g.revoked.contains(&cap_id),
                                        }))
                                    }
                                    Some("broker.lane_token") => RpcResponse::ok(req.id, json!({
                                        "token": UPSTREAM_TOKEN, "expires_at": "2026-12-31T23:59:59Z",
                                    })),
                                    Some(op @ ("broker.workflow_push_token" | "broker.workflow_merge_token")) => {
                                        assert_eq!(req.params, json!({ "repo": BOUND_REPO }));
                                        RpcResponse::ok(req.id, json!({ "token": op }))
                                    }
                                    _ => RpcResponse::err(req.id, foreman_protocol::RpcError::new("unknown_op", "unknown")),
                                }
                            };
                            if write_json_frame(&mut stream, &resp, max_frame_bytes).await.is_err() { break; }
                        }
                    });
                }
            }
        }
    });
    (stop_tx, task)
}

#[tokio::test]
async fn unix_broker_client_syncs_secret_and_enforces_live_revocation() {
    let dir = TempDir::new().unwrap();
    let (broker_sock, relay_sock) = (
        dir.path().join("broker.sock"),
        dir.path().join("relay.sock"),
    );
    let (gen_1, secret_1) = (
        Uuid::new_v4(),
        CapabilitySecret::new([0x7E; CAPABILITY_SECRET_LEN]),
    );
    let broker_state = Arc::new(RwLock::new(MockBrokerState {
        generation: gen_1,
        secret: secret_1.clone(),
        revoked: Vec::new(),
        rotate_on_first_page: None,
        page_calls: AtomicUsize::new(0),
    }));
    let (b_stop_tx, broker_task) = spawn_mock_broker_unix(
        &broker_sock,
        Arc::clone(&broker_state),
        MAX_CONTROL_FRAME_BYTES,
    );

    let client = UnixBrokerClient::new(&broker_sock);
    let push = client.fetch_workflow_push_token(BOUND_REPO).await.unwrap();
    let merge = client.fetch_workflow_merge_token(BOUND_REPO).await.unwrap();
    let tokens = [push, merge].map(|issued| issued.token.expose_secret().to_owned());
    assert_eq!(
        tokens,
        ["broker.workflow_push_token", "broker.workflow_merge_token"]
    );

    let mock_github = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "repository": { "id": "R_1" } } })),
        )
        .mount(&mock_github)
        .await;

    let base_url = Url::parse(&mock_github.uri()).unwrap();
    let clock = Arc::new(AtomicClock::new(1_750_000_000));
    let auth = Arc::new(AtomicPeerAuth::new(UID_LANE_PRIMARY));
    let config = RelayConfig {
        socket_path: relay_sock.clone(),
        broker_socket_path: broker_sock.clone(),
        expected_broker_uid: None,
        api_base_url: base_url,
        gh_bin: None,
        uid_map: build_uid_map(),
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: true,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let service = Arc::new(
        RelayService::new(
            config,
            None,
            Arc::new(UnixBrokerClient::new(&broker_sock)),
            clock.clone(),
        )
        .unwrap(),
    );
    assert_eq!(service.sync_from_broker().await.unwrap(), gen_1);

    let server = RelayServer::bind(&relay_sock, Arc::clone(&service), auth, 0o600).unwrap();
    let (r_stop_tx, r_stop_rx) = watch::channel(false);
    let relay_task = tokio::spawn(async move { server.serve(r_stop_rx).await });

    let mk = |sec: &CapabilitySecret, issue: u64| {
        mint_cap(
            sec,
            CapabilityAudience::Relay,
            (issue, Uuid::new_v4()),
            LaneAccount::Primary,
            clock.now_unix() + 3600,
        )
    };
    let (cap_valid_gen1, _) = mk(&secret_1, 10);
    let (cap_revoked_gen1, revoked_claims) = mk(&secret_1, 11);

    let mut stream = UnixStream::connect(&relay_sock).await.unwrap();
    let mut fr = FrameReader::new();
    let mut query_repo = async |cap: &str| {
        rpc_call_on(
            &mut stream,
            &mut fr,
            "relay.graphql",
            json!({ "capability": cap, "repo": BOUND_REPO, "query": REPO_QUERY }),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
    };

    assert!(query_repo(&cap_valid_gen1).await.is_ok());

    broker_state
        .write()
        .unwrap()
        .revoked
        .push(revoked_claims.cap_id);
    assert_eq!(
        query_repo(&cap_revoked_gen1).await.error().unwrap().code,
        ERR_CAPABILITY_REVOKED
    );

    let (gen_2, secret_2) = (
        Uuid::new_v4(),
        CapabilitySecret::new([0xC3; CAPABILITY_SECRET_LEN]),
    );
    {
        let mut g = broker_state.write().unwrap();
        g.generation = gen_2;
        g.secret = secret_2.clone();
        g.revoked.clear();
    }
    for tok in [&cap_valid_gen1, &cap_revoked_gen1] {
        assert_eq!(
            query_repo(tok).await.error().unwrap().code,
            ERR_UNAUTHORIZED_CAPABILITY
        );
    }
    assert_eq!(service.broker_generation(), Some(gen_2));

    let (cap_gen2, _) = mk(&secret_2, 12);
    assert!(query_repo(&cap_gen2).await.is_ok());

    let (gen_3, secret_3) = (
        Uuid::new_v4(),
        CapabilitySecret::new([0xE1; CAPABILITY_SECRET_LEN]),
    );
    {
        let mut g = broker_state.write().unwrap();
        g.generation = gen_3;
        g.secret = secret_3.clone();
        g.revoked.clear();
    }
    let (cap_gen3, _) = mk(&secret_3, 13);
    assert!(query_repo(&cap_gen3).await.is_ok());
    assert_eq!(service.broker_generation(), Some(gen_3));

    let _ = r_stop_tx.send(true);
    let _ = b_stop_tx.send(true);
    let _ = relay_task.await;
    let _ = broker_task.await;
}

#[tokio::test]
async fn validates_protocol_version_and_os_peer_authenticator() {
    let dir = TempDir::new().unwrap();
    let socket_path = dir.path().join("os-relay.sock");
    let mock_github = MockServer::start().await;
    let base_url = Url::parse(&mock_github.uri()).unwrap();

    let my_uid = nix::unistd::geteuid().as_raw();
    let mut uid_map = UidRoleMap::new();
    uid_map.insert(my_uid, PeerRole::LanePrimary).unwrap();

    let secret = CapabilitySecret::new([0x33; CAPABILITY_SECRET_LEN]);
    const BASE_TS: i64 = 1_800_000_000;
    let (capability, claims) = mint_cap(
        &secret,
        CapabilityAudience::Relay,
        (1, Uuid::new_v4()),
        LaneAccount::Primary,
        BASE_TS + 3600,
    );
    let broker = Arc::new(FakeBrokerClient::new(
        Uuid::new_v4(),
        secret.clone(),
        GH_TEST_TOKEN,
    ));
    let broker_ref = Arc::clone(&broker);
    let config = RelayConfig {
        socket_path: socket_path.clone(),
        broker_socket_path: dir.path().join("unused.sock"),
        expected_broker_uid: None,
        api_base_url: base_url,
        gh_bin: None,
        uid_map,
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: false,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let runner = Arc::new(FakeGhRunner(
        |args: &[String], stdin, token: &SecretString| {
            assert_eq!(
                args,
                ["pr", "edit", "5", "--body-file=-", "--repo", BOUND_REPO]
            );
            assert_eq!(stdin, [0, 0x80, 0xff]);
            assert_eq!(token.expose_secret(), GH_TEST_TOKEN);
            let output = [
                b"\x00\xff ".as_slice(),
                GH_TEST_TOKEN.as_bytes(),
                b" / ",
                UPSTREAM_TOKEN.as_bytes(),
            ]
            .concat();
            GhOutput {
                exit_code: 37,
                stdout: output.clone(),
                stderr: output,
            }
        },
    ));
    let service = Arc::new(
        RelayService::new(
            config,
            Some(secret.clone()),
            broker,
            FixedClock::arc(BASE_TS),
        )
        .unwrap()
        .with_gh_runner(runner),
    );
    let server = RelayServer::bind_os(&socket_path, service, 0o600).unwrap();
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move { server.serve(rx).await });

    let mut stream = UnixStream::connect(&socket_path).await.unwrap();
    let mut fr = FrameReader::new();
    let gql_params = json!({ "capability": capability, "repo": BOUND_REPO, "query": REPO_QUERY });
    let gh_params = json!({
        "capability": capability,
        "argv": ["pr", "edit", "5", "--body-file", "-"],
        "stdin_b64": "AID/",
    });
    for (op, params) in [
        ("relay.ping", Value::Null),
        ("relay.graphql", gql_params),
        ("relay.gh", gh_params.clone()),
    ] {
        let version_id = Uuid::new_v4();
        let extra_id = Uuid::new_v4();
        for (id, payload, expected_code) in [
            (
                version_id,
                json!({ "v": 2, "id": version_id, "op": op, "params": params }),
                ERR_UNSUPPORTED_VERSION,
            ),
            (
                extra_id,
                json!({ "v": 1, "id": extra_id, "op": op, "params": params, "extra": 1 }),
                ERR_INVALID_REQUEST,
            ),
        ] {
            write_frame(
                &mut stream,
                &serde_json::to_vec(&payload).unwrap(),
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .unwrap();
            let resp: RpcResponse = fr
                .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(resp.id, id);
            assert_eq!(resp.error().unwrap().code, expected_code, "{op}");
        }
    }
    for op in ["relay.rest", "relay.git"] {
        let resp = rpc_call_on(
            &mut stream,
            &mut fr,
            op,
            Value::Null,
            MAX_CONTROL_FRAME_BYTES,
        )
        .await;
        assert_eq!(resp.error().unwrap().code, ERR_UNKNOWN_OP, "{op}");
    }
    let resp = rpc_call_on(
        &mut stream,
        &mut fr,
        "relay.ping",
        Value::Null,
        MAX_CONTROL_FRAME_BYTES,
    )
    .await;
    assert_eq!(resp.result().unwrap()["account"], "primary");

    let (routed, _) = mint_cap(
        &secret,
        CapabilityAudience::Relay,
        (claims.issue, claims.attempt_id),
        LaneAccount::Routed,
        claims.exp_unix,
    );
    for (field, value, code) in [
        ("capability", json!("invalid"), ERR_UNAUTHORIZED_CAPABILITY),
        ("capability", json!(routed), ERR_UNAUTHORIZED_CAPABILITY),
        ("repo", json!("acme/another"), ERR_UNAUTHORIZED_CAPABILITY),
        ("issue", json!(2), ERR_UNAUTHORIZED_CAPABILITY),
        (
            "attempt_id",
            json!(Uuid::new_v4()),
            ERR_UNAUTHORIZED_CAPABILITY,
        ),
        ("stdin_b64", json!("invalid!"), ERR_INVALID_PARAMS),
        (
            "stdin_b64",
            json!(BASE64_STD.encode(vec![0; foreman_protocol::relay::MAX_GH_STDIN_BYTES + 1])),
            ERR_PAYLOAD_TOO_LARGE,
        ),
    ] {
        let mut params = gh_params.clone();
        params[field] = value;
        let resp = rpc_call_on(
            &mut stream,
            &mut fr,
            "relay.gh",
            params,
            MAX_CONTROL_FRAME_BYTES,
        )
        .await;
        assert_eq!(resp.error().unwrap().code, code, "{field}");
    }
    assert_eq!(broker_ref.token_fetch_count(), 0);

    for binding in [
        None,
        Some(("attempt_id", json!(claims.attempt_id))),
        Some(("issue", json!(claims.issue))),
    ] {
        let mut params = gh_params.clone();
        if let Some((field, value)) = binding {
            params[field] = value;
        }
        let resp = rpc_call_on(
            &mut stream,
            &mut fr,
            "relay.gh",
            params,
            MAX_CONTROL_FRAME_BYTES,
        )
        .await;
        let result = resp.result().unwrap();
        assert_eq!(result["exit_code"], 37);
        for field in ["stdout_b64", "stderr_b64"] {
            assert_eq!(
                BASE64_STD.decode(result[field].as_str().unwrap()).unwrap(),
                b"\x00\xff [REDACTED] / [REDACTED]"
            );
        }
    }

    let _ = tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn create_ref_only_for_the_authoritative_repository_node_id() {
    let harness = TestRelayHarness::start().await;
    let capability = harness.mint_primary(123);
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {UPSTREAM_TOKEN}")))
        .and(body_partial_json(json!({
            "operationName": "RelayRepositoryId",
            "variables": { "owner": "vulcancodehq", "name": "foreman" },
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"repository": {"id": "R_bound"}}
        })))
        .expect(1)
        .mount(&harness.mock_github)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({
            "query": CREATE_REF_QUERY,
            "variables": {"input": {"repositoryId": "R_bound"}},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"createRef": {"ref": {"name": "refs/heads/feat/123-update"}}}
        })))
        .expect(1)
        .mount(&harness.mock_github)
        .await;

    for (repo_id, expected) in [("R_other", false), ("R_bound", true), ("R_other", false)] {
        let response = harness.graphql(&capability, CREATE_REF_QUERY, json!({"input": {
            "name": "refs/heads/feat/123-update", "oid": "a".repeat(40), "repositoryId": repo_id,
        }})).await;
        if expected {
            assert_eq!(
                response.result().unwrap()["body"]["data"]["createRef"]["ref"]["name"],
                "refs/heads/feat/123-update"
            );
        } else {
            assert_eq!(response.error().unwrap().code, ERR_DISALLOWED_OPERATION);
        }
    }
    harness.stop().await;
}

#[tokio::test]
async fn relay_gh_isolates_the_configured_process_and_scrubs_both_streams() {
    const AMBIENT: &str = "FOREMAN_TEST_RELAY_GH_AMBIENT_SECRET";
    if std::env::var_os(AMBIENT).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "relay_isolation::relay_gh_isolates_the_configured_process_and_scrubs_both_streams",
            ])
            .env(AMBIENT, "fixture-ambient-token")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }

    let dir = TempDir::new().unwrap();
    let gh_bin = dir.path().join("gh");
    fs::write(
        &gh_bin,
        r#"#!/bin/sh
set -eu
test -z "${FOREMAN_TEST_RELAY_GH_AMBIENT_SECRET+x}"
test "$GH_TOKEN" = synthetic-installation-exact-token
test "$(pwd -P)" = /
test -d "$HOME"
case "$(ls -ld "$HOME")" in
    drwx------*) ;;
    *) exit 91 ;;
esac
test "$GH_CONFIG_DIR" = "$HOME/gh"
test ! -e "$GH_CONFIG_DIR"
printf 'stdout %s ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n' "$GH_TOKEN"
cat
printf 'stderr %s ghs_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n' "$GH_TOKEN" >&2
exit 37
"#,
    )
    .unwrap();
    fs::set_permissions(&gh_bin, fs::Permissions::from_mode(0o700)).unwrap();
    let config = RelayConfig {
        socket_path: dir.path().join("unused-relay.sock"),
        broker_socket_path: dir.path().join("unused-broker.sock"),
        expected_broker_uid: None,
        api_base_url: "https://api.github.com".parse().unwrap(),
        gh_bin: Some(gh_bin),
        uid_map: build_uid_map(),
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: false,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let secret = CapabilitySecret::new([0x42; CAPABILITY_SECRET_LEN]);
    let clock = FixedClock::arc(1_750_000_000);
    let (capability, _) = mint_cap(
        &secret,
        CapabilityAudience::Relay,
        (123, Uuid::new_v4()),
        LaneAccount::Primary,
        clock.now_unix() + 3600,
    );
    let broker = Arc::new(FakeBrokerClient::new(
        Uuid::new_v4(),
        secret.clone(),
        GH_TEST_TOKEN,
    ));
    let service = RelayService::new(config, Some(secret), broker, clock).unwrap();
    let response = service
        .handle_request(
            Some(PeerRole::LanePrimary),
            RpcRequest::new(
                "relay.gh",
                json!({
                    "capability": capability,
                    "argv": ["pr", "edit", "5", "--body-file", "-", "--help"],
                    "stdin_b64": BASE64_STD.encode(b"\x00\xff body\n"),
                }),
            ),
        )
        .await;
    let result = response.result().unwrap();
    assert_eq!(result["exit_code"], 37);
    assert_eq!(
        BASE64_STD
            .decode(result["stdout_b64"].as_str().unwrap())
            .unwrap(),
        b"stdout [REDACTED] [REDACTED]\n\x00\xff body\n"
    );
    assert_eq!(
        BASE64_STD
            .decode(result["stderr_b64"].as_str().unwrap())
            .unwrap(),
        b"stderr [REDACTED] [REDACTED]\n"
    );
}

#[tokio::test]
async fn gh_ready_only_marks_the_pull_request_for_the_bound_issue() {
    let harness = TestRelayHarness::start().await;
    let runner = Arc::new(FakeGhRunner(|args: &[String], _, _: &SecretString| {
        if args[1] == "ready" {
            assert_eq!(args, ["pr", "ready", "5", "--repo", BOUND_REPO]);
            return GhOutput {
                exit_code: 0,
                stdout: b"ready".to_vec(),
                stderr: Vec::new(),
            };
        }
        let selector = args[2].as_str();
        assert_eq!(
            args,
            [
                "pr",
                "view",
                selector,
                "--repo",
                BOUND_REPO,
                "--json",
                "number,headRefName,isCrossRepository"
            ]
        );
        let (branch, cross_repo) = match selector {
            "feat/123-update" => ("feat/123-update", false),
            "6" => ("feat/999-other", false),
            "7" => ("feat/123-update", true),
            "8" => {
                return GhOutput {
                    exit_code: 1,
                    stdout: Vec::new(),
                    stderr: b"lookup failed".to_vec(),
                };
            }
            other => panic!("unexpected lookup for {other}"),
        };
        GhOutput {
            exit_code: 0,
            stdout: serde_json::to_vec(&json!({
                "number": 5, "headRefName": branch, "isCrossRepository": cross_repo,
            }))
            .unwrap(),
            stderr: Vec::new(),
        }
    }));
    let service = RelayService::new(
        harness.service.config().clone(),
        Some(harness.secret.clone()),
        harness.broker.clone(),
        harness.clock.clone(),
    )
    .unwrap()
    .with_gh_runner(runner);
    service.sync_from_broker().await.unwrap();
    for (issue, selector, expected) in [
        (123, "feat/123-update", true),
        (123, "6", false),
        (123, "7", false),
        (123, "8", false),
        (0, "9", false),
    ] {
        let (capability, _) = mint_cap(
            &harness.secret,
            CapabilityAudience::Relay,
            (issue, Uuid::new_v4()),
            LaneAccount::Routed,
            harness.clock.now_unix() + 3600,
        );
        let response = service
            .handle_request(
                Some(PeerRole::LaneRouted),
                RpcRequest::new(
                    "relay.gh",
                    json!({"capability": capability, "argv": ["pr", "ready", selector]}),
                ),
            )
            .await;
        if expected {
            assert_eq!(response.result().unwrap()["exit_code"], 0);
        } else {
            assert_eq!(
                response.error().unwrap().code,
                ERR_DISALLOWED_OPERATION,
                "selector={selector}"
            );
        }
    }
    harness.stop().await;
}

#[tokio::test]
async fn enforces_relay_connection_caps_and_stalled_partial_frame_timeout() {
    use tokio::io::AsyncWriteExt;

    let harness = TestRelayHarness::start_with(
        RelayServerLimits {
            max_connections: 2,
            max_connections_per_uid: 1,
            frame_read_timeout: Duration::from_millis(50),
            ..RelayServerLimits::default()
        },
        false,
    )
    .await;

    harness.auth.set_uid(UID_LANE_PRIMARY);
    let mut stalled = {
        let stalled_accepted = harness.auth.notified();
        tokio::pin!(stalled_accepted);
        stalled_accepted.as_mut().enable();
        let s = UnixStream::connect(&harness.socket_path).await.unwrap();
        stalled_accepted.await;
        s
    };
    stalled.write_all(&[0x00, 0x00]).await.unwrap();
    stalled.flush().await.unwrap();

    let routed_resp = harness
        .call_as(UID_LANE_ROUTED, "relay.ping", Value::Null)
        .await;
    assert!(routed_resp.is_ok());
    assert_eq!(routed_resp.result().unwrap()["account"], json!("routed"));

    let mut stalled_reader = FrameReader::new();
    let stalled_res: Result<Option<RpcResponse>, _> = stalled_reader
        .read_json_frame(&mut stalled, MAX_CONTROL_FRAME_BYTES)
        .await;
    assert!(matches!(stalled_res, Ok(None) | Err(_)));
    drop(stalled);

    let recovered_resp = harness
        .call_as(UID_LANE_PRIMARY, "relay.ping", Value::Null)
        .await;
    assert!(recovered_resp.is_ok());
    assert_eq!(
        recovered_resp.result().unwrap()["account"],
        json!("primary")
    );

    harness.stop().await;
}

#[tokio::test]
async fn syncs_7500_active_revocations_across_paginated_256kib_broker_frames() {
    const BROKER_FRAME_CAP: usize = 256 * 1024;
    let dir = TempDir::new().unwrap();
    let (broker_sock, relay_sock) = (
        dir.path().join("paginated-broker.sock"),
        dir.path().join("paginated-relay.sock"),
    );
    let (gen_1, gen_2) = (Uuid::new_v4(), Uuid::new_v4());
    let secret_2 = CapabilitySecret::new([0x88; CAPABILITY_SECRET_LEN]);
    let mut revoked_ids: Vec<Uuid> = (0..7500).map(|_| Uuid::new_v4()).collect();
    revoked_ids.sort_unstable();
    let samples = [revoked_ids[0], revoked_ids[3750], revoked_ids[7499]];

    let state = Arc::new(RwLock::new(MockBrokerState {
        generation: gen_1,
        secret: secret_2.clone(),
        revoked: revoked_ids,
        rotate_on_first_page: Some(gen_2),
        page_calls: AtomicUsize::new(0),
    }));
    let (b_stop_tx, broker_task) = spawn_mock_broker_unix(&broker_sock, state, BROKER_FRAME_CAP);

    let mock_github = MockServer::start().await;
    let base_url = Url::parse(&mock_github.uri()).unwrap();
    let clock = Arc::new(AtomicClock::new(1_750_000_000));
    let config = RelayConfig {
        socket_path: relay_sock,
        broker_socket_path: broker_sock.clone(),
        expected_broker_uid: None,
        api_base_url: base_url,
        gh_bin: None,
        uid_map: build_uid_map(),
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: false,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let service = RelayService::new(
        config,
        None,
        Arc::new(UnixBrokerClient::new(&broker_sock)),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(service.sync_from_broker().await.unwrap(), gen_2);

    for revoked_id in samples {
        let claims = CapClaims {
            cap_id: revoked_id,
            aud: CapabilityAudience::Relay,
            repo: BOUND_REPO.to_owned(),
            issue: 1,
            attempt_id: Uuid::new_v4(),
            account: LaneAccount::Primary,
            exp_unix: clock.now_unix() + 3600,
            workflow_grants: Vec::new(),
        };
        let tok = sign_capability(&secret_2, &claims).unwrap();
        let resp = service
            .handle_request(
                Some(PeerRole::LanePrimary),
                RpcRequest::new(
                    "relay.graphql",
                    json!({ "capability": tok, "repo": BOUND_REPO, "query": REPO_QUERY }),
                ),
            )
            .await;
        assert_eq!(resp.error().unwrap().code, ERR_CAPABILITY_REVOKED);
    }

    let _ = b_stop_tx.send(true);
    let _ = broker_task.await;
}

#[tokio::test]
async fn evicts_stalled_write_lane_client_and_releases_per_uid_slot() {
    let harness = TestRelayHarness::start_with(
        RelayServerLimits {
            max_connections: 2,
            max_connections_per_uid: 1,
            frame_read_timeout: Duration::from_secs(5),
            frame_write_timeout: Duration::from_millis(50),
            ..RelayServerLimits::default()
        },
        false,
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0x55u8; 4 * 1024 * 1024]))
        .expect(1)
        .mount(&harness.mock_github)
        .await;
    let cap = harness.mint_primary(160);

    let mut stalled = UnixStream::connect(&harness.socket_path).await.unwrap();
    let req = RpcRequest::new(
        "relay.graphql",
        json!({
            "capability": cap,
            "repo": BOUND_REPO,
            "query": REPO_QUERY,
        }),
    );
    write_json_frame(&mut stalled, &req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    let ping_frame = {
        let payload = serde_json::to_vec(&RpcRequest::new("relay.ping", Value::Null)).unwrap();
        let mut buf = (u32::try_from(payload.len()).unwrap())
            .to_be_bytes()
            .to_vec();
        buf.extend_from_slice(&payload);
        buf
    };
    {
        use tokio::io::AsyncWriteExt;
        while stalled.write_all(&ping_frame).await.is_ok() {}
    }
    drop(stalled);

    let ping = RpcRequest::new("relay.ping", Value::Null);
    let resp: RpcResponse = wait_until_async(Duration::from_secs(2), || async {
        let mut fresh = UnixStream::connect(&harness.socket_path).await.ok()?;
        write_json_frame(&mut fresh, &ping, MAX_CONTROL_FRAME_BYTES)
            .await
            .ok()?;
        FrameReader::new()
            .read_json_frame::<RpcResponse, _>(&mut fresh, MAX_CONTROL_FRAME_BYTES)
            .await
            .ok()?
    })
    .await
    .expect("timed out waiting for evicted relay per-uid slot release");
    assert!(resp.is_ok());

    harness.stop().await;
}

#[tokio::test]
async fn rejects_oversized_and_excessive_token_graphql_documents_before_upstream() {
    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(170);

    for (label, query) in [
        (
            "300 KiB query",
            format!(
                "query {{ repository(owner: \"vulcancodehq\", name: \"foreman\") {{ id }} }} # {}",
                "a".repeat(300 * 1024)
            ),
        ),
        ("token bomb", "(".repeat(10_000)),
    ] {
        let resp = harness
            .call_as(
                UID_LANE_PRIMARY,
                "relay.graphql",
                json!({ "capability": cap, "repo": BOUND_REPO, "query": query }),
            )
            .await;
        assert_eq!(resp.error().expect(label).code, ERR_PAYLOAD_TOO_LARGE);
    }

    assert_eq!(harness.broker.token_fetch_count(), 0);
    harness.stop().await;
}

#[tokio::test]
async fn bounds_graphql_upstream_and_serialized_response_size_while_keeping_socket_healthy() {
    let harness = TestRelayHarness::start_with(
        RelayServerLimits {
            max_graphql_response_bytes: 4096,
            max_response_frame_bytes: 4600,
            ..RelayServerLimits::default()
        },
        false,
    )
    .await;

    let cap = harness.mint_primary(180);
    let mut stream = UnixStream::connect(&harness.socket_path).await.unwrap();
    let mut reader = FrameReader::new();

    for (query, body) in [
        (REPO_QUERY, vec![b'x'; 4200]),
        (
            r#"query { repository(owner: "vulcancodehq", name: "foreman") { name } }"#,
            vec![0; 3500],
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(json!({ "query": query })))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(1)
            .mount(&harness.mock_github)
            .await;
        let resp = rpc_call_on(
            &mut stream,
            &mut reader,
            "relay.graphql",
            json!({ "capability": cap, "repo": BOUND_REPO, "query": query }),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await;
        assert_eq!(resp.error().unwrap().code, ERR_PAYLOAD_TOO_LARGE);
    }

    assert!(
        rpc_call_on(
            &mut stream,
            &mut reader,
            "relay.ping",
            Value::Null,
            MAX_CONTROL_FRAME_BYTES
        )
        .await
        .is_ok()
    );
    harness.stop().await;
}

#[tokio::test]
async fn encodes_3mib_nul_byte_graphql_response_without_6x_json_escape_overflow() {
    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(185);
    const NUL_BODY_LEN: usize = 3 * 1024 * 1024;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; NUL_BODY_LEN]))
        .mount(&harness.mock_github)
        .await;

    let resp = harness.graphql(&cap, REPO_QUERY, Value::Null).await;
    assert!(
        resp.is_ok(),
        "3 MiB NUL payload must succeed: {:?}",
        resp.error()
    );
    let decoded = BASE64_STD
        .decode(resp.result().unwrap()["body_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded.len(), NUL_BODY_LEN);
    assert!(decoded.iter().all(|&byte| byte == 0));
    harness.stop().await;
}

#[tokio::test]
async fn blocks_create_commit_on_branch_path_normalization_case_and_dot_git_bypasses() {
    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(190);
    let mutation = "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }";
    let mk_vars = |branch: &str, fc: Value| {
        json!({
            "input": {
                "branch": { "repositoryNameWithOwner": BOUND_REPO, "branchName": branch },
                "expectedHeadOid": "1111111111111111111111111111111111111111",
                "message": { "headline": "test" },
                "fileChanges": fc,
            }
        })
    };
    let bad_paths = [
        "",
        "/leading.txt",
        "trailing/",
        "/./.github/workflows/a.yml",
        ".GitHub/workflows/a.yml",
        ".github/WORKFLOWS/a.yml",
        ".github//workflows/a.yml",
        "a/../.github/workflows/a.yml",
        ".github\\workflows\\a.yml",
        "./.github/workflows/a.yml",
        ".git/config",
        ".GIT/hooks/pre-commit",
        "sub/.git/HEAD",
        "src/../secret.txt",
        "src/./foo.rs",
        "src//bar.rs",
        "bad\0name.txt",
        ".git./config",
        ".\u{200c}git/config",
        ".github./workflows/ci.yml",
        ".github /workflows/ci.yml",
        "\u{FF0E}git/config",
    ];
    for bad in bad_paths {
        for (field, entry) in [
            ("additions", json!({ "path": bad, "contents": "YWJj" })),
            ("deletions", json!({ "path": bad })),
        ] {
            let resp = harness
                .graphql(
                    &cap,
                    mutation,
                    mk_vars("feat/190-test-branch", json!({ field: [entry] })),
                )
                .await;
            assert_eq!(resp.error().expect(bad).code, ERR_DISALLOWED_OPERATION);
        }
    }
    for bad_fc in [json!("string"), json!([]), json!(42)] {
        let resp = harness
            .graphql(&cap, mutation, mk_vars("feat/190-test-branch", bad_fc))
            .await;
        assert_eq!(resp.error().unwrap().code, ERR_DISALLOWED_OPERATION);
    }
    for bad_branch in [
        "refs/heads//main",
        "refs/heads/./main",
        "REFS/HEADS/main",
        "HEAD",
        "head",
        "/main",
        "main/",
        " main",
        "refs/tags/v1",
        "issue-190-foo",
        "feat/99-wrong-issue",
        "refs/heads/feat/99-wrong-issue",
        "Feat/190-upper",
    ] {
        let resp = harness
            .graphql(
                &cap,
                mutation,
                mk_vars(
                    bad_branch,
                    json!({ "additions": [{ "path": "src/ok.rs", "contents": "YWJj" }] }),
                ),
            )
            .await;
        assert_eq!(
            resp.error().expect(bad_branch).code,
            ERR_DISALLOWED_OPERATION
        );
    }

    let validated_mut = foreman_relayd::allowlist::validate_graphql_request(
        BOUND_REPO,
        190,
        "fragment CommitFields on Commit { oid } mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { ...CommitFields } } }",
        Some(&mk_vars("feat/190-ok", json!({ "additions": [{ "path": "src/ok.rs", "contents": "YWJj" }] }))),
        &default_protected_branches(),
    )
    .expect("leading fragment + valid mutation must validate");
    assert!(validated_mut.is_mutation);
    assert_eq!(harness.broker.token_fetch_count(), 0);
    harness.stop().await;
}

#[tokio::test]
async fn prunes_expired_revoked_caps_on_sync_and_revoke_and_paces_upstream_via_governor() {
    let harness = TestRelayHarness::start().await;
    let t0 = harness.clock.now_unix();
    harness
        .service
        .revoke_local_with_exp(Uuid::new_v4(), t0 + 30);
    harness
        .service
        .revoke_local_with_exp(Uuid::new_v4(), t0 + 3600);
    assert_eq!(harness.service.revoked_cache_len(), 2);

    harness.clock.set(t0 + 60);
    harness.service.sync_from_broker().await.unwrap();
    assert_eq!(harness.service.revoked_cache_len(), 1);

    let reset_ts = t0 + 3600;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "graphql")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4321")
                .insert_header("x-ratelimit-reset", format!("{reset_ts}"))
                .set_body_json(json!({ "number": 200 })),
        )
        .expect(1)
        .mount(&harness.mock_github)
        .await;

    let cap = harness.mint_primary(200);
    assert!(harness.graphql(&cap, REPO_QUERY, Value::Null).await.is_ok());
    let snap = harness
        .service
        .governor()
        .snapshot_for(&foreman_github::AuthScope::from_installation_id(7001));
    let graphql = &snap.buckets[&foreman_github::RateLimitBucket::Graphql];
    assert_eq!(
        (graphql.limit, graphql.remaining, graphql.requests_allowed),
        (Some(5000), Some(4321), 1)
    );
    harness.stop().await;
}

#[tokio::test]
async fn rejects_graphql_unicode_escape_parser_differentials_and_complexity_bombs() {
    use foreman_relayd::allowlist::{
        AllowlistError, ValidatedGraphqlRequest, validate_graphql_request,
    };

    let protected = default_protected_branches();

    for smuggled in [
        r#"query { repository(owner: "\u006fther", name: "foreman") { id } }"#,
        r#"query { repository(owner: "vulcancodehq", name: "\u006fther") { id } }"#,
        r#"query { repository(owner: "\u{6f}ther", name: "foreman") { id } }"#,
        r#"query { repository(owner: """other""", name: "foreman") { id } }"#,
    ] {
        assert_eq!(
            validate_graphql_request(BOUND_REPO, 190, smuggled, None, &protected),
            Err(AllowlistError::CrossRepoTarget),
            "escaped cross-repo GraphQL target must fail closed: {smuggled}"
        );
    }

    assert_eq!(
        validate_graphql_request(
            BOUND_REPO,
            190,
            r#"query { repository(owner: "\u0076ulcancodehq", name: "\u0066oreman") { id } }"#,
            None,
            &protected,
        ),
        Ok(ValidatedGraphqlRequest {
            auto_merge: None,
            is_mutation: false,
            create_ref_repo_id: None,
        }),
        "valid \\uXXXX escape matching bound repo must decode and succeed"
    );

    assert!(
        matches!(
            validate_graphql_request(
                BOUND_REPO,
                190,
                r#"query { repository(owner: "\uD800", name: "foreman") { id } }"#,
                None,
                &protected,
            ),
            Err(AllowlistError::DisallowedGraphql(_))
        ),
        "unpaired surrogate escape must be rejected fail-closed"
    );

    let pair_poll_vars = json!({ "owner": "vulcancodehq", "name": "foreman" });
    assert_eq!(
        validate_graphql_request(
            BOUND_REPO,
            190,
            "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { pullRequest(number: 1) { commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 10) { nodes { __typename ... on CheckRun { name } } } } } } } } } }",
            Some(&pair_poll_vars),
            &protected,
        ),
        Ok(ValidatedGraphqlRequest {
            auto_merge: None,
            is_mutation: false,
            create_ref_repo_id: None,
        }),
        "nested __typename and typed non-root inline fragment must remain permitted"
    );

    let commit_mut = "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }";
    for raw_vars in [
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":"\u002e\u0067\u0069\u0074/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":"\u002e\u0067\u0069\u0074hub/workflows/ci.yml","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":"git~1/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".git~1/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":"GI7EBA~1/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".git::$DATA/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".github::$DATA/workflows/ci.yml","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".\u00ADgit/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".g\u2060it/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".\u034Fgit/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[{"path":".g\uFE0Fit/config","contents":"eA=="}]}}}"#,
        r#"{"input":{"branch":{"id":"REF_victim","repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"}}}"#,
        r#"{"input":{"branch":{"repositoryNameWithOwner":"vulcancodehq/foreman","branchName":"feat/190-u"},"fileChanges":{"additions":[],"extra":[]}}}"#,
    ] {
        let parsed_vars: Value = serde_json::from_str(raw_vars).unwrap();
        assert!(
            matches!(
                validate_graphql_request(
                    BOUND_REPO,
                    190,
                    commit_mut,
                    Some(&parsed_vars),
                    &protected
                ),
                Err(AllowlistError::DisallowedGraphql(_))
            ),
            "disallowed createCommitOnBranch input must be rejected: {raw_vars}"
        );
    }
    let inline_commit_mut = r#"mutation { createCommitOnBranch(input: { branch: { repositoryNameWithOwner: "vulcancodehq/foreman", branchName: "feat/190-u" }, fileChanges: { additions: [{ path: "\u002e\u0067\u0069\u0074/config", contents: "eA==" }] } }) { commit { oid } } }"#;
    assert!(
        matches!(
            validate_graphql_request(BOUND_REPO, 190, inline_commit_mut, None, &protected),
            Err(AllowlistError::DisallowedGraphql(_))
        ),
        "inline GraphQL object literal for createCommitOnBranch must be rejected"
    );

    let structural_bypasses = [
        r#"query { ... on Query { viewer { login } } }"#,
        r#"fragment R on Query { viewer { login } } query { ...R }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") { ... on Query { viewer { login } } } }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") { ... { id } } }"#,
        r#"query @foo { repository(owner: "vulcancodehq", name: "foreman") { id } }"#,
        r#"query($o: String @foo) { repository(owner: $o, name: "foreman") { id } }"#,
        r#"query($o: String = "victim") { repository(owner: $o, name: "foreman") { id } }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") @include(if: true) { id } }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") { id @skip(if: false) } }"#,
        r#"query { r: repository(owner: "vulcancodehq", name: "foreman") { id } }"#,
        r#"query { __schema { types { name } } }"#,
        r#"query { __typename }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") { __schema { types { name } } } }"#,
        r#"query { repository(owner: "vulcancodehq", name: "foreman") { __type(name: "Repository") { name } } }"#,
        r#"subscription { repository(owner: "vulcancodehq", name: "foreman") { id } }"#,
    ];
    for query in structural_bypasses {
        assert!(
            matches!(
                validate_graphql_request(BOUND_REPO, 190, query, Some(&pair_poll_vars), &protected),
                Err(AllowlistError::DisallowedGraphql(_))
            ),
            "structural GraphQL bypass must be rejected fail-closed: {query}"
        );
    }

    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(201);

    let wire_cases = [
        (
            "unicode_smuggle",
            json!({ "capability": cap, "repo": BOUND_REPO, "query": r#"query { repository(owner: "\u006fther", name: "foreman") { id } }"# }),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "deep_recursion",
            json!({
                "capability": cap, "repo": BOUND_REPO,
                "query": format!(r#"query {{ repository(owner: "vulcancodehq", name: "foreman") {{ {} id {} }} }}"#, "a { ".repeat(45), " }".repeat(45)),
            }),
            ERR_PAYLOAD_TOO_LARGE,
        ),
        (
            "wide_tokens",
            json!({
                "capability": cap, "repo": BOUND_REPO,
                "query": format!(r#"query {{ repository(owner: "vulcancodehq", name: "foreman") {{ {} }} }}"#, "id ".repeat(4_500)),
            }),
            ERR_PAYLOAD_TOO_LARGE,
        ),
    ];
    for (name, params, expected_code) in wire_cases {
        let resp = harness
            .call_as(UID_LANE_PRIMARY, "relay.graphql", params)
            .await;
        assert_eq!(resp.error().expect(name).code, expected_code, "case {name}");
    }

    assert_eq!(harness.broker.token_fetch_count(), 0);
    harness.stop().await;
}

#[tokio::test]
async fn redacts_percent_encoded_tokens_and_basic_b64_in_graphql_headers_and_bodies() {
    use foreman_protocol::percent_encode_rfc3986;
    use foreman_relayd::proxy::{scrub_bytes, scrub_text};

    let lower_pct = |encoded: &str| -> String {
        let bytes = encoded.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                out.push(b'%');
                out.push(bytes[i + 1].to_ascii_lowercase());
                out.push(bytes[i + 2].to_ascii_lowercase());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    };

    let tricky_tok = SecretString::from("tok+Ab/Cd=XyZ012345".to_owned());
    let raw_upper = percent_encode_rfc3986("tok+Ab/Cd=XyZ012345");
    let raw_lower = lower_pct(&raw_upper);
    assert_ne!(raw_upper, raw_lower);
    let basic_b64 = BASE64_STD.encode("x-access-token:tok+Ab/Cd=XyZ012345");
    let b64_upper = percent_encode_rfc3986(&basic_b64);
    let b64_lower = lower_pct(&b64_upper);
    assert_ne!(b64_upper, b64_lower);

    let payload = format!("a={raw_upper} b={raw_lower} c={b64_upper} d={b64_lower}");
    let scrubbed = scrub_text(&payload, &tricky_tok);
    for secret_form in [&raw_upper, &raw_lower, &basic_b64, &b64_upper, &b64_lower] {
        assert!(
            !scrubbed.contains(secret_form),
            "scrub_text leaked {secret_form} in {scrubbed:?}"
        );
    }
    assert_eq!(
        scrubbed,
        "a=[REDACTED] b=[REDACTED] c=[REDACTED] d=[REDACTED]"
    );
    assert_eq!(
        scrub_bytes(payload.as_bytes(), &tricky_tok),
        scrubbed.as_bytes()
    );

    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(202);

    let upstream_basic_b64 = BASE64_STD.encode(format!("x-access-token:{UPSTREAM_TOKEN}"));
    let upstream_b64_upper = percent_encode_rfc3986(&upstream_basic_b64);
    let upstream_b64_lower = lower_pct(&upstream_b64_upper);
    assert!(upstream_b64_upper.contains("%3D") && upstream_b64_lower.contains("%3d"));

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-leak-upper", upstream_b64_upper.as_str())
                .insert_header("x-leak-lower", upstream_b64_lower.as_str())
                .set_body_json(json!({ "upper": upstream_b64_upper, "lower": upstream_b64_lower })),
        )
        .expect(1)
        .mount(&harness.mock_github)
        .await;

    let response = harness.graphql(&cap, REPO_QUERY, Value::Null).await;
    let value = response.result().expect("GraphQL proxy must succeed");
    assert_eq!(
        (
            &value["headers"]["x-leak-upper"],
            &value["headers"]["x-leak-lower"],
            &value["body"]["upper"],
            &value["body"]["lower"],
        ),
        (
            &json!("[REDACTED]"),
            &json!("[REDACTED]"),
            &json!("[REDACTED]"),
            &json!("[REDACTED]")
        )
    );

    harness.stop().await;
}

#[tokio::test]
async fn graphql_secondary_rate_limit_redacts_token_and_updates_governor() {
    let harness = TestRelayHarness::start().await;
    let cap = harness.mint_primary(203);
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(403).set_body_string(format!(
            "You have exceeded a secondary rate limit (echo {UPSTREAM_TOKEN})"
        )))
        .expect(1)
        .mount(&harness.mock_github)
        .await;

    let response = harness.graphql(&cap, REPO_QUERY, Value::Null).await;
    let value = response.result().unwrap();
    assert_eq!(value["status"], 403);
    assert_eq!(
        value["body_text"],
        "You have exceeded a secondary rate limit (echo [REDACTED])"
    );
    let snapshot = harness
        .service
        .governor()
        .snapshot_for(&foreman_github::AuthScope::from_installation_id(7001));
    assert!(
        snapshot.buckets[&foreman_github::RateLimitBucket::Graphql]
            .secondary_retry_until
            .is_some()
    );
    harness.stop().await;
}

#[tokio::test]
async fn relay_policy_reports_enabled_workflow_paths_beside_pr_only() {
    let file = json!({ "enabled": true, "repos": { BOUND_REPO: {
        "allow_tier1": [".github/workflows/ci.yml"],
        "allow_tier2": [".github/workflows/release.yml"],
        "allowed_hosted_runners": ["ubuntu-24.04"],
    } } });
    let workflows =
        RelayWorkflowsConfig::from_file_config(serde_json::from_value(file).unwrap()).unwrap();
    let limits = (RelayServerLimits::default(), true);
    let harness =
        TestRelayHarness::start_configured(limits, workflows, |service| service.with_pr_only(true))
            .await;
    let policy = harness
        .call_as(UID_FOUNDER, RELAY_POLICY_OP, Value::Null)
        .await;
    assert_eq!(
        policy.result().unwrap(),
        &json!({
            "policy_version": RELAY_POLICY_VERSION,
            "pr_only": true,
            "workflows": { BOUND_REPO: {
                "allow_tier1": [".github/workflows/ci.yml"],
                "allow_tier2": [".github/workflows/release.yml"],
                "deny": [],
            } },
        })
    );
    harness.stop().await;
}

const CI_BASE: &str = "on: workflow_dispatch
jobs:
  test:
    runs-on: ubuntu-24.04
    steps:
      - run: true
";
const WORKFLOW_CAP: Uuid = Uuid::from_u128(6);
const LANE_TIP: &str = "1111111111111111111111111111111111111111";
const DEFAULT_TIP: &str = "2222222222222222222222222222222222222222";
const WORKFLOW_COMMIT: &str = "3333333333333333333333333333333333333333";

fn workflow_path(name: &str) -> String {
    format!(".github/workflows/{name}.yml")
}

fn workflow_upstream(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let variables = &body["variables"];
    let mutation = body["operationName"] == "RelayWorkflowCommit";
    let token = if mutation {
        WORKFLOW_TOKEN
    } else {
        UPSTREAM_TOKEN
    };
    assert_eq!(request.headers["authorization"], format!("Bearer {token}"));
    let reply = if mutation {
        if variables["input"]["branch"]["branchName"] == "feat/190-fails" {
            json!({ "errors": [{ "message": format!("denied for {WORKFLOW_TOKEN}") }] })
        } else {
            let url = format!("https://github.com/c?t={WORKFLOW_TOKEN}");
            let commit = json!({ "oid": WORKFLOW_COMMIT, "url": url });
            json!({ "data": { "createCommitOnBranch": { "commit": commit } } })
        }
    } else {
        let mut target = json!({ "oid": DEFAULT_TIP });
        let mut errors = Vec::new();
        for index in 0.. {
            let Some(path) = variables[format!("p{index}")].as_str() else {
                break;
            };
            let blob = json!({ "text": CI_BASE, "isTruncated": false, "byteSize": CI_BASE.len() });
            let alias = format!("f{index}");
            target[&alias] = match path {
                ".github/workflows/absent.yml" => {
                    let path = ["repository", "defaultBranchRef", "target", &alias];
                    errors.push(json!({ "type": "NOT_FOUND", "path": path }));
                    Value::Null
                }
                ".github/workflows/link.yml" => json!({ "mode": 0o120_000, "object": blob }),
                _ => json!({ "mode": 0o100_644, "object": blob }),
            };
        }
        let branch = match variables["branch"].as_str().unwrap() {
            "refs/heads/feat/190-array" => {
                return ResponseTemplate::new(200).set_body_json(json!([]));
            }
            "refs/heads/feat/190-forbidden" => {
                errors.push(json!({ "type": "FORBIDDEN", "path": ["repository", "branch"] }));
                Value::Null
            }
            "refs/heads/feat/190-missing" => Value::Null,
            "refs/heads/feat/190-moved" => json!({ "target": { "oid": DEFAULT_TIP } }),
            _ => json!({ "target": { "oid": LANE_TIP } }),
        };
        let default = json!({ "name": "main", "target": target });
        let repository = json!({ "branch": branch, "defaultBranchRef": default });
        let mut reply = json!({ "data": { "repository": repository } });
        if !errors.is_empty() {
            reply["errors"] = json!(errors);
        }
        reply
    };
    ResponseTemplate::new(200).set_body_json(reply)
}

async fn workflow_harness(enabled: bool, pr_only: bool) -> (TestRelayHarness, Value) {
    let tier1 = ["absent", "ci", "denied", "link"].map(workflow_path);
    let file = json!({ "enabled": enabled, "repos": { BOUND_REPO: {
        "allow_tier1": tier1,
        "allow_tier2": [workflow_path("release")],
        "deny": [workflow_path("denied")],
        "allowed_hosted_runners": ["ubuntu-24.04"],
    } } });
    let workflows =
        RelayWorkflowsConfig::from_file_config(serde_json::from_value(file).unwrap()).unwrap();
    let limits = (RelayServerLimits::default(), true);
    let harness = TestRelayHarness::start_configured(limits, workflows, |service| {
        service.with_pr_only(pr_only)
    })
    .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(workflow_upstream)
        .mount(&harness.mock_github)
        .await;
    let grants = ["*", "absent", "ci", "denied", "link", "release"].map(|name| WorkflowFileGrant {
        path: workflow_path(name),
        tier: match name {
            "release" => WorkflowTier::Tier2PrOnly,
            _ => WorkflowTier::Tier1SafeCi,
        },
    });
    let claims = CapClaims {
        cap_id: WORKFLOW_CAP,
        aud: CapabilityAudience::Relay,
        repo: BOUND_REPO.to_owned(),
        issue: 190,
        attempt_id: Uuid::from_u128(7),
        account: LaneAccount::Primary,
        exp_unix: harness.clock.now_unix() + 3600,
        workflow_grants: grants.to_vec(),
    };
    let params = json!({
        "capability": sign_capability(&harness.secret, &claims).unwrap(),
        "repo": BOUND_REPO,
        "issue": 190,
        "attempt_id": claims.attempt_id,
        "branch": "feat/190-ci",
        "expected_head_oid": LANE_TIP,
        "message": "ci: change\n\nBody",
        "additions": [workflow_file(&workflow_path("ci"), "true && ls")],
    });
    (harness, params)
}

fn workflow_file(path: &str, command: &str) -> Value {
    let contents = CI_BASE.replace("run: true", &format!("run: {command}"));
    json!({ "path": path, "contents_b64": BASE64_STD.encode(contents) })
}

#[tokio::test]
async fn workflow_commit_refuses_everything_unproven_before_the_workflow_token() {
    let file = |name: &str| workflow_file(&workflow_path(name), "ls");
    let encoded = |bytes: &[u8]| json!([{ "path": workflow_path("ci"), "contents_b64": BASE64_STD.encode(bytes) }]);
    let (harness, valid) = workflow_harness(true, false).await;
    for (field, value, code) in [
        ("branch", json!("pr-pictures"), ERR_DISALLOWED_OPERATION),
        ("branch", json!("main"), ERR_DISALLOWED_OPERATION),
        ("branch", json!("feat/99-other"), ERR_DISALLOWED_OPERATION),
        (
            "branch",
            json!("refs/heads/feat/190-ci"),
            ERR_DISALLOWED_OPERATION,
        ),
        ("branch", json!("feat/190-moved"), ERR_DISALLOWED_OPERATION),
        ("branch", json!("feat/190-missing"), ERR_BRANCH_NOT_FOUND),
        ("branch", json!("feat/190-array"), ERR_UPSTREAM_ERROR),
        ("branch", json!("feat/190-forbidden"), ERR_UPSTREAM_ERROR),
        ("repo", json!("other/repo"), ERR_UNAUTHORIZED_CAPABILITY),
        ("issue", json!(191), ERR_UNAUTHORIZED_CAPABILITY),
        (
            "attempt_id",
            json!(Uuid::from_u128(8)),
            ERR_UNAUTHORIZED_CAPABILITY,
        ),
        ("expected_head_oid", json!("abc123"), ERR_INVALID_PARAMS),
        ("message", json!("\n\nBody"), ERR_INVALID_PARAMS),
        (
            "message",
            json!("x".repeat(64 * 1024 + 1)),
            ERR_INVALID_PARAMS,
        ),
        ("deletions", json!([]), ERR_INVALID_PARAMS),
        ("additions", json!([]), ERR_INVALID_PARAMS),
        ("additions", json!(vec![file("ci"); 17]), ERR_INVALID_PARAMS),
        (
            "additions",
            json!([file("ci"), file("ci")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([file("ci"), file("other")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([file("ci"), file("denied")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([file("ci"), file("release")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([file("absent")]),
            ERR_DISALLOWED_OPERATION,
        ),
        ("additions", json!([file("link")]), ERR_DISALLOWED_OPERATION),
        ("additions", json!([file("*")]), ERR_DISALLOWED_OPERATION),
        (
            "additions",
            json!([file("../workflows/ci")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([workflow_file(".GITHUB/WORKFLOWS/ci.yml", "ls")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([workflow_file("src/lib.rs", "ls")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([workflow_file(&workflow_path("ci"), "echo ${{ secrets.A }}")]),
            ERR_DISALLOWED_OPERATION,
        ),
        (
            "additions",
            json!([{ "path": workflow_path("ci"), "contents_b64": "%%" }]),
            ERR_INVALID_PARAMS,
        ),
        (
            "additions",
            encoded(&vec![b'#'; 131_073]),
            ERR_PAYLOAD_TOO_LARGE,
        ),
        (
            "additions",
            encoded(&vec![b'#'; 131_075]),
            ERR_PAYLOAD_TOO_LARGE,
        ),
    ] {
        let mut params = valid.clone();
        params[field] = value;
        let response = harness
            .call_as(UID_LANE_PRIMARY, RELAY_WORKFLOW_COMMIT_OP, params)
            .await;
        let error = response.error().unwrap_or_else(|| panic!("{field} {code}"));
        assert_eq!(error.code, code, "{field}: {}", error.message);
    }
    let mut unsafe_on_missing = valid.clone();
    unsafe_on_missing["branch"] = json!("feat/190-missing");
    unsafe_on_missing["additions"] = encoded(b"on: pull_request");
    let graphql = json!({
        "capability": valid["capability"],
        "repo": BOUND_REPO,
        "query": "mutation Commit($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
        "variables": { "input": {
            "branch": { "repositoryNameWithOwner": BOUND_REPO, "branchName": "feat/190-ci" },
            "message": { "headline": "ci: change" },
            "expectedHeadOid": LANE_TIP,
            "fileChanges": { "additions": [{ "path": workflow_path("ci"), "contents": "eA==" }] },
        } },
    });
    for (uid, op, params, code) in [
        (UID_FOUNDER, RELAY_WORKFLOW_COMMIT_OP, &valid, ERR_FORBIDDEN),
        (
            UID_LANE_ROUTED,
            RELAY_WORKFLOW_COMMIT_OP,
            &valid,
            ERR_UNAUTHORIZED_CAPABILITY,
        ),
        (
            UID_LANE_PRIMARY,
            RELAY_WORKFLOW_COMMIT_OP,
            &unsafe_on_missing,
            ERR_DISALLOWED_OPERATION,
        ),
        (
            UID_LANE_PRIMARY,
            "relay.graphql",
            &graphql,
            ERR_DISALLOWED_OPERATION,
        ),
    ] {
        let response = harness.call_as(uid, op, params.clone()).await;
        assert_eq!(response.error().unwrap().code, code);
    }
    harness.broker.revoke(WORKFLOW_CAP);
    let revoked = harness
        .call_as(UID_LANE_PRIMARY, RELAY_WORKFLOW_COMMIT_OP, valid)
        .await;
    assert_eq!(revoked.error().unwrap().code, ERR_CAPABILITY_REVOKED);
    assert_eq!(
        harness.broker.workflow_token_fetches.load(Ordering::SeqCst),
        0
    );
    harness.stop().await;

    let (disabled, params) = workflow_harness(false, true).await;
    let response = disabled
        .call_as(UID_LANE_PRIMARY, RELAY_WORKFLOW_COMMIT_OP, params)
        .await;
    assert_eq!(response.error().unwrap().code, ERR_DISALLOWED_OPERATION);
    assert_eq!(disabled.broker.token_fetch_count(), 0);
    disabled.stop().await;
}

#[tokio::test]
async fn workflow_commit_publishes_accepted_files_with_only_the_workflow_token() {
    for (pr_only, name, tier) in [
        (false, "ci", "tier1_safe_ci"),
        (true, "ci", "tier1_safe_ci"),
        (true, "release", "tier2_pr_only"),
    ] {
        let (harness, mut params) = workflow_harness(true, pr_only).await;
        let file = workflow_file(&workflow_path(name), "ls");
        params["additions"] = json!([file]);
        let response = harness
            .call_as(UID_LANE_PRIMARY, RELAY_WORKFLOW_COMMIT_OP, params.clone())
            .await;
        let result = response.result().unwrap();
        assert_eq!(result["oid"], WORKFLOW_COMMIT);
        assert_eq!(result["tier"], tier);
        assert!(!result.to_string().contains(WORKFLOW_TOKEN), "{result}");

        let requests = harness.mock_github.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let mutation: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            mutation["variables"]["input"],
            json!({
                "branch": { "repositoryNameWithOwner": BOUND_REPO, "branchName": "feat/190-ci" },
                "message": { "headline": "ci: change", "body": "Body" },
                "expectedHeadOid": LANE_TIP,
                "fileChanges": { "additions": [
                    { "path": file["path"], "contents": file["contents_b64"] }
                ] },
            })
        );

        params["branch"] = json!("feat/190-fails");
        let refused = harness
            .call_as(UID_LANE_PRIMARY, RELAY_WORKFLOW_COMMIT_OP, params)
            .await;
        let error = refused.error().unwrap();
        assert_eq!(error.code, ERR_UPSTREAM_ERROR);
        assert!(!error.message.contains(WORKFLOW_TOKEN), "{}", error.message);
        harness.stop().await;
    }
}

const MOVED_TIP: &str = "4444444444444444444444444444444444444444";
const TIER1_PR: u64 = 1;

fn landing_upstream(request: &wiremock::Request) -> ResponseTemplate {
    let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let authorization = &request.headers["authorization"];
    let sources = |count: usize| vec![json!({ "filename": "src/lib.rs" }); count];
    if request.method.as_str() == "GET" {
        assert_eq!(authorization, &format!("Bearer {UPSTREAM_TOKEN}"));
        let number = request.url.path().split('/').nth(5).unwrap();
        let first = request.url.query().unwrap().ends_with("&page=1");
        return reply(match (number, first) {
            ("2" | "5" | "9", true) => json!(sources(100)),
            ("2", false) | ("4", _) => json!(sources(1)),
            ("5", false) => json!([{
                "filename": "moved.txt", "previous_filename": workflow_path("ci"),
            }]),
            ("8", _) => (0..17)
                .map(|index| json!({ "filename": workflow_path(&index.to_string()) }))
                .collect(),
            ("9", false) => json!({ "message": "unavailable" }),
            _ => json!([{ "filename": workflow_path("ci") }]),
        });
    }
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let variables = &body["variables"];
    if body["operationName"] == "RelayWorkflowLand" {
        assert_eq!(authorization, &format!("Bearer {WORKFLOW_TOKEN}"));
        if variables["input"]["pullRequestId"] == "PR_3" {
            let denied = json!([{ "message": format!("denied for {WORKFLOW_TOKEN}") }]);
            return reply(json!({ "errors": denied }));
        }
        let armed = json!({ "merged": false, "autoMergeRequest": { "enabledAt": "now" } });
        let merged = json!({ "merged": true, "autoMergeRequest": null });
        return reply(json!({ "data": {
            "enablePullRequestAutoMerge": { "pullRequest": armed },
            "mergePullRequest": { "pullRequest": merged },
        } }));
    }
    if body["operationName"].is_null() {
        let leak = authorization.to_str().unwrap();
        return reply(json!({ "data": {}, "errors": [{ "message": leak }] }));
    }
    assert_eq!(authorization, &format!("Bearer {UPSTREAM_TOKEN}"));
    if body["operationName"] == "RelayPullRequestById" {
        let id = variables["id"].as_str().unwrap();
        let (kind, number) = id.split_once('_').unwrap();
        let repository = match kind {
            "OTHER" => json!({ "nameWithOwner": "vulcancodehq/other" }),
            "BARE" => Value::Null,
            _ => json!({ "nameWithOwner": BOUND_REPO.to_uppercase() }),
        };
        let node = json!({
            "__typename": if kind == "I" { "Issue" } else { "PullRequest" },
            "number": number.parse::<u64>().ok(), "repository": repository,
        });
        return reply(json!({ "data": { "node": node } }));
    }
    if body["operationName"] == "RelayPullRequestByBranch" {
        let pull = |fork: bool| json!({ "number": TIER1_PR, "isCrossRepository": fork });
        let nodes = match variables["branch"].as_str().unwrap() {
            "feat/55-one" => json!([pull(false)]),
            "feat/55-zero" => json!([{ "number": 0, "isCrossRepository": false }]),
            "feat/55-fork" => json!([pull(true)]),
            "feat/55-two" => json!([pull(false), pull(false)]),
            _ => json!([]),
        };
        return reply(json!({ "data": { "repository": { "pullRequests": { "nodes": nodes } } } }));
    }
    let number = variables["number"].as_u64().unwrap();
    assert!(number > 0);
    let reads_files = !variables["head"].is_null();
    let file = |text: &str| {
        let object = json!({ "text": text, "isTruncated": false, "byteSize": text.len() });
        json!({ "mode": 0o100_644, "object": object })
    };
    let command = ["ls", "echo ${{ secrets.A }}"][usize::from(number == 11)];
    let changed = CI_BASE.replace("run: true", &format!("run: {command}"));
    let (mut head, mut errors) = (json!({ "oid": LANE_TIP, "f0": file(&changed) }), json!([]));
    let missing = |path: &[&str]| json!([{ "type": "NOT_FOUND", "path": path }]);
    if reads_files && number == 5 {
        head["f0"] = Value::Null;
        errors = missing(&["repository", "headCommit", "f0"]);
    } else if reads_files && number == 10 {
        head = Value::Null;
        errors = missing(&["repository", "headCommit"]);
    }
    let changed_files = match number {
        2 | 5 | 9 => 101,
        4 => 2,
        8 => 17,
        _ => 1,
    };
    let tip = |mover: u64, oid| match reads_files && number == mover {
        true => MOVED_TIP,
        false => oid,
    };
    reply(json!({ "errors": errors, "data": { "repository": {
        "pullRequest": {
            "id": format!("PR_{number}"), "headRefOid": tip(6, LANE_TIP),
            "baseRefName": if number == 7 { "release" } else { "main" },
            "baseRefOid": tip(12, WORKFLOW_COMMIT),
            "changedFiles": changed_files,
        },
        "defaultBranchRef": {
            "name": "main", "target": { "oid": tip(13, DEFAULT_TIP), "f0": file(CI_BASE) },
        },
        "headCommit": head,
    } } }))
}

async fn landing_harness(enabled: bool, pr_only: bool) -> TestRelayHarness {
    let (harness, _) = workflow_harness(enabled, pr_only).await;
    Mock::given(wiremock::matchers::any())
        .respond_with(landing_upstream)
        .with_priority(1)
        .mount(&harness.mock_github)
        .await;
    harness
}

fn landing_params(op: &str, number: u64, mode: &str) -> Value {
    let mut params =
        json!({ "repo": BOUND_REPO, "pr_number": number, "expected_head_oid": LANE_TIP });
    if op == RELAY_WORKFLOW_LAND_OP {
        params["mode"] = json!(mode);
    }
    params
}

#[tokio::test]
async fn founder_classifies_every_workflow_pull_request_that_is_not_proven_safe_as_held_or_unknown()
{
    for (enabled, number, verdict) in [
        (true, TIER1_PR, "tier1_eligible"),
        (true, 2, "no_workflow_changes"),
        (true, 4, "unknown"),
        (true, 5, "founder_hold"),
        (true, 6, "unknown"),
        (true, 7, "founder_hold"),
        (true, 8, "founder_hold"),
        (true, 9, "unknown"),
        (true, 10, "unknown"),
        (true, 11, "founder_hold"),
        (true, 12, "unknown"),
        (true, 13, "unknown"),
        (false, TIER1_PR, "founder_hold"),
        (false, 2, "no_workflow_changes"),
    ] {
        let harness = landing_harness(enabled, false).await;
        let [classify, land] = [RELAY_CLASSIFY_WORKFLOW_PR_OP, RELAY_WORKFLOW_LAND_OP]
            .map(|op| (op, landing_params(op, number, "merge_now")));
        let response = harness.call_as(UID_FOUNDER, classify.0, classify.1).await;
        let result = response.result().unwrap();
        assert_eq!(result["verdict"]["verdict"], verdict, "{number}: {result}");
        assert_eq!(result["head_oid"], LANE_TIP);
        assert_eq!(result["default_branch"], "main");
        if number == TIER1_PR {
            assert_eq!(result["workflow_paths"], json!([workflow_path("ci")]));
        }
        if verdict != "tier1_eligible" {
            let refused = harness.call_as(UID_FOUNDER, land.0, land.1).await;
            assert_eq!(refused.error().unwrap().code, ERR_DISALLOWED_OPERATION);
        }
        let fetches = harness.broker.workflow_token_fetches.load(Ordering::SeqCst);
        assert_eq!(fetches, 0);
        harness.stop().await;
    }
}

#[tokio::test]
async fn founder_landing_is_pinned_to_the_classified_head_and_uses_only_the_workflow_token() {
    let harness = landing_harness(true, false).await;
    let land = async |number: u64, mode: &str| {
        let op = RELAY_WORKFLOW_LAND_OP;
        harness
            .call_as(UID_FOUNDER, op, landing_params(op, number, mode))
            .await
    };
    for (mode, merged, field) in [
        ("enable_auto_merge", false, "{ enablePullRequestAutoMerge("),
        ("merge_now", true, "{ mergePullRequest("),
    ] {
        let response = land(TIER1_PR, mode).await;
        assert_eq!(
            response.result().unwrap(),
            &json!({
                "mode": mode, "head_oid": LANE_TIP, "pr_node_id": "PR_1",
                "merged": merged, "auto_merge_enabled": !merged,
            })
        );
        let requests = harness.mock_github.received_requests().await.unwrap();
        let mutation: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        assert!(mutation["query"].as_str().unwrap().contains(field));
        assert_eq!(
            mutation["variables"]["input"],
            json!({ "pullRequestId": "PR_1", "mergeMethod": "SQUASH", "expectedHeadOid": LANE_TIP })
        );
        let error = land(3, mode).await.error().unwrap().clone();
        assert_eq!(error.code, ERR_UPSTREAM_ERROR);
        assert!(!error.message.contains(WORKFLOW_TOKEN), "{}", error.message);
    }
    harness.stop().await;
}

#[tokio::test]
async fn founder_workflow_operations_refuse_lanes_invalid_targets_stale_heads_and_pr_only_hosts() {
    let harness = landing_harness(true, false).await;
    for op in [RELAY_CLASSIFY_WORKFLOW_PR_OP, RELAY_WORKFLOW_LAND_OP] {
        let valid = landing_params(op, TIER1_PR, "merge_now");
        for uid in [UID_LANE_PRIMARY, UID_LANE_ROUTED] {
            let refused = harness.call_as(uid, op, valid.clone()).await;
            assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN);
        }
        for (field, value) in [
            ("repo", json!("foreman")),
            ("pr_number", json!(0)),
            ("expected_head_oid", json!("abc123")),
            ("force", json!(true)),
        ] {
            let mut params = valid.clone();
            params[field] = value;
            let refused = harness.call_as(UID_FOUNDER, op, params).await;
            assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS, "{field}");
        }
    }
    assert_eq!(harness.broker.token_fetch_count(), 0);

    let mut stale = landing_params(RELAY_CLASSIFY_WORKFLOW_PR_OP, TIER1_PR, "");
    stale["expected_head_oid"] = json!(DEFAULT_TIP);
    let classified = harness
        .call_as(UID_FOUNDER, RELAY_CLASSIFY_WORKFLOW_PR_OP, stale.clone())
        .await;
    let result = classified.result().unwrap();
    assert_eq!(result["verdict"]["verdict"], "unknown");
    assert_eq!(result["head_oid"], LANE_TIP);
    stale["mode"] = json!("enable_auto_merge");
    let pr_only = landing_harness(true, true).await;
    let current = landing_params(RELAY_WORKFLOW_LAND_OP, TIER1_PR, "enable_auto_merge");
    for (relay, params) in [(&harness, stale), (&pr_only, current)] {
        let refused = relay
            .call_as(UID_FOUNDER, RELAY_WORKFLOW_LAND_OP, params)
            .await;
        assert_eq!(refused.error().unwrap().code, ERR_DISALLOWED_OPERATION);
        let fetches = relay.broker.workflow_token_fetches.load(Ordering::SeqCst);
        assert_eq!(fetches, 0);
    }
    harness.stop().await;
    pr_only.stop().await;
}

const ARM: &str = "mutation($input: EnablePullRequestAutoMergeInput!) { enablePullRequestAutoMerge(input: $input) { clientMutationId } }";
const HELD_PRS: [u64; 10] = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

#[tokio::test]
async fn lane_arming_is_pinned_to_the_classified_head_and_refused_unless_proven_safe() {
    let harness = landing_harness(true, false).await;
    let cap = harness.mint_primary(55);
    for (id, head, token) in [
        ("PR_1", None, WORKFLOW_TOKEN),
        ("PR_1", Some(json!(LANE_TIP)), WORKFLOW_TOKEN),
        ("PR_2", Some(Value::Null), UPSTREAM_TOKEN),
        ("PR_2", Some(json!(LANE_TIP)), UPSTREAM_TOKEN),
    ] {
        let mut input = json!({ "pullRequestId": id, "mergeMethod": "SQUASH" });
        if let Some(head) = head {
            input["expectedHeadOid"] = head;
        }
        let armed = harness.graphql(&cap, ARM, json!({ "input": input })).await;
        assert!(!armed.result().unwrap().to_string().contains(token), "{id}");
        input["expectedHeadOid"] = json!(LANE_TIP);
        let forwarded = harness.forwarded_mutations().await;
        assert_eq!(forwarded.last().unwrap(), &(token.to_owned(), input));
    }

    const INLINE: &str = "mutation { enablePullRequestAutoMerge(input: { pullRequestId: \"PR_2\" }) { clientMutationId } }";
    const TWICE: &str = "mutation($input: EnablePullRequestAutoMergeInput!) { enablePullRequestAutoMerge(input: $input) { clientMutationId } enablePullRequestAutoMerge(input: $input) { clientMutationId } }";
    const BATCHED: &str = "mutation($input: EnablePullRequestAutoMergeInput!) { enablePullRequestAutoMerge(input: $input) { clientMutationId } addComment(input: { subjectId: \"PR_1\", body: \"x\" }) { clientMutationId } }";
    let id = |id: &str| json!({ "pullRequestId": id });
    let head = |id: &str, head: Value| json!({ "pullRequestId": id, "expectedHeadOid": head });
    let mut refusals = vec![
        (INLINE, id("PR_2")),
        (TWICE, id("PR_2")),
        (BATCHED, id("PR_1")),
        (ARM, Value::Null),
        (ARM, id(" ")),
        (ARM, json!({ "pullRequestId": 2 })),
        (ARM, id("OTHER_2")),
        (ARM, id("BARE_2")),
        (ARM, id("I_2")),
        (ARM, id("PR_x")),
        (ARM, id("PR_0")),
        (ARM, head("PR_1", json!(DEFAULT_TIP))),
        (ARM, head("PR_2", json!(DEFAULT_TIP))),
        (ARM, head("PR_2", json!("abc"))),
        (ARM, head("PR_2", json!(7))),
    ];
    refusals.extend(HELD_PRS.map(|number| (ARM, id(&format!("PR_{number}")))));
    for (query, input) in refusals {
        let refused = harness
            .graphql(&cap, query, json!({ "input": input }))
            .await;
        let error = refused.error().unwrap_or_else(|| panic!("{query} {input}"));
        assert_eq!(error.code, ERR_DISALLOWED_OPERATION, "{query} {input}");
    }
    assert_eq!(harness.forwarded_mutations().await.len(), 4);
    assert_eq!(harness.workflow_token_fetch_count(), 2);
    harness.stop().await;
}

#[tokio::test]
async fn lane_gh_merge_is_pinned_to_the_classified_head_and_refused_unless_proven_safe() {
    let harness = landing_harness(true, false).await;
    let cap = harness.mint_primary(55);
    let merge = async |harness: &TestRelayHarness, tail: &[&str]| {
        let argv = [&["pr", "merge"], tail].concat();
        let params = json!({ "capability": cap, "repo": BOUND_REPO, "argv": argv });
        harness.call_as(UID_LANE_PRIMARY, "relay.gh", params).await
    };
    let url = format!("https://github.com/{BOUND_REPO}/pull/1");
    let attached = format!("--match-head-commit={LANE_TIP}");
    for (tail, number, token) in [
        (&["1", "--squash"][..], "1", WORKFLOW_TOKEN),
        (&["--squash", "#1"], "1", WORKFLOW_TOKEN),
        (&[&url, "--squash"], "1", WORKFLOW_TOKEN),
        (&["feat/55-one", "--squash"], "1", WORKFLOW_TOKEN),
        (&["1", "--squash", &attached], "1", WORKFLOW_TOKEN),
        (&["2", "--squash", &attached], "2", UPSTREAM_TOKEN),
        (
            &["2", "--match-head-commit", LANE_TIP, "--squash"],
            "2",
            UPSTREAM_TOKEN,
        ),
    ] {
        let response = merge(&harness, tail).await;
        let result = response.result().unwrap();
        for stream in ["stdout_b64", "stderr_b64"] {
            let output = BASE64_STD.decode(result[stream].as_str().unwrap()).unwrap();
            assert!(!String::from_utf8(output).unwrap().contains(token));
        }
        let argv = format!("pr merge {number} --squash --repo {BOUND_REPO} {attached}");
        let argv = argv.split(' ').map(str::to_owned).collect();
        assert_eq!(harness.take_gh_calls(), [(argv, token.to_owned())]);
    }
    for tail in [&["2", "--delete-branch"], &["5", "--disable-auto"]] {
        assert!(merge(&harness, tail).await.is_ok());
    }
    let calls = harness.take_gh_calls();
    assert!(calls.iter().all(|(_, token)| token == UPSTREAM_TOKEN));
    assert_eq!(calls[1].0[2..4], ["5", "--disable-auto"]);
    assert_eq!(harness.workflow_token_fetch_count(), 5);

    let held = HELD_PRS.map(|number| number.to_string());
    let mut refusals: Vec<Vec<&str>> = held.iter().map(|pr| vec![pr.as_str()]).collect();
    refusals.extend([
        vec!["1", "--delete-branch"],
        vec!["1", "--delete-branch=true"],
        vec!["1", "--match-head-commit", DEFAULT_TIP],
        vec!["2", "--match-head-commit", DEFAULT_TIP],
        vec!["feat/55-fork"],
        vec!["feat/55-zero"],
        vec!["feat/55-two"],
        vec!["feat/55-none"],
        vec!["5", "--disable-auto=false"],
        vec![],
    ]);
    let disabled = landing_harness(false, false).await;
    let pr_only = landing_harness(true, true).await;
    let refusals = refusals.iter().map(|tail| (&harness, tail.as_slice()));
    for (relay, tail) in refusals.chain([(&disabled, &["1"][..]), (&pr_only, &["1"])]) {
        let refused = merge(relay, &[tail, &["--squash"]].concat()).await;
        let error = refused.error().unwrap_or_else(|| panic!("{tail:?}"));
        assert_eq!(error.code, ERR_DISALLOWED_OPERATION, "{tail:?}");
        assert!(relay.take_gh_calls().is_empty(), "{tail:?}");
    }
    assert_eq!(harness.workflow_token_fetch_count(), 5);
    assert!(merge(&disabled, &["2", "--squash"]).await.is_ok());
    let arm = json!({ "input": { "pullRequestId": "PR_1" } });
    for relay in [&disabled, &pr_only] {
        let refused = relay.graphql(&cap, ARM, arm.clone()).await;
        assert_eq!(refused.error().unwrap().code, ERR_DISALLOWED_OPERATION);
        assert!(relay.forwarded_mutations().await.is_empty());
        assert_eq!(relay.workflow_token_fetch_count(), 0);
    }
    assert_eq!(pr_only.broker.token_fetch_count(), 0);
    for relay in [harness, disabled, pr_only] {
        relay.stop().await;
    }
}
