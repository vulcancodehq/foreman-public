use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use foreman_contract::schema::validate_command_result;
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::observability::{GenerationOutcome, GenerationSummary};
use foreman_protocol::{
    HarnessKind, IssueRelationKind, LaneState, NoticeKind, RearmAction, RearmParams, RefineAction,
    RefineApplyParams, RefineBriefAction, RefineBriefParams, RefineNextParams, RefineRefreshParams,
    WatchEvent,
};
use foreman_store::test_support::{make_issue, make_pull, make_relation, make_repo, starting_lane};
use foreman_store::{
    GenerationFilter, IssueRecord, LaneRecord, NoticeRecord, PrFilesUpdate, PullRecord, RepoRecord,
    StoredCommitCheck, StoredMainHealthCommit, format_rfc3339_utc,
};
use foreman_test_support::{AtomicClock, FifoRendezvous, MockUnixRpcServer, rpc_err, rpc_ok};
use foremand::config::{PrCheckMode, PrOnlyProtectLabels, VisualQaScope};
use foremand::refine::{
    handle_refine_apply, handle_refine_brief, handle_refine_next, handle_refine_refresh,
};
use foremand::test_support::{
    InMemoryReviewerProvenance, MockIssue, MockPull, MockTrackerClient, RecordedCall, WhClient,
    test_daemon_config,
};
use foremand::tracker_ops::handle_rearm;
use foremand::{
    DaemonCore, DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder, ForemandError,
    ForemandResult, HydratedRelations, InMemoryBrokerClient, MergePlanDecision, MergePlanEvaluator,
    MergePlanRequest, RelationCompleteness, ReviewerProvenance, SidecarEndpoints,
    TrackerDeltaClient, WakeHandlingMode,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

const REPO: &str = "acme/app";
const BASE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SECRET: &str = "multi-host-secret";
const T0: i64 = 1_800_000_000;
const READY: &[&str] = &["area: core", "priority: p1", "spec: ready"];
const DRAFT: &[&str] = &["area: core", "priority: p1", "spec: draft"];
const PERF_READY: &[&str] = &[
    "area: core",
    "priority: p0",
    "spec: ready",
    "perf-regression",
];
const PERF_DRAFT: &[&str] = &[
    "area: core",
    "priority: p0",
    "spec: draft",
    "perf-regression",
];
const OK_REVIEW: &str = r#"[{"name":"Pair review","state":"SUCCESS"}]"#;
const CFG_YAML: &str = "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n";
const ROLES_JSON: &str = r#"{"version":1,"revision":1,"updated_at":"2026-12-10T00:00:00Z","roles":{"implementer":{"model":"gpt-6.3-astra","effort":"high"},"designer":{"model":"fable","effort":"medium"}}}"#;

struct EmptyDeltaClient;

impl TrackerDeltaClient for EmptyDeltaClient {
    fn fetch_issues_delta<'a>(
        &'a self,
        _: &'a foreman_protocol::RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }
    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a foreman_protocol::RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }
    fn fetch_default_branch_sha<'a>(
        &'a self,
        _: &'a foreman_protocol::RepoSlug,
        _: &'a str,
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Option<String>>> {
        Box::pin(async { Ok(Some(BASE_SHA.to_owned())) })
    }
    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a foreman_protocol::RepoSlug,
        _: &'a [u64],
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(async { Ok(HydratedRelations::default()) })
    }
    fn fetch_pull_files<'a>(
        &'a self,
        _: &'a foreman_protocol::RepoSlug,
        pr: u64,
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async move { Ok(Some(vec![format!("src/ui/pr_{pr}.rs")])) })
    }
}

struct ApproveAllMergePlan;

impl MergePlanEvaluator for ApproveAllMergePlan {
    fn evaluate(
        &self,
        req: MergePlanRequest,
    ) -> foreman_runtime::BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            Ok(MergePlanDecision {
                repo: req.repo,
                pr: req.pr,
                head_sha: req.head_sha,
                arm: true,
                reasons: Vec::new(),
            })
        })
    }
}

struct GatedProvenance {
    fail: AtomicBool,
    entered: Notify,
    release: Notify,
    gated_pr: AtomicU64,
    inner: InMemoryReviewerProvenance,
}

impl GatedProvenance {
    fn new(gated_pr: u64) -> Arc<Self> {
        Arc::new(Self {
            fail: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
            gated_pr: AtomicU64::new(gated_pr),
            inner: InMemoryReviewerProvenance::new(),
        })
    }
}

impl ReviewerProvenance for GatedProvenance {
    fn origin_attempt_ids<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        head_sha: &'a str,
    ) -> foreman_runtime::BoxFuture<'a, ForemandResult<BTreeSet<String>>> {
        Box::pin(async move {
            if self.fail.load(Ordering::SeqCst) {
                return Err(ForemandError::Plan("reviewer unavailable".into()));
            }
            if pr == self.gated_pr.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.origin_attempt_ids(repo, pr, head_sha).await
        })
    }
}

fn ready_body(touches: &str) -> String {
    format!(
        "## Goal\nShip.\n\n## Done when\n- [ ] Ok.\n\n## Out of scope\nNone.\n\n## Choices made\n- Small.\n\n## Foreman\n```yaml\nlane:\n  base: \"{}\"\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [{touches}]\n  reads: []\n  resources: []\n  run_surface: none\n```\n",
        &BASE_SHA[..7]
    )
}

fn draft_body() -> String {
    "## Goal\nRefine.\n\n## Done when\n- [ ] Ok.\n\n## Out of scope\nNone.\n\n## Choices made\n- TBD.\n"
        .to_owned()
}

fn promo_draft(touches: &str) -> String {
    format!(
        "## Choices made\n- Refinement path: routine\n- TBD.\n- Evidence plan (other): Done.\n- Done-when coverage:\n  - Item 1: ok\n\n## Foreman\n```yaml\nlane:\n  base: \"{BASE_SHA}\"\n  touches: [{touches}]\n  reads: []\n  resources: []\n  run_surface: none\n```\n"
    )
}

fn issue_row(number: u64, labels: &[&str], body: String) -> IssueRecord {
    IssueRecord {
        issue_type: Some("Task".into()),
        labels: labels.iter().map(|s| (*s).to_owned()).collect(),
        milestone: Some("v1".into()),
        body,
        updated_at: T0,
        ..make_issue(REPO, number, "open")
    }
}

fn run_async(fut: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut);
}

fn rearm_params(pr: Option<u64>, confirm_unlinked: bool) -> RearmParams {
    RearmParams {
        repo: REPO.into(),
        pr,
        environment_resolved: false,
        performance_measured: false,
        confirm_unlinked: confirm_unlinked.into(),
        dry_run: false,
    }
}

fn apply_params(issue: u64, draft: &str, live_body: &str) -> RefineApplyParams {
    RefineApplyParams {
        repo: REPO.into(),
        issue,
        draft_body: draft.to_owned(),
        verified_sha256: Some(sha256_hex(draft.as_bytes())),
        expect_revision: Some(sha256_hex(live_body.as_bytes())),
        basis: None,
        goal: None,
        validate_visual: false,
        dry_run: false,
        today: None,
    }
}

fn review_job_json(pr: u64, attempt_id: &str, authenticated: bool) -> Value {
    json!({
        "job_id": if authenticated { "job-auth" } else { "job-corr" },
        "loop_id": "loop-1", "repo": REPO, "pr": pr, "head_sha": HEAD_SHA,
        "reviewer_id": "primary", "kind": "review", "scope": "full", "round": 1,
        "state": "completed", "verdict": "pass",
        "origin_issue": authenticated.then_some(43),
        "origin_attempt_id": authenticated.then_some(attempt_id),
        "origin_account": null,
        "corr_issue": (!authenticated).then_some(42),
        "corr_attempt_id": (!authenticated).then_some(attempt_id),
        "corr_source": if authenticated { "cap_claims" } else { "founder_hint" },
        "harness": null, "model": null, "effort": null, "order_ts_ms": T0 * 1000,
        "admitted_at_ms": null, "started_at_ms": null, "completed_at_ms": null,
        "duration_ms": null, "current_phase": null, "phases_ms": null,
        "findings_by_severity": null, "resolutions_by_disposition": null,
        "verifier_decisions": null, "discussion_exchanges": 0, "error_code": null,
        "capture_status": "complete", "transcript_bytes": null, "bytes_dropped": null,
    })
}

async fn seed_repo(core: &DaemonCore, config_yaml: &str) {
    let rec = RepoRecord {
        default_sha: Some(BASE_SHA.into()),
        config_yaml: Some(config_yaml.into()),
        ..make_repo(REPO)
    };
    core.store.upsert_repo(rec).await.unwrap();
}

async fn seed_lane(core: &DaemonCore, issue: u64, state: LaneState, pr: Option<u64>) -> String {
    let id = Uuid::new_v4().to_string();
    let rec = LaneRecord {
        state,
        pr_number: pr,
        started_at: T0,
        ..starting_lane(&id, REPO, issue, 1)
    };
    core.store.insert_lane(rec).await.unwrap();
    id
}

async fn seed_pull(core: &DaemonCore, pr: u64, issue: u64, head: &str, meta: (bool, &str, i64)) {
    let rec = PullRecord {
        closing_issues: vec![issue],
        auto_merge: meta.0,
        checks_json: meta.1.into(),
        updated_at: meta.2,
        ..make_pull(REPO, pr, head, BASE_SHA)
    };
    core.store.upsert_pull(rec).await.unwrap();
}

async fn seed_pr_files(core: &DaemonCore, pr: u64, head: &str, file: &str, ts: i64) {
    let upd = PrFilesUpdate {
        repo: REPO,
        pr_number: pr,
        head_sha: head,
        files: vec![file.into()],
        updated_at: ts,
    };
    core.store.set_pr_files(upd).await.unwrap();
}

async fn lane_row(core: &DaemonCore, id: &str) -> LaneRecord {
    core.store.get_lane(id).await.unwrap().unwrap()
}

async fn has_notice(core: &DaemonCore, pred: impl Fn(&NoticeRecord) -> bool) -> bool {
    let rows = core.store.list_notices(Some(REPO), true).await.unwrap();
    rows.iter().any(pred)
}

async fn lane_gens(core: &DaemonCore, id: String) -> Vec<GenerationSummary> {
    let filter = GenerationFilter {
        attempt_id: Some(id),
        ..Default::default()
    };
    core.store
        .list_lane_generations(filter, i64::MAX, None, 10)
        .await
        .unwrap()
}

async fn launch_sleep(sock: &std::path::Path, issue: u64) -> String {
    let args = json!({ "repo": REPO, "issues": [issue], "command": "/bin/sh", "args": ["-c", "exec sleep 30"] });
    let res = rpc_ok(sock, "launch", args).await;
    res["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn send_pr(
    wh: &WhClient,
    delivery: &str,
    pr_meta: (&str, u64, &str, &str),
    flags: (bool, i64),
) {
    let (action, pr, branch, body) = pr_meta;
    let auto_merge = if flags.0 {
        json!({ "merge_method": "squash" })
    } else {
        Value::Null
    };
    wh.ok(
        "pull_request",
        delivery,
        json!({
            "action": action, "repository": { "full_name": REPO },
            "pull_request": {
                "number": pr, "state": "open", "draft": false, "auto_merge": auto_merge,
                "body": body, "updated_at": format_rfc3339_utc(flags.1),
                "head": { "sha": HEAD_SHA, "ref": branch }, "base": { "sha": BASE_SHA, "ref": "main" }
            }
        }),
    )
    .await;
}

async fn send_check(wh: &WhClient, delivery: &str, check: (&str, &str), target: (&str, u64)) {
    wh.ok(
        "check_run",
        delivery,
        json!({
            "action": "completed", "repository": { "full_name": REPO },
            "check_run": {
                "name": check.0, "status": "completed", "conclusion": check.1,
                "head_sha": target.0, "pull_requests": [{ "number": target.1 }]
            }
        }),
    )
    .await;
}

async fn wait_lane_exit(
    events: &mut tokio::sync::broadcast::Receiver<foremand::PersistedWatchEvent>,
    target: &str,
    forbid_handoff: bool,
) -> (Option<u64>, Option<String>, Option<String>) {
    loop {
        match events.recv().await.unwrap().event {
            WatchEvent::NoticeEmitted { notice_id, .. } if forbid_handoff => {
                assert!(
                    !notice_id.starts_with("pr-only-handoff:"),
                    "unexpected handoff: {notice_id}"
                );
            }
            WatchEvent::LaneExited {
                attempt_id,
                pr,
                outcome,
                details,
                ..
            } if attempt_id.to_string() == target => return (pr, outcome, details.cause),
            _ => {}
        }
    }
}

#[test]
fn positive_local_provenance_blocks_foreign_pr_adoption_arming_rearm_and_wake() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);
    let jobs = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let jobs_ref = Arc::clone(&jobs);
    let reviewer_sock = tmp.path().join("reviewer.sock");
    let _reviewer = MockUnixRpcServer::start_at(reviewer_sock.clone(), move |op, params| {
        assert_eq!(op, "reviewer.list_jobs");
        let all = jobs_ref.lock().unwrap().clone();
        let (slice, next) = if all.len() > 1 && params["cursor"].is_null() {
            (&all[..1], json!("page-2"))
        } else if all.len() > 1 {
            (&all[1..], Value::Null)
        } else {
            (&all[..], Value::Null)
        };
        Ok(json!({ "cutoff_ms": T0 * 1000, "jobs": slice, "next_cursor": next }))
    });
    let mut endpoints = SidecarEndpoints::with_broker(tmp.path().join("broker.sock"));
    endpoints.reviewer = reviewer_sock;

    run_async(async move {
        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.wake_handling = WakeHandlingMode::QueueForResume;
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_clock(clock)
            .with_sidecar_endpoints(endpoints)
            .with_tracker_write(writer.clone())
            .with_merge_planner(Arc::new(ApproveAllMergePlan))
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
        seed_repo(core, CFG_YAML).await;

        for (issue, pr, branch, file, auth, ts) in [
            (42_u64, 99_u64, "fix/42-foreign", "src/a.rs", false, T0 + 10),
            (43, 100, "fix/43-local", "src/b.rs", true, T0 + 15),
        ] {
            core.store
                .upsert_issue(issue_row(issue, READY, ready_body(file)))
                .await
                .unwrap();
            let lane_id = seed_lane(core, issue, LaneState::Running, None).await;
            jobs.lock()
                .unwrap()
                .push(review_job_json(pr, &lane_id, auth));
            let mut live = MockPull::open(branch, HEAD_SHA, vec![issue]);
            live.node["baseRefOid"] = json!(BASE_SHA);
            writer.seed_pull(REPO, pr, live);
            let body = format!("Closes #{issue}");
            send_pr(
                &wh,
                &format!("open-{pr}"),
                ("opened", pr, branch, &body),
                (false, ts),
            )
            .await;
            seed_pr_files(core, pr, HEAD_SHA, file, ts).await;
            send_check(
                &wh,
                &format!("chk-{pr}"),
                ("Pair review", "success"),
                (HEAD_SHA, pr),
            )
            .await;
            let row = lane_row(core, &lane_id).await;
            if !auth {
                assert_eq!(
                    (row.pr_number, row.state, writer.write_count()),
                    (None, LaneState::Running, 0)
                );
                assert!(
                    has_notice(core, |n| n.notice_id
                        == format!("uncorroborated-pr:{REPO}#{pr}")
                        && n.kind == NoticeKind::ActionRequired)
                    .await
                );
                assert_eq!(
                    handle_rearm(core, rearm_params(None, false))
                        .await
                        .unwrap()
                        .results[0]
                        .action,
                    RearmAction::Skipped
                );
                assert_eq!(
                    handle_rearm(core, rearm_params(Some(pr), false))
                        .await
                        .unwrap()
                        .results[0]
                        .action,
                    RearmAction::Refused
                );
                assert_eq!(writer.write_count(), 0);
            } else {
                assert_eq!(
                    (row.state, row.pr_number),
                    (LaneState::ParkedArmed, Some(pr))
                );
            }
        }
        assert_eq!(
            handle_rearm(core, rearm_params(Some(99), true))
                .await
                .unwrap()
                .results[0]
                .action,
            RearmAction::Armed
        );
        daemon.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn default_exclude_labels_partitions_all_entry_points_and_allows_explicit_override() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);
    let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
    cfg.wake_handling = WakeHandlingMode::QueueForResume;
    cfg.default_exclude_labels =
        BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".into()])]);
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    let (core, sock) = (daemon.core(), daemon.socket_path());
    seed_repo(core, &format!("{CFG_YAML}lanes:\n  max_parallel: 10\n")).await;
    core.set_relation_completeness(REPO, RelationCompleteness::complete());

    for row in [
        issue_row(1, &["area: core"], "## Goal\nControl.\n".into()),
        issue_row(10, READY, ready_body("src/ok.rs")),
    ] {
        core.store.upsert_issue(row).await.unwrap();
    }
    for (op, schema) in [
        ("bootstrap", "bootstrap"),
        ("bootstrap.startup", "bootstrap-startup"),
    ] {
        let res = rpc_ok(sock, op, json!({ "repo": REPO })).await;
        validate_command_result(schema, &res).unwrap();
        assert_eq!(res["excluded_labels"], json!(["perf-regression"]));
        assert_eq!(res["plan"]["excluded_labels"], json!(["perf-regression"]));
        assert!(
            res["plan"]["batch"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n == 10)
        );
    }

    let (body22, body23) = (
        draft_body(),
        ready_body("src/stale.rs").replace(&BASE_SHA[..7], "1111111"),
    );
    for row in [
        issue_row(20, PERF_READY, ready_body("src/perf20.rs")),
        issue_row(21, PERF_DRAFT, draft_body()),
        issue_row(22, DRAFT, body22.clone()),
        issue_row(23, READY, body23.clone()),
        issue_row(24, READY, ready_body("src/shared.rs")),
        issue_row(25, PERF_READY, ready_body("src/shared.rs")),
        issue_row(28, PERF_READY, ready_body("src/q28.rs")),
    ] {
        core.store.upsert_issue(row).await.unwrap();
    }
    writer.seed_issue(REPO, 22, MockIssue::task(22, &body22, PERF_DRAFT));
    writer.seed_issue(REPO, 23, MockIssue::task(23, &body23, PERF_READY));
    seed_pull(core, 250, 25, HEAD_SHA, (false, "[]", T0)).await;
    seed_pr_files(core, 250, HEAD_SHA, "src/shared.rs", T0).await;

    let plan = rpc_ok(sock, "plan", json!({ "repo": REPO })).await;
    validate_command_result("plan", &plan["plan"]).unwrap();
    assert_eq!(plan["excluded_labels"], json!(["perf-regression"]));
    assert_eq!(plan["plan"]["excluded_labels"], json!(["perf-regression"]));
    let batch: Vec<u64> = serde_json::from_value(plan["plan"]["batch"].clone()).unwrap();
    assert!(batch.contains(&10) && !batch.contains(&20) && !batch.contains(&24));
    assert!(
        !plan["plan"]["refinable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["number"] == 21)
    );
    let over = rpc_ok(
        sock,
        "plan",
        json!({ "repo": REPO, "goal": { "version": 1, "select": { "label": "perf-regression" } } }),
    )
    .await;
    assert!(over.get("excluded_labels").is_none());
    assert!(
        over["plan"]["batch"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == 20)
    );

    let next = handle_refine_next(
        core,
        RefineNextParams {
            repo: REPO.into(),
            goal: None,
            count: None,
            limit: None,
            tried: vec![],
            written: vec![],
            in_progress: vec![],
            today: None,
        },
    )
    .await
    .unwrap();
    validate_command_result("refine-payload", &serde_json::to_value(&next).unwrap()).unwrap();
    assert_eq!(next.excluded_labels, vec!["perf-regression"]);
    assert!(!next.candidates.contains(&21));
    let brief_req = |goal| RefineBriefParams {
        repo: REPO.into(),
        issue: 21,
        goal,
        force: true,
        today: None,
    };
    assert_eq!(
        handle_refine_brief(core, brief_req(None))
            .await
            .unwrap()
            .action,
        RefineBriefAction::Refused
    );
    assert_eq!(
        handle_refine_brief(
            core,
            brief_req(Some(json!({ "version": 1, "select": { "issue": 21 } })))
        )
        .await
        .unwrap()
        .action,
        RefineBriefAction::Brief
    );

    assert_eq!(
        handle_refine_apply(core, apply_params(22, &promo_draft("src/d22.rs"), &body22))
            .await
            .unwrap()
            .action,
        RefineAction::Refused
    );
    let ref23 = RefineRefreshParams {
        repo: REPO.into(),
        issue: 23,
        expect_revision: Some(sha256_hex(body23.as_bytes())),
        goal: None,
        dry_run: false,
        today: None,
    };
    assert_eq!(
        handle_refine_refresh(core, ref23).await.unwrap().action,
        RefineAction::Refused
    );
    assert_eq!(writer.write_count(), 0);

    assert_eq!(
        rpc_err(
            sock,
            "launch",
            json!({ "repo": REPO, "issues": [20], "dry_run": true })
        )
        .await
        .code,
        "outside_goal"
    );
    writer.seed_issue(
        REPO,
        10,
        MockIssue::task(10, &ready_body("src/ok.rs"), PERF_READY),
    );
    assert_eq!(
        rpc_err(
            sock,
            "launch",
            json!({ "repo": REPO, "issues": [10], "dry_run": true })
        )
        .await
        .code,
        "outside_goal"
    );
    writer.seed_issue(
        REPO,
        10,
        MockIssue::task(10, &ready_body("src/ok.rs"), READY),
    );
    assert_eq!(rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [20], "dry_run": true, "goal": { "version": 1, "select": { "issue": 20 } } })).await["launched"][0]["issue"], 20);

    let body29 = draft_body();
    core.store
        .upsert_issue(issue_row(29, DRAFT, body29.clone()))
        .await
        .unwrap();
    writer.seed_issue(REPO, 29, MockIssue::task(29, &body29, DRAFT));
    writer.change_issue_after_patch(REPO, 29, |n| {
        n["labels"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "perf-regression" }));
    });
    assert_eq!(
        handle_refine_apply(core, apply_params(29, &promo_draft("src/d29.rs"), &body29))
            .await
            .unwrap()
            .action,
        RefineAction::Partial
    );
    assert!(!writer.calls().into_iter().any(
        |c| matches!(c, RecordedCall::Rest { path, .. } if path.contains("/issues/29/labels"))
    ));
    writer.clear_faults();

    let body30 = draft_body();
    core.store
        .upsert_issue(issue_row(30, DRAFT, body30.clone()))
        .await
        .unwrap();
    writer.seed_issue(REPO, 30, MockIssue::task(30, &body30, DRAFT));
    let posted30 = Arc::new(AtomicBool::new(false));
    let p30 = Arc::clone(&posted30);
    writer.override_response(Arc::new(move |state, _, call| {
        if matches!(call, RecordedCall::Rest { method: foremand::WriteMethod::Post, path, .. } if path.contains("/issues/30/labels")) {
            p30.store(true, Ordering::SeqCst);
        } else if p30.swap(false, Ordering::SeqCst) && call.reads_issue() {
            state.issues.get_mut(&format!("I_{REPO}#30")).unwrap().node["labels"]["pageInfo"]
                ["hasNextPage"] = json!(true);
        }
        None
    }));
    assert_eq!(
        handle_refine_apply(core, apply_params(30, &promo_draft("src/d30.rs"), &body30))
            .await
            .unwrap()
            .action,
        RefineAction::Partial
    );
    assert!(!writer.calls().iter().any(|c| matches!(c, RecordedCall::Rest { method: foremand::WriteMethod::Delete, path, .. } if path.contains("/issues/30/labels"))));
    writer.clear_faults();

    let body31 = draft_body();
    core.store
        .upsert_issue(issue_row(31, DRAFT, body31.clone()))
        .await
        .unwrap();
    writer.seed_issue(REPO, 31, MockIssue::task(31, &body31, DRAFT));
    let (reads, posted, entered, release, armed) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(true)),
    );
    let (r, p, p2, e, rel) = (
        Arc::clone(&reads),
        Arc::clone(&posted),
        Arc::clone(&posted),
        Arc::clone(&entered),
        Arc::clone(&release),
    );
    writer.override_response(Arc::new(move |state, _, call| {
        if matches!(call, RecordedCall::Rest { method: foremand::WriteMethod::Post, path, .. } if path.contains("/issues/31/labels")) {
            p.store(true, Ordering::SeqCst);
        } else if p.load(Ordering::SeqCst) && call.reads_issue() && r.fetch_add(1, Ordering::SeqCst) == 1 {
            state.issues.get_mut(&format!("I_{REPO}#31")).unwrap().node["labels"]["nodes"].as_array_mut().unwrap().push(Value::Null);
        }
        None
    }));
    writer.delay_answers(move |call| {
        (p2.load(Ordering::SeqCst) && call.reads_issue() && armed.swap(false, Ordering::SeqCst))
            .then(|| {
                let (e, rel) = (Arc::clone(&e), Arc::clone(&rel));
                Box::pin(async move {
                    e.notify_one();
                    rel.notified().await;
                }) as _
            })
    });
    let (res31, ()) = tokio::join!(
        handle_refine_apply(core, apply_params(31, &promo_draft("src/d31.rs"), &body31)),
        async {
            entered.notified().await;
            let mut cur = core.store.get_issue(REPO, 31).await.unwrap().unwrap();
            cur.title = "Same-second concurrent title".into();
            cur.updated_at += 1;
            core.store.upsert_issue(cur).await.unwrap();
            release.notify_one();
        }
    );
    assert_eq!(
        (reads.load(Ordering::SeqCst), res31.unwrap().action),
        (2, RefineAction::Partial)
    );
    assert!(!writer.calls().iter().any(|c| matches!(c, RecordedCall::Rest { method: foremand::WriteMethod::Delete, path, .. } if path.contains("/issues/31/labels"))));
    writer.clear_faults();

    let tmp_off = TempDir::new().unwrap();
    let mut off_cfg = test_daemon_config(tmp_off.path(), None);
    off_cfg.default_exclude_labels =
        BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".into()])]);
    let off = ForemandBuilder::new(off_cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock)
        .start()
        .await
        .unwrap();
    seed_repo(off.core(), CFG_YAML).await;
    off.core()
        .store
        .upsert_issue(issue_row(10, READY, ready_body("src/ok.rs")))
        .await
        .unwrap();
    assert_ne!(
        rpc_err(
            off.socket_path(),
            "launch",
            json!({ "repo": REPO, "issues": [10], "dry_run": true })
        )
        .await
        .code,
        ""
    );
    off.shutdown().await.unwrap();

    core.store
        .replace_issue_relations(
            REPO,
            vec![make_relation(28, 10, IssueRelationKind::BlockedBy)],
        )
        .await
        .unwrap();
    assert_eq!(rpc_err(sock, "launch.queue", json!({ "repo": REPO, "issue": 28, "blocker": 10, "reviewed_running": [], "reviewed_open_prs": [250], "dry_run": true })).await.code, "outside_goal");

    let parked_id = seed_lane(core, 20, LaneState::ParkedArmed, Some(200)).await;
    seed_pull(core, 200, 20, HEAD_SHA, (true, "[]", T0)).await;
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    send_check(
        &wh,
        "excl-wake-200",
        ("Pair review", "failure"),
        (HEAD_SHA, 200),
    )
    .await;
    assert!(
        !has_notice(core, |n| n
            .notice_id
            .starts_with(&format!("wake-{parked_id}-")))
        .await
    );

    seed_repo(
        core,
        &format!("{CFG_YAML}health:\n  required_checks: [CI]\n"),
    )
    .await;
    core.store
        .upsert_issue(issue_row(
            26,
            PERF_READY,
            format!("{}\nFixes main CI incident.\n", ready_body("src/rec26.rs")),
        ))
        .await
        .unwrap();
    let failed_ci = StoredMainHealthCommit {
        oid: BASE_SHA.into(),
        checks: vec![StoredCommitCheck {
            name: "CI".into(),
            state: "FAILURE".into(),
            issuer: None,
            run: None,
            job: None,
            url: None,
        }],
    };
    core.store
        .replace_main_health_commits(REPO, vec![failed_ci])
        .await
        .unwrap();
    let rec_plan = rpc_ok(sock, "plan", json!({ "repo": REPO })).await;
    assert!(
        !rec_plan["plan"]["recovery"]["eligible"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["issue"] == 26)
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_pr_only_protection_in_foremand_ignores_unrelated_and_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);
    let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
    cfg.disable_auto_merge = true;
    cfg.pr_only_protect_labels = PrOnlyProtectLabels::Global(vec!["Perf-Regression".into()]);
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock)
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    seed_repo(core, CFG_YAML).await;
    for (num, lbls, f) in [(10, READY, "src/other.rs"), (20, PERF_READY, "src/perf.rs")] {
        core.store
            .upsert_issue(issue_row(num, lbls, ready_body(f)))
            .await
            .unwrap();
    }
    writer.seed_issue(REPO, 10, MockIssue::task(10, "", &["area: core"]));
    writer.seed_issue(
        REPO,
        20,
        MockIssue::task(20, "", &["area: core", "perf-regression"]),
    );
    let mut trunc_lbl = MockIssue::task(11, "", &["area: core"]);
    trunc_lbl.node["labels"]["pageInfo"]["hasNextPage"] = json!(true);
    writer.seed_issue(REPO, 11, trunc_lbl);

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    let cases: &[(u64, &str, &[u64], bool)] = &[
        (50, "fix/10-unrelated", &[10], false),
        (51, "fix/20-protected", &[20], true),
        (52, "fix/11-trunc-lbl", &[11], true),
        (53, "fix/10-mixed", &[10, 20], true),
    ];
    for (idx, &(pr, branch, issues, expected)) in cases.iter().enumerate() {
        let mut live = MockPull::open(branch, HEAD_SHA, issues.to_vec());
        live.node["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" });
        live.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
        writer.seed_pull(REPO, pr, live);
        let body: String = issues.iter().map(|n| format!("Closes #{n}\n")).collect();
        send_pr(
            &wh,
            &format!("arm-{pr}"),
            ("auto_merge_enabled", pr, branch, &body),
            (true, T0 + 2 + idx as i64),
        )
        .await;
        assert_eq!(
            has_notice(core, |n| n.notice_id
                == format!("pr-only-armed:{REPO}#{pr}"))
            .await,
            expected,
            "PR #{pr}"
        );
    }

    seed_lane(core, 10, LaneState::Running, None).await;
    send_pr(
        &wh,
        "arm-50-recheck",
        ("auto_merge_enabled", 50, "fix/10-unrelated", "Closes #10"),
        (true, T0 + 10),
    )
    .await;
    assert!(has_notice(core, |n| n.notice_id == format!("pr-only-armed:{REPO}#50")).await);
    daemon.shutdown().await.unwrap();
}

#[test]
fn disable_pr_check_and_visual_qa_scope_owned_lanes_enforce_single_publisher() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let qa_ops = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let qa_ops_ref = Arc::clone(&qa_ops);
    let diag_calls = Arc::new(AtomicUsize::new(0));
    let diag_ref = Arc::clone(&diag_calls);
    let (qa_sock, diag_sock) = (tmp.path().join("qa.sock"), tmp.path().join("diag.sock"));
    let _qa = MockUnixRpcServer::start_at(qa_sock.clone(), move |op, _| {
        qa_ops_ref.lock().unwrap().push(op.to_owned());
        if op == "qa.ping" {
            return Ok(json!({
                "status": "ok",
                "app_identities": { "foreman_app_id": 1, "qa_app_id": 2, "reviewer_app_id": 3 }
            }));
        }
        Ok(json!({ "ok": true }))
    });
    let _diag = MockUnixRpcServer::start_at(diag_sock.clone(), move |_, _| {
        diag_ref.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ok": true }))
    });
    let mut ep = SidecarEndpoints::with_broker(tmp.path().join("broker.sock"));
    ep.qa_founder = qa_sock;
    ep.diag = diag_sock;

    let tmp_req = TempDir::new().unwrap();
    let relay_sock = tmp_req.path().join("relay.sock");
    let _relay = MockUnixRpcServer::start_at(relay_sock.clone(), |_, _| {
        Ok(json!({ "status": "ok", "policy_version": 1, "pr_only": true }))
    });

    run_async(async move {
        let mut req_ep = SidecarEndpoints::with_broker(tmp_req.path().join("broker.sock"));
        req_ep.relay = relay_sock;
        let mut req_cfg = test_daemon_config(tmp_req.path(), None);
        req_cfg.visual_qa_scope = VisualQaScope::OwnedLanes;
        req_cfg.visual_qa = foremand::VisualQaMode::Disabled;
        req_cfg.disable_auto_merge = true;
        let req_daemon = ForemandBuilder::new(req_cfg.clone())
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(req_ep)
            .start()
            .await
            .unwrap();
        let req_yaml =
            "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review, Visual QA]\n";
        let reg_err = rpc_err(
            req_daemon.socket_path(),
            "repo.register",
            json!({ "repo": REPO, "default_branch": "main", "default_sha": BASE_SHA, "config_yaml": req_yaml }),
        )
        .await;
        assert!(reg_err.message.contains("visual_qa_scope"), "{reg_err:?}");
        seed_repo(req_daemon.core(), req_yaml).await;
        req_daemon
            .core()
            .store
            .upsert_issue(issue_row(44, READY, ready_body("src/r44.rs")))
            .await
            .unwrap();
        let launch_err = rpc_err(
            req_daemon.socket_path(),
            "launch",
            json!({ "repo": REPO, "issues": [44], "dry_run": true }),
        )
        .await;
        assert!(
            launch_err.message.contains("visual_qa_scope"),
            "{launch_err:?}"
        );
        let resume_id = seed_lane(req_daemon.core(), 44, LaneState::Exited, None).await;
        let resume_err = rpc_err(
            req_daemon.socket_path(),
            "resume",
            json!({ "attempt_id": resume_id, "dry_run": true }),
        )
        .await;
        assert!(
            resume_err.message.contains("visual_qa_scope"),
            "{resume_err:?}"
        );
        req_daemon.shutdown().await.unwrap();
        let startup_err = ForemandBuilder::new(req_cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .start()
            .await
            .err()
            .expect("startup must refuse owned_lanes + required Visual QA");
        assert!(
            startup_err.to_string().contains("visual_qa_scope"),
            "{startup_err}"
        );

        let adv_yaml = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review]\nvisual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: ['src/ui/**']\n      recipes: ['recipes/app#home']\n  generated_acceptance:\n    - path: generated.json\n      recipes: ['recipes/app#home']\npr_check:\n  name: Diagnostics\n  setup: none\n  commands: [[validate]]\n";
        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.visual_qa_scope = VisualQaScope::OwnedLanes;
        cfg.pr_check = PrCheckMode::Disabled;
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(T0))
            .with_sidecar_endpoints(ep)
            .with_delta_client(Arc::new(EmptyDeltaClient))
            .with_tracker_write(writer.clone())
            .with_reviewer_provenance(Arc::new(InMemoryReviewerProvenance::new()))
            .start()
            .await
            .unwrap();
        seed_repo(daemon.core(), adv_yaml).await;
        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
        send_pr(
            &wh,
            "vqa-70",
            ("opened", 70, "fix/999-foreign", "Closes #999"),
            (false, T0 + 5),
        )
        .await;
        send_check(
            &wh,
            "vqa-70-chk",
            ("Pair review", "success"),
            (HEAD_SHA, 70),
        )
        .await;
        assert!(qa_ops.lock().unwrap().is_empty());
        assert_eq!(diag_calls.load(Ordering::SeqCst), 0);
        assert!(
            writer
                .calls()
                .into_iter()
                .all(|c| matches!(c, RecordedCall::GraphqlQuery(..)))
        );

        seed_lane(daemon.core(), 71, LaneState::Running, Some(71)).await;
        let mut live71 = MockPull::open("fix/71-local", HEAD_SHA, vec![71]);
        live71.node["baseRefOid"] = json!(BASE_SHA);
        live71.node["baseRefName"] = json!("main");
        writer.seed_pull(REPO, 71, live71);
        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::RestGet(p) if p == &format!("/repos/{REPO}/pulls/71") => {
                Some(Ok(json!({
                    "number": 71, "state": "open",
                    "head": { "sha": HEAD_SHA, "ref": "fix/71-local" },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                })))
            }
            RecordedCall::GraphqlQuery(q, _) if q.contains("VisualQaFile") => Some(Ok(json!({
                "repository": {
                    "object": { "__typename": "Blob", "text": adv_yaml, "isTruncated": false }
                }
            }))),
            _ => None,
        }));
        send_pr(
            &wh,
            "vqa-71",
            ("opened", 71, "fix/71-local", "Closes #71"),
            (false, T0 + 10),
        )
        .await;
        let ops = qa_ops.lock().unwrap().clone();
        assert_eq!(ops, vec!["qa.ping"]);
        assert!(
            writer
                .calls()
                .iter()
                .any(|c| matches!(c, RecordedCall::RestGet(p) if p.contains("/compare/"))),
            "owned PR #71 must pass qa.ping and reach reconcile_gate's confirmed_files compare"
        );
        assert_eq!(diag_calls.load(Ordering::SeqCst), 0);
        daemon.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn exit_recovery_superseded_head_and_reviewer_outages_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);
    let gated = GatedProvenance::new(82);
    let start_daemon = |clock: Arc<AtomicClock>,
                        writer: Arc<MockTrackerClient>,
                        gated: Arc<GatedProvenance>,
                        planner: bool| {
        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.wake_handling = WakeHandlingMode::QueueForResume;
        cfg.default_lane_args = vec!["-c".into(), "exit 0".into()];
        let b = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_clock(clock)
            .with_delta_client(Arc::new(EmptyDeltaClient))
            .with_tracker_write(writer)
            .with_reviewer_provenance(gated);
        async move {
            if planner {
                b.with_merge_planner(Arc::new(ApproveAllMergePlan))
                    .start()
                    .await
                    .unwrap()
            } else {
                b.start().await.unwrap()
            }
        }
    };

    let daemon = start_daemon(clock.clone(), writer.clone(), gated.clone(), false).await;
    seed_repo(
        daemon.core(),
        &format!("{CFG_YAML}lanes:\n  max_parallel: 10\n"),
    )
    .await;
    for num in 42..=49 {
        daemon
            .core()
            .store
            .upsert_issue(issue_row(num, READY, ready_body(&format!("src/e{num}.rs"))))
            .await
            .unwrap();
    }

    let mut events = daemon.core().subscribe_events();
    let foreign_id = launch_sleep(daemon.socket_path(), 42).await;
    seed_pull(daemon.core(), 80, 42, HEAD_SHA, (false, "[]", T0)).await;
    seed_pr_files(daemon.core(), 80, HEAD_SHA, "src/e42.rs", T0).await;
    rpc_ok(
        daemon.socket_path(),
        "stop",
        json!({ "attempt_id": foreign_id, "action": "kill" }),
    )
    .await;
    wait_lane_exit(&mut events, &foreign_id, false).await;
    assert_eq!(lane_row(daemon.core(), &foreign_id).await.pr_number, None);

    let mut dead = std::process::Command::new("/bin/sh")
        .args(["-c", "true"])
        .spawn()
        .unwrap();
    let dead_pid = dead.id();
    let _ = dead.wait().unwrap();
    let rec_id = Uuid::new_v4().to_string();
    let rec_lane = LaneRecord {
        state: LaneState::Running,
        pr_number: None,
        pid: Some(dead_pid),
        start_time_ns: Some(1),
        started_at: T0,
        ..starting_lane(&rec_id, REPO, 42, 2)
    };
    daemon.core().store.insert_lane(rec_lane).await.unwrap();
    daemon.shutdown().await.unwrap();

    let daemon = start_daemon(clock.clone(), writer.clone(), gated.clone(), true).await;
    let (core, sock) = (daemon.core(), daemon.socket_path());
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    let mut events = core.subscribe_events();
    let recovered = lane_row(core, &rec_id).await;
    assert_eq!(
        (recovered.state, recovered.pr_number),
        (LaneState::Exited, None)
    );

    let local_id = launch_sleep(sock, 43).await;
    seed_pull(core, 81, 43, HEAD_SHA, (false, "[]", T0)).await;
    seed_pr_files(core, 81, HEAD_SHA, "src/e43.rs", T0).await;
    gated.inner.record(REPO, 81, HEAD_SHA, &local_id);
    rpc_ok(
        sock,
        "stop",
        json!({ "attempt_id": local_id, "action": "kill" }),
    )
    .await;
    wait_lane_exit(&mut events, &local_id, false).await;
    assert_eq!(lane_row(core, &local_id).await.pr_number, Some(81));

    let sha = |c: &str| c.repeat(40);
    let (h1, h2, h3, h4, h5, h6, h7, h8) = (
        sha("1"),
        sha("2"),
        sha("3"),
        sha("4"),
        sha("5"),
        sha("6"),
        sha("7"),
        sha("8"),
    );
    let bind_id = seed_lane(core, 44, LaneState::Exited, None).await;
    seed_pull(core, 82, 44, &h1, (false, "[]", T0 + 10)).await;
    gated.inner.record(REPO, 82, &h1, &bind_id);
    let _ = tokio::join!(
        send_check(&wh, "race-82", ("CI", "success"), (&h1, 82)),
        async {
            gated.entered.notified().await;
            seed_pull(core, 82, 44, &h2, (false, "[]", T0 + 20)).await;
            seed_pr_files(core, 82, &h2, "src/e44.rs", T0 + 20).await;
            gated.release.notify_one();
        }
    );
    assert_eq!(lane_row(core, &bind_id).await.pr_number, None);

    let exit_id = launch_sleep(sock, 46).await;
    seed_pull(core, 86, 46, &h3, (false, "[]", T0 + 25)).await;
    gated.inner.record(REPO, 86, &h3, &exit_id);
    gated.gated_pr.store(86, Ordering::SeqCst);
    let mut exit_events = core.subscribe_events();
    let _ = tokio::join!(
        rpc_ok(
            sock,
            "stop",
            json!({ "attempt_id": exit_id, "action": "kill" })
        ),
        async {
            gated.entered.notified().await;
            seed_pull(core, 86, 46, &h4, (false, "[]", T0 + 26)).await;
            gated.release.notify_one();
        }
    );
    assert_eq!(lane_row(core, &exit_id).await.pr_number, None);
    let (ev_pr, ev_out, _) = wait_lane_exit(&mut exit_events, &exit_id, false).await;
    assert_eq!(ev_pr, None);
    assert_ne!(ev_out.as_deref(), Some("exited_with_pr"));

    let wake_race_id = seed_lane(core, 47, LaneState::ParkedArmed, None).await;
    seed_pull(core, 87, 47, &h5, (true, "[]", T0 + 30)).await;
    seed_pr_files(core, 87, &h5, "src/e47.rs", T0 + 30).await;
    gated.inner.record(REPO, 87, &h5, &wake_race_id);
    gated.gated_pr.store(87, Ordering::SeqCst);
    let _ = tokio::join!(
        send_check(&wh, "race-87", ("Pair review", "failure"), (&h5, 87)),
        async {
            gated.entered.notified().await;
            seed_pull(core, 87, 47, &h6, (true, "[]", T0 + 31)).await;
            gated.release.notify_one();
        }
    );
    assert!(
        !has_notice(core, |n| n
            .notice_id
            .starts_with(&format!("wake-{wake_race_id}-87-")))
        .await
    );
    gated.gated_pr.store(0, Ordering::SeqCst);

    let wake_id = seed_lane(core, 45, LaneState::ParkedArmed, None).await;
    seed_pull(core, 85, 45, HEAD_SHA, (true, "[]", T0 + 10)).await;
    gated.inner.record(REPO, 85, HEAD_SHA, &wake_id);
    let arm_id = seed_lane(core, 48, LaneState::Running, None).await;
    let mut live88 = MockPull::open("fix/48-arm-outage", &h7, vec![48]);
    live88.node["baseRefOid"] = json!(BASE_SHA);
    writer.seed_pull(REPO, 88, live88);
    seed_pull(core, 88, 48, &h7, (false, "[]", T0 + 35)).await;
    gated.inner.record(REPO, 88, &h7, &arm_id);
    for (pr, s, f) in [
        (85, HEAD_SHA, "src/e45.rs"),
        (88, h7.as_str(), "src/e48.rs"),
    ] {
        seed_pr_files(core, pr, s, f, T0 + 35).await;
    }
    gated.fail.store(true, Ordering::SeqCst);
    send_check(&wh, "outage-85", ("Pair review", "failure"), (HEAD_SHA, 85)).await;
    send_check(&wh, "outage-88", ("Pair review", "success"), (&h7, 88)).await;
    let owed: BTreeSet<u64> = core
        .store
        .owed_follow_ups(REPO)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.pr)
        .collect();
    assert!(owed.contains(&85) && owed.contains(&88));
    assert!(
        !has_notice(core, |n| n.notice_id
            == format!("uncorroborated-pr:{REPO}#88"))
        .await
    );
    gated.fail.store(false, Ordering::SeqCst);
    clock.advance(600);
    daemon
        .delta_syncer()
        .unwrap()
        .sync_repo(daemon.sync_context().unwrap(), REPO)
        .await
        .unwrap();
    assert!(
        has_notice(core, |n| n
            .notice_id
            .starts_with(&format!("wake-{wake_id}-85-")))
        .await
    );
    let parked = lane_row(core, &arm_id).await;
    assert_eq!(
        (parked.state, parked.pr_number),
        (LaneState::ParkedArmed, Some(88))
    );

    seed_lane(core, 49, LaneState::Running, Some(89)).await;
    let mut live89 = MockPull::open("fix/49-trunc", &h8, vec![49]);
    live89.node["baseRefOid"] = json!(BASE_SHA);
    live89.node["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
    writer.seed_pull(REPO, 89, live89);
    seed_pull(core, 89, 49, &h8, (false, OK_REVIEW, T0 + 40)).await;
    let writes = writer.write_count();
    let named = handle_rearm(core, rearm_params(Some(89), true))
        .await
        .unwrap();
    assert_eq!(named.results[0].action, RearmAction::Refused);
    assert!(named.results[0].reason.contains("incomplete"));
    let sweep = handle_rearm(core, rearm_params(None, false)).await.unwrap();
    assert_eq!(
        sweep.results.iter().find(|e| e.pr == 89).unwrap().action,
        RearmAction::Refused
    );
    assert_eq!(writer.write_count(), writes);
    daemon.shutdown().await.unwrap();
}

#[test]
fn parked_wake_aborts_when_head_changes_during_live_label_read_in_both_modes() {
    let handoff_tmp = TempDir::new().unwrap();
    let relay_sock = handoff_tmp.path().join("relay.sock");
    let _relay = MockUnixRpcServer::start_at(relay_sock.clone(), |_, _| {
        Ok(json!({ "status": "ok", "policy_version": 1, "pr_only": true }))
    });

    run_async(async move {
        for mode in [
            WakeHandlingMode::QueueForResume,
            WakeHandlingMode::AutoSpawn,
        ] {
            let tmp = TempDir::new().unwrap();
            let writer = Arc::new(MockTrackerClient::new(1));
            let clock = AtomicClock::arc(T0);
            let prov = Arc::new(InMemoryReviewerProvenance::new());
            let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
            cfg.wake_handling = mode;
            cfg.default_exclude_labels =
                BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".into()])]);
            let daemon = ForemandBuilder::new(cfg)
                .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
                .with_clock(clock)
                .with_tracker_write(writer.clone())
                .with_reviewer_provenance(prov.clone())
                .start()
                .await
                .unwrap();
            let core = daemon.core();
            seed_repo(core, CFG_YAML).await;
            core.store
                .upsert_issue(issue_row(61, READY, ready_body("src/w61.rs")))
                .await
                .unwrap();
            writer.seed_issue(
                REPO,
                61,
                MockIssue::task(61, &ready_body("src/w61.rs"), READY),
            );
            let id = seed_lane(core, 61, LaneState::ParkedArmed, None).await;
            let (ha, hb) = ("a".repeat(39) + "1", "a".repeat(39) + "2");
            seed_pull(core, 91, 61, &ha, (true, "[]", T0 + 10)).await;
            seed_pr_files(core, 91, &ha, "src/w61.rs", T0 + 10).await;
            prov.record(REPO, 91, &ha, &id);
            let (entered, release, once) = (
                Arc::new(Notify::new()),
                Arc::new(Notify::new()),
                Arc::new(AtomicBool::new(true)),
            );
            let (e, r) = (Arc::clone(&entered), Arc::clone(&release));
            writer.delay_answers(move |call| {
                (call.reads_issue() && once.swap(false, Ordering::SeqCst)).then(|| {
                    let (e, r) = (Arc::clone(&e), Arc::clone(&r));
                    Box::pin(async move {
                        e.notify_one();
                        r.notified().await;
                    }) as _
                })
            });
            let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
            let _ = tokio::join!(
                send_check(&wh, "wake-race-91", ("Pair review", "failure"), (&ha, 91)),
                async {
                    entered.notified().await;
                    seed_pull(core, 91, 61, &hb, (true, "[]", T0 + 11)).await;
                    release.notify_one();
                }
            );
            assert!(
                !has_notice(core, |n| n.notice_id.starts_with(&format!("wake-{id}-91-"))).await
            );
            assert_eq!(lane_row(core, &id).await.state, LaneState::ParkedArmed);
            daemon.shutdown().await.unwrap();
        }

        let mut ep = SidecarEndpoints::with_broker(handoff_tmp.path().join("broker.sock"));
        ep.relay = relay_sock;
        let clock = AtomicClock::arc(T0);
        let gated = GatedProvenance::new(92);
        let mut gate62 = FifoRendezvous::open(handoff_tmp.path().join("g62")).unwrap();
        let harness = handoff_tmp.path().join("fake-codex-handback");
        std::fs::write(&harness, format!("#!/bin/sh\nread -r _ < '{}'\nprintf '%s' '{{\"outcome\":\"hand_back\",\"cause\":\"founder_step\",\"notes\":\"Rotate\"}}' > \"$FOREMAN_RESULT\"\nexit 0\n", gate62.path().display())).unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = test_daemon_config(handoff_tmp.path(), Some(SECRET));
        std::fs::create_dir_all(cfg.roles_file_path.parent().unwrap()).unwrap();
        std::fs::write(&cfg.roles_file_path, ROLES_JSON).unwrap();
        cfg.disable_auto_merge = true;
        cfg.visual_qa = foremand::VisualQaMode::Disabled;
        cfg.default_lane_program = None;
        cfg.default_lane_args.clear();
        cfg.harness_commands.insert(HarnessKind::Codex, harness);
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_clock(clock)
            .with_sidecar_endpoints(ep)
            .with_reviewer_provenance(gated.clone())
            .start()
            .await
            .unwrap();
        let (core, sock) = (daemon.core(), daemon.socket_path());
        seed_repo(core, CFG_YAML).await;
        for num in [62_u64, 63] {
            core.store
                .upsert_issue(issue_row(num, READY, ready_body(&format!("src/h{num}.rs"))))
                .await
                .unwrap();
        }

        let id62 = rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [62] })).await["launched"][0]["attempt_id"].as_str().unwrap().to_owned();
        let (ha, hb) = ("c".repeat(39) + "1", "c".repeat(39) + "2");
        seed_pull(core, 92, 62, &ha, (false, OK_REVIEW, T0 + 10)).await;
        gated.inner.record(REPO, 92, &ha, &id62);
        let mut ev62 = core.subscribe_events();
        gate62.signal().unwrap();
        gated.entered.notified().await;
        seed_pull(core, 92, 62, &hb, (false, OK_REVIEW, T0 + 11)).await;
        seed_pr_files(core, 92, &hb, "src/h62.rs", T0 + 11).await;
        gated.release.notify_one();
        let (pr62, out62, _) = wait_lane_exit(&mut ev62, &id62, true).await;
        assert_eq!((pr62, out62.as_deref()), (None, Some("failed")));
        let lane62 = lane_row(core, &id62).await;
        let gens62 = lane_gens(core, id62).await;
        assert_eq!((lane62.state, lane62.pr_number), (LaneState::Exited, None));
        assert_eq!(
            (
                gens62.len(),
                gens62[0].first_observed_pr_ms,
                gens62[0].outcome
            ),
            (1, None, Some(GenerationOutcome::Failed))
        );
        assert!(
            !lane62
                .exit_cause
                .as_deref()
                .unwrap_or_default()
                .contains("left to the founder")
        );
        assert!(
            !gens62[0]
                .exit_cause
                .as_deref()
                .unwrap_or_default()
                .contains("left to the founder")
        );
        assert!(!has_notice(core, |n| n.notice_id.starts_with("pr-only-handoff:")).await);

        let mut gate63 = FifoRendezvous::open(handoff_tmp.path().join("g63")).unwrap();
        let script63 = handoff_tmp.path().join("inferred.sh");
        std::fs::write(
            &script63,
            format!(
                "#!/bin/sh\nread -r _ < '{}'\nexit 0\n",
                gate63.path().display()
            ),
        )
        .unwrap();
        let id63 = rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [63], "command": "/bin/sh", "args": [script63.to_string_lossy()] })).await["launched"][0]["attempt_id"].as_str().unwrap().to_owned();
        let hc = "d".repeat(40);
        seed_pull(core, 93, 63, &hc, (false, OK_REVIEW, T0 + 20)).await;
        gated.inner.record(REPO, 93, &hc, &id63);
        gated.gated_pr.store(93, Ordering::SeqCst);
        let mut ev63 = core.subscribe_events();
        gate63.signal().unwrap();
        gated.entered.notified().await;
        seed_pull(
            core,
            93,
            63,
            &hc,
            (
                false,
                r#"[{"name":"Pair review","state":"FAILURE"}]"#,
                T0 + 21,
            ),
        )
        .await;
        gated.release.notify_one();
        let (pr63, out63, cause63) = wait_lane_exit(&mut ev63, &id63, true).await;
        assert_eq!(
            (pr63, out63.as_deref(), cause63),
            (Some(93), Some("exited_with_pr"), None)
        );
        let lane63 = lane_row(core, &id63).await;
        let gens63 = lane_gens(core, id63).await;
        assert_eq!(
            (lane63.pr_number, gens63.len(), gens63[0].outcome),
            (Some(93), 1, Some(GenerationOutcome::ExitedWithPr))
        );
        assert!(
            !lane63
                .exit_cause
                .as_deref()
                .unwrap_or_default()
                .contains("left to the founder")
        );
        assert!(
            !gens63[0]
                .exit_cause
                .as_deref()
                .unwrap_or_default()
                .contains("left to the founder")
        );
        assert!(!has_notice(core, |n| n.notice_id.starts_with("pr-only-handoff:")).await);
        daemon.shutdown().await.unwrap();
    });
}
