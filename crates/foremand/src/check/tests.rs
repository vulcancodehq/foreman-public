use std::sync::Arc;

use foreman_contract::check::{CheckSigningKey, sign_check_marker};
use foreman_contract::sha256::canonical_json_digest;
use foreman_ipc::SystemClock;
use foreman_protocol::{CheckState, CheckVerdict};
use foreman_store::{RepoRecord, SchemaProfile, Store, StoreConfig};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::test_support::{MockTrackerClient, RecordedCall, test_daemon_config};
use crate::{DaemonConfig, InMemoryBrokerClient, SidecarEndpoints};

const REPO: &str = "acme/app";
const CONFIG: &str = "contract: 2\nareas: [app]\ncontrol_issue: 1\nobservations_issue: 2\nmerge:\n  required_checks: [check]\n";
const APP: u64 = 1234;

struct Fixture {
    _dir: TempDir,
    core: Arc<DaemonCore>,
    github: Arc<MockTrackerClient>,
    key: CheckSigningKey,
}

fn open_issue(number: u64) -> Value {
    json!({
        "number": number, "state": "open", "locked": false,
        "body": "Ledger\n<!-- foreman: observations issue -->\n"
    })
}

fn schedule() -> Value {
    json!({
        "version": 1, "op": "schedule", "repo": REPO, "issue": 2, "check_id": "slow-step",
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "target_issue": 7,
        "spec": {
            "probe": "reminder", "judge_mode": "never",
            "on_pass": "comment_issue", "on_fail": "notify_only"
        }
    })
}

fn cancel() -> Value {
    json!({
        "version": 1, "op": "cancel", "repo": REPO, "issue": 2, "check_id": "slow-step"
    })
}

fn passed(schedule: &Value) -> Value {
    json!({
        "version": 1, "repo": REPO, "issue": 2, "check_id": schedule["check_id"],
        "schedule_digest": canonical_json_digest(schedule), "verdict": "passed",
        "evaluated_at": "2027-01-11T00:00:00Z", "observed": {"p95_ms": 40}
    })
}

fn with(record: &Value, pointer: &str, value: Value) -> Value {
    let mut record = record.clone();
    *record.pointer_mut(pointer).unwrap() = value;
    record
}

impl Fixture {
    async fn new() -> Self {
        Self::with_config(CONFIG, |_| {}).await
    }

    async fn with_config(yaml: &str, configure: impl FnOnce(&mut DaemonConfig)) -> Self {
        let dir = TempDir::new().unwrap();
        let pkcs8 = CheckSigningKey::generate_pkcs8().unwrap();
        let key = CheckSigningKey::from_pkcs8(&pkcs8).unwrap();
        let mut config = test_daemon_config(dir.path(), None);
        config.check_founder_public_key = Some(key.public_key());
        configure(&mut config);
        let profile = StoreConfig::default().with_schema_profile(SchemaProfile::Foremand);
        let store = Store::open_with_config(&config.db_path, profile).unwrap();
        let github = Arc::new(MockTrackerClient::new(100));
        let core = DaemonCore::new(
            config,
            store,
            Arc::new(InMemoryBrokerClient::new()),
            Arc::new(SystemClock),
            SidecarEndpoints::in_dir(dir.path()),
        )
        .unwrap()
        .with_tracker_write(github.clone());
        let repo = RepoRecord {
            repo: REPO.into(),
            checkout_path: None,
            default_branch: "main".into(),
            default_sha: None,
            config_yaml: Some(yaml.into()),
            config_sha: None,
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: None,
        };
        core.store.upsert_repo(repo).await.unwrap();
        let fixture = Self {
            _dir: dir,
            core: Arc::new(core),
            github,
            key,
        };
        fixture.serve(open_issue(2), open_issue(7), |_, _| None);
        fixture
    }

    fn serve(
        &self,
        anchor: Value,
        target: Value,
        post: impl Fn(&mut Vec<Value>, &str) -> Option<ForemandResult<Value>> + Send + Sync + 'static,
    ) {
        let respond = move |comments: &mut Vec<Value>, call: &RecordedCall| match call {
            RecordedCall::RestGet(path) if path.ends_with("/issues/2") => Some(Ok(anchor.clone())),
            RecordedCall::RestGet(path) if path.ends_with("/issues/7") => Some(Ok(target.clone())),
            RecordedCall::RestGet(path) if path.ends_with("/issues/2/comments") => {
                let ledger = comments.iter().filter(|comment| comment["issue"] == "2");
                let page = ledger.map(|comment| {
                    json!({
                        "id": comment["id"], "body": comment["body"],
                        "updated_at": "2027-01-09T00:00:00Z",
                        "performed_via_github_app": {"id": APP}
                    })
                });
                Some(Ok(page.collect()))
            }
            RecordedCall::Rest { path, .. } => post(comments, path),
            RecordedCall::GraphqlQuery(query, _) if query.contains("search(") => {
                let page = json!({"hasNextPage": false, "endCursor": null});
                Some(Ok(json!({"search": {"nodes": [], "pageInfo": page}})))
            }
            _ => None,
        };
        self.github
            .override_response(Arc::new(move |state, _, call| {
                respond(&mut state.comments, call)
            }));
    }

    fn sign(&self, record: &Value) -> String {
        sign_check_marker(&self.key, record).unwrap()
    }

    fn seed_comment(&self, body: &str) {
        let mut state = self.github.state();
        let id = state.comments.len() + 1;
        let comment = json!({"issue": "2", "id": id, "body": body});
        state.comments.push(comment);
    }

    fn bodies(&self, issue: u64) -> Vec<String> {
        let issue = issue.to_string();
        let state = self.github.state();
        let comments = state.comments.iter();
        comments
            .filter(|comment| comment["issue"] == issue.as_str())
            .map(|comment| comment["body"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn publish(&self, marker: &str, dry_run: bool) -> ForemandResult<CheckDelivery> {
        let params = CheckPublishParams {
            repo: REPO.into(),
            signed_marker: marker.into(),
            dry_run,
        };
        let published = handle_check_publish(&self.core, params).await?;
        Ok(published.delivery)
    }

    async fn record(
        &self,
        marker: &str,
        result: Value,
        delivery: CheckDeliveryTarget,
    ) -> ForemandResult<(CheckDelivery, CheckDelivery)> {
        let params = CheckRecordOutcomeParams {
            repo: REPO.into(),
            signed_schedule_marker: marker.into(),
            result,
            delivery,
            filing: None,
            dry_run: false,
        };
        let recorded = handle_check_record_outcome(&self.core, params).await?;
        Ok((recorded.anchor, recorded.target))
    }
}

fn status(delivery: &CheckDelivery) -> &'static str {
    match delivery {
        CheckDelivery::Delivered { .. } => "delivered",
        CheckDelivery::Failed { .. } => "failed",
        CheckDelivery::Uncertain { .. } => "uncertain",
        CheckDelivery::Skipped { .. } => "skipped",
    }
}

fn statuses((anchor, target): &(CheckDelivery, CheckDelivery)) -> (&'static str, &'static str) {
    (status(anchor), status(target))
}

fn http(status: u16) -> ForemandError {
    ForemandError::GitHub(GitHubError::Api {
        status,
        message: "refused".into(),
        body: None,
    })
}

fn unwritable_issues(number: u64) -> Vec<Value> {
    let open = open_issue(number);
    let mut pull = open.clone();
    pull["pull_request"] = json!({"url": "https://example.test"});
    vec![
        with(&open, "/state", json!("closed")),
        with(&open, "/locked", json!(true)),
        with(&open, "/number", json!(99)),
        pull,
    ]
}

#[tokio::test]
async fn checks_need_a_pinned_key_and_a_configured_anchor() {
    let unpinned =
        Fixture::with_config(CONFIG, |config| config.check_founder_public_key = None).await;
    let no_anchor = CONFIG.replace("observations_issue: 2\n", "");
    let unanchored = Fixture::with_config(&no_anchor, |_| {}).await;
    for fixture in [unpinned, unanchored] {
        let marker = fixture.sign(&schedule());
        let list = CheckListParams { repo: REPO.into() };
        assert!(handle_check_list(&fixture.core, list).await.is_err());
        assert!(fixture.publish(&marker, false).await.is_err());
        let result = passed(&schedule());
        let recorded = fixture.record(&marker, result, CheckDeliveryTarget::Both);
        assert!(recorded.await.is_err());
        assert!(fixture.github.calls().is_empty());
    }
}

#[tokio::test]
async fn list_and_show_report_the_folded_ledger_or_fail() {
    let fixture = Fixture::new().await;
    let marker = fixture.sign(&schedule());
    fixture.seed_comment(&marker);
    fixture.seed_comment(&render_result_marker(&passed(&schedule())).unwrap());
    fixture.seed_comment(&marker);
    let list = || {
        let repo = "Acme/App".into();
        handle_check_list(&fixture.core, CheckListParams { repo })
    };
    let show = |check_id: &str| {
        let (repo, check_id) = (REPO.into(), check_id.into());
        handle_check_show(&fixture.core, CheckShowParams { repo, check_id })
    };
    let listed = list().await.unwrap();
    assert_eq!((listed.repo.as_str(), listed.issue), (REPO, 2));
    assert_eq!(listed.checks[0].state, CheckState::Completed);
    assert_eq!(listed.checks[0].verdict, Some(CheckVerdict::Passed));
    assert_eq!(listed.anomalies[0].comment_id, 3);
    let shown = show("slow-step").await.unwrap();
    assert_eq!(shown.check.schedule, schedule());
    let observed = &shown.check.result.unwrap()["observed"];
    assert_eq!(observed, &json!({"p95_ms": 40}));
    assert_eq!(shown.anomalies.len(), 1);
    let missing = show("missing").await;
    assert!(matches!(missing, Err(ForemandError::NotFound { .. })));
    assert_eq!(fixture.github.write_count(), 0);

    fixture.github.state().comments[0]["id"] = json!(0);
    assert!(list().await.is_err());
    fixture.github.fail_when(|_| true);
    assert!(list().await.is_err());
}

#[tokio::test]
async fn publish_posts_each_signed_check_once_to_a_writable_anchor() {
    let fixture = Fixture::new().await;
    let marker = fixture.sign(&schedule());
    let cancelled = fixture.sign(&cancel());
    let stranger = CheckSigningKey::generate_pkcs8().unwrap();
    let stranger = CheckSigningKey::from_pkcs8(&stranger).unwrap();
    for refused in [
        sign_check_marker(&stranger, &schedule()).unwrap(),
        fixture.sign(&with(&schedule(), "/repo", json!("acme/other"))),
        fixture.sign(&with(&schedule(), "/issue", json!(3))),
        fixture.sign(&with(&schedule(), "/target_issue", json!(1))),
        fixture.sign(&with(&schedule(), "/target_issue", json!(2))),
    ] {
        assert!(fixture.publish(&refused, false).await.is_err());
    }
    let unknown = fixture.publish(&cancelled, false).await.unwrap();
    assert_eq!(status(&unknown), "failed");

    let mut anchors = unwritable_issues(2);
    anchors.push(with(&open_issue(2), "/body", json!("no marker")));
    for anchor in anchors {
        fixture.serve(anchor.clone(), open_issue(7), |_, _| None);
        let delivery = fixture.publish(&marker, false).await.unwrap();
        assert_eq!(status(&delivery), "failed", "{anchor}");
    }
    fixture.serve(open_issue(2), open_issue(7), |_, _| None);
    let preview = fixture.publish(&marker, true).await.unwrap();
    assert_eq!(status(&preview), "skipped");
    assert_eq!(fixture.github.write_count(), 0);

    for (marker, expected) in [
        (&marker, "delivered"),
        (&marker, "failed"),
        (&cancelled, "delivered"),
        (&cancelled, "failed"),
    ] {
        let delivery = fixture.publish(marker, false).await.unwrap();
        assert_eq!(status(&delivery), expected);
    }
    assert_eq!(fixture.github.write_count(), 2);
    assert!(fixture.bodies(2)[0].starts_with(&marker));

    let fixture = Fixture::new().await;
    fixture.seed_comment(&fixture.sign(&cancel()));
    let reused = fixture.publish(&fixture.sign(&schedule()), false).await;
    assert_eq!(status(&reused.unwrap()), "failed");
    assert_eq!(fixture.github.write_count(), 0);
}

#[tokio::test]
async fn an_outcome_is_written_only_for_its_signed_pending_schedule() {
    let fixture = Fixture::new().await;
    let marker = fixture.sign(&schedule());
    fixture.seed_comment(&marker);
    let good = passed(&schedule());
    let tampered = marker.replace("sig=", "sig=A");
    for (marker, result) in [
        (&tampered, good.clone()),
        (
            &marker,
            with(&good, "/schedule_digest", json!("a".repeat(64))),
        ),
        (&marker, with(&good, "/check_id", json!("other"))),
        (&marker, with(&good, "/repo", json!("acme/other"))),
        (&marker, with(&good, "/issue", json!(3))),
        (&marker, with(&good, "/observed", json!({"note": "fine"}))),
    ] {
        let recorded = fixture.record(marker, result.clone(), CheckDeliveryTarget::Both);
        assert!(recorded.await.is_err(), "{result}");
    }
    let unconfirmed = CheckDeliveryTarget::TargetOnly {
        anchor_comment_id: 1,
    };
    assert!(fixture.record(&marker, good, unconfirmed).await.is_err());

    let unpublished = with(&schedule(), "/check_id", json!("unpublished"));
    let marker = fixture.sign(&unpublished);
    let recorded = fixture.record(&marker, passed(&unpublished), CheckDeliveryTarget::Both);
    assert_eq!(statuses(&recorded.await.unwrap()), ("failed", "skipped"));
    assert_eq!(fixture.github.write_count(), 0);
}

#[tokio::test]
async fn an_outcome_carries_only_the_evidence_its_schedule_allows() {
    let spec = json!({
        "probe": "github", "judge_mode": "never",
        "on_pass": "record_only", "on_fail": "notify_only",
        "target": {"kind": "check_run", "name": "CI"},
        "assertions": [{"metric": "conclusion", "op": "eq", "value": "success"}]
    });
    let check_run = with(&schedule(), "/spec", spec);
    let pr = with(
        &check_run,
        "/spec/target",
        json!({"kind": "pr", "number": 3}),
    );
    let sample = json!({"sampled_at": "2027-01-11T00:00:00Z", "run_id": 91});
    for (case, schedule, metric, accepted) in [
        ("asserted token and run", &check_run, "conclusion", true),
        ("unasserted token", &check_run, "title", false),
        ("run of another target", &pr, "conclusion", false),
    ] {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(schedule);
        fixture.seed_comment(&marker);
        let mut result = with(&passed(schedule), "/observed", json!({metric: "success"}));
        result["sample"] = sample.clone();
        let recorded = fixture.record(&marker, result, CheckDeliveryTarget::Both);
        assert_eq!(recorded.await.is_ok(), accepted, "{case}");
        let writes = fixture.github.write_count();
        assert_eq!(writes, usize::from(accepted), "{case}");
    }
}

#[tokio::test]
async fn each_outcome_destination_reports_its_own_delivery() {
    let silent = with(&schedule(), "/spec/on_pass", json!("record_only"));
    let commenting = schedule();
    let both = CheckDeliveryTarget::Both;
    let anchor_only = CheckDeliveryTarget::AnchorOnly;
    for (case, schedule, verdict, delivery, target) in [
        ("both", &commenting, "passed", both, "delivered"),
        ("anchor only", &commenting, "passed", anchor_only, "skipped"),
        ("failed verdict", &commenting, "failed", both, "skipped"),
        ("no authority", &silent, "passed", both, "skipped"),
    ] {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(schedule);
        fixture.seed_comment(&marker);
        let result = with(&passed(schedule), "/verdict", json!(verdict));
        let recorded = fixture.record(&marker, result.clone(), delivery).await;
        let recorded = recorded.unwrap();
        assert_eq!(statuses(&recorded), ("delivered", target), "{case}");
        let posted = render_result_marker(&result).unwrap();
        assert!(fixture.bodies(2)[1].starts_with(&posted), "{case}");
        let CheckDelivery::Delivered { comment_id } = recorded.0 else {
            unreachable!()
        };
        let link = format!("/issues/2#issuecomment-{comment_id}");
        let linked = fixture.bodies(7);
        assert_eq!(linked.len(), usize::from(target == "delivered"), "{case}");
        assert!(linked.iter().all(|body| body.contains(&link)), "{case}");
        let repeated = fixture.record(&marker, result, both).await.unwrap();
        assert_eq!(statuses(&repeated), ("failed", "skipped"), "{case}");
    }

    for target in unwritable_issues(7) {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(&schedule());
        fixture.seed_comment(&marker);
        fixture.serve(open_issue(2), target.clone(), |_, _| None);
        let recorded = fixture.record(&marker, passed(&schedule()), both).await;
        let recorded = statuses(&recorded.unwrap());
        assert_eq!(recorded, ("delivered", "failed"), "{target}");
        assert!(fixture.bodies(7).is_empty());
    }
}

#[tokio::test]
async fn a_failed_or_uncertain_write_is_reported_and_never_retried() {
    type Reply = fn() -> ForemandResult<Value>;
    let unreadable = || {
        let error = serde_json::from_str::<Value>("{").unwrap_err();
        Err(GitHubError::Json(error).into())
    };
    let replies: [(&str, Reply, &str); 5] = [
        ("locked", || Err(http(403)), "failed"),
        ("gone", || Err(http(410)), "failed"),
        ("server error", || Err(http(502)), "uncertain"),
        ("unreadable reply", unreadable, "uncertain"),
        ("no comment id", || Ok(json!({"id": null})), "uncertain"),
    ];
    for (case, reply, expected) in replies {
        for failing in [2, 7] {
            let fixture = Fixture::new().await;
            let marker = fixture.sign(&schedule());
            fixture.seed_comment(&marker);
            let failing_path = format!("/issues/{failing}/comments");
            fixture.serve(open_issue(2), open_issue(7), move |_, path| {
                path.ends_with(&failing_path).then(reply)
            });
            let record = |delivery| fixture.record(&marker, passed(&schedule()), delivery);
            let recorded = record(CheckDeliveryTarget::Both).await.unwrap();
            let writes = fixture.github.write_count();
            if failing == 2 {
                let outcome = (statuses(&recorded), writes);
                assert_eq!(outcome, ((expected, "skipped"), 1), "{case}");
                continue;
            }
            let outcome = (statuses(&recorded), writes);
            assert_eq!(outcome, (("delivered", expected), 2), "{case}");
            let CheckDelivery::Delivered { comment_id } = recorded.0 else {
                unreachable!()
            };
            fixture.serve(open_issue(2), open_issue(7), |_, _| None);
            let retry = CheckDeliveryTarget::TargetOnly {
                anchor_comment_id: comment_id,
            };
            let retried = record(retry).await.unwrap();
            assert_eq!(statuses(&retried), ("skipped", "delivered"), "{case}");
            let posted = (fixture.bodies(2).len(), fixture.bodies(7).len());
            assert_eq!(posted, (2, 1), "{case}");
        }
    }
}

#[tokio::test]
async fn a_summary_needs_a_live_anchor_that_accepted_the_result() {
    let fixture = Fixture::new().await;
    let marker = fixture.sign(&schedule());
    fixture.seed_comment(&marker);
    let withdrawn = fixture.sign(&cancel());
    fixture.serve(open_issue(2), open_issue(7), move |comments, path| {
        if path.ends_with("/issues/2/comments") {
            let id = comments.len() + 1;
            comments.push(json!({"issue": "2", "id": id, "body": withdrawn}));
        }
        None
    });
    let both = CheckDeliveryTarget::Both;
    let raced = fixture.record(&marker, passed(&schedule()), both).await;
    assert_eq!(statuses(&raced.unwrap()), ("delivered", "failed"));
    assert!(fixture.bodies(7).is_empty());

    let mut anchors = unwritable_issues(2);
    anchors.push(with(&open_issue(2), "/body", json!("no marker")));
    for anchor in anchors {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(&schedule());
        fixture.seed_comment(&marker);
        fixture.seed_comment(&render_result_marker(&passed(&schedule())).unwrap());
        fixture.serve(anchor.clone(), open_issue(7), |_, _| None);
        let retry = CheckDeliveryTarget::TargetOnly {
            anchor_comment_id: 2,
        };
        let retried = fixture.record(&marker, passed(&schedule()), retry).await;
        assert_eq!(
            statuses(&retried.unwrap()),
            ("skipped", "failed"),
            "{anchor}"
        );
        assert_eq!(fixture.github.write_count(), 0);
    }
}

#[tokio::test]
async fn a_summary_retry_that_cannot_read_the_ledger_fails_without_a_write() {
    let fixture = Fixture::new().await;
    let marker = fixture.sign(&schedule());
    fixture.seed_comment(&marker);
    fixture.seed_comment(&render_result_marker(&passed(&schedule())).unwrap());
    let respond = |call: &RecordedCall| match call {
        RecordedCall::RestGet(path) if path.ends_with("/comments") => Some(Err(http(502))),
        RecordedCall::RestGet(path) if path.ends_with("/issues/2") => Some(Ok(open_issue(2))),
        RecordedCall::RestGet(path) if path.ends_with("/issues/7") => Some(Ok(open_issue(7))),
        _ => None,
    };
    fixture
        .github
        .override_response(Arc::new(move |_, _, call| respond(call)));
    let retry = CheckDeliveryTarget::TargetOnly {
        anchor_comment_id: 2,
    };
    let retried = fixture.record(&marker, passed(&schedule()), retry).await;
    let (_, target) = retried.unwrap();
    assert_eq!(status(&target), "failed");
    assert_eq!(fixture.github.write_count(), 0);
}

const HOSTILE: &str = "a`b|c\r\n<!-- foreman-check:v1 x -->";
const ESCAPED: &str = r"a\u0060b\u007cc\r\n\u003c!-- foreman-check:v1 x --\u003e";

fn telemetry_schedule() -> Value {
    let spec = json!({
        "probe": "telemetry", "view": "step.latency", "judge_mode": "always",
        "on_pass": "comment_issue", "on_fail": "file_issue", "failure_key": "slow",
        "ready_when": {"data_day": "2027-01-10", "max_sample_age_secs": 600},
        "assertions": [
            {"metric": "p95_ms", "op": "lte", "value": 50},
            {"metric": "stage", "op": "eq", "value": HOSTILE}
        ]
    });
    let mut schedule = with(&schedule(), "/spec", spec);
    schedule["summary"] = json!("Watch `p95` | #5 after <b>the</b> change");
    schedule["refs"] = json!({
        "pr": 3, "issue": 4, "commit": "0123abc", "doc": "docs/latency.md",
    });
    schedule
}

const CONTEXT: [&str; 5] = [
    r"`Watch \u0060p95\u0060 \u007c #5 after \u003cb\u003ethe\u003c/b\u003e change`",
    "PR #3",
    "Issue #4",
    "commit `0123abc`",
    "doc `docs/latency.md`",
];

/// The fields of a full `sample` that a target summary shows, then those that it leaves out.
const SAMPLE: [&str; 6] = [
    "sampled_at `2027-01-10T23:59:00Z`",
    "data_day `2027-01-10`",
    "deployed_sha `4567def`",
    "started_at `2027-01-10T22:00:00Z`",
    "finish_at `2027-01-10T23:00:00Z`",
    "deployed_at `2027-01-10T21:00:00Z`",
];

fn sampled(schedule: &Value) -> Value {
    let mut result = passed(schedule);
    result["sample"] = json!({
        "sampled_at": "2027-01-10T23:59:00Z", "data_day": "2027-01-10",
        "deployed_sha": "4567def", "started_at": "2027-01-10T22:00:00Z",
        "finish_at": "2027-01-10T23:00:00Z", "deployed_at": "2027-01-10T21:00:00Z",
    });
    result
}

fn assert_lacks(body: &str, unexpected: &[&str]) {
    for text in unexpected {
        assert!(!body.contains(text), "{text} is in:\n{body}");
    }
}

fn assert_contains(body: &str, expected: &[&str]) {
    for text in expected {
        assert!(body.contains(text), "{text} is missing from:\n{body}");
    }
}

fn ledger_markers(body: &str) -> usize {
    let prefixes = ["<!-- foreman-check:v1", "<!-- foreman-check-result:v1"];
    let is_marker = |line: &&str| prefixes.iter().any(|p| line.trim().starts_with(p));
    body.lines().filter(is_marker).count()
}

#[tokio::test]
async fn a_schedule_comment_shows_its_signed_terms_and_folds_cleanly() {
    let mut github = telemetry_schedule();
    let spec = github["spec"].as_object_mut().unwrap();
    spec.remove("view");
    spec.insert("probe".into(), json!("github"));
    let target = json!({"kind": "check_run", "name": HOSTILE});
    spec.insert("target".into(), target);
    let name = format!("name `{ESCAPED}`");
    let stage = format!("| `stage` | `eq` | `\"{ESCAPED}\"` |");
    let telemetry = [
        "`telemetry`",
        "view `step.latency`",
        "data_day `2027-01-10`",
        "max_sample_age_secs `600`",
        "| `p95_ms` | `lte` | `50` |",
        &stage,
        "`file_issue`",
        "`always`",
        "`slow`",
    ];
    for (schedule, expected) in [
        (
            schedule(),
            &["`reminder`", "`notify_only`", "`never`", "#7"][..],
        ),
        (telemetry_schedule(), &telemetry),
        (github, &["`github`", "kind `check_run`", &name]),
    ] {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(&schedule);
        let delivery = fixture.publish(&marker, false).await.unwrap();
        assert_eq!(status(&delivery), "delivered");
        let body = fixture.bodies(2).remove(0);
        assert_eq!(body.lines().next(), Some(marker.as_str()));
        assert_eq!(ledger_markers(&body), 1, "{body}");
        let (headline, details) = body.split_once("<details>").expect(&body);
        assert_contains(headline, &["`slow-step`"]);
        let window = ["`2027-01-10T00:00:00Z`", "`2027-01-12T00:00:00Z`"];
        assert_contains(details, &window);
        assert_contains(details, &["`comment_issue`", "</details>"]);
        assert_contains(details, expected);
        if schedule.get("summary").is_some() {
            assert_contains(details, &CONTEXT);
        }
        let list = CheckListParams { repo: REPO.into() };
        let listed = handle_check_list(&fixture.core, list).await.unwrap();
        assert_eq!(listed.checks[0].state, CheckState::Scheduled);
        assert!(listed.anomalies.is_empty(), "{:?}", listed.anomalies);
    }
}

#[tokio::test]
async fn an_outcome_shows_its_evidence_and_links_its_schedule() {
    let schedule = telemetry_schedule();
    let stage = format!("| `stage` | `eq` | `\"{ESCAPED}\"` | `\"evil.example\"` |");
    let evidence = [
        "https://github.com/acme/app/issues/2#issuecomment-1",
        "`2027-01-11T00:00:00Z`",
        "view `step.latency`",
    ];
    for (verdict, issue, reference, reads) in [
        ("passed", None, "", 2),
        ("failed", Some("filed_issue"), "Filed #9", 1),
        ("failed", Some("linked_issue"), "Already reported in #9", 1),
    ] {
        let fixture = Fixture::new().await;
        let marker = fixture.sign(&schedule);
        fixture.seed_comment(&marker);
        let mut result = with(&sampled(&schedule), "/verdict", json!(verdict));
        result["observed"]["stage"] = json!("evil.example");
        if let Some(key) = issue {
            result[key] = json!(9);
        }
        let both = CheckDeliveryTarget::Both;
        let recorded = fixture.record(&marker, result, both).await.unwrap();
        let CheckDelivery::Delivered { comment_id } = recorded.0 else {
            panic!("{recorded:?}");
        };
        let result_url = format!("https://github.com/acme/app/issues/2#issuecomment-{comment_id}");
        let calls = fixture.github.calls();
        let is_ledger_read = |call: &&RecordedCall| matches!(call, RecordedCall::RestGet(path) if path.ends_with("/issues/2/comments"));
        assert_eq!(calls.iter().filter(is_ledger_read).count(), reads);

        let body = fixture.bodies(2).remove(1);
        assert_eq!(ledger_markers(&body), 1, "{body}");
        let (headline, details) = body.split_once("<details>").expect(&body);
        assert_contains(headline, &["`slow-step`", verdict]);
        assert_contains(details, &evidence);
        let latency = "| `p95_ms` | `lte` | `50` | `40` |";
        assert_contains(details, &[latency, &stage, reference]);
        assert_contains(details, &CONTEXT);
        assert_contains(details, &SAMPLE);
        assert_contains(details, &["stage `evil.example`"]);

        let summaries = fixture.bodies(7);
        assert_eq!(summaries.len(), usize::from(verdict == "passed"));
        for summary in summaries {
            assert_eq!(ledger_markers(&summary), 0, "{summary}");
            assert_contains(&summary, &evidence);
            assert_contains(&summary, &["passed", "p95_ms `40`", &result_url]);
            assert_contains(&summary, &["stage `evil.example`"]);
            assert_contains(&summary, &SAMPLE[..3]);
            assert_lacks(&summary, &SAMPLE[3..]);
            assert_lacks(&summary, &CONTEXT);
        }
    }
}

#[tokio::test]
async fn a_filed_bug_shows_its_evidence_and_keeps_its_markers() {
    let fixture = Fixture::new().await;
    let mut schedule = telemetry_schedule();
    schedule.as_object_mut().unwrap().remove("target_issue");
    let marker = fixture.sign(&schedule);
    fixture.seed_comment(&marker);
    let params = CheckRecordOutcomeParams {
        repo: REPO.into(),
        signed_schedule_marker: marker,
        result: with(&sampled(&schedule), "/verdict", json!("failed")),
        delivery: CheckDeliveryTarget::FileFailure,
        filing: Some(CheckFilingOptions {
            area: "app".into(),
            priority: "p2".into(),
            milestone: None,
            case_title_prefix: None,
        }),
        dry_run: false,
    };
    let recorded = handle_check_record_outcome(&fixture.core, params).await;
    let filing = recorded.unwrap().filing;
    let is_filed = matches!(filing, CheckIssueDelivery::Filed { .. });
    assert!(is_filed, "{filing:?}");
    let mut calls = fixture.github.calls().into_iter();
    let posted = calls.find_map(|call| match call {
        RecordedCall::Rest { body, .. } => body,
        _ => None,
    });
    let posted = posted.unwrap();
    let body = posted["body"].as_str().unwrap();
    assert_eq!(ledger_markers(body), 0, "{body}");
    let dedup = check_dedup_marker("slow-step");
    for marker in [dedup, check_failure_key_marker("slow")] {
        assert!(has_marker_line(body, &marker), "{body}");
    }
    for section in ["Goal", "Done when", "Out of scope", "Choices made"] {
        let heading = format!("## {section}");
        assert!(body.lines().any(|line| line == heading), "{body}");
    }
    let stage = format!("| `stage` | `eq` | `\"{ESCAPED}\"` | not recorded |");
    let schedule_url = "https://github.com/acme/app/issues/2#issuecomment-1";
    let latency = "| `p95_ms` | `lte` | `50` | `40` |";
    assert_contains(body, &[schedule_url, latency, &stage]);
    assert_contains(body, &CONTEXT);
    assert_contains(body, &SAMPLE);
}

#[tokio::test]
async fn a_comment_with_an_unexpected_number_of_ledger_records_is_not_posted() {
    let fixture = Fixture::new().await;
    let github = GitHubGateway::for_repo(&fixture.core, REPO).unwrap();
    let (record, result) = (
        "<!-- foreman-check:v1 x -->",
        "<!-- foreman-check-result:v1 x -->",
    );
    let others = format!(
        "{}\n{}",
        check_dedup_marker("a"),
        check_failure_key_marker("b")
    );
    for (body, expected, outcome) in [
        (record.to_owned(), 1, "delivered"),
        (format!("{result}\n\n{others}"), 1, "delivered"),
        (format!("{others}\nQuoted {record}"), 0, "delivered"),
        (format!("{record}\n  {result}"), 1, "failed"),
        (others, 1, "failed"),
        (format!("text\n {result}"), 0, "failed"),
    ] {
        fixture.github.clear();
        let delivery = post(&github, 7, &body, expected).await;
        assert_eq!(status(&delivery), outcome, "{body}");
        let writes = usize::from(outcome == "delivered");
        assert_eq!(fixture.github.write_count(), writes, "{body}");
    }
}
