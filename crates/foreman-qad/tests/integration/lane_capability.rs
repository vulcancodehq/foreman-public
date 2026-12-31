use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use foreman_protocol::{
    CapClaims, ERR_CAPABILITY_REVOKED, ERR_UNAUTHORIZED_CAPABILITY, LaneAccount, PeerRole,
    RpcRequest, RpcResponse,
};
use foreman_qa::test_support::{MockQaGitHub, MockQaGitHubSpec, make_qa_png};
use foreman_qa::{QaStatusProjection, sha256_hex};
use foreman_qad::broker::BrokerClientError;
use foreman_qad::peer::QaChannel;
use foreman_qad::rpc::{
    ERR_BROKER_ERROR, ERR_CANCELLED, ERR_FORBIDDEN, ERR_GITHUB_ERROR, ERR_INVALID_PARAMS,
    ERR_QA_ERROR,
};
use foreman_store::{QaRunRecord, Store};
use foreman_test_support::{FakeCapabilityBroker, UID_FOUNDER, lane_claims};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::qad_e2e::{APP_IDS, TestRig, hex_n, managed_assessment, spawn_qad};

const NOW: i64 = 1_700_000_200;
const REPO: &str = "acme/app";
const ISSUE: u64 = 12;
const SIBLING: u64 = 13;

const OWN_PR: u64 = 7;
const SIBLING_PR: u64 = 8;
const FORK_PR: u64 = 9;
const DELETED_FORK_PR: u64 = 10;
const MISSING_PR: u64 = 11;
const FAILING_PR: u64 = 12;

struct Lanes {
    rig: TestRig,
    github: MockServer,
    head_on_github: Arc<Mutex<Option<String>>>,
    head: String,
    base: String,
    _dir: TempDir,
}

impl Lanes {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (head, base) = (hex_n('a', 40), hex_n('b', 40));
        let head_on_github = Arc::new(Mutex::new(Some(head.clone())));
        let github = mock_github(&head, &base, Arc::clone(&head_on_github)).await;
        let store = Store::open(dir.path().join("qad.db")).unwrap();
        store
            .upsert_qa_run(assessed_run(&head, &base))
            .await
            .unwrap();
        let shot = make_qa_png(8, 8, [8, 24, 32, 255], None);
        let rig = spawn_qad(
            dir.path(),
            github.uri(),
            store,
            (BTreeMap::from([("header".to_owned(), shot)]), ""),
            (UID_FOUNDER, Default::default()),
        );
        Self {
            rig,
            github,
            head_on_github,
            head,
            base,
            _dir: dir,
        }
    }

    async fn call(
        &self,
        (channel, role): (QaChannel, PeerRole),
        op: &str,
        params: Value,
    ) -> RpcResponse {
        self.rig
            .svc
            .handle_request(channel, Some(role), RpcRequest::new(op, params))
            .await
    }

    async fn lane_error_code(&self, claims: &CapClaims, op: &str, params: Value) -> Option<String> {
        let role = match claims.account {
            LaneAccount::Primary => PeerRole::LanePrimary,
            LaneAccount::Routed => PeerRole::LaneRouted,
        };
        let params = with_capability(params, json!(self.sign(claims)));
        let response = self.call((QaChannel::Lane, role), op, params).await;
        response.error().map(|error| error.code.clone())
    }

    fn sign(&self, claims: &CapClaims) -> String {
        self.rig.broker.capabilities.sign(claims)
    }

    fn calls(&self, repo: &str, pr: u64, head: &str) -> [(&'static str, Value); 3] {
        let revision = json!({ "repo": repo, "pr": pr, "head_sha": head, "base_sha": self.base });
        let publish = json!({
            "repo": repo, "pr": pr, "head_sha": head,
            "rounds": [{
                "review_id": hex_n('e', 64), "receipt_sha256": sha256_hex(b"{}"),
                "run": "header-check", "verdict": "passed"
            }]
        });
        [
            ("qa.status", revision.clone()),
            ("qa.gate", revision),
            ("qa.publish", publish),
        ]
    }

    fn move_head(&self, head: Option<&str>) {
        *self.head_on_github.lock().unwrap() = head.map(ToOwned::to_owned);
    }

    async fn github_calls(&self) -> Vec<String> {
        let requests = self.github.received_requests().await.unwrap();
        requests
            .iter()
            .map(|request| format!("{} {}", request.method, request.url.path()))
            .collect()
    }

    fn token_calls(&self) -> usize {
        self.rig.broker.qa_token_calls.load(Ordering::SeqCst)
    }

    async fn stored_runs(&self) -> Vec<QaRunRecord> {
        let store = self.rig.svc.store();
        store
            .list_qa_runs_for_pr_head(REPO, OWN_PR, &self.head)
            .await
            .unwrap()
    }

    async fn stop(self) {
        self.rig.tx.send(true).unwrap();
        self.rig.task.await.unwrap().unwrap();
        self.rig.svc.store().shutdown().await.unwrap();
    }
}

async fn mock_github(
    head: &str,
    base: &str,
    current_head: Arc<Mutex<Option<String>>>,
) -> MockServer {
    let github = MockServer::start().await;
    let spec = MockQaGitHubSpec {
        evidence_repo: "acme/qa-evidence",
        product_repo: REPO,
        pr: OWN_PR,
        head_sha: head,
        commit_ev: &hex_n('3', 40),
        app_ids: APP_IDS,
        review_id_gh: 901,
        gate_check_id: 8801,
    };
    MockQaGitHub::mount_dynamic(&github, spec, None).await;
    let same_repo = json!({ "full_name": "Acme/App" });
    for (pr, branch, repo) in [
        (OWN_PR, "feat/12-own", same_repo.clone()),
        (SIBLING_PR, "feat/13-sibling", same_repo),
        (FORK_PR, "feat/12-fork", json!({ "full_name": "fork/app" })),
        (DELETED_FORK_PR, "feat/12-gone", Value::Null),
    ] {
        let (base, head) = (base.to_owned(), Arc::clone(&current_head));
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO}/pulls/{pr}")))
            .respond_with(move |_: &Request| match &*head.lock().unwrap() {
                Some(head) => ResponseTemplate::new(200).set_body_json(json!({
                    "state": "open",
                    "head": { "sha": head, "ref": branch, "repo": repo },
                    "base": {
                        "sha": base, "ref": "main",
                        "repo": { "full_name": REPO, "default_branch": "main" }
                    },
                })),
                None => ResponseTemplate::new(404).set_body_json(json!({ "message": "no" })),
            })
            .with_priority(1)
            .mount(&github)
            .await;
    }
    for (pr, status) in [(MISSING_PR, 404), (FAILING_PR, 500)] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO}/pulls/{pr}")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "message": "no" })))
            .with_priority(1)
            .mount(&github)
            .await;
    }
    github
}

fn assessed_run(head: &str, base: &str) -> QaRunRecord {
    serde_json::from_value(json!({
        "run_id": "assessed", "repo": REPO, "pr": OWN_PR, "head_sha": head, "base_sha": base,
        "review_id": hex_n('e', 64), "stable_id": hex_n('f', 64), "run_name": "header-check",
        "viewport_key": "desktop", "dep_manifest_hash": base, "recipe_revision": base,
        "actual_screenshot_sha256": hex_n('0', 64), "stage": "done", "verdict": "passed",
        "baseline_hit": false, "evidence_commit": hex_n('3', 40), "findings_json": "[]",
        "result_json": "{}", "started_at": NOW, "ended_at": NOW
    }))
    .unwrap()
}

fn with_capability(mut params: Value, capability: Value) -> Value {
    params["capability"] = capability;
    params
}

fn lane(issue: u64) -> CapClaims {
    lane_claims(REPO, issue, LaneAccount::Primary, NOW + 3600)
}

fn unconfigured_app() -> BrokerClientError {
    BrokerClientError::Rpc {
        code: "not_configured".to_owned(),
        message: "qa_app is not configured".to_owned(),
    }
}

#[tokio::test]
async fn every_lane_operation_refuses_an_unproven_lane_before_it_reads_or_changes_anything() {
    let lanes = Lanes::start().await;
    let capabilities = &lanes.rig.broker.capabilities;
    let unauthorized = ERR_UNAUTHORIZED_CAPABILITY;
    let stored = lanes.stored_runs().await;
    let mut calls: Vec<_> = lanes.calls(REPO, OWN_PR, &lanes.head).into();
    for (_, params) in &mut calls {
        params["unexpected"] = json!("only a proven lane has its parameters checked");
    }
    let refuse = async |role: PeerRole, name: &str, capability: Option<Value>, code: &str| {
        *lanes.rig.broker.qa_token_error.lock().unwrap() = Some(unconfigured_app());
        for (op, params) in calls.clone() {
            let params = match &capability {
                Some(capability) => with_capability(params, capability.clone()),
                None => params,
            };
            let response = lanes.call((QaChannel::Lane, role), op, params).await;
            let error = response
                .error()
                .unwrap_or_else(|| panic!("{role:?}, {name}: {op} passed"));
            assert_eq!(error.code, code, "{role:?}, {name}: {op}");
        }
    };
    for (role, account, other_account) in [
        (
            PeerRole::LanePrimary,
            LaneAccount::Primary,
            LaneAccount::Routed,
        ),
        (
            PeerRole::LaneRouted,
            LaneAccount::Routed,
            LaneAccount::Primary,
        ),
    ] {
        let own = lane_claims(REPO, ISSUE, account, NOW + 3600);
        let sign = |claims: CapClaims| Some(json!(capabilities.sign(&claims)));
        let valid = sign(own.clone());
        let revoked = lane_claims(REPO, ISSUE, account, NOW + 3600);
        capabilities.revoke(revoked.cap_id);
        let forged = FakeCapabilityBroker::arc().sign(&own);
        let expired = CapClaims {
            exp_unix: NOW,
            ..own.clone()
        };
        let elsewhere = lane_claims("acme/other", ISSUE, account, NOW + 3600);
        let of_other_account = CapClaims {
            account: other_account,
            ..own
        };
        for (name, capability, code) in [
            ("missing", None, unauthorized),
            ("empty", Some(json!("")), unauthorized),
            ("malformed", Some(json!("v1.a.b")), unauthorized),
            ("number", Some(json!(5)), ERR_INVALID_PARAMS),
            ("null", Some(Value::Null), ERR_INVALID_PARAMS),
            ("forged", Some(json!(forged)), unauthorized),
            ("expired", sign(expired), unauthorized),
            ("other account", sign(of_other_account), unauthorized),
            ("other repository", sign(elsewhere), unauthorized),
            ("revoked", sign(revoked), ERR_CAPABILITY_REVOKED),
            ("valid", valid.clone(), ERR_INVALID_PARAMS),
        ] {
            refuse(role, name, capability, code).await;
        }
        capabilities.set_reachable(false);
        refuse(role, "broker down", valid.clone(), ERR_BROKER_ERROR).await;
        capabilities.set_reachable(true);
        capabilities.restart();
        refuse(role, "broker restarted", valid, unauthorized).await;
    }
    for repo in [Value::Null, json!("not a repository")] {
        for (_, params) in &mut calls {
            params["repo"] = repo.clone();
        }
        for (op, params) in calls.clone() {
            let code = lanes.lane_error_code(&lane(ISSUE), op, params).await;
            assert_eq!(code.as_deref(), Some(ERR_INVALID_PARAMS), "{op}: {repo}");
        }
    }

    assert_eq!(lanes.token_calls(), 0);
    assert!(lanes.github_calls().await.is_empty());
    assert_eq!(lanes.stored_runs().await, stored);
    lanes.stop().await;
}

#[tokio::test]
async fn a_lane_acts_only_on_the_current_head_of_pull_requests_of_its_issue() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let stored = lanes.stored_runs().await;
    let unknown = hex_n('d', 40);
    for (claims, pr, head, code) in [
        (&own, SIBLING_PR, &lanes.head, ERR_FORBIDDEN),
        (&own, FORK_PR, &lanes.head, ERR_FORBIDDEN),
        (&own, DELETED_FORK_PR, &lanes.head, ERR_FORBIDDEN),
        (&own, MISSING_PR, &lanes.head, ERR_FORBIDDEN),
        (&own, FAILING_PR, &lanes.head, ERR_GITHUB_ERROR),
        (&lane(SIBLING), OWN_PR, &lanes.head, ERR_FORBIDDEN),
        (&own, OWN_PR, &unknown, ERR_FORBIDDEN),
        (&lane(SIBLING), OWN_PR, &lanes.head, ERR_FORBIDDEN),
    ] {
        for (op, params) in lanes.calls(REPO, pr, head) {
            let before = lanes.github_calls().await.len();
            let refused = lanes.lane_error_code(claims, op, params).await;
            assert_eq!(refused.as_deref(), Some(code), "{op} {pr} {head}");
            assert_eq!(
                lanes.github_calls().await[before..],
                [format!("GET /repos/{REPO}/pulls/{pr}")],
                "{op} {pr} {head}"
            );
        }
    }
    assert_eq!(lanes.stored_runs().await, stored);

    let resumed = lane_claims("Acme/App", ISSUE, LaneAccount::Routed, NOW + 3600);
    for claims in [&own, &resumed] {
        let [status, gate, _] = lanes.calls("ACME/app", OWN_PR, &lanes.head);
        for (on_github, (op, params)) in [(None, status), (Some(&*lanes.head), gate)] {
            lanes.move_head(on_github);
            let tokens = lanes.token_calls();
            let code = lanes.lane_error_code(claims, op, params).await;
            assert_eq!(code, None, "{op}, on GitHub: {on_github:?}");
            assert_eq!(lanes.token_calls(), tokens + 1, "{op}");
        }
    }
    let [.., (op, params)] = lanes.calls(REPO, OWN_PR, &lanes.head);
    let tokens = lanes.token_calls();
    assert_eq!(lanes.lane_error_code(&own, op, params).await, None);
    assert_eq!(lanes.token_calls(), tokens + 1);
    let posted = format!("POST /repos/{REPO}/pulls/{OWN_PR}/reviews");
    assert!(lanes.github_calls().await.contains(&posted));
    assert_eq!(lanes.stored_runs().await, stored);
    lanes.stop().await;
}

#[tokio::test]
async fn a_displaced_head_is_refused_however_the_daemon_learned_of_its_successor() {
    let lanes = Lanes::start().await;
    let (own, sibling) = (lane(ISSUE), lane(SIBLING));
    let displaced = lanes.head.clone();
    let (current, unknown) = (hex_n('c', 40), hex_n('d', 40));
    let founder = (QaChannel::Founder, PeerRole::Founder);
    let [status_displaced, _, publish_displaced] = lanes.calls(REPO, OWN_PR, &displaced);
    let png = make_qa_png(8, 8, [8, 24, 32, 255], None);
    let managed = managed_assessment(OWN_PR, &displaced, &lanes.base, &png);
    let mut unmanaged = managed.clone();
    unmanaged.as_object_mut().unwrap().remove("run_id");
    unmanaged["screens"][0]["run_name"] = json!("second-check");
    let [status_unknown, ..] = lanes.calls(REPO, OWN_PR, &unknown);

    for observer in [
        "another lookup",
        "a sibling lane",
        "the lane's own publication",
        "a founder publication",
        "a gate revocation",
        "a managed assessment",
        "an assessment that publishes",
    ] {
        lanes.move_head(Some(&displaced));
        let (op, params) = status_displaced.clone();
        let code = lanes.lane_error_code(&own, op, params).await;
        assert_eq!(code, None, "{observer}");
        lanes.move_head(Some(&current));
        let (op, params) = publish_displaced.clone();
        let (seen, expected) = match observer {
            "another lookup" => {
                let (op, params) = status_unknown.clone();
                let code = lanes.lane_error_code(&own, op, params).await;
                (code, Some(ERR_FORBIDDEN))
            }
            "a sibling lane" => {
                let code = lanes.lane_error_code(&sibling, op, params).await;
                (code, Some(ERR_FORBIDDEN))
            }
            "the lane's own publication" => {
                let code = lanes.lane_error_code(&own, op, params).await;
                (code, Some(ERR_QA_ERROR))
            }
            _ => {
                let (op, params, expected) = match observer {
                    "a founder publication" => (op, params, Some(ERR_QA_ERROR)),
                    "a gate revocation" => {
                        ("qa.revoke_non_ui_gate", status_displaced.1.clone(), None)
                    }
                    "a managed assessment" => ("qa.assess", managed.clone(), Some(ERR_CANCELLED)),
                    _ => ("qa.assess", unmanaged.clone(), Some(ERR_QA_ERROR)),
                };
                let response = lanes.call(founder, op, params).await;
                (response.error().map(|error| error.code.clone()), expected)
            }
        };
        assert_eq!(seen.as_deref(), expected, "{observer}");

        let stored = lanes.stored_runs().await;
        for (op, params) in lanes.calls(REPO, OWN_PR, &displaced) {
            let before = lanes.github_calls().await.len();
            let code = lanes.lane_error_code(&own, op, params).await;
            assert_eq!(code.as_deref(), Some(ERR_FORBIDDEN), "{observer}: {op}");
            let lookup = format!("GET /repos/{REPO}/pulls/{OWN_PR}");
            assert_eq!(
                lanes.github_calls().await[before..],
                [lookup],
                "{observer}: {op}"
            );
        }
        assert_eq!(lanes.stored_runs().await, stored, "{observer}");
    }

    lanes.move_head(None);
    let [(op, params), ..] = lanes.calls(REPO, OWN_PR, &current);
    assert_eq!(lanes.lane_error_code(&own, op, params).await, None);
    lanes.stop().await;
}

#[tokio::test]
async fn a_lane_gate_is_not_written_to_a_head_that_moved_unobserved() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let current = hex_n('c', 40);
    let posted = format!("POST /repos/{REPO}/check-runs");
    let [status_displaced, gate_displaced, _] = lanes.calls(REPO, OWN_PR, &lanes.head);
    let [status_current, gate_current, _] = lanes.calls(REPO, OWN_PR, &current);
    let founder_gate = gate_displaced.clone();
    let (displaced, current) = (Some(&*lanes.head), Some(&*current));
    for (on_github, (op, params), code, writes) in [
        (displaced, status_displaced.clone(), None, 0),
        (None, gate_displaced.clone(), Some(ERR_FORBIDDEN), 0),
        (current, status_displaced.clone(), None, 0),
        (current, gate_displaced, Some(ERR_FORBIDDEN), 0),
        (current, status_displaced, Some(ERR_FORBIDDEN), 0),
        (None, status_current, None, 0),
        (current, gate_current, None, 1),
    ] {
        lanes.move_head(on_github);
        let before = lanes.github_calls().await.len();
        let step = format!("{op} {}, on GitHub: {on_github:?}", params["head_sha"]);
        let refused = lanes.lane_error_code(&own, op, params).await;
        assert_eq!(refused.as_deref(), code, "{step}");
        let calls = lanes.github_calls().await.split_off(before);
        let written = calls.iter().filter(|call| **call == posted).count();
        assert_eq!(written, writes, "{step}: {calls:?}");
    }

    let before = lanes.github_calls().await.len();
    let (op, params) = founder_gate;
    let founder = (QaChannel::Founder, PeerRole::Founder);
    assert!(lanes.call(founder, op, params).await.is_ok());
    let calls = lanes.github_calls().await.split_off(before);
    assert!(calls.contains(&posted), "{calls:?}");
    assert!(!calls.contains(&format!("GET /repos/{REPO}/pulls/{OWN_PR}")));
    lanes.stop().await;
}

#[tokio::test]
async fn only_a_proven_lane_learns_that_the_qa_app_is_unconfigured() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let revoked = lane(ISSUE);
    lanes.rig.broker.capabilities.revoke(revoked.cap_id);
    let lane_peer = (QaChannel::Lane, PeerRole::LanePrimary);
    let [status, gate, publish] = lanes.calls(REPO, SIBLING_PR, &lanes.head);
    let mut required = status.clone();
    required.1["visual_qa_required_check"] = json!(true);
    for (claims, (op, params), code) in [
        (&revoked, status.clone(), Some(ERR_CAPABILITY_REVOKED)),
        (&own, status, None),
        (&own, required, Some(ERR_BROKER_ERROR)),
        (&own, gate, Some(ERR_BROKER_ERROR)),
        (&own, publish, Some(ERR_BROKER_ERROR)),
    ] {
        *lanes.rig.broker.qa_token_error.lock().unwrap() = Some(unconfigured_app());
        let params = with_capability(params, json!(lanes.sign(claims)));
        let response = lanes.call(lane_peer, op, params).await;
        let refused = response.error().map(|error| error.code.as_str());
        assert_eq!(refused, code, "{op}");
        if let Some(projection) = response.result() {
            assert_eq!(projection["unavailable_reason"], "qa_app_unconfigured");
            assert_eq!(projection["checks_readable"], false);
            serde_json::from_value::<QaStatusProjection>(projection.clone()).unwrap();
        }
    }
    assert!(lanes.github_calls().await.is_empty());
    lanes.stop().await;
}

#[tokio::test]
async fn the_founder_needs_no_capability_and_a_capability_opens_no_founder_operation() {
    let lanes = Lanes::start().await;
    let own = json!(lanes.sign(&lane(ISSUE)));
    let founder = PeerRole::Founder;
    for channel in [QaChannel::Lane, QaChannel::Founder] {
        for (op, params) in lanes.calls(REPO, OWN_PR, &lanes.head) {
            for (capability, code) in [
                (None, None),
                (Some(json!("ignored")), None),
                (Some(json!(5)), Some(ERR_INVALID_PARAMS)),
            ] {
                let params = match capability {
                    Some(capability) => with_capability(params.clone(), capability),
                    None => params.clone(),
                };
                let response = lanes.call((channel, founder), op, params).await;
                let refused = response.error().map(|error| error.code.as_str());
                assert_eq!(refused, code, "{channel:?}: {op}: {response:?}");
            }
        }
    }
    let png = make_qa_png(8, 8, [8, 24, 32, 255], None);
    let [(_, revision), ..] = lanes.calls(REPO, OWN_PR, &lanes.head);
    for role in [PeerRole::LanePrimary, PeerRole::LaneRouted, founder] {
        let peer = (QaChannel::Lane, role);
        let ping = lanes.call(peer, "qa.ping", json!({})).await;
        assert_eq!(ping.result().unwrap()["workflow_claims_supported"], true);
        for (op, params) in [
            (
                "qa.assess",
                managed_assessment(OWN_PR, &lanes.head, &lanes.base, &png),
            ),
            ("qa.cancel", json!({ "repo": REPO, "pr": OWN_PR })),
            ("qa.revoke_non_ui_gate", revision.clone()),
            ("qa.watch_events", json!({})),
            ("qa.restart", json!({})),
        ] {
            for params in [params.clone(), with_capability(params, own.clone())] {
                let response = lanes.call(peer, op, params).await;
                let refused = response.error().unwrap();
                assert_eq!(refused.code, ERR_FORBIDDEN, "{role:?}: {op}");
            }
        }
    }
    lanes.stop().await;
}
