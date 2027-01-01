use std::path::Path;
use std::sync::Arc;

use foreman_contract::check::{CheckSigningKey, sign_check_marker};
use foreman_contract::sha256::canonical_json_digest;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::{ERR_FORBIDDEN, MAX_CONTROL_FRAME_BYTES};
use foremand::test_support::{
    MockIssue, MockTrackerClient, MockTrackerState, RecordedCall, test_daemon_config,
};
use foremand::{ForemandBuilder, ForemandResult, InMemoryBrokerClient};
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

/// Serves the anchor and its comments, which hold every record that was published.
fn anchor_reply(state: &MockTrackerState, call: &RecordedCall) -> Option<ForemandResult<Value>> {
    match call {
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
    }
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
    github.override_response(Arc::new(|state, _, call| anchor_reply(state, call)));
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

const DEDUP: &str = "<!-- foreman-check-dedup:check-1 -->";
const KEY: &str = "<!-- foreman-check-failure-key:slow -->";

type Search = fn(&Value) -> ForemandResult<Value>;

fn candidate(number: u64, title: &str, body: &str, state: &str, kind: &str) -> Value {
    json!({
        "number": number, "title": title, "body": body, "state": state, "issueType": {"name": kind}
    })
}

fn found(nodes: &[Value], next: Option<&str>) -> ForemandResult<Value> {
    let page = json!({"hasNextPage": next.is_some(), "endCursor": next});
    Ok(json!({"search": {"nodes": nodes, "pageInfo": page}}))
}

fn nothing(_: &Value) -> ForemandResult<Value> {
    found(&[], None)
}

fn on_the_second_page(variables: &Value) -> ForemandResult<Value> {
    if variables["after"] == "next" {
        return found(&[candidate(50, "Old", DEDUP, "CLOSED", "Bug")], None);
    }
    found(&[candidate(51, "Old", "x", "OPEN", "Bug")], Some("next"))
}

fn endless(_: &Value) -> ForemandResult<Value> {
    found(&[], Some("next"))
}

fn unreadable(_: &Value) -> ForemandResult<Value> {
    Ok(json!({"search": {"nodes": [null]}}))
}

fn filing_schedule(check_id: &str, on_fail: &str, target: Option<u64>) -> Value {
    let mut schedule = json!({
        "version": 1, "op": "schedule", "repo": "acme/app", "issue": 2, "check_id": check_id,
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "spec": {
            "probe": "reminder", "judge_mode": "always", "failure_key": "slow",
            "on_pass": "record_only", "on_fail": on_fail
        }
    });
    if let Some(target) = target {
        schedule["target_issue"] = json!(target);
    }
    schedule
}

/// Answers each search with `search`, and refuses a new issue with the status `refusal`.
fn serve(github: &MockTrackerClient, search: Search, refusal: Option<u16>) {
    github.override_response(Arc::new(move |state, _, call| match call {
        RecordedCall::GraphqlQuery(query, variables) if query.contains("search(") => {
            Some(search(variables))
        }
        RecordedCall::Rest { path, .. } if path.ends_with("/issues") => {
            let error = |status| foreman_github::GitHubError::Api {
                status,
                message: "refused".into(),
                body: None,
            };
            refusal.map(|status| Err(error(status).into()))
        }
        _ => anchor_reply(state, call),
    }));
}

#[tokio::test]
async fn a_failed_check_files_one_bug_unless_an_issue_may_already_report_it() {
    let dir = TempDir::new().unwrap();
    let pkcs8 = CheckSigningKey::generate_pkcs8().unwrap();
    let key = CheckSigningKey::from_pkcs8(&pkcs8).unwrap();
    let mut config = test_daemon_config(dir.path(), None);
    config.check_founder_public_key = Some(key.public_key());
    let socket = config.socket_path.clone();
    let github = Arc::new(MockTrackerClient::new(100));
    let daemon = ForemandBuilder::new(config)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_tracker_write(github.clone())
        .start()
        .await
        .unwrap();

    let request = |schedule: &Value, verdict: &str, mode: &str| {
        json!({
            "repo": "acme/app", "signed_schedule_marker": sign_check_marker(&key, schedule).unwrap(),
            "result": {
                "version": 1, "repo": "acme/app", "issue": 2, "check_id": schedule["check_id"],
                "schedule_digest": canonical_json_digest(schedule), "verdict": verdict,
                "evaluated_at": "2027-01-11T00:00:00Z", "observed": {"p95_ms": 90}
            },
            "delivery": {"mode": mode},
            "filing": {"area": "app", "priority": "p2", "case_title_prefix": "Regression: "}
        })
    };
    let plain = filing_schedule("check-1", "file_issue", None);
    let targeted = filing_schedule("check-2", "file_issue", Some(7));
    let silent = filing_schedule("check-3", "notify_only", None);
    let publish = [&plain, &targeted, &silent].map(|schedule| {
        json!({"repo": "acme/app", "signed_marker": sign_check_marker(&key, schedule).unwrap()})
    });
    let file = request(&plain, "failed", "file_failure");
    let reconcile = request(&plain, "failed", "reconcile_failure");
    let file_targeted = request(&targeted, "failed", "file_failure");
    let mut without_terms = file.clone();
    without_terms.as_object_mut().unwrap().remove("filing");
    let unauthorized = [
        request(&silent, "failed", "file_failure"),
        request(&silent, "failed", "reconcile_failure"),
        request(&plain, "passed", "file_failure"),
        without_terms,
    ];
    let complete = request(&plain, "failed", "anchor_only");

    tokio::task::spawn_blocking(move || {
        let record = |params: &Value| {
            let reply = connect(&socket).call("check.record_outcome", params.clone());
            reply.map(|reply| reply["filing"].clone())
        };
        serve(&github, nothing, None);
        let register = json!({"repo": "acme/app", "config_yaml": CONFIG});
        connect(&socket).call("repo.register", register).unwrap();
        for params in publish {
            connect(&socket).call("check.publish", params).unwrap();
        }

        let run = |case: &str, recent: Option<[&str; 4]>, search, refusal, expected: [&str; 2]| {
            let [filed, reconciled] = expected;
            github.state().issues.clear();
            if let Some([title, body, state, kind]) = recent {
                let mut issue = MockIssue::new(title, body, Some(kind), None, vec![]);
                issue.node["state"] = json!(state);
                github.seed_issue("acme/app", 50, issue);
            }
            serve(&github, search, refusal);
            github.clear();
            let answer = record(&reconcile).unwrap();
            assert_eq!(answer["status"], reconciled, "{case}: {answer}");
            assert_eq!(github.write_count(), 0, "{case}");
            let answer = record(&file).unwrap();
            let expected = if filed == "new" { "filed" } else { filed };
            assert_eq!(answer["status"], expected, "{case}: {answer}");
            if matches!(filed, "filed" | "linked") {
                assert_eq!(answer["issue"], 50, "{case}");
            }
            let posts = usize::from(filed == "new" || refusal.is_some());
            assert_eq!(github.write_count(), posts, "{case}");
            if filed == "new" {
                let repeated = record(&file).unwrap();
                assert_eq!(repeated, answer, "{case}");
                assert_eq!(github.write_count(), 1, "{case}");
            }
        };
        let other = "<!-- foreman-check-dedup:check-10 -->";
        let keyed = "Regression: slow";
        for (case, recent, filed) in [
            (
                "an own closed issue",
                ["Old", DEDUP, "CLOSED", "Bug"],
                "filed",
            ),
            ("another check", ["Old", other, "OPEN", "Bug"], "new"),
            ("a keyed title", [keyed, "x", "OPEN", "Bug"], "linked"),
            ("a keyed body", ["Old", KEY, "OPEN", "Bug"], "linked"),
            (
                "a longer title",
                ["Regression: slower", "x", "OPEN", "Bug"],
                "new",
            ),
            ("a closed Bug", [keyed, KEY, "CLOSED", "Bug"], "new"),
            ("a keyed Task", [keyed, KEY, "OPEN", "Task"], "new"),
        ] {
            let is_own = filed == "filed";
            let reconciled = if is_own { "filed" } else { "uncertain" };
            run(
                case,
                Some(recent),
                nothing as Search,
                None,
                [filed, reconciled],
            );
        }
        let old: Search = on_the_second_page;
        run("nothing", None, nothing, None, ["new", "uncertain"]);
        run("an old own issue", None, old, None, ["filed", "filed"]);
        run("many matches", None, endless, None, ["failed", "uncertain"]);
        run("unreadable", None, unreadable, None, ["failed", "failed"]);
        run("refused", None, nothing, Some(422), ["failed", "uncertain"]);
        run("lost", None, nothing, Some(502), ["uncertain", "uncertain"]);

        github.state().issues.clear();
        github.state().milestones = vec![(4, "M1".into())];
        serve(&github, nothing, None);
        let labels = ["area: app", "priority: p0", "spec: ready"].map(Into::into);
        let target = MockIssue::new("Target", "x", Some("Task"), Some("M1"), labels.to_vec());
        github.seed_issue("acme/app", 7, target);
        for (params, labels, milestone) in [
            (
                &file_targeted,
                ["area: app", "priority: p0", "spec: draft"],
                json!(4),
            ),
            (
                &file,
                ["area: app", "priority: p2", "spec: draft"],
                Value::Null,
            ),
        ] {
            github.state().issues.retain(|id, _| id.ends_with("#7"));
            github.clear();
            assert_eq!(record(params).unwrap()["status"], "filed");
            let posted = github.calls().into_iter().find_map(|call| match call {
                RecordedCall::Rest { body, .. } => body,
                _ => None,
            });
            let posted = posted.unwrap();
            assert_eq!(posted["labels"], json!(labels));
            assert_eq!(posted["milestone"], milestone);
            assert_eq!(posted["type"], "Bug");
            let body = posted["body"].as_str().unwrap();
            assert!(body.lines().any(|line| line == KEY), "{body}");
        }

        github.clear();
        github.state().issues.clear();
        for params in &unauthorized {
            assert!(record(params).is_err(), "{params}");
        }
        assert_eq!(record(&complete).unwrap()["status"], "skipped");
        assert_eq!(record(&file).unwrap()["status"], "failed");
        assert_eq!(github.write_count(), 1);
    })
    .await
    .unwrap();
    daemon.shutdown().await.unwrap();
}
