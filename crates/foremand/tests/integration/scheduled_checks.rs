use std::path::Path;
use std::sync::Arc;

use foreman_contract::check::{CheckSigningKey, sign_check_marker};
use foreman_contract::sha256::canonical_json_digest;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::{ERR_FORBIDDEN, MAX_CONTROL_FRAME_BYTES};
use foremand::test_support::{MockTrackerClient, RecordedCall, test_daemon_config};
use foremand::{ForemandBuilder, InMemoryBrokerClient};
use serde_json::{Value, json};
use tempfile::TempDir;

const CONFIG: &str = "contract: 2\nareas: [app]\ncontrol_issue: 1\nobservations_issue: 2\nmerge:\n  required_checks: [check]\n";

fn connect(socket: &Path) -> SyncUnixRpcClient {
    let config = SyncRpcConfig {
        max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
        ..SyncRpcConfig::default()
    };
    SyncUnixRpcClient::connect(socket, config).unwrap()
}

#[tokio::test]
async fn only_the_founder_socket_publishes_records_and_shows_checks() {
    let dir = TempDir::new().unwrap();
    let pkcs8 = CheckSigningKey::generate_pkcs8().unwrap();
    let key = CheckSigningKey::from_pkcs8(&pkcs8).unwrap();
    let mut config = test_daemon_config(dir.path(), None);
    config.check_founder_public_key = Some(key.public_key());
    let founder_socket = config.socket_path.clone();
    let lane_socket = dir.path().join("run/foremand-lane.sock");
    config.lane_socket_path = Some(lane_socket.clone());
    let github = Arc::new(MockTrackerClient::new(100));
    github.override_response(Arc::new(|state, _, call| match call {
        RecordedCall::RestGet(path) if path.ends_with("/issues/2") => Some(Ok(json!({
            "number": 2, "state": "open", "locked": false,
            "body": "<!-- foreman: observations issue -->"
        }))),
        RecordedCall::RestGet(path) if path.ends_with("/issues/2/comments") => {
            let comments = state.comments.iter().map(|comment| {
                json!({
                    "id": comment["id"], "body": comment["body"],
                    "updated_at": "2027-01-09T00:00:00Z",
                    "performed_via_github_app": {"id": 1234}
                })
            });
            Some(Ok(comments.collect()))
        }
        _ => None,
    }));
    let daemon = ForemandBuilder::new(config)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_tracker_write(github)
        .start()
        .await
        .unwrap();

    let schedule = json!({
        "version": 1, "op": "schedule", "repo": "acme/app", "issue": 2, "check_id": "slow-step",
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "spec": {
            "probe": "reminder", "judge_mode": "never",
            "on_pass": "record_only", "on_fail": "notify_only"
        }
    });
    let marker = sign_check_marker(&key, &schedule).unwrap();
    let result = json!({
        "version": 1, "repo": "acme/app", "issue": 2, "check_id": "slow-step",
        "schedule_digest": canonical_json_digest(&schedule), "verdict": "passed",
        "evaluated_at": "2027-01-11T00:00:00Z", "observed": {"p95_ms": 40}
    });
    let list = json!({"repo": "acme/app"});
    let show = json!({"repo": "acme/app", "check_id": "slow-step"});
    let publish = json!({"repo": "acme/app", "signed_marker": marker});
    let record = json!({"repo": "acme/app", "signed_schedule_marker": marker, "result": result});
    tokio::task::spawn_blocking(move || {
        let call = |op: &str, params: &Value| -> Value {
            let reply = connect(&founder_socket).call(op, params.clone());
            reply.unwrap_or_else(|error| panic!("{op}: {error}"))
        };
        let register = json!({"repo": "acme/app", "config_yaml": CONFIG});
        call("repo.register", &register);
        let published = call("check.publish", &publish);
        assert_eq!(published["delivery"]["status"], "delivered");
        let recorded = call("check.record_outcome", &record);
        assert_eq!(recorded["anchor"]["status"], "delivered");
        assert_eq!(recorded["target"]["status"], "skipped");
        let listed = call("check.list", &list);
        assert_eq!(listed["checks"][0]["state"], "completed");
        let shown = call("check.show", &show);
        assert_eq!(shown["check"]["result"]["observed"]["p95_ms"], 40);

        for (op, params) in [
            ("check.list", &list),
            ("check.show", &show),
            ("check.publish", &publish),
            ("check.record_outcome", &record),
        ] {
            let refused = connect(&lane_socket).call(op, params.clone()).unwrap_err();
            let refused = refused.to_string();
            assert!(refused.contains(ERR_FORBIDDEN), "{op}: {refused}");
        }
    })
    .await
    .unwrap();
    daemon.shutdown().await.unwrap();
}
