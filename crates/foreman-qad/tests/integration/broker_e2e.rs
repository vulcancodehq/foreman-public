//! Real cross-crate E2E test connecting `foreman-qad`'s `UnixQaBrokerClient`
//! to a real in-process `foreman-brokerd` (`BrokerServer`), verifying real UUID
//! `generation` `broker.ping`, `qa_token` (including token caching),
//! `qa_evidence_token`, `qa_evidence_read_token`, and cross-role `ERR_FORBIDDEN`.

use std::time::Duration;

use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_brokerd::traits::TokenKind;
use foreman_ipc::{Clock, current_euid};
use foreman_qad::broker::{BrokerClientError, QaBrokerClient, UnixQaBrokerClient};
use foreman_test_support::{FixedClock, SwitchPeerAuth, UID_QA, UID_REVIEWER, test_uid_role_map};
use secrecy::ExposeSecret;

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
