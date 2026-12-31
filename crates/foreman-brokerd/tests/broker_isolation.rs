//! Comprehensive negative isolation, `LOCAL_PEERCRED`/`SO_PEERCRED` caller-matrix,
//! capability lifecycle, token caching, secret hardening, and framing tests for `foreman-brokerd`.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::DateTime;
use foreman_brokerd::config::{AppConfig, BrokerConfig, BrokerFileConfig, ControlPlaneAppConfig};
use foreman_brokerd::peer::{Clock, UidRoleMap};
use foreman_brokerd::policy::{
    BrokerOp, PermissionLevel, default_lane_permissions, is_op_allowed,
    qa_evidence_read_permissions, qa_evidence_write_permissions, qa_permissions,
    reviewer_permissions, workflow_merge_permissions, workflow_push_permissions,
};
use foreman_brokerd::secrets::{
    BrokerSecrets, LockedCapabilitySecret, SecretBytes, load_private_secret_file,
};
use foreman_brokerd::server::{
    BrokerServer, BrokerServerLimits, BrokerService, ERR_FORBIDDEN, ERR_INVALID_PARAMS,
    ERR_NOT_CONFIGURED, ERR_REPO_NOT_ALLOWED,
};
use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_brokerd::traits::{
    GitHubTokenIssuer, InMemoryRateLimitReporter, RateLimitBucket, RateLimitSnapshot, TokenKind,
};
use foreman_github::{GitHubClient, GovernorConfig};
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, ERR_INVALID_REQUEST, ERR_UNSUPPORTED_VERSION,
    ExpectedBinding, FrameReader, LaneAccount, MAX_CONTROL_FRAME_BYTES, PeerRole, RpcRequest,
    RpcResponse, verify_capability, write_frame, write_json_frame,
};
use foreman_test_support::{
    AtomicClock, FixedClock, SwitchPeerAuth as AtomicPeerAuth, UID_BROKER, UID_DIAGNOSTIC,
    UID_FOUNDER, UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN,
    expect_connection_refused_as, rpc_call_as, test_rsa_keypair, test_uid_role_map,
    wait_until_async,
};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::sync::watch;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_REPO: &str = "vulcancodehq/foreman";
const EVIDENCE_REPO: &str = "vulcancodehq/foreman-evidence";
const LANES_PEM_SENTINEL: &str =
    "-----BEGIN PRIVATE KEY-----\nLANES_PEM_SECRET_12345\n-----END PRIVATE KEY-----";
const REVIEWER_PEM_SENTINEL: &str =
    "-----BEGIN PRIVATE KEY-----\nREVIEWER_PEM_SECRET_67890\n-----END PRIVATE KEY-----";
const QA_PEM_SENTINEL: &str =
    "-----BEGIN PRIVATE KEY-----\nQA_PEM_SECRET_ABCDE\n-----END PRIVATE KEY-----";
const EVIDENCE_PEM_SENTINEL: &str =
    "-----BEGIN PRIVATE KEY-----\nEVIDENCE_PEM_SECRET_FGHIJ\n-----END PRIVATE KEY-----";
const WORKFLOW_PEM_SENTINEL: &str =
    "-----BEGIN PRIVATE KEY-----\nWORKFLOW_PEM_SECRET_KLMNO\n-----END PRIVATE KEY-----";
const REVIEWER_OAUTH_SENTINEL: &str = "sk-ant-oat01-reviewer-secret-credential-99999";

fn test_issuer(clock: Arc<AtomicClock>) -> FakeTokenIssuer {
    FakeTokenIssuer::with_response(move |n, req| {
        assert!(!req.app_pem.is_empty(), "broker must pass loaded PEM bytes");
        let expires_unix = clock.now_unix() + 3600;
        let expires_at = DateTime::from_timestamp(expires_unix, 0).unwrap_or(DateTime::UNIX_EPOCH);
        let token = format!("ghs_fake_{}_{n}_0123456789abcdef", req.kind.as_str());
        Ok(FakeTokenIssuer::issued_token(req, token, expires_at))
    })
}

fn build_test_config(socket_path: PathBuf) -> BrokerConfig {
    test_config(
        socket_path,
        TEST_REPO,
        Some(EVIDENCE_REPO),
        test_uid_role_map(),
    )
    .unwrap()
}

fn control_app() -> ControlPlaneAppConfig {
    ControlPlaneAppConfig {
        organization_projects: None,
        app_id: 105,
        installation_ids: BTreeMap::from([("vulcancodehq".into(), 7001)]),
        key_path: "/unused/control.pem".into(),
    }
}

fn workflow_app() -> AppConfig {
    AppConfig {
        app_id: 106,
        installation_ids: BTreeMap::from([("vulcancodehq".into(), 7001)]),
        key_path: "/unused/workflow.pem".into(),
    }
}

fn workflow_grants(names: &[&str]) -> Value {
    names
        .iter()
        .map(|name| json!({"path": format!(".github/workflows/{name}"), "tier": "tier1_safe_ci"}))
        .collect()
}

fn build_test_secrets() -> BrokerSecrets {
    let mut secrets = BrokerSecrets::try_generate().unwrap();
    secrets.lanes_app_pem =
        Some(SecretBytes::try_from_string(LANES_PEM_SENTINEL.to_owned()).unwrap());
    secrets.reviewer_app_pem =
        Some(SecretBytes::try_from_string(REVIEWER_PEM_SENTINEL.to_owned()).unwrap());
    secrets.qa_app_pem = Some(SecretBytes::try_from_string(QA_PEM_SENTINEL.to_owned()).unwrap());
    secrets.evidence_app_pem =
        Some(SecretBytes::try_from_string(EVIDENCE_PEM_SENTINEL.to_owned()).unwrap());
    secrets.workflow_app_pem =
        Some(SecretBytes::try_from_string(WORKFLOW_PEM_SENTINEL.to_owned()).unwrap());
    secrets.reviewer_credential_env.insert(
        "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
        SecretBytes::try_from_string(REVIEWER_OAUTH_SENTINEL.to_owned()).unwrap(),
    );
    secrets
}

struct IsolationBroker {
    broker: TestBrokerHarness,
    auth: Arc<AtomicPeerAuth>,
    clock: Arc<AtomicClock>,
    issuer: Arc<FakeTokenIssuer>,
    _dir: TempDir,
}

impl IsolationBroker {
    fn start() -> Self {
        Self::start_with_limits(BrokerServerLimits::default(), UID_FOUNDER)
    }

    fn start_with_limits(limits: BrokerServerLimits, initial_uid: u32) -> Self {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("broker.sock");
        let auth = AtomicPeerAuth::arc(initial_uid);
        let clock = AtomicClock::arc(1_750_000_000);
        let issuer = Arc::new(test_issuer(Arc::clone(&clock)));
        let rate_limits = Arc::new(InMemoryRateLimitReporter::new(RateLimitSnapshot {
            collected_at_unix: 1_750_000_000,
            buckets: vec![RateLimitBucket {
                resource: "core".to_owned(),
                limit: 5000,
                remaining: 4820,
                reset_unix: 1_750_003_600,
            }],
        }));

        let config = BrokerConfig {
            control_plane_app: Some(control_app()),
            workflow_app: Some(workflow_app()),
            ..build_test_config(socket_path.clone())
        }
        .validate()
        .unwrap();
        let service = Arc::new(BrokerService::new(
            config,
            build_test_secrets().with_control_plane_pem(Some(
                SecretBytes::try_from_string("CONTROL_PEM".into()).unwrap(),
            )),
            issuer.clone(),
            rate_limits,
            clock.clone(),
        ));
        let broker =
            TestBrokerHarness::bind_with_limits(&socket_path, service, auth.clone(), limits)
                .unwrap();

        Self {
            broker,
            auth,
            clock,
            issuer,
            _dir: dir,
        }
    }

    async fn call_as(&self, uid: u32, op: &str, params: Value) -> RpcResponse {
        rpc_call_as(&self.auth, uid, self.broker.socket_path(), op, params).await
    }

    async fn expect_connection_refused_as(&self, uid: u32, op: &str, params: Value) {
        expect_connection_refused_as(&self.auth, uid, self.broker.socket_path(), op, params).await;
    }

    async fn stop(self) {
        self.broker.shutdown().await.unwrap();
    }
}

fn valid_params_for(op: BrokerOp) -> Value {
    match op {
        BrokerOp::Ping
        | BrokerOp::Restart
        | BrokerOp::ReviewerCredential
        | BrokerOp::CapabilitySyncSecret
        | BrokerOp::CapabilityRevocations
        | BrokerOp::RateLimitSnapshot => Value::Null,
        BrokerOp::ControlPlaneToken
        | BrokerOp::LaneToken
        | BrokerOp::ReviewerToken
        | BrokerOp::QaToken
        | BrokerOp::WorkflowPushToken
        | BrokerOp::WorkflowMergeToken => {
            json!({ "repo": TEST_REPO })
        }
        BrokerOp::QaEvidenceToken | BrokerOp::QaEvidenceReadToken => {
            json!({ "repo": EVIDENCE_REPO })
        }
        BrokerOp::CapabilityMint => json!({
            "repo": TEST_REPO,
            "issue": 42,
            "attempt_id": Uuid::new_v4(),
            "account": "primary",
            "ttl_secs": 3600,
        }),
        BrokerOp::CapabilityRevoke | BrokerOp::CapabilityIsRevoked => {
            json!({ "cap_id": Uuid::new_v4() })
        }
    }
}

const fn expected_op_allowed(role: PeerRole, op: BrokerOp) -> bool {
    match role {
        PeerRole::Relay => match op {
            BrokerOp::Ping
            | BrokerOp::LaneToken
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations => true,
            BrokerOp::Restart
            | BrokerOp::ControlPlaneToken
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::RateLimitSnapshot => false,
        },
        PeerRole::Reviewer => match op {
            BrokerOp::Ping
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations => true,
            BrokerOp::Restart
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::ControlPlaneToken
            | BrokerOp::LaneToken
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::RateLimitSnapshot => false,
        },
        PeerRole::Qa => match op {
            BrokerOp::Ping
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations => true,
            BrokerOp::Restart
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::ControlPlaneToken
            | BrokerOp::LaneToken
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::RateLimitSnapshot => false,
        },
        PeerRole::LanePrimary | PeerRole::LaneRouted => match op {
            BrokerOp::Ping => true,
            BrokerOp::Restart
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::ControlPlaneToken
            | BrokerOp::LaneToken
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations
            | BrokerOp::RateLimitSnapshot => false,
        },
        PeerRole::Founder => match op {
            BrokerOp::Ping
            | BrokerOp::Restart
            | BrokerOp::ControlPlaneToken
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::RateLimitSnapshot => true,
            BrokerOp::LaneToken
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations => false,
        },
        PeerRole::Diagnostic | PeerRole::Broker => match op {
            BrokerOp::Ping
            | BrokerOp::Restart
            | BrokerOp::WorkflowPushToken
            | BrokerOp::WorkflowMergeToken
            | BrokerOp::ControlPlaneToken
            | BrokerOp::LaneToken
            | BrokerOp::ReviewerToken
            | BrokerOp::ReviewerCredential
            | BrokerOp::QaToken
            | BrokerOp::QaEvidenceToken
            | BrokerOp::QaEvidenceReadToken
            | BrokerOp::CapabilityMint
            | BrokerOp::CapabilityRevoke
            | BrokerOp::CapabilitySyncSecret
            | BrokerOp::CapabilityIsRevoked
            | BrokerOp::CapabilityRevocations
            | BrokerOp::RateLimitSnapshot => false,
        },
    }
}

#[test]
fn production_authorization_matches_static_expected_matrix() {
    let roles = [
        PeerRole::Founder,
        PeerRole::LanePrimary,
        PeerRole::LaneRouted,
        PeerRole::Relay,
        PeerRole::Broker,
        PeerRole::Reviewer,
        PeerRole::Qa,
        PeerRole::Diagnostic,
    ];
    for role in roles {
        for &op in BrokerOp::ALL {
            assert_eq!(
                is_op_allowed(role, op),
                expected_op_allowed(role, op),
                "role {role:?} on {}",
                op.as_str()
            );
        }
    }
}

#[tokio::test]
async fn enforces_full_peercred_caller_authorization_matrix() {
    let harness = IsolationBroker::start();

    let allowed_connection_roles = [
        (UID_LANE_PRIMARY, PeerRole::LanePrimary),
        (UID_LANE_ROUTED, PeerRole::LaneRouted),
        (UID_FOUNDER, PeerRole::Founder),
        (UID_RELAY, PeerRole::Relay),
        (UID_REVIEWER, PeerRole::Reviewer),
        (UID_QA, PeerRole::Qa),
    ];

    for (uid, role) in allowed_connection_roles {
        for &op in BrokerOp::ALL {
            let resp = if (role, op) == (PeerRole::Founder, BrokerOp::Restart) {
                harness
                    .broker
                    .service()
                    .handle_request(
                        Some(role),
                        RpcRequest::new(op.as_str(), valid_params_for(op)),
                    )
                    .await
            } else {
                harness
                    .call_as(uid, op.as_str(), valid_params_for(op))
                    .await
            };
            let raw_resp = serde_json::to_string(&resp).unwrap();

            for pem in [
                "CONTROL_PEM",
                LANES_PEM_SENTINEL,
                REVIEWER_PEM_SENTINEL,
                QA_PEM_SENTINEL,
                EVIDENCE_PEM_SENTINEL,
                WORKFLOW_PEM_SENTINEL,
            ] {
                assert!(
                    !raw_resp.contains(pem),
                    "PEM secret leaked to role {role} on op {}",
                    op.as_str()
                );
            }

            if !(role == PeerRole::Reviewer && op == BrokerOp::ReviewerCredential) {
                assert!(
                    !raw_resp.contains(REVIEWER_OAUTH_SENTINEL),
                    "reviewer credential leaked to role {role} on op {}",
                    op.as_str()
                );
            }

            if matches!(
                op,
                BrokerOp::WorkflowPushToken | BrokerOp::WorkflowMergeToken
            ) {
                assert_eq!(resp.is_ok(), role == PeerRole::Relay, "{role} on {op:?}");
            }
            if op == BrokerOp::ControlPlaneToken {
                assert_eq!(expected_op_allowed(role, op), role == PeerRole::Founder);
                assert!(!format!("{resp:?}").contains("ghs_fake_"));
            }
            if matches!(
                op,
                BrokerOp::CapabilitySyncSecret
                    | BrokerOp::CapabilityIsRevoked
                    | BrokerOp::CapabilityRevocations
            ) {
                assert_eq!(
                    resp.is_ok(),
                    matches!(role, PeerRole::Relay | PeerRole::Reviewer | PeerRole::Qa),
                    "role {role} on {}",
                    op.as_str()
                );
            }
            if expected_op_allowed(role, op) {
                assert!(
                    resp.is_ok(),
                    "expected role {role} to succeed on {}, got {:?}",
                    op.as_str(),
                    resp.error()
                );
            } else {
                let err = resp.error().unwrap_or_else(|| {
                    panic!(
                        "SECURITY VIOLATION: role {role} MUST be refused on {}",
                        op.as_str()
                    )
                });
                assert_eq!(
                    err.code,
                    ERR_FORBIDDEN,
                    "role {role} on {} must return `forbidden`, got {:?}",
                    op.as_str(),
                    err
                );
            }
        }
    }

    for (uid, role_opt) in [
        (UID_DIAGNOSTIC, Some(PeerRole::Diagnostic)),
        (UID_BROKER, Some(PeerRole::Broker)),
        (UID_UNKNOWN, None),
    ] {
        for &op in BrokerOp::ALL {
            harness
                .expect_connection_refused_as(uid, op.as_str(), valid_params_for(op))
                .await;

            let direct = harness
                .broker
                .service()
                .handle_request(role_opt, RpcRequest::new(op.as_str(), valid_params_for(op)))
                .await;
            assert_eq!(
                direct.error().expect("must fail closed").code,
                ERR_FORBIDDEN
            );
        }
    }

    harness.stop().await;
}

#[tokio::test]
async fn enforces_repo_allowlist_fixed_permissions_and_token_cache_semantics() {
    let harness = IsolationBroker::start();

    let ping = harness
        .call_as(UID_FOUNDER, "broker.ping", Value::Null)
        .await;
    assert_eq!(ping.result().unwrap()["control_plane_app_configured"], true);
    for field in [
        "permissions",
        "app_id",
        "installation_id",
        "uid",
        "rejected_token_sha256",
    ] {
        let resp = harness
            .call_as(
                UID_FOUNDER,
                "broker.control_plane_token",
                json!({"repo": TEST_REPO, (field): 123}),
            )
            .await;
        assert_eq!(resp.error().unwrap().code, "invalid_params");
    }
    for params in [
        json!({"repo": TEST_REPO, "rejected_token_sha256": vec![0u8;32]}),
        json!({"repo": TEST_REPO, "force_refresh": true, "rejected_token_sha256": null}),
    ] {
        let resp = harness
            .call_as(UID_FOUNDER, "broker.control_plane_token", params)
            .await;
        assert_eq!(resp.error().unwrap().code, "invalid_params");
    }
    let denied = harness
        .call_as(
            UID_FOUNDER,
            "broker.control_plane_token",
            json!({"repo": "vulcancodehq/other", "force_refresh": true}),
        )
        .await;
    assert_eq!(denied.error().unwrap().code, ERR_REPO_NOT_ALLOWED);
    assert_eq!(harness.issuer.call_count(), 0);

    let before = harness.issuer.call_count();
    let bad_repo = harness
        .call_as(
            UID_RELAY,
            "broker.lane_token",
            json!({ "repo": "evil/repo" }),
        )
        .await;
    assert_eq!(bad_repo.error().unwrap().code, ERR_REPO_NOT_ALLOWED);

    let traversal = harness
        .call_as(
            UID_RELAY,
            "broker.lane_token",
            json!({ "repo": "../vulcancodehq/foreman" }),
        )
        .await;
    assert!(!traversal.is_ok());
    assert_eq!(harness.issuer.call_count(), before);

    let first = harness
        .call_as(UID_RELAY, "broker.lane_token", json!({ "repo": TEST_REPO }))
        .await;
    assert!(first.is_ok());
    assert_eq!(first.result().unwrap()["cached"], json!(false));
    assert_eq!(first.result().unwrap()["installation_id"], json!(7001));
    let recorded = harness.issuer.last_issue().unwrap();
    assert_eq!(recorded.kind, TokenKind::Lane);
    assert_eq!(recorded.app_id, 101);
    assert_eq!(recorded.installation_id, 7001);
    assert_eq!(recorded.repo, TEST_REPO);
    assert_eq!(recorded.permissions, default_lane_permissions());
    assert!(!recorded.permissions.contains_key("checks"));
    assert!(!recorded.permissions.contains_key("administration"));
    assert!(!recorded.permissions.contains_key("workflows"));

    let rev = harness
        .call_as(
            UID_REVIEWER,
            "broker.reviewer_token",
            json!({ "repo": TEST_REPO }),
        )
        .await;
    assert!(rev.is_ok());
    assert_eq!(rev.result().unwrap()["installation_id"], json!(7001));
    assert_eq!(
        harness.issuer.last_issue().unwrap().permissions,
        reviewer_permissions()
    );

    let qa_ok = harness
        .call_as(UID_QA, "broker.qa_token", json!({ "repo": TEST_REPO }))
        .await;
    assert!(qa_ok.is_ok());
    assert_eq!(
        harness.issuer.last_issue().unwrap().permissions,
        qa_permissions()
    );

    let ev_wrong_repo = harness
        .call_as(
            UID_QA,
            "broker.qa_evidence_token",
            json!({ "repo": TEST_REPO }),
        )
        .await;
    assert_eq!(ev_wrong_repo.error().unwrap().code, ERR_REPO_NOT_ALLOWED);

    let ev_write = harness
        .call_as(
            UID_QA,
            "broker.qa_evidence_token",
            json!({ "repo": EVIDENCE_REPO }),
        )
        .await;
    assert!(ev_write.is_ok());
    assert_eq!(
        harness.issuer.last_issue().unwrap().permissions,
        qa_evidence_write_permissions()
    );

    let ev_read = harness
        .call_as(
            UID_QA,
            "broker.qa_evidence_read_token",
            json!({ "repo": EVIDENCE_REPO }),
        )
        .await;
    assert!(ev_read.is_ok());
    assert_eq!(
        harness.issuer.last_issue().unwrap().permissions,
        qa_evidence_read_permissions()
    );

    harness.stop().await;
}

#[tokio::test]
async fn capability_mint_sync_and_sub_millisecond_revocation() {
    let harness = IsolationBroker::start();
    let attempt_id = Uuid::new_v4();

    let mint_resp = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.mint",
            json!({
                "repo": TEST_REPO,
                "issue": 77,
                "attempt_id": attempt_id,
                "account": "primary",
                "ttl_secs": 1800,
            }),
        )
        .await;
    assert!(mint_resp.is_ok());
    let token = mint_resp.result().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let claims: CapClaims =
        serde_json::from_value(mint_resp.result().unwrap()["claims"].clone()).unwrap();

    let expected_gen = harness.broker.service().generation().to_string();
    let ping_resp = harness
        .call_as(UID_FOUNDER, "broker.ping", Value::Null)
        .await;
    assert_eq!(
        ping_resp.result().unwrap()["generation"],
        json!(expected_gen)
    );

    let sync_resp = harness
        .call_as(UID_RELAY, "broker.capability.sync_secret", Value::Null)
        .await;
    assert!(sync_resp.is_ok());
    assert_eq!(
        sync_resp.result().unwrap()["generation"],
        json!(expected_gen)
    );
    let secret_b64 = sync_resp.result().unwrap()["secret_b64"].as_str().unwrap();
    let secret_bytes = URL_SAFE_NO_PAD.decode(secret_b64).unwrap();
    let secret = CapabilitySecret::from_slice(&secret_bytes).unwrap();

    let verified = verify_capability(
        &secret,
        &token,
        harness.clock.now_unix(),
        ExpectedBinding::Lane {
            aud: CapabilityAudience::Relay,
            repo: TEST_REPO,
            issue: 77,
            attempt_id,
            account: LaneAccount::Primary,
        },
        |_| false,
    )
    .unwrap();
    assert_eq!(verified, claims);

    let before_rev = harness
        .call_as(
            UID_RELAY,
            "broker.capability.is_revoked",
            json!({ "cap_id": claims.cap_id }),
        )
        .await;
    assert_eq!(before_rev.result().unwrap()["revoked"], json!(false));
    assert_eq!(
        before_rev.result().unwrap()["generation"],
        json!(expected_gen)
    );

    let revoke_resp = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.revoke",
            json!({ "cap_id": claims.cap_id }),
        )
        .await;
    assert!(revoke_resp.is_ok());
    assert_eq!(revoke_resp.result().unwrap()["revoked"], json!(true));
    assert_eq!(revoke_resp.result().unwrap()["was_active"], json!(true));

    let cap_id_2 = Uuid::new_v4();
    let mem_rev = harness
        .broker
        .service()
        .capabilities()
        .revoke(cap_id_2, harness.clock.now_unix(), None)
        .unwrap();
    assert!(mem_rev.revoked);
    assert!(
        harness
            .broker
            .service()
            .capabilities()
            .is_revoked(cap_id_2, harness.clock.now_unix())
    );

    let after_rev = harness
        .call_as(
            UID_RELAY,
            "broker.capability.is_revoked",
            json!({ "cap_id": claims.cap_id }),
        )
        .await;
    assert_eq!(after_rev.result().unwrap()["revoked"], json!(true));

    let list_rev = harness
        .call_as(UID_RELAY, "broker.capability.revocations", Value::Null)
        .await;
    let revoked_ids: Vec<Uuid> =
        serde_json::from_value(list_rev.result().unwrap()["revocations"].clone()).unwrap();
    assert!(revoked_ids.contains(&claims.cap_id));
    assert_eq!(list_rev.result().unwrap()["next_cursor"], Value::Null);

    let bad_mint = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.mint",
            json!({
                "repo": "other/unlisted",
                "issue": 1,
                "attempt_id": Uuid::new_v4(),
                "account": "primary",
            }),
        )
        .await;
    assert_eq!(bad_mint.error().unwrap().code, ERR_REPO_NOT_ALLOWED);

    harness.stop().await;
}

#[tokio::test]
async fn validates_protocol_version_envelope_and_closes_on_framing_errors() {
    let harness = IsolationBroker::start();
    harness.auth.set_uid(UID_FOUNDER);
    let mut stream = UnixStream::connect(harness.broker.socket_path())
        .await
        .unwrap();
    let mut reader = FrameReader::new();

    let (bad_v_id, extra_key_id, retired_op_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (id, payload, expected_code) in [
        (
            bad_v_id,
            json!({ "v": 99, "id": bad_v_id, "op": "broker.ping", "params": null }),
            ERR_UNSUPPORTED_VERSION,
        ),
        (
            extra_key_id,
            json!({ "v": 1, "id": extra_key_id, "op": "broker.ping", "params": null, "smuggled": true }),
            ERR_INVALID_REQUEST,
        ),
        (
            retired_op_id,
            json!({ "v": 1, "id": retired_op_id, "op": "broker.capability.register", "params": null }),
            foreman_protocol::ERR_UNKNOWN_OP,
        ),
    ] {
        write_frame(
            &mut stream,
            &serde_json::to_vec(&payload).unwrap(),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .unwrap();
        let resp: RpcResponse = reader
            .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.id, id);
        assert_eq!(resp.error().unwrap().code, expected_code);
    }

    use tokio::io::AsyncWriteExt;
    stream.write_all(&0u32.to_be_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let eof: Result<Option<RpcResponse>, _> = reader
        .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
        .await;
    assert!(matches!(eof, Ok(None) | Err(_)));
    harness.stop().await;
}

#[tokio::test]
async fn os_peer_authenticator_authenticates_real_kernel_credentials() {
    let dir = TempDir::new().unwrap();
    let socket_path = dir.path().join("os-broker.sock");
    let mut cfg = build_test_config(socket_path.clone());
    let mut uid_map = UidRoleMap::new();
    uid_map
        .insert(nix::unistd::geteuid().as_raw(), PeerRole::Founder)
        .unwrap();
    cfg.uid_map = uid_map;

    let service = Arc::new(BrokerService::with_defaults(cfg, build_test_secrets()).unwrap());
    let server = BrokerServer::bind_os(&socket_path, service, 0o600).unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(async move { server.serve(shutdown_rx).await });

    let resp = foreman_test_support::rpc_call(&socket_path, "broker.ping", Value::Null).await;
    assert_eq!(resp.result().unwrap()["role"], json!("founder"));

    let _ = shutdown_tx.send(true);
    let _ = task.await;
}

#[test]
fn config_rejects_forbidden_lane_permissions_and_unsafe_secret_files() {
    let mut actions_cfg = build_test_config(PathBuf::from("/tmp/unused.sock"));
    actions_cfg
        .lanes_app
        .permissions
        .insert("actions".to_owned(), PermissionLevel::Write);
    assert!(
        actions_cfg.validate().is_ok(),
        "lane permission `actions: write` must be accepted"
    );

    for forbidden in ["checks", "administration", "workflows", "secrets"] {
        let mut cfg = build_test_config(PathBuf::from("/tmp/unused.sock"));
        cfg.lanes_app
            .permissions
            .insert(forbidden.to_owned(), PermissionLevel::Write);
        assert!(
            cfg.validate().is_err(),
            "lane permission `{forbidden}: write` must be rejected"
        );
    }

    for id in [0, 101, 102, 103, 104] {
        let cfg = BrokerConfig {
            control_plane_app: Some(ControlPlaneAppConfig {
                app_id: id,
                ..control_app()
            }),
            ..build_test_config(PathBuf::new())
        };
        assert!(cfg.validate().is_err());
    }
    for (owner, id) in [
        ("Upper", 1),
        ("bad/name", 1),
        ("", 1),
        ("bad name", 1),
        ("org", 0),
    ] {
        let cfg = BrokerConfig {
            control_plane_app: Some(ControlPlaneAppConfig {
                installation_ids: BTreeMap::from([(owner.into(), id)]),
                ..control_app()
            }),
            ..build_test_config(PathBuf::new())
        };
        assert!(cfg.validate().is_err());
    }
    let with_workflow_app = |app| BrokerConfig {
        control_plane_app: Some(control_app()),
        workflow_app: Some(app),
        ..build_test_config(PathBuf::new())
    };
    assert!(with_workflow_app(workflow_app()).validate().is_ok());
    for app_id in [0, 101, 102, 103, 104, 105] {
        let app = AppConfig {
            app_id,
            ..workflow_app()
        };
        assert!(with_workflow_app(app).validate().is_err(), "{app_id}");
    }
    for (owner, id) in [("Upper", 1), ("bad/name", 1), ("org", 0)] {
        let app = AppConfig {
            installation_ids: BTreeMap::from([(owner.into(), id)]),
            ..workflow_app()
        };
        assert!(with_workflow_app(app).validate().is_err(), "{owner}={id}");
    }
    let dir = TempDir::new().unwrap();
    let secret_path = dir.path().join("app.pem");
    std::fs::write(&secret_path, b"SECRET_KEY_MATERIAL").unwrap();
    std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_private_secret_file(&secret_path, None, Some(dir.path())).is_err());

    std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let loaded = load_private_secret_file(&secret_path, None, Some(dir.path())).unwrap();
    assert_eq!(loaded.as_bytes(), b"SECRET_KEY_MATERIAL");
    assert!(!format!("{loaded:?}").contains("SECRET_KEY_MATERIAL"));

    let symlink_path = dir.path().join("link.pem");
    std::os::unix::fs::symlink(&secret_path, &symlink_path).unwrap();
    assert!(load_private_secret_file(&symlink_path, None, Some(dir.path())).is_err());
}

#[tokio::test]
async fn enforces_connection_caps_frame_size_cap_and_stalled_frame_timeout() {
    use tokio::io::AsyncWriteExt;

    let harness = IsolationBroker::start_with_limits(
        BrokerServerLimits {
            max_connections: 3,
            max_connections_per_uid: 2,
            max_lane_connections_per_uid: 1,
            max_frame_bytes: 1024,
            frame_read_timeout: Duration::from_millis(50),
            frame_write_timeout: Duration::from_millis(200),
        },
        UID_LANE_PRIMARY,
    );

    let mut stalled = {
        let stalled_accepted = harness.auth.notified();
        tokio::pin!(stalled_accepted);
        stalled_accepted.as_mut().enable();
        let s = UnixStream::connect(harness.broker.socket_path())
            .await
            .unwrap();
        stalled_accepted.await;
        s
    };
    stalled.write_all(&[0x00, 0x00]).await.unwrap();
    stalled.flush().await.unwrap();

    harness
        .expect_connection_refused_as(UID_LANE_PRIMARY, "broker.ping", Value::Null)
        .await;

    harness.auth.set_uid(UID_FOUNDER);
    let mut founder_stream = UnixStream::connect(harness.broker.socket_path())
        .await
        .unwrap();
    write_json_frame(
        &mut founder_stream,
        &RpcRequest::new("broker.ping", Value::Null),
        1024,
    )
    .await
    .unwrap();
    let mut founder_reader = FrameReader::new();
    assert!(
        founder_reader
            .read_json_frame::<RpcResponse, _>(&mut founder_stream, 1024)
            .await
            .unwrap()
            .unwrap()
            .is_ok()
    );
    let _ = write_frame(&mut founder_stream, &vec![b'a'; 2048], 4096).await;
    assert!(matches!(
        founder_reader
            .read_json_frame::<RpcResponse, _>(&mut founder_stream, 1024)
            .await,
        Ok(None) | Err(_)
    ));
    drop(founder_stream);

    assert!(matches!(
        FrameReader::new()
            .read_json_frame::<RpcResponse, _>(&mut stalled, 1024)
            .await,
        Ok(None) | Err(_)
    ));
    drop(stalled);
    assert!(
        harness
            .call_as(UID_LANE_PRIMARY, "broker.ping", Value::Null)
            .await
            .is_ok()
    );

    harness.stop().await;
}

#[tokio::test]
async fn connection_stats_keep_the_peak_and_never_leak_active_slots() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let custom = BrokerServerLimits {
        max_connections_per_uid: 3,
        max_lane_connections_per_uid: 2,
        ..BrokerServerLimits::default()
    };
    for (limits, uid, cap) in [
        (custom, UID_LANE_PRIMARY, 2),
        (custom, UID_FOUNDER, 3),
        (BrokerServerLimits::default(), UID_LANE_PRIMARY, 16),
        (BrokerServerLimits::default(), UID_LANE_ROUTED, 16),
    ] {
        let harness = IsolationBroker::start_with_limits(limits, uid);
        let stats = || harness.broker.service().connection_stats(uid);
        let open = || async {
            let mut stream = UnixStream::connect(harness.broker.socket_path())
                .await
                .unwrap();
            let ping = RpcRequest::new("broker.ping", Value::Null);
            write_json_frame(&mut stream, &ping, 1024).await.unwrap();
            let reply = FrameReader::new()
                .read_json_frame::<RpcResponse, _>(&mut stream, 65_536)
                .await;
            assert!(reply.unwrap().unwrap().is_ok());
            stream
        };
        for round in 1..=3 {
            let mut held = Vec::new();
            for n in 1..=cap {
                held.push(open().await);
                assert_eq!(stats().peak, if round == 1 { n } else { cap });
                assert_eq!(stats().rejected, round - 1);
            }
            harness
                .expect_connection_refused_as(uid, "broker.ping", Value::Null)
                .await;
            assert_eq!((stats().peak, stats().rejected), (cap, round));
            for (n, mut stream) in held.into_iter().enumerate() {
                if n == 0 {
                    stream.write_all(&[0x00, 0x00]).await.unwrap();
                }
                stream.shutdown().await.unwrap();
                let _ = stream.read_to_end(&mut Vec::new()).await;
            }
        }
        harness.stop().await;
    }
}

#[tokio::test]
async fn prunes_expired_revocations_and_paginates_7500_active_revocations_within_256kib() {
    let harness = IsolationBroker::start();
    let now = harness.clock.now_unix();

    let mut expected_active = std::collections::HashSet::with_capacity(7500);
    for _ in 0..7500 {
        let id = Uuid::new_v4();
        harness
            .broker
            .service()
            .capabilities()
            .revoke(id, now, Some(now + 3600))
            .unwrap();
        expected_active.insert(id);
    }
    for _ in 0..100 {
        let id = Uuid::new_v4();
        harness
            .broker
            .service()
            .capabilities()
            .revoke(id, now, Some(now + 10))
            .unwrap();
    }

    harness.clock.set(now + 20);

    let sync = harness
        .call_as(UID_RELAY, "broker.capability.sync_secret", Value::Null)
        .await;
    assert!(sync.is_ok());
    let expected_gen = sync.result().unwrap()["generation"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut collected = std::collections::HashSet::with_capacity(7500);
    let mut cursor = 0usize;
    let mut pages = 0usize;
    loop {
        let resp = harness
            .call_as(
                UID_RELAY,
                "broker.capability.revocations",
                json!({ "cursor": cursor, "limit": 500 }),
            )
            .await;
        assert!(resp.is_ok(), "page {pages} failed: {:?}", resp.error());
        let val = resp.result().unwrap();
        assert_eq!(val["generation"], json!(expected_gen));
        let page_ids: Vec<Uuid> = serde_json::from_value(val["revocations"].clone()).unwrap();
        assert!(page_ids.len() <= 500);
        for id in page_ids {
            assert!(collected.insert(id), "duplicate cap_id across pages");
        }
        pages += 1;
        match val.get("next_cursor").and_then(Value::as_u64) {
            Some(next) => cursor = next as usize,
            None => break,
        }
    }

    assert_eq!(pages, 15, "7,500 / 500 = 15 pages");
    assert_eq!(collected, expected_active);

    harness.stop().await;
}

#[tokio::test]
async fn evicts_stalled_write_client_and_releases_per_uid_slot() {
    let harness = IsolationBroker::start_with_limits(
        BrokerServerLimits {
            max_connections: 4,
            max_connections_per_uid: 1,
            max_lane_connections_per_uid: 1,
            max_frame_bytes: 256 * 1024,
            frame_read_timeout: Duration::from_secs(5),
            frame_write_timeout: Duration::from_millis(50),
        },
        UID_FOUNDER,
    );

    let mut stalled = UnixStream::connect(harness.broker.socket_path())
        .await
        .unwrap();
    let req_frame = {
        let payload = serde_json::to_vec(&RpcRequest::new("broker.ping", Value::Null)).unwrap();
        let mut buf = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        buf.extend_from_slice(&payload);
        buf
    };
    {
        use tokio::io::AsyncWriteExt;
        while stalled.write_all(&req_frame).await.is_ok() {}
    }
    drop(stalled);

    let req = RpcRequest::new("broker.ping", Value::Null);
    let resp: RpcResponse = wait_until_async(Duration::from_secs(2), || async {
        let mut fresh = UnixStream::connect(harness.broker.socket_path())
            .await
            .ok()?;
        write_json_frame(&mut fresh, &req, 256 * 1024).await.ok()?;
        FrameReader::new()
            .read_json_frame::<RpcResponse, _>(&mut fresh, 256 * 1024)
            .await
            .ok()?
    })
    .await
    .expect("timed out waiting for evicted per-uid slot release");
    assert!(resp.is_ok());

    harness.stop().await;
}

#[tokio::test]
async fn repeated_revocation_preserves_maximum_known_expiry() {
    let harness = IsolationBroker::start();
    harness.clock.set(1_000);

    let mint = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.mint",
            json!({
                "repo": TEST_REPO,
                "issue": 91,
                "attempt_id": Uuid::new_v4(),
                "account": "primary",
                "ttl_secs": 3600,
            }),
        )
        .await;
    assert!(mint.is_ok());
    let cap_id: Uuid =
        serde_json::from_value(mint.result().unwrap()["claims"]["cap_id"].clone()).unwrap();

    let rev1 = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.revoke",
            json!({ "cap_id": cap_id }),
        )
        .await;
    assert!(rev1.is_ok());

    let rev2 = harness
        .call_as(
            UID_FOUNDER,
            "broker.capability.revoke",
            json!({ "cap_id": cap_id, "exp_unix": 1100 }),
        )
        .await;
    assert!(rev2.is_ok());

    harness.clock.set(1_200);

    let check = harness
        .call_as(
            UID_RELAY,
            "broker.capability.is_revoked",
            json!({ "cap_id": cap_id }),
        )
        .await;
    assert_eq!(check.result().unwrap()["revoked"], json!(true));

    let page = harness
        .call_as(
            UID_RELAY,
            "broker.capability.revocations",
            json!({ "cursor": 0, "limit": 500 }),
        )
        .await;
    let ids: Vec<Uuid> =
        serde_json::from_value(page.result().unwrap()["revocations"].clone()).unwrap();
    assert!(
        ids.contains(&cap_id),
        "re-revocation with shorter expiry must not cause premature pruning"
    );

    harness.stop().await;
}

#[test]
fn capability_registry_prunes_expired_entries_on_mint_and_revoke() {
    let registry = foreman_brokerd::capability::CapabilityRegistry::new();
    let secret = LockedCapabilitySecret::try_generate()
        .unwrap()
        .to_capability_secret()
        .unwrap();

    let minted = registry
        .mint(
            &secret,
            foreman_brokerd::capability::MintCapabilityParams {
                aud: CapabilityAudience::Relay,
                repo: TEST_REPO.to_owned(),
                issue: 1,
                attempt_id: Uuid::new_v4(),
                account: LaneAccount::Primary,
                ttl_secs: 60,
                workflow_grants: Vec::new(),
            },
            1_000,
            |_| true,
        )
        .unwrap();
    let short_rev_id = Uuid::new_v4();
    registry.revoke(short_rev_id, 1_000, Some(1_050)).unwrap();
    assert!(registry.is_revoked(short_rev_id, 1_010));

    let _ = registry
        .mint(
            &secret,
            foreman_brokerd::capability::MintCapabilityParams {
                aud: CapabilityAudience::Relay,
                repo: TEST_REPO.to_owned(),
                issue: 2,
                attempt_id: Uuid::new_v4(),
                account: LaneAccount::Primary,
                ttl_secs: 3600,
                workflow_grants: Vec::new(),
            },
            2_000,
            |_| true,
        )
        .unwrap();
    let page = registry.revocations_page(0, 500, 2_000).unwrap();
    assert!(page.revocations.is_empty());

    let rev = registry
        .revoke(minted.claims.cap_id, 2_000, Some(1_060))
        .unwrap();
    assert!(!rev.was_active);

    let version_before = registry.revocation_version().unwrap();
    let re_rev = registry.revoke(short_rev_id, 2_000, Some(3_600)).unwrap();
    assert_eq!(re_rev.revocation_version, version_before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_token_issuer_singleflight_caches_all_apps_and_reports_live_rate_limits() {
    struct FixedGhClock(DateTime<chrono::Utc>);
    impl foreman_github::Clock for FixedGhClock {
        fn now(&self) -> DateTime<chrono::Utc> {
            self.0
        }
    }

    const BASE_TS: i64 = 1_800_000_000;
    const QA_APP_ID: u64 = 103;
    const QA_APP_SLUG: &str = "example-qa";
    let mock_gh = MockServer::start().await;
    let pem = test_rsa_keypair().private_pem.expose_secret().to_owned();
    let expires_at = FixedClock::new(BASE_TS + 3600).now_utc().to_rfc3339();
    let reset_unix = BASE_TS + 3600;

    let mint_counter = Arc::new(AtomicUsize::new(0));
    let recorded_bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let counter_ref = Arc::clone(&mint_counter);
    let bodies_ref = Arc::clone(&recorded_bodies);
    let exp_ref = expires_at.clone();
    Mock::given(method("POST"))
        .and(path("/app/installations/7001/access_tokens"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("JSON access_tokens body");
            bodies_ref.lock().unwrap().push(body);
            let n = counter_ref.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(201)
                .insert_header("x-ratelimit-resource", "app_tokens")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", format!("{}", 5000 - n))
                .insert_header("x-ratelimit-reset", format!("{reset_unix}"))
                .set_body_json(json!({
                    "token": format!("ghs_live_mint_{n}_0123456789abcdef"),
                    "expires_at": exp_ref,
                }))
        })
        .expect(12)
        .mount(&mock_gh)
        .await;

    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_gh)
        .await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": QA_APP_ID, "slug": QA_APP_SLUG,
        })))
        .expect(1)
        .mount(&mock_gh)
        .await;

    let gh_client = Arc::new(
        GitHubClient::builder()
            .api_base_url(mock_gh.uri())
            .clock(Arc::new(FixedGhClock(FixedClock::new(BASE_TS).now_utc())))
            .governor_config(GovernorConfig {
                mutation_spacing: Duration::ZERO,
                ..GovernorConfig::default()
            })
            .build()
            .expect("build GitHubClient"),
    );

    const SECOND_REPO: &str = "vulcancodehq/foreman-second";
    let dir = TempDir::new().unwrap();
    let socket_path = dir.path().join("live-broker.sock");
    let mut cfg = build_test_config(socket_path.clone());
    cfg.repositories = vec![
        SECOND_REPO.into(),
        "other/private".into(),
        TEST_REPO.into(),
        TEST_REPO.to_uppercase(),
    ];
    let base = cfg;
    let app_json = serde_json::to_value(control_app()).unwrap();
    assert!(app_json.get("organization_projects").is_none());
    let cfg = BrokerConfig {
        control_plane_app: Some(serde_json::from_value(app_json.clone()).unwrap()),
        workflow_app: Some(workflow_app()),
        ..base.clone()
    }
    .validate()
    .unwrap();
    let secrets = test_secrets(&cfg, &pem).unwrap();
    let issuer = Arc::new(GitHubTokenIssuer::new(
        gh_client.clone(),
        Duration::from_secs(u64::try_from(cfg.token_cache_margin_secs).unwrap_or(0)),
    ));
    let rate_limits = issuer.rate_limit_reporter();
    let service = Arc::new(BrokerService::new(
        cfg,
        secrets,
        issuer,
        rate_limits,
        FixedClock::arc(BASE_TS),
    ));

    let cases = [
        (
            PeerRole::Founder,
            "broker.control_plane_token",
            TEST_REPO,
            "foreman",
            BTreeMap::from([
                ("checks".into(), PermissionLevel::Write),
                ("contents".into(), PermissionLevel::Write),
                ("issues".into(), PermissionLevel::Write),
                ("metadata".into(), PermissionLevel::Read),
                ("pull_requests".into(), PermissionLevel::Write),
                ("statuses".into(), PermissionLevel::Read),
            ]),
        ),
        (
            PeerRole::Relay,
            "broker.lane_token",
            TEST_REPO,
            "foreman",
            default_lane_permissions(),
        ),
        (
            PeerRole::Relay,
            "broker.lane_token",
            SECOND_REPO,
            "foreman-second",
            default_lane_permissions(),
        ),
        (
            PeerRole::Reviewer,
            "broker.reviewer_token",
            TEST_REPO,
            "foreman",
            reviewer_permissions(),
        ),
        (
            PeerRole::Qa,
            "broker.qa_token",
            TEST_REPO,
            "foreman",
            qa_permissions(),
        ),
        (
            PeerRole::Qa,
            "broker.qa_evidence_token",
            EVIDENCE_REPO,
            "foreman-evidence",
            qa_evidence_write_permissions(),
        ),
        (
            PeerRole::Qa,
            "broker.qa_evidence_read_token",
            EVIDENCE_REPO,
            "foreman-evidence",
            qa_evidence_read_permissions(),
        ),
        (
            PeerRole::Relay,
            "broker.workflow_push_token",
            TEST_REPO,
            "foreman",
            BTreeMap::from([
                ("contents".into(), PermissionLevel::Write),
                ("workflows".into(), PermissionLevel::Write),
            ]),
        ),
        (
            PeerRole::Relay,
            "broker.workflow_merge_token",
            TEST_REPO,
            "foreman",
            BTreeMap::from([
                ("contents".into(), PermissionLevel::Write),
                ("pull_requests".into(), PermissionLevel::Write),
                ("workflows".into(), PermissionLevel::Write),
            ]),
        ),
    ];

    let mut distinct_tokens = std::collections::HashSet::new();
    for (idx, (role, op, repo, expected_repo_name, expected_perms)) in cases.iter().enumerate() {
        let is_qa = *op == "broker.qa_token";
        if is_qa {
            let first = service
                .handle_request(Some(*role), RpcRequest::new(*op, json!({ "repo": repo })))
                .await;
            let res = first.result().unwrap();
            assert_eq!(res["cached"], false);
            assert!(res.get("app_id").is_none());
            assert!(res.get("app_slug").is_none());
        }
        let mut handles = Vec::new();
        for _ in 0..4 {
            let svc = Arc::clone(&service);
            let role = *role;
            let op = *op;
            let repo = *repo;
            handles.push(tokio::spawn(async move {
                svc.handle_request(Some(role), RpcRequest::new(op, json!({ "repo": repo })))
                    .await
            }));
        }
        let mut tokens = Vec::new();
        for h in handles {
            let resp = h.await.unwrap();
            assert!(resp.is_ok(), "{op} failed: {:?}", resp.error());
            let res = resp.result().unwrap();
            assert_eq!(res["installation_id"], json!(7001));
            if is_qa {
                assert_eq!(res["cached"], true);
                assert_eq!(res["app_id"], QA_APP_ID);
                assert_eq!(res["app_slug"], QA_APP_SLUG);
            } else {
                assert!(res.get("app_id").is_none());
                assert!(res.get("app_slug").is_none());
            }
            tokens.push(res["token"].as_str().unwrap().to_owned());
        }
        assert!(
            tokens.iter().all(|t| t == &tokens[0]),
            "{op} must singleflight"
        );
        assert!(
            distinct_tokens.insert(tokens[0].clone()),
            "{op} for {repo} must mint a distinct token from every other kind/repo"
        );

        let body = recorded_bodies.lock().unwrap()[idx].clone();
        if *role == PeerRole::Founder {
            assert_eq!(body["repositories"], json!(["foreman", "foreman-second"]));
            let sibling = service
                .handle_request(
                    Some(*role),
                    RpcRequest::new(*op, json!({"repo":SECOND_REPO})),
                )
                .await;
            assert_eq!(sibling.result().unwrap()["token"], tokens[0]);
        } else {
            assert_eq!(body["repositories"], json!([expected_repo_name]));
        }
        assert_eq!(body["permissions"], json!(expected_perms));

        let cached_resp = service
            .handle_request(Some(*role), RpcRequest::new(*op, json!({ "repo": repo })))
            .await;
        assert!(cached_resp.is_ok());
        assert_eq!(cached_resp.result().unwrap()["cached"], json!(true));
        assert_eq!(cached_resp.result().unwrap()["token"], json!(tokens[0]));
        assert_eq!(
            cached_resp.result().unwrap()["installation_id"],
            json!(7001)
        );
    }

    let forced = service
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new(
                "broker.control_plane_token",
                json!({"repo": TEST_REPO.to_uppercase(), "force_refresh": true}),
            ),
        )
        .await;
    let fresh = forced.result().unwrap();
    assert_eq!(fresh["cached"], false);
    assert!(!distinct_tokens.contains(fresh["token"].as_str().unwrap()));
    for (role, op, repo, _, _) in cases {
        let resp = service
            .handle_request(Some(role), RpcRequest::new(op, json!({"repo":repo})))
            .await;
        assert_eq!(resp.result().unwrap()["cached"], true);
    }
    assert_eq!(mint_counter.load(Ordering::SeqCst), 10);

    let rl_resp = service
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("broker.rate_limit.snapshot", Value::Null),
        )
        .await;
    assert!(rl_resp.is_ok());
    let snap: RateLimitSnapshot =
        serde_json::from_value(rl_resp.result().unwrap().clone()).unwrap();
    let app_bucket = snap
        .buckets
        .iter()
        .find(|b| b.resource == "app_tokens")
        .expect("app_tokens bucket must be reported in live rate_limit.snapshot");
    assert_eq!(app_bucket.limit, 5000);
    assert_eq!(app_bucket.remaining, 4990);
    assert_eq!(app_bucket.reset_unix, reset_unix);

    for level in ["read", "write"] {
        let mut configured = app_json.clone();
        configured["organization_projects"] = json!(level);
        let cfg = BrokerConfig {
            control_plane_app: Some(serde_json::from_value(configured).unwrap()),
            ..base.clone()
        }
        .validate()
        .unwrap();
        let secrets = BrokerSecrets::try_generate()
            .unwrap()
            .with_control_plane_pem(Some(SecretBytes::try_from_string(pem.clone()).unwrap()));
        let scoped = BrokerService::with_github(cfg, secrets, gh_client.clone());
        let reply = scoped
            .handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new("broker.control_plane_token", json!({"repo": TEST_REPO})),
            )
            .await;
        assert!(reply.is_ok());
        let bodies = recorded_bodies.lock().unwrap();
        let mut expected = bodies[0].clone();
        expected["permissions"]["organization_projects"] = json!(level);
        assert_eq!(bodies.last().unwrap(), &expected);
    }
    let ping_resp = service
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("broker.ping", Value::Null),
        )
        .await;
    assert_eq!(
        ping_resp.result().unwrap()["secrets_loaded"]["reviewer_credential"],
        json!(false)
    );
    let empty_cred_resp = service
        .handle_request(
            Some(PeerRole::Reviewer),
            RpcRequest::new("broker.reviewer_credential", Value::Null),
        )
        .await;
    assert!(empty_cred_resp.is_ok());
    assert_eq!(empty_cred_resp.result().unwrap(), &json!({ "env": {} }));
    let denied_cred_resp = service
        .handle_request(
            Some(PeerRole::Founder),
            RpcRequest::new("broker.reviewer_credential", Value::Null),
        )
        .await;
    assert_eq!(denied_cred_resp.error().unwrap().code, ERR_FORBIDDEN);
}

#[tokio::test]
async fn control_plane_app_is_optional() {
    for (app_installed, pem_loaded) in [(false, false), (true, false), (true, true)] {
        let app = app_installed.then(|| ControlPlaneAppConfig {
            installation_ids: BTreeMap::from([("another".into(), 12)]),
            ..control_app()
        });
        let app_id = app.as_ref().filter(|_| pem_loaded).map(|app| app.app_id);
        let cfg = BrokerConfig {
            control_plane_app: app,
            ..build_test_config(PathBuf::new())
        }
        .validate()
        .unwrap();
        let service = BrokerService::new(
            cfg,
            build_test_secrets().with_control_plane_pem(
                pem_loaded.then(|| SecretBytes::try_from_string("CONTROL_PEM".into()).unwrap()),
            ),
            Arc::new(test_issuer(AtomicClock::arc(123))),
            Arc::new(InMemoryRateLimitReporter::default()),
            AtomicClock::arc(123),
        );
        let ping = service
            .handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new("broker.ping", Value::Null),
            )
            .await;
        assert_eq!(
            ping.result().unwrap()["control_plane_app_configured"],
            app_id.is_some()
        );
        assert_eq!(
            ping.result().unwrap()["control_plane_app_id"],
            json!(app_id)
        );
        let resp = service
            .handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new("broker.control_plane_token", json!({"repo": TEST_REPO})),
            )
            .await;
        assert_eq!(resp.error().unwrap().code, "not_configured");
    }
}

#[test]
fn broker_file_config_accepts_an_optional_workflow_app() {
    let legacy = json!({
        "founder_user": "founder",
        "lane_user": "lane",
        "relay_user": "relay",
        "reviewer_user": "reviewer",
        "repositories": [TEST_REPO],
        "lanes_app": build_test_config(PathBuf::new()).lanes_app,
        "reviewer_app": build_test_config(PathBuf::new()).reviewer_app,
        "reviewer_credential_path": "/unused/reviewer.json",
    });
    for app in [None, Some(workflow_app())] {
        let mut file = legacy.clone();
        if let Some(app) = &app {
            file["workflow_app"] = json!(app);
        }
        let parsed: BrokerFileConfig = serde_json::from_value(file).unwrap();
        assert_eq!(parsed.workflow_app, app);
    }
}

#[test]
fn workflow_app_key_is_loaded_only_from_a_private_file() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str, body: &str, mode| {
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    let key = write("app.pem", LANES_PEM_SENTINEL, 0o600);
    let mut cfg = build_test_config(PathBuf::new());
    cfg.lanes_app.key_path = key.clone();
    cfg.reviewer_app.key_path = key;
    cfg.qa_app = None;
    cfg.evidence_app = None;
    cfg.reviewer_credential_path = dir.path().join("absent.json");
    let load = |cfg: &BrokerConfig| cfg.load_secrets(None, Some(dir.path()));

    assert!(load(&cfg).unwrap().workflow_app_pem.is_none());
    for (mode, loads) in [(0o600, true), (0o644, false)] {
        cfg.workflow_app = Some(AppConfig {
            key_path: write("workflow.pem", WORKFLOW_PEM_SENTINEL, mode),
            ..workflow_app()
        });
        let pem = load(&cfg).ok().and_then(|secrets| secrets.workflow_app_pem);
        assert_eq!(
            pem.as_ref().map(SecretBytes::as_bytes),
            loads.then_some(WORKFLOW_PEM_SENTINEL.as_bytes()),
            "{mode:o}"
        );
    }
}

#[tokio::test]
async fn workflow_tokens_and_grants_require_a_ready_workflow_app() {
    const UNMAPPED_REPO: &str = "another/product";
    for (configured, pem_loaded) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut cfg = build_test_config(PathBuf::new());
        cfg.repositories = vec![
            TEST_REPO.into(),
            UNMAPPED_REPO.into(),
            "Vulcancodehq/API".into(),
        ];
        cfg.workflow_app = configured.then(workflow_app);
        let mut secrets = build_test_secrets();
        if !pem_loaded {
            secrets.workflow_app_pem = None;
        }
        let service = BrokerService::new(
            cfg.validate().unwrap(),
            secrets,
            Arc::new(test_issuer(AtomicClock::arc(123))),
            Arc::new(InMemoryRateLimitReporter::default()),
            AtomicClock::arc(123),
        );
        let call = |role, op: &str, params| {
            service.handle_request(Some(role), RpcRequest::new(op, params))
        };
        let ready = configured && pem_loaded;

        let ping = call(PeerRole::Founder, "broker.ping", Value::Null).await;
        assert_eq!(
            ping.result().unwrap()["workflow_app_repos"],
            if ready {
                json!(["vulcancodehq/api", TEST_REPO])
            } else {
                json!([])
            }
        );
        for (repo, code) in [
            (TEST_REPO, (!ready).then_some(ERR_NOT_CONFIGURED)),
            (UNMAPPED_REPO, Some(ERR_NOT_CONFIGURED)),
        ] {
            let mint = |grants: Value| {
                let mut params = valid_params_for(BrokerOp::CapabilityMint);
                params["repo"] = json!(repo);
                params["workflow_grants"] = grants;
                call(PeerRole::Founder, "broker.capability.mint", params)
            };
            for resp in [
                call(
                    PeerRole::Relay,
                    "broker.workflow_push_token",
                    json!({"repo": repo}),
                )
                .await,
                call(
                    PeerRole::Relay,
                    "broker.workflow_merge_token",
                    json!({"repo": repo}),
                )
                .await,
                mint(workflow_grants(&["ci.yml"])).await,
            ] {
                assert_eq!(
                    resp.error().map(|err| err.code.as_str()),
                    code,
                    "{repo} configured={configured} pem_loaded={pem_loaded}"
                );
                assert!(!format!("{resp:?}").contains("WORKFLOW_PEM_SECRET"));
            }
            assert!(mint(json!([])).await.is_ok());
        }
    }
}

#[tokio::test]
async fn workflow_token_params_are_strict_and_scoped_to_the_workflow_app() {
    let harness = IsolationBroker::start();
    for (op, kind, permissions) in [
        (
            "broker.workflow_push_token",
            TokenKind::WorkflowPush,
            workflow_push_permissions(),
        ),
        (
            "broker.workflow_merge_token",
            TokenKind::WorkflowMerge,
            workflow_merge_permissions(),
        ),
    ] {
        for (params, code) in [
            (
                json!({"repo": TEST_REPO, "permissions": {}}),
                ERR_INVALID_PARAMS,
            ),
            (
                json!({"repo": TEST_REPO, "rejected_token_sha256": vec![0u8; 32]}),
                ERR_INVALID_PARAMS,
            ),
            (json!({"repo": "../foreman"}), ERR_INVALID_PARAMS),
            (json!({"repo": "vulcancodehq/other"}), ERR_REPO_NOT_ALLOWED),
        ] {
            let before = harness.issuer.call_count();
            let resp = harness.call_as(UID_RELAY, op, params).await;
            assert_eq!(resp.error().unwrap().code, code);
            assert_eq!(harness.issuer.call_count(), before);
        }
        let params = json!({"repo": TEST_REPO, "force_refresh": true, "rejected_token_sha256": vec![0u8; 32]});
        assert!(harness.call_as(UID_RELAY, op, params).await.is_ok());
        let issued = harness.issuer.last_issue().unwrap();
        assert_eq!((issued.kind, issued.app_id), (kind, 106));
        assert_eq!(issued.permissions, permissions);
        assert!(issued.force_refresh);
    }
    harness.stop().await;
}

#[tokio::test]
async fn capability_mint_accepts_only_canonical_workflow_grants() {
    let harness = IsolationBroker::start();
    let many: Vec<String> = (0..17).map(|n| format!("w{n:02}.yml")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    for (names, accepted) in [
        (&["a.yml", "b.yaml"][..], true),
        (&many[..16], true),
        (&many[..], false),
        (&["b.yml", "a.yml"], false),
        (&["a.yml", "a.yml"], false),
        (&["../a.yml"], false),
        (&["nested/a.yml"], false),
    ] {
        let grants = workflow_grants(names);
        let mut params = valid_params_for(BrokerOp::CapabilityMint);
        params["workflow_grants"] = grants.clone();
        let resp = harness
            .call_as(UID_FOUNDER, "broker.capability.mint", params)
            .await;
        if accepted {
            assert_eq!(resp.result().unwrap()["claims"]["workflow_grants"], grants);
        } else {
            assert_eq!(resp.error().unwrap().code, ERR_INVALID_PARAMS, "{names:?}");
        }
    }
    harness.stop().await;
}

#[tokio::test]
async fn broker_ping_redacts_internal_telemetry_for_untrusted_lane_roles() {
    let harness = IsolationBroker::start();
    let expected_gen = harness.broker.service().generation().to_string();

    for (uid, role) in [
        (UID_LANE_PRIMARY, "lane_primary"),
        (UID_LANE_ROUTED, "lane_routed"),
    ] {
        let resp = harness.call_as(uid, "broker.ping", Value::Null).await;
        let obj = resp.result().unwrap().as_object().unwrap();
        let keys: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["generation", "role", "status"])
        );
        assert_eq!(
            (&obj["status"], &obj["role"], &obj["generation"]),
            (&json!("ok"), &json!(role), &json!(expected_gen))
        );
        assert!(!serde_json::to_string(obj).unwrap().contains(TEST_REPO));
    }

    for (uid, role) in [
        (UID_FOUNDER, "founder"),
        (UID_RELAY, "relay"),
        (UID_REVIEWER, "reviewer"),
        (UID_QA, "qa"),
    ] {
        let resp = harness.call_as(uid, "broker.ping", Value::Null).await;
        let obj = resp.result().unwrap().as_object().unwrap();
        assert_eq!(obj["role"], json!(role));
        assert_eq!(obj["repositories"], json!([TEST_REPO]));
        assert_eq!(obj["reviewer_app_id"], json!(102));
        assert_eq!(obj["workflow_app_repos"], json!([TEST_REPO]));
        assert_eq!(obj["workflow_claims_supported"], json!(true));
        assert!(
            obj.contains_key("permissions")
                && obj.contains_key("secrets_loaded")
                && obj.contains_key("control_plane_app_configured")
        );
        let founder = role == "founder";
        assert_eq!(
            (obj.get("pid"), obj.get("restart_supported")),
            (
                founder.then_some(&json!(std::process::id())),
                founder.then_some(&json!(true))
            ),
            "{role}"
        );
    }

    harness.stop().await;
}

#[tokio::test]
async fn only_a_parameterless_founder_restart_stops_the_broker() {
    let harness = IsolationBroker::start();
    let generation = harness.broker.service().generation();
    for (uid, params, code) in [
        (UID_LANE_PRIMARY, Value::Null, ERR_FORBIDDEN),
        (UID_LANE_ROUTED, Value::Null, ERR_FORBIDDEN),
        (UID_RELAY, Value::Null, ERR_FORBIDDEN),
        (UID_REVIEWER, Value::Null, ERR_FORBIDDEN),
        (UID_QA, Value::Null, ERR_FORBIDDEN),
        (UID_FOUNDER, json!({"force": true}), "invalid_params"),
    ] {
        let resp = harness.call_as(uid, "broker.restart", params).await;
        assert_eq!(resp.error().unwrap().code, code, "{uid}");
        let ping = harness.call_as(uid, "broker.ping", Value::Null).await;
        assert!(ping.is_ok(), "{uid}");
    }

    let resp = harness
        .call_as(UID_FOUNDER, "broker.restart", json!({}))
        .await;

    assert_eq!(
        resp.result().unwrap(),
        &json!({"ok": true, "pid": std::process::id(), "generation": generation})
    );
    let socket = harness.broker.socket_path().to_owned();
    wait_until_async(Duration::from_secs(5), || async {
        (!socket.exists()).then_some(())
    })
    .await
    .expect("the broker must exit without another signal");
    harness.stop().await;
}
