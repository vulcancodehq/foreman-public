//! Real cross-crate E2E test connecting `foreman-qad`'s `UnixQaBrokerClient`
//! to a real in-process `foreman-brokerd` (`BrokerServer`), verifying real UUID
//! `generation` `broker.ping`, `qa_token` (including token caching),
//! `qa_evidence_token`, `qa_evidence_read_token`, and cross-role `ERR_FORBIDDEN`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_brokerd::traits::TokenKind;
use foreman_github::GitHubClient;
use foreman_ipc::{Clock, current_euid};
use foreman_protocol::{
    ERR_BROKER_ERROR, ERR_CAPABILITY_REVOKED, ERR_UNAUTHORIZED_CAPABILITY, PeerRole, RpcRequest,
    RpcResponse,
};
use foreman_qa::test_support::{MockCapture, MockVision};
use foreman_qad::broker::{BrokerClientError, QaBrokerClient, UnixQaBrokerClient};
use foreman_qad::config::QadConfig;
use foreman_qad::peer::QaChannel;
use foreman_qad::service::{QaAssessor, QadDependencies, QadService};
use foreman_store::Store;
use foreman_test_support::{FixedClock, SwitchPeerAuth, UID_QA, UID_REVIEWER, test_uid_role_map};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::MockServer;

use super::qad_e2e::{hex_n, mount_owned_pull, qad_system_layer};

const APP_REPO: &str = "acme/app";
const EVIDENCE_REPO: &str = "acme/qa-evidence";
const BASE_TS: i64 = 1_800_000_000;

#[tokio::test]
async fn qad_broker_client_talks_to_real_brokerd_with_caching_and_role_isolation() {
    let my_uid = current_euid();
    let auth = SwitchPeerAuth::arc(UID_QA);
    let issuer = FakeTokenIssuer::with_response(|n, req| {
        let mut token = FakeTokenIssuer::issued_token(
            req,
            format!("ghs_broker_app{}_call{n}", req.app_id),
            FixedClock::new(BASE_TS + 3600).now_utc(),
        );
        token.app_slug = (req.kind == TokenKind::Qa).then(|| "example-qa".to_owned());
        Ok(token)
    })
    .with_cache();
    let broker =
        TestBrokerHarness::start(auth.clone(), FixedClock::arc(BASE_TS), issuer, |socket| {
            let config =
                test_config(socket, APP_REPO, Some(EVIDENCE_REPO), test_uid_role_map()).unwrap();
            let secrets = test_secrets(&config, "TEST_PEM").unwrap();
            (config, secrets)
        })
        .unwrap();
    let expected_gen = broker.service().generation();
    let broker_sock = broker.socket_path();

    let client =
        UnixQaBrokerClient::with_options(broker_sock, Duration::from_secs(10), Some(my_uid));

    let ping = client.ping().await.unwrap();
    assert_eq!(ping.status, "ok");
    assert_eq!(ping.generation, expected_gen);
    assert_eq!(ping.role, "qa");

    let wrong_uid = my_uid.wrapping_add(1);
    let mismatched =
        UnixQaBrokerClient::with_options(broker_sock, Duration::from_secs(10), Some(wrong_uid));
    assert!(matches!(
        mismatched.ping().await,
        Err(BrokerClientError::PeerUidMismatch { expected, actual })
            if expected == wrong_uid && actual == my_uid
    ));

    let t1 = client.qa_token(APP_REPO).await.unwrap();
    assert!(!t1.cached);
    assert!(t1.token.expose_secret().starts_with("ghs_broker_app103_"));
    let t2 = client.qa_token(APP_REPO).await.unwrap();
    assert!(t2.cached);
    assert_eq!(t1.token.expose_secret(), t2.token.expose_secret());
    for token in [t1, t2] {
        assert_eq!(token.app_id, Some(103));
        assert_eq!(token.app_slug.as_deref(), Some("example-qa"));
    }

    let ev_w = client.qa_evidence_token(EVIDENCE_REPO).await.unwrap();
    assert!(ev_w.token.expose_secret().starts_with("ghs_broker_app104_"));
    assert_eq!(ev_w.app_slug, None);
    let ev_r = client.qa_evidence_read_token(EVIDENCE_REPO).await.unwrap();
    assert!(ev_r.token.expose_secret().starts_with("ghs_broker_app104_"));

    auth.set_uid(UID_REVIEWER);
    let client_as_reviewer =
        UnixQaBrokerClient::with_options(broker_sock, Duration::from_secs(10), Some(my_uid));
    for res in [
        client_as_reviewer.qa_token(APP_REPO).await,
        client_as_reviewer.qa_evidence_token(EVIDENCE_REPO).await,
        client_as_reviewer
            .qa_evidence_read_token(EVIDENCE_REPO)
            .await,
    ] {
        assert!(
            matches!(res, Err(BrokerClientError::Rpc { ref code, .. }) if code == "forbidden"),
            "expected forbidden for cross-role QA broker call, got {res:?}"
        );
    }

    broker.shutdown().await.unwrap();
}

fn error_code(response: &RpcResponse) -> Option<&str> {
    response.error().map(|error| error.code.as_str())
}

#[tokio::test]
async fn a_lane_capability_works_only_while_the_live_broker_vouches_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let github = MockServer::start().await;
    let (head, base) = (hex_n('a', 40), hex_n('b', 40));
    mount_owned_pull(&github, 7, &head).await;
    let issuer = FakeTokenIssuer::static_token("ghs_qa", FixedClock::new(BASE_TS).now_utc());
    let broker = TestBrokerHarness::start(
        SwitchPeerAuth::arc(UID_QA),
        FixedClock::arc(BASE_TS),
        issuer,
        |socket| {
            let config =
                test_config(socket, APP_REPO, Some(EVIDENCE_REPO), test_uid_role_map()).unwrap();
            let secrets = test_secrets(&config, "TEST_PEM").unwrap();
            (config, secrets)
        },
    )
    .unwrap();
    let client = UnixQaBrokerClient::with_options(
        broker.socket_path(),
        Duration::from_secs(10),
        Some(current_euid()),
    );
    let capture = MockCapture::new(BTreeMap::new());
    let vision = MockVision::new(Vec::new(), Arc::clone(&capture.active_captures));
    let layer = qad_system_layer(dir.path(), &github.uri());
    let service = QadService::new(
        QadConfig::from_layers(layer, None, dir.path()).unwrap(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        QadDependencies {
            broker: Arc::new(client),
            github: Arc::new(
                GitHubClient::builder()
                    .api_base_url(github.uri())
                    .build()
                    .unwrap(),
            ),
            executor: Arc::new(capture),
            assessor: QaAssessor::Injected(Arc::new(vision)),
            clock: FixedClock::arc(BASE_TS),
        },
    );
    let founder = async |op: &str, params: Value| {
        let request = RpcRequest::new(op, params);
        let response = broker
            .service()
            .handle_request(Some(PeerRole::Founder), request)
            .await;
        response.result().unwrap().clone()
    };
    let mint = async || {
        let minted = founder(
            "broker.capability.mint",
            json!({
                "repo": APP_REPO, "issue": 12, "attempt_id": Uuid::new_v4(), "account": "primary",
                "ttl_secs": 3600
            }),
        )
        .await;
        (minted["token"].clone(), minted["claims"]["cap_id"].clone())
    };
    let status = async |role: PeerRole, capability: &Value| {
        let params = json!({
            "repo": APP_REPO, "pr": 7, "head_sha": head, "base_sha": base,
            "capability": capability
        });
        let request = RpcRequest::new("qa.status", params);
        service
            .handle_request(QaChannel::Lane, Some(role), request)
            .await
    };

    let (first, first_id) = mint().await;
    let (second, _) = mint().await;
    for capability in [&first, &second] {
        let response = status(PeerRole::LanePrimary, capability).await;
        assert_eq!(error_code(&response), None, "{response:?}");
        let response = status(PeerRole::LaneRouted, capability).await;
        assert_eq!(error_code(&response), Some(ERR_UNAUTHORIZED_CAPABILITY));
    }
    founder("broker.capability.revoke", json!({ "cap_id": first_id })).await;
    let revoked = status(PeerRole::LanePrimary, &first).await;
    assert_eq!(error_code(&revoked), Some(ERR_CAPABILITY_REVOKED));
    let unaffected = status(PeerRole::LanePrimary, &second).await;
    assert_eq!(error_code(&unaffected), None);

    broker.shutdown().await.unwrap();
    let unconfirmed = status(PeerRole::LanePrimary, &second).await;
    assert_eq!(error_code(&unconfirmed), Some(ERR_BROKER_ERROR));
    service.store().shutdown().await.unwrap();
}
