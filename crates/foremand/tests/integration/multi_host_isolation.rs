use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use foreman_contract::schema::validate_command_result;
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::observability::GenerationOutcome;
use foreman_protocol::{
    LaneState, NoticeKind, RearmAction, RearmParams, RefineAction, RefineApplyParams,
    RefineBriefAction, RefineBriefParams, RefineNextParams, RefineRefreshParams, WatchEvent,
};
use foreman_store::test_support::{make_issue, make_pull, make_relation, make_repo, starting_lane};
use foreman_store::{
    GenerationFilter, IssueRecord, LaneRecord, PrFilesUpdate, PullRecord, RepoRecord,
    format_rfc3339_utc,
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
    DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder, ForemandError, ForemandResult,
    HydratedRelations, InMemoryBrokerClient, MergePlanDecision, MergePlanEvaluator,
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

const CFG_YAML: &str = "\
contract: 2
areas: [core]
control_issue: 1
merge:
  method: squash
  auto: true
  required_checks: [Pair review]
";

struct EmptyDeltaClient;

impl TrackerDeltaClient for EmptyDeltaClient {
    fn fetch_issues_delta<'a>(
        &'a self,
        _repo: &'a foreman_protocol::RepoSlug,
        _since_unix: Option<i64>,
        _etag: Option<&'a str>,
    ) -> foreman_runtime::BoxFuture<'a, foremand::ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>>
    {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        _repo: &'a foreman_protocol::RepoSlug,
        _default_branch: &'a str,
        _since_unix: Option<i64>,
        _etag: Option<&'a str>,
    ) -> foreman_runtime::BoxFuture<'a, foremand::ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>>
    {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        _repo: &'a foreman_protocol::RepoSlug,
        _default_branch: &'a str,
    ) -> foreman_runtime::BoxFuture<'a, foremand::ForemandResult<Option<String>>> {
        Box::pin(async { Ok(Some(BASE_SHA.to_owned())) })
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        _repo: &'a foreman_protocol::RepoSlug,
        _issue_numbers: &'a [u64],
    ) -> foreman_runtime::BoxFuture<'a, foremand::ForemandResult<HydratedRelations>> {
        Box::pin(async { Ok(HydratedRelations::default()) })
    }

    fn fetch_pull_files<'a>(
        &'a self,
        _repo: &'a foreman_protocol::RepoSlug,
        pr_number: u64,
    ) -> foreman_runtime::BoxFuture<'a, foremand::ForemandResult<Option<Vec<String>>>> {
        Box::pin(async move { Ok(Some(vec![format!("src/ui/pr_{pr_number}.rs")])) })
    }
}

struct ApproveAllMergePlan;

impl MergePlanEvaluator for ApproveAllMergePlan {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> foreman_runtime::BoxFuture<'_, foremand::ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            Ok(MergePlanDecision {
                repo: request.repo,
                pr: request.pr,
                head_sha: request.head_sha,
                arm: true,
                reasons: Vec::new(),
            })
        })
    }
}

fn ready_body(touches: &str) -> String {
    format!(
        "## Goal\nShip work.\n\n## Done when\n- [ ] Works.\n\n## Out of scope\nNone.\n\n## Choices made\n- Keep it small.\n\n## Foreman\n```yaml\nlane:\n  base: \"{}\"\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [{touches}]\n  reads: []\n  resources: []\n  run_surface: none\n```\n",
        &BASE_SHA[..7]
    )
}

fn draft_body() -> String {
    "## Goal\nNeeds refinement.\n\n## Done when\n- [ ] Works.\n\n## Out of scope\nNone.\n\n## Choices made\n- TBD.\n"
        .to_owned()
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

fn run_async(fut: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut);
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
        if all.len() > 1 {
            if params["cursor"].is_null() {
                return Ok(json!({
                    "cutoff_ms": T0 * 1000,
                    "jobs": &all[..1],
                    "next_cursor": "page-2",
                }));
            }
            return Ok(json!({
                "cutoff_ms": T0 * 1000,
                "jobs": &all[1..],
                "next_cursor": null,
            }));
        }
        Ok(json!({
            "cutoff_ms": T0 * 1000,
            "jobs": all,
            "next_cursor": null,
        }))
    });
    let mut endpoints = SidecarEndpoints::with_broker(tmp.path().join("broker.sock"));
    endpoints.reviewer = reviewer_sock;

    run_async(async move {
        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.wake_handling = WakeHandlingMode::QueueForResume;
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_clock(clock.clone())
            .with_sidecar_endpoints(endpoints)
            .with_tracker_write(writer.clone())
            .with_merge_planner(Arc::new(ApproveAllMergePlan))
            .start()
            .await
            .unwrap();

        let core = daemon.core();
        core.store
            .upsert_repo(RepoRecord {
                default_sha: Some(BASE_SHA.into()),
                config_yaml: Some(CFG_YAML.into()),
                ..make_repo(REPO)
            })
            .await
            .unwrap();
        core.store
            .upsert_issue(issue_row(
                42,
                &["area: core", "priority: p1", "spec: ready"],
                ready_body("src/a.rs"),
            ))
            .await
            .unwrap();
        let attempt_id = Uuid::new_v4().to_string();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                pr_number: None,
                started_at: T0,
                ..starting_lane(&attempt_id, REPO, 42, 1)
            })
            .await
            .unwrap();

        jobs.lock().unwrap().push(json!({
            "job_id": "job-corr-only",
            "loop_id": "loop-1",
            "repo": REPO,
            "pr": 99,
            "head_sha": HEAD_SHA,
            "reviewer_id": "primary",
            "kind": "review",
            "scope": "full",
            "round": 1,
            "state": "completed",
            "verdict": "pass",
            "origin_issue": null,
            "origin_attempt_id": null,
            "origin_account": null,
            "corr_issue": 42,
            "corr_attempt_id": attempt_id,
            "corr_source": "founder_hint",
            "harness": null,
            "model": null,
            "effort": null,
            "order_ts_ms": T0 * 1000,
            "admitted_at_ms": null,
            "started_at_ms": null,
            "completed_at_ms": null,
            "duration_ms": null,
            "current_phase": null,
            "phases_ms": null,
            "findings_by_severity": null,
            "resolutions_by_disposition": null,
            "verifier_decisions": null,
            "discussion_exchanges": 0,
            "error_code": null,
            "capture_status": "complete",
            "transcript_bytes": null,
            "bytes_dropped": null,
        }));

        let mut live_foreign = MockPull::open("fix/42-foreign", HEAD_SHA, vec![42]);
        live_foreign.node["baseRefOid"] = json!(BASE_SHA);
        writer.seed_pull(REPO, 99, live_foreign);

        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
        wh.ok(
            "pull_request",
            "foreign-opened",
            json!({
                "action": "opened",
                "repository": { "full_name": REPO },
                "pull_request": {
                    "number": 99, "state": "open", "draft": false, "auto_merge": null,
                    "body": "Closes #42", "updated_at": format_rfc3339_utc(T0 + 10),
                    "head": { "sha": HEAD_SHA, "ref": "fix/42-foreign" },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                }
            }),
        )
        .await;
        core.store
            .set_pr_files(PrFilesUpdate {
                repo: REPO,
                pr_number: 99,
                head_sha: HEAD_SHA,
                files: vec!["src/a.rs".into()],
                updated_at: T0 + 10,
            })
            .await
            .unwrap();

        wh.ok(
            "check_run",
            "foreign-approved",
            json!({
                "action": "completed",
                "repository": { "full_name": REPO },
                "check_run": {
                    "name": "Pair review", "status": "completed", "conclusion": "success",
                    "head_sha": HEAD_SHA, "pull_requests": [{ "number": 99 }]
                }
            }),
        )
        .await;

        let lane = core.store.get_lane(&attempt_id).await.unwrap().unwrap();
        assert_eq!(lane.pr_number, None);
        assert_eq!(lane.state, LaneState::Running);
        assert_eq!(writer.write_count(), 0);
        let notices = core.store.list_notices(Some(REPO), true).await.unwrap();
        assert!(
            notices.iter().any(|n| {
                n.notice_id == format!("uncorroborated-pr:{REPO}#99")
                    && n.kind == NoticeKind::ActionRequired
            }),
            "expected safety conflict notice, got {notices:?}"
        );

        let sweep = handle_rearm(
            core,
            RearmParams {
                repo: REPO.into(),
                pr: None,
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(sweep.results[0].action, RearmAction::Skipped);
        let explicit = handle_rearm(
            core,
            RearmParams {
                repo: REPO.into(),
                pr: Some(99),
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(explicit.results[0].action, RearmAction::Refused);
        assert_eq!(writer.write_count(), 0);

        core.store
            .upsert_issue(issue_row(
                43,
                &["area: core", "priority: p1", "spec: ready"],
                ready_body("src/b.rs"),
            ))
            .await
            .unwrap();
        let local_attempt = Uuid::new_v4().to_string();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                pr_number: None,
                started_at: T0,
                ..starting_lane(&local_attempt, REPO, 43, 1)
            })
            .await
            .unwrap();
        let mut local_job = jobs.lock().unwrap()[0].clone();
        local_job["job_id"] = json!("job-origin-auth");
        local_job["pr"] = json!(100);
        local_job["origin_issue"] = json!(43);
        local_job["origin_attempt_id"] = json!(local_attempt);
        local_job["corr_attempt_id"] = Value::Null;
        local_job["corr_source"] = json!("cap_claims");
        jobs.lock().unwrap().push(local_job);

        let mut live_local = MockPull::open("fix/43-local", HEAD_SHA, vec![43]);
        live_local.node["baseRefOid"] = json!(BASE_SHA);
        writer.seed_pull(REPO, 100, live_local);
        wh.ok(
            "pull_request",
            "local-opened",
            json!({
                "action": "opened",
                "repository": { "full_name": REPO },
                "pull_request": {
                    "number": 100, "state": "open", "draft": false, "auto_merge": null,
                    "body": "Closes #43", "updated_at": format_rfc3339_utc(T0 + 15),
                    "head": { "sha": HEAD_SHA, "ref": "fix/43-local" },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                }
            }),
        )
        .await;
        core.store
            .set_pr_files(PrFilesUpdate {
                repo: REPO,
                pr_number: 100,
                head_sha: HEAD_SHA,
                files: vec!["src/b.rs".into()],
                updated_at: T0 + 15,
            })
            .await
            .unwrap();
        wh.ok(
            "check_run",
            "local-approved",
            json!({
                "action": "completed",
                "repository": { "full_name": REPO },
                "check_run": {
                    "name": "Pair review", "status": "completed", "conclusion": "success",
                    "head_sha": HEAD_SHA, "pull_requests": [{ "number": 100 }]
                }
            }),
        )
        .await;
        let bound_local = core.store.get_lane(&local_attempt).await.unwrap().unwrap();
        assert_eq!(bound_local.state, LaneState::ParkedArmed);
        assert_eq!(bound_local.pr_number, Some(100));

        let confirmed = handle_rearm(
            core,
            RearmParams {
                repo: REPO.into(),
                pr: Some(99),
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: true.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(confirmed.results[0].action, RearmAction::Armed);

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
        BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".to_owned()])]);

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let sock = daemon.socket_path();

    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some(BASE_SHA.into()),
            config_yaml: Some(format!("{CFG_YAML}lanes:\n  max_parallel: 10\n")),
            ..make_repo(REPO)
        })
        .await
        .unwrap();
    core.set_relation_completeness(REPO, RelationCompleteness::complete());

    core.store
        .upsert_issue(issue_row(1, &["area: core"], "## Goal\nControl.\n".into()))
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            10,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/ok.rs"),
        ))
        .await
        .unwrap();
    let boot_unseen = rpc_ok(sock, "bootstrap", json!({ "repo": REPO })).await;
    validate_command_result("bootstrap", &boot_unseen).unwrap();
    assert_eq!(boot_unseen["excluded_labels"], json!(["perf-regression"]));
    assert_eq!(
        boot_unseen["plan"]["excluded_labels"],
        json!(["perf-regression"])
    );
    assert_eq!(boot_unseen["plan"]["batch"], json!([10]));
    let boot_startup = rpc_ok(sock, "bootstrap.startup", json!({ "repo": REPO })).await;
    validate_command_result("bootstrap-startup", &boot_startup).unwrap();
    assert_eq!(boot_startup["excluded_labels"], json!(["perf-regression"]));
    assert_eq!(
        boot_startup["plan"]["excluded_labels"],
        json!(["perf-regression"])
    );

    core.store
        .upsert_issue(issue_row(
            20,
            &[
                "area: core",
                "priority: p0",
                "spec: ready",
                "perf-regression",
            ],
            ready_body("src/perf20.rs"),
        ))
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            21,
            &[
                "area: core",
                "priority: p0",
                "spec: draft",
                "perf-regression",
            ],
            draft_body(),
        ))
        .await
        .unwrap();
    let body22 = draft_body();
    core.store
        .upsert_issue(issue_row(
            22,
            &["area: core", "priority: p1", "spec: draft"],
            body22.clone(),
        ))
        .await
        .unwrap();
    writer.seed_issue(
        REPO,
        22,
        MockIssue::task(
            22,
            &body22,
            &[
                "area: core",
                "priority: p1",
                "spec: draft",
                "perf-regression",
            ],
        ),
    );
    let body23 = ready_body("src/stale.rs").replace(&BASE_SHA[..7], "1111111");
    core.store
        .upsert_issue(issue_row(
            23,
            &["area: core", "priority: p1", "spec: ready"],
            body23.clone(),
        ))
        .await
        .unwrap();
    writer.seed_issue(
        REPO,
        23,
        MockIssue::task(
            23,
            &body23,
            &[
                "area: core",
                "priority: p1",
                "spec: ready",
                "perf-regression",
            ],
        ),
    );
    core.store
        .upsert_issue(issue_row(
            24,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/shared.rs"),
        ))
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            25,
            &[
                "area: core",
                "priority: p1",
                "spec: ready",
                "perf-regression",
            ],
            ready_body("src/shared.rs"),
        ))
        .await
        .unwrap();
    let pr25 = PullRecord {
        closing_issues: vec![25],
        ..make_pull(REPO, 250, HEAD_SHA, BASE_SHA)
    };
    core.store.upsert_pull(pr25).await.unwrap();
    core.store
        .set_pr_files(PrFilesUpdate {
            repo: REPO,
            pr_number: 250,
            head_sha: HEAD_SHA,
            files: vec!["src/shared.rs".into()],
            updated_at: T0,
        })
        .await
        .unwrap();

    let plan = rpc_ok(sock, "plan", json!({ "repo": REPO })).await;
    validate_command_result("plan", &plan["plan"]).unwrap();
    assert_eq!(plan["excluded_labels"], json!(["perf-regression"]));
    assert_eq!(plan["plan"]["excluded_labels"], json!(["perf-regression"]));
    let batch: Vec<u64> = serde_json::from_value(plan["plan"]["batch"].clone()).unwrap();
    assert!(batch.contains(&10), "{batch:?}");
    assert!(!batch.contains(&20), "{batch:?}");
    assert!(
        !batch.contains(&24),
        "global occupied_issues must still block #24 due to open PR on excluded #25: {batch:?}"
    );
    let refinable: Vec<u64> = plan["plan"]["refinable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["number"].as_u64().unwrap())
        .collect();
    assert!(!refinable.contains(&21), "{refinable:?}");

    let override_label = rpc_ok(
        sock,
        "plan",
        json!({
            "repo": REPO,
            "goal": { "version": 1, "select": { "label": "perf-regression" } }
        }),
    )
    .await;
    assert!(override_label.get("excluded_labels").is_none());
    let override_batch: Vec<u64> =
        serde_json::from_value(override_label["plan"]["batch"].clone()).unwrap();
    assert!(override_batch.contains(&20), "{override_batch:?}");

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
    assert_eq!(next.excluded_labels, vec!["perf-regression".to_owned()]);
    validate_command_result("refine-payload", &serde_json::to_value(&next).unwrap()).unwrap();
    assert!(!next.candidates.contains(&21));

    let brief_refused = handle_refine_brief(
        core,
        RefineBriefParams {
            repo: REPO.into(),
            issue: 21,
            goal: None,
            force: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(brief_refused.action, RefineBriefAction::Refused);
    assert!(
        brief_refused.reasons[0].contains("default_exclude_labels"),
        "{:?}",
        brief_refused.reasons
    );
    let brief_override = handle_refine_brief(
        core,
        RefineBriefParams {
            repo: REPO.into(),
            issue: 21,
            goal: Some(json!({ "version": 1, "select": { "issue": 21 } })),
            force: false,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(brief_override.action, RefineBriefAction::Brief);

    let draft = format!(
        "## Choices made\n- Updated.\n\n## Foreman\n```yaml\nlane:\n  base: \"{}\"\n  touches: [src/d22.rs]\n  reads: []\n  resources: []\n  run_surface: none\n```\n\n## Open questions\nNone.\n",
        &BASE_SHA[..7]
    );
    let apply = handle_refine_apply(
        core,
        RefineApplyParams {
            repo: REPO.into(),
            issue: 22,
            draft_body: draft.clone(),
            verified_sha256: Some(sha256_hex(draft.as_bytes())),
            expect_revision: Some(sha256_hex(body22.as_bytes())),
            basis: None,
            goal: None,
            validate_visual: false,
            dry_run: false,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(apply.action, RefineAction::Refused);
    assert!(
        apply
            .reasons
            .iter()
            .any(|r| r.contains("default_exclude_labels")),
        "{:?}",
        apply.reasons
    );
    assert_eq!(writer.write_count(), 0);

    let refresh = handle_refine_refresh(
        core,
        RefineRefreshParams {
            repo: REPO.into(),
            issue: 23,
            expect_revision: Some(sha256_hex(body23.as_bytes())),
            goal: None,
            dry_run: false,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(refresh.action, RefineAction::Refused);
    assert!(
        refresh
            .reasons
            .iter()
            .any(|r| r.contains("default_exclude_labels")),
        "{:?}",
        refresh.reasons
    );
    assert_eq!(writer.write_count(), 0);

    let launch_refused = rpc_err(
        sock,
        "launch",
        json!({ "repo": REPO, "issues": [20], "dry_run": true }),
    )
    .await;
    assert_eq!(launch_refused.code, "outside_goal");
    writer.seed_issue(
        REPO,
        10,
        MockIssue::task(
            10,
            &ready_body("src/ok.rs"),
            &[
                "area: core",
                "priority: p1",
                "spec: ready",
                "perf-regression",
            ],
        ),
    );
    let live_label_launch_refused = rpc_err(
        sock,
        "launch",
        json!({ "repo": REPO, "issues": [10], "dry_run": true }),
    )
    .await;
    assert_eq!(
        live_label_launch_refused.code, "outside_goal",
        "live GitHub excluded label must block launch even when SQLite still looks eligible"
    );
    writer.seed_issue(
        REPO,
        10,
        MockIssue::task(
            10,
            &ready_body("src/ok.rs"),
            &["area: core", "priority: p1", "spec: ready"],
        ),
    );
    let launch_override = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": REPO,
            "issues": [20],
            "dry_run": true,
            "goal": { "version": 1, "select": { "issue": 20 } }
        }),
    )
    .await;
    assert_eq!(launch_override["launched"][0]["issue"], 20);

    let body29 = draft_body();
    core.store
        .upsert_issue(issue_row(
            29,
            &["area: core", "priority: p1", "spec: draft"],
            body29.clone(),
        ))
        .await
        .unwrap();
    writer.seed_issue(
        REPO,
        29,
        MockIssue::task(29, &body29, &["area: core", "priority: p1", "spec: draft"]),
    );
    writer.change_issue_after_patch(REPO, 29, |node| {
        node["labels"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "perf-regression" }));
    });
    let draft29 = format!(
        "\
## Choices made
- Refinement path: routine
- TBD.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: implements the feature

## Foreman
```yaml
lane:
  base: \"{BASE_SHA}\"
  touches: [src/d29.rs]
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let apply_relabeled = handle_refine_apply(
        core,
        RefineApplyParams {
            repo: REPO.into(),
            issue: 29,
            draft_body: draft29.clone(),
            verified_sha256: Some(sha256_hex(draft29.as_bytes())),
            expect_revision: Some(sha256_hex(body29.as_bytes())),
            basis: None,
            goal: None,
            validate_visual: false,
            dry_run: false,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        apply_relabeled.action,
        RefineAction::Partial,
        "post-PATCH relabel must abort spec label promotion: {:?}",
        apply_relabeled.reasons
    );
    assert!(
        !writer.calls().iter().any(|c| matches!(
            c,
            RecordedCall::Rest { path, .. } if path.contains("/issues/29/labels")
        )),
        "must not write spec: ready / spec: draft after post-PATCH exclusion"
    );
    writer.clear_faults();

    let body30 = draft_body();
    core.store
        .upsert_issue(issue_row(
            30,
            &["area: core", "priority: p1", "spec: draft"],
            body30.clone(),
        ))
        .await
        .unwrap();
    writer.seed_issue(
        REPO,
        30,
        MockIssue::task(30, &body30, &["area: core", "priority: p1", "spec: draft"]),
    );
    let ready_added = Arc::new(AtomicBool::new(false));
    let ready_added_ref = Arc::clone(&ready_added);
    writer.override_response(Arc::new(move |state, _, call| {
        if matches!(
            call,
            RecordedCall::Rest {
                method: foremand::WriteMethod::Post,
                path,
                ..
            } if path.contains("/issues/30/labels")
        ) {
            ready_added_ref.store(true, Ordering::SeqCst);
        } else if ready_added_ref.load(Ordering::SeqCst) && call.reads_issue() {
            ready_added_ref.store(false, Ordering::SeqCst);
            if let Some(issue) = state.issues.get_mut(&format!("I_{REPO}#30")) {
                issue.node["labels"]["pageInfo"]["hasNextPage"] = json!(true);
            }
        }
        None
    }));
    let draft30 = format!(
        "\
## Choices made
- Refinement path: routine
- TBD.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: implements the feature

## Foreman
```yaml
lane:
  base: \"{BASE_SHA}\"
  touches: [src/d30.rs]
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let apply_truncated_mid_promo = handle_refine_apply(
        core,
        RefineApplyParams {
            repo: REPO.into(),
            issue: 30,
            draft_body: draft30.clone(),
            verified_sha256: Some(sha256_hex(draft30.as_bytes())),
            expect_revision: Some(sha256_hex(body30.as_bytes())),
            basis: None,
            goal: None,
            validate_visual: false,
            dry_run: false,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        apply_truncated_mid_promo.action,
        RefineAction::Partial,
        "incomplete label read after adding spec: ready must stop before removing spec: draft: {:?}",
        apply_truncated_mid_promo.reasons
    );
    assert!(
        !writer.calls().iter().any(|c| matches!(
            c,
            RecordedCall::Rest {
                method: foremand::WriteMethod::Delete,
                path,
                ..
            } if path.contains("/issues/30/labels")
        )),
        "must not delete spec: draft after incomplete label read"
    );
    writer.clear_faults();

    let body31 = draft_body();
    core.store
        .upsert_issue(issue_row(
            31,
            &["area: core", "priority: p1", "spec: draft"],
            body31.clone(),
        ))
        .await
        .unwrap();
    writer.seed_issue(
        REPO,
        31,
        MockIssue::task(31, &body31, &["area: core", "priority: p1", "spec: draft"]),
    );
    let tie_reads = Arc::new(AtomicUsize::new(0));
    let tie_reads_ref = Arc::clone(&tie_reads);
    let post_seen = Arc::new(AtomicBool::new(false));
    let post_seen_ref = Arc::clone(&post_seen);
    let tie_entered = Arc::new(Notify::new());
    let tie_entered_ref = Arc::clone(&tie_entered);
    let tie_release = Arc::new(Notify::new());
    let tie_release_ref = Arc::clone(&tie_release);
    writer.override_response(Arc::new(move |state, _, call| {
        if matches!(
            call,
            RecordedCall::Rest {
                method: foremand::WriteMethod::Post,
                path,
                ..
            } if path.contains("/issues/31/labels")
        ) {
            post_seen_ref.store(true, Ordering::SeqCst);
        } else if post_seen_ref.load(Ordering::SeqCst) && call.reads_issue() {
            let n = tie_reads_ref.fetch_add(1, Ordering::SeqCst);
            if n == 1
                && let Some(issue) = state.issues.get_mut(&format!("I_{REPO}#31"))
            {
                issue.node["labels"]["nodes"]
                    .as_array_mut()
                    .unwrap()
                    .push(Value::Null);
            }
        }
        None
    }));
    let delay_armed = Arc::new(AtomicBool::new(true));
    let delay_armed_ref = Arc::clone(&delay_armed);
    let post_seen_delay = Arc::clone(&post_seen);
    writer.delay_answers(move |call| {
        if post_seen_delay.load(Ordering::SeqCst)
            && call.reads_issue()
            && delay_armed_ref.swap(false, Ordering::SeqCst)
        {
            let entered = Arc::clone(&tie_entered_ref);
            let release = Arc::clone(&tie_release_ref);
            return Some(Box::pin(async move {
                entered.notify_one();
                release.notified().await;
            }));
        }
        None
    });
    let draft31 = format!(
        "\
## Choices made
- Refinement path: routine
- TBD.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: implements the feature

## Foreman
```yaml
lane:
  base: \"{BASE_SHA}\"
  touches: [src/d31.rs]
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let apply31_fut = handle_refine_apply(
        core,
        RefineApplyParams {
            repo: REPO.into(),
            issue: 31,
            draft_body: draft31.clone(),
            verified_sha256: Some(sha256_hex(draft31.as_bytes())),
            expect_revision: Some(sha256_hex(body31.as_bytes())),
            basis: None,
            goal: None,
            validate_visual: false,
            dry_run: false,
            today: None,
        },
    );
    let concurrent_tie_fut = async {
        tie_entered.notified().await;
        let current_rec = core.store.get_issue(REPO, 31).await.unwrap().unwrap();
        let mut conflicting = current_rec.clone();
        conflicting.title = "Same-second concurrent title".to_owned();
        conflicting.updated_at = current_rec.updated_at + 1;
        core.store.upsert_issue(conflicting).await.unwrap();
        tie_release.notify_one();
    };
    let (apply_tie_res, ()) = tokio::join!(apply31_fut, concurrent_tie_fut);
    let apply_tie = apply_tie_res.unwrap();
    assert_eq!(
        tie_reads.load(Ordering::SeqCst),
        2,
        "expected initial refresh plus same-second tie-breaking live read"
    );
    assert_eq!(
        apply_tie.action,
        RefineAction::Partial,
        "incomplete tie-breaking read must stop before deleting spec: draft: {:?}",
        apply_tie.reasons
    );
    assert!(
        !writer.calls().iter().any(|c| matches!(
            c,
            RecordedCall::Rest {
                method: foremand::WriteMethod::Delete,
                path,
                ..
            } if path.contains("/issues/31/labels")
        )),
        "must not delete spec: draft after incomplete tie-breaking read"
    );
    writer.clear_faults();

    let tmp_offline = TempDir::new().unwrap();
    let mut offline_cfg = test_daemon_config(tmp_offline.path(), None);
    offline_cfg.default_exclude_labels =
        BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".to_owned()])]);
    let offline_daemon = ForemandBuilder::new(offline_cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .start()
        .await
        .unwrap();
    offline_daemon
        .core()
        .store
        .upsert_repo(RepoRecord {
            default_sha: Some(BASE_SHA.into()),
            config_yaml: Some(CFG_YAML.into()),
            ..make_repo(REPO)
        })
        .await
        .unwrap();
    offline_daemon
        .core()
        .store
        .upsert_issue(issue_row(
            10,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/ok.rs"),
        ))
        .await
        .unwrap();
    let offline_err = rpc_err(
        offline_daemon.socket_path(),
        "launch",
        json!({ "repo": REPO, "issues": [10], "dry_run": true }),
    )
    .await;
    assert_ne!(offline_err.code, "");
    offline_daemon.shutdown().await.unwrap();

    core.store
        .upsert_issue(issue_row(
            28,
            &[
                "area: core",
                "priority: p1",
                "spec: ready",
                "perf-regression",
            ],
            ready_body("src/q28.rs"),
        ))
        .await
        .unwrap();
    core.store
        .replace_issue_relations(
            REPO,
            vec![make_relation(
                28,
                10,
                foreman_protocol::IssueRelationKind::BlockedBy,
            )],
        )
        .await
        .unwrap();
    let queued_err = rpc_err(
        sock,
        "launch.queue",
        json!({
            "repo": REPO,
            "issue": 28,
            "blocker": 10,
            "reviewed_running": [],
            "reviewed_open_prs": [250],
            "dry_run": true,
        }),
    )
    .await;
    assert_eq!(queued_err.code, "outside_goal");

    let parked_id = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::ParkedArmed,
            pr_number: Some(200),
            started_at: T0,
            ..starting_lane(&parked_id, REPO, 20, 1)
        })
        .await
        .unwrap();
    let pr200 = PullRecord {
        closing_issues: vec![20],
        auto_merge: true,
        ..make_pull(REPO, 200, HEAD_SHA, BASE_SHA)
    };
    core.store.upsert_pull(pr200).await.unwrap();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    wh.ok(
        "check_run",
        "excluded-wake-200",
        json!({
            "action": "completed",
            "repository": { "full_name": REPO },
            "check_run": {
                "name": "Pair review", "status": "completed", "conclusion": "failure",
                "head_sha": HEAD_SHA, "pull_requests": [{ "number": 200 }]
            }
        }),
    )
    .await;
    let notices_after_wake = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        !notices_after_wake
            .iter()
            .any(|n| n.notice_id.starts_with(&format!("wake-{parked_id}-"))),
        "excluded issue must not auto-wake: {notices_after_wake:?}"
    );

    let mut cfg_with_ci = CFG_YAML.to_owned();
    cfg_with_ci.push_str("health:\n  required_checks: [CI]\n");
    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some(BASE_SHA.into()),
            config_yaml: Some(cfg_with_ci),
            ..make_repo(REPO)
        })
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            26,
            &[
                "area: core",
                "priority: p0",
                "spec: ready",
                "perf-regression",
            ],
            format!("{}\nFixes main CI incident.\n", ready_body("src/rec26.rs")),
        ))
        .await
        .unwrap();
    core.store
        .replace_main_health_commits(
            REPO,
            vec![foreman_store::StoredMainHealthCommit {
                oid: BASE_SHA.into(),
                checks: vec![foreman_store::StoredCommitCheck {
                    name: "CI".into(),
                    state: "FAILURE".into(),
                    issuer: None,
                    run: None,
                    job: None,
                    url: None,
                }],
            }],
        )
        .await
        .unwrap();
    let recovery_plan = rpc_ok(sock, "plan", json!({ "repo": REPO })).await;
    let eligible: Vec<u64> = recovery_plan["plan"]["recovery"]["eligible"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["issue"].as_u64().unwrap())
        .collect();
    assert!(!eligible.contains(&26), "{eligible:?}");

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_pr_only_protection_in_foremand_ignores_unrelated_and_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);

    let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
    cfg.disable_auto_merge = true;
    cfg.visual_qa = foremand::VisualQaMode::Disabled;
    cfg.pr_only_protect_labels = PrOnlyProtectLabels::Global(vec!["perf-regression".into()]);

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let repo = RepoRecord {
        default_sha: Some(BASE_SHA.into()),
        config_yaml: Some(CFG_YAML.into()),
        ..make_repo(REPO)
    };
    core.store.upsert_repo(repo).await.unwrap();
    core.store
        .upsert_issue(issue_row(
            10,
            &["area: core", "priority: p2"],
            ready_body("src/ok.rs"),
        ))
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            20,
            &["area: core", "priority: p1", "perf-regression"],
            ready_body("src/perf.rs"),
        ))
        .await
        .unwrap();
    writer.seed_issue(REPO, 10, MockIssue::task(10, "", &["area: core"]));
    writer.seed_issue(
        REPO,
        20,
        MockIssue::task(20, "", &["area: core", "perf-regression"]),
    );

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    let send_armed = async |delivery: &str, pr: u64, branch: &str, body: &str, ts: i64| {
        wh.ok(
            "pull_request",
            delivery,
            json!({
                "action": "auto_merge_enabled",
                "repository": { "full_name": REPO },
                "pull_request": {
                    "number": pr, "state": "open", "draft": false,
                    "auto_merge": { "merge_method": "squash" },
                    "body": body, "updated_at": format_rfc3339_utc(ts),
                    "head": { "sha": HEAD_SHA, "ref": branch },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                }
            }),
        )
        .await
    };

    let mut live50 = MockPull::open("fix/10-unrelated", HEAD_SHA, vec![10]);
    live50.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live50.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 2));
    writer.seed_pull(REPO, 50, live50);
    send_armed("arm-50", 50, "fix/10-unrelated", "Closes #10", T0 + 1).await;
    let notices = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        !notices
            .iter()
            .any(|n| n.notice_id.starts_with("pr-only-armed:")),
        "unrelated armed PR should not raise notice: {notices:?}"
    );

    let mut truncated_issue = MockIssue::task(11, "", &["area: core"]);
    truncated_issue.node["labels"]["pageInfo"]["hasNextPage"] = json!(true);
    writer.seed_issue(REPO, 11, truncated_issue);
    let mut null_label_issue = MockIssue::task(12, "", &["area: core"]);
    null_label_issue.node["labels"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(Value::Null);
    writer.seed_issue(REPO, 12, null_label_issue);

    for (idx, (pr, closing, body, truncated)) in [
        (51_u64, vec![20_u64], "Closes #20", false),
        (52, vec![10, 20], "Closes #10\nCloses #20", false),
        (53, vec![10], "Closes #10", true),
    ]
    .into_iter()
    .enumerate()
    {
        let branch = format!("fix/{}-case", closing[0]);
        let mut live = MockPull::open(&branch, HEAD_SHA, closing);
        live.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
        live.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
        if truncated {
            live.node["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
        }
        writer.seed_pull(REPO, pr, live);
        send_armed(&format!("arm-{pr}"), pr, &branch, body, T0 + 2 + idx as i64).await;
    }

    let mut live54 = MockPull::open("fix/10-empty", HEAD_SHA, vec![]);
    live54.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live54.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 54, live54);
    send_armed("arm-54", 54, "fix/10-empty", "No keyword", T0 + 5).await;

    let mut live55 = MockPull::open("fix/10-cross", HEAD_SHA, vec![]);
    live55.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live55.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 55, live55);
    writer.update_pull(REPO, 55, |node| {
        node["closingIssuesReferences"]["nodes"] =
            json!([{ "number": 10, "repository": { "nameWithOwner": "other/repo" } }]);
    });
    send_armed("arm-55", 55, "fix/10-cross", "Closes other/repo#10", T0 + 6).await;

    let mut live56 = MockPull::open("fix/10-live-branch", HEAD_SHA, vec![10]);
    live56.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live56.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 56, live56);
    send_armed("arm-56", 56, "fix/10-observed-branch", "Closes #10", T0 + 7).await;

    let mut live57 = MockPull::open("fix/10-stale", HEAD_SHA, vec![10]);
    live57.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live57.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 1));
    writer.seed_pull(REPO, 57, live57);
    send_armed("arm-57", 57, "fix/10-stale", "Closes #10", T0 + 8).await;

    let mut live58 = MockPull::open("fix/10-null-node", HEAD_SHA, vec![10]);
    live58.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live58.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 58, live58);
    writer.update_pull(REPO, 58, |node| {
        node["closingIssuesReferences"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(Value::Null);
    });
    send_armed("arm-58", 58, "fix/10-null-node", "Closes #10", T0 + 9).await;

    let mut live59 = MockPull::open("fix/11-trunc-lbl", HEAD_SHA, vec![11]);
    live59.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live59.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 59, live59);
    send_armed("arm-59", 59, "fix/11-trunc-lbl", "Closes #11", T0 + 10).await;

    let mut live60 = MockPull::open("fix/12-null-lbl", HEAD_SHA, vec![12]);
    live60.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live60.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 60, live60);
    send_armed("arm-60", 60, "fix/12-null-lbl", "Closes #12", T0 + 11).await;

    let mut live61 = MockPull::open("", HEAD_SHA, vec![10]);
    live61.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live61.node["updatedAt"] = json!(format_rfc3339_utc(T0 + 20));
    writer.seed_pull(REPO, 61, live61);
    send_armed("arm-61", 61, "", "Closes #10", T0 + 12).await;

    let mut live62 = MockPull::open("fix/10-missing-ts", HEAD_SHA, vec![10]);
    live62.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    live62.node["updatedAt"] = Value::Null;
    writer.seed_pull(REPO, 62, live62);
    send_armed("arm-62", 62, "fix/10-missing-ts", "Closes #10", T0 + 13).await;

    let armed_ids: Vec<_> = core
        .store
        .list_notices(Some(REPO), true)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice_id.starts_with("pr-only-armed:"))
        .map(|n| n.notice_id)
        .collect();
    for expected in [51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62] {
        assert!(
            armed_ids.contains(&format!("pr-only-armed:{REPO}#{expected}")),
            "expected PR #{expected} protected, got {armed_ids:?}"
        );
    }
    assert!(!armed_ids.contains(&format!("pr-only-armed:{REPO}#50")));

    let unbound = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::Running,
            pr_number: None,
            started_at: T0,
            ..starting_lane(&unbound, REPO, 10, 1)
        })
        .await
        .unwrap();
    send_armed(
        "arm-50-recheck",
        50,
        "fix/10-unrelated",
        "Closes #10",
        T0 + 10,
    )
    .await;
    let armed_ids: Vec<_> = core
        .store
        .list_notices(Some(REPO), true)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice_id.starts_with("pr-only-armed:"))
        .map(|n| n.notice_id)
        .collect();
    assert!(
        armed_ids.contains(&format!("pr-only-armed:{REPO}#50")),
        "unbound local lane must protect PR #50: {armed_ids:?}"
    );

    daemon.shutdown().await.unwrap();
}

#[test]
fn disable_pr_check_and_visual_qa_scope_owned_lanes_enforce_single_publisher() {
    let tmp = TempDir::new().unwrap();
    let qa_calls = Arc::new(AtomicUsize::new(0));
    let qa_calls_ref = Arc::clone(&qa_calls);
    let qa_sock = tmp.path().join("qa-founder.sock");
    let _qa = MockUnixRpcServer::start_at(qa_sock.clone(), move |op, _params| {
        qa_calls_ref.fetch_add(1, Ordering::SeqCst);
        if op == "qa.ping" {
            return Ok(json!({
                "status": "ok",
                "app_identities": { "foreman_app_id": 1, "qa_app_id": 2, "reviewer_app_id": 3 }
            }));
        }
        Ok(json!({ "ok": true }))
    });
    let diag_calls = Arc::new(AtomicUsize::new(0));
    let diag_calls_ref = Arc::clone(&diag_calls);
    let diag_sock = tmp.path().join("diag.sock");
    let _diag = MockUnixRpcServer::start_at(diag_sock.clone(), move |_op, _params| {
        diag_calls_ref.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ok": true }))
    });

    let tmp_req = TempDir::new().unwrap();
    let relay_sock = tmp_req.path().join("relay.sock");
    let _relay = MockUnixRpcServer::start_at(relay_sock.clone(), |_op, _| {
        Ok(json!({ "status": "ok", "policy_version": 1, "pr_only": true }))
    });

    run_async(async move {
        let mut req_endpoints = SidecarEndpoints::with_broker(tmp_req.path().join("broker.sock"));
        req_endpoints.relay = relay_sock;
        let mut req_cfg = test_daemon_config(tmp_req.path(), None);
        req_cfg.visual_qa_scope = VisualQaScope::OwnedLanes;
        req_cfg.visual_qa = foremand::VisualQaMode::Disabled;
        req_cfg.disable_auto_merge = true;
        let daemon_req = ForemandBuilder::new(req_cfg.clone())
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_sidecar_endpoints(req_endpoints)
            .start()
            .await
            .unwrap();
        let required_yaml = "\
contract: 2
areas: [core]
merge:
  required_checks: [Pair review, Visual QA]
";
        let err = rpc_err(
            daemon_req.socket_path(),
            "repo.register",
            json!({
                "repo": REPO,
                "default_branch": "main",
                "default_sha": BASE_SHA,
                "config_yaml": required_yaml,
            }),
        )
        .await;
        assert!(
            err.message.contains("visual_qa_scope"),
            "expected visual_qa_scope refusal even when disable_visual_qa && disable_auto_merge, got {err:?}"
        );
        daemon_req
            .core()
            .store
            .upsert_repo(RepoRecord {
                default_sha: Some(BASE_SHA.into()),
                config_yaml: Some(required_yaml.into()),
                ..make_repo(REPO)
            })
            .await
            .unwrap();
        daemon_req
            .core()
            .store
            .upsert_issue(issue_row(
                44,
                &["area: core", "priority: p1", "spec: ready"],
                ready_body("src/r44.rs"),
            ))
            .await
            .unwrap();
        let launch_err = rpc_err(
            daemon_req.socket_path(),
            "launch",
            json!({ "repo": REPO, "issues": [44], "dry_run": true }),
        )
        .await;
        assert!(
            launch_err.message.contains("visual_qa_scope"),
            "launch must refuse owned_lanes + required Visual QA: {launch_err:?}"
        );
        let resume_id = Uuid::new_v4().to_string();
        daemon_req
            .core()
            .store
            .insert_lane(LaneRecord {
                state: LaneState::Exited,
                started_at: T0,
                ..starting_lane(&resume_id, REPO, 44, 1)
            })
            .await
            .unwrap();
        let resume_err = rpc_err(
            daemon_req.socket_path(),
            "resume",
            json!({ "attempt_id": resume_id, "dry_run": true }),
        )
        .await;
        assert!(
            resume_err.message.contains("visual_qa_scope"),
            "resume must refuse owned_lanes + required Visual QA: {resume_err:?}"
        );
        daemon_req.shutdown().await.unwrap();
        let startup_err = ForemandBuilder::new(req_cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .start()
            .await
            .err()
            .expect("startup must refuse owned_lanes + required Visual QA");
        assert!(
            startup_err.to_string().contains("visual_qa_scope"),
            "unexpected startup error: {startup_err}"
        );

        let writer = Arc::new(MockTrackerClient::new(1));
        let provenance = Arc::new(InMemoryReviewerProvenance::new());
        let mut endpoints = SidecarEndpoints::with_broker(tmp.path().join("broker.sock"));
        endpoints.qa_founder = qa_sock;
        endpoints.diag = diag_sock;

        let advisory_yaml = "\
contract: 2
areas: [core]
merge:
  required_checks: [Pair review]
visual_qa:
  scenario_dir: qa
  ui_paths:
    - paths: ['src/ui/**']
      recipes: ['recipes/app#home']
  generated_acceptance:
    - path: generated.json
      recipes: ['recipes/app#home']
pr_check:
  name: Diagnostics
  setup: none
  commands: [[validate]]
";
        foreman_contract::config::parse_config(advisory_yaml).unwrap();
        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.visual_qa_scope = VisualQaScope::OwnedLanes;
        cfg.pr_check = PrCheckMode::Disabled;
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(T0))
            .with_sidecar_endpoints(endpoints)
            .with_delta_client(Arc::new(EmptyDeltaClient))
            .with_tracker_write(writer.clone())
            .with_reviewer_provenance(provenance)
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        core.store
            .upsert_repo(RepoRecord {
                default_sha: Some(BASE_SHA.into()),
                config_yaml: Some(advisory_yaml.into()),
                ..make_repo(REPO)
            })
            .await
            .unwrap();

        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
        wh.ok(
            "pull_request",
            "foreign-vqa-70",
            json!({
                "action": "opened",
                "repository": { "full_name": REPO },
                "pull_request": {
                    "number": 70, "state": "open", "draft": false, "auto_merge": null,
                    "body": "Closes #999", "updated_at": format_rfc3339_utc(T0 + 5),
                    "head": { "sha": HEAD_SHA, "ref": "fix/999-foreign" },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                }
            }),
        )
        .await;
        wh.ok(
            "check_run",
            "foreign-vqa-70-check",
            json!({
                "action": "completed",
                "repository": { "full_name": REPO },
                "check_run": {
                    "name": "Pair review", "status": "completed", "conclusion": "success",
                    "head_sha": HEAD_SHA, "pull_requests": [{ "number": 70 }]
                }
            }),
        )
        .await;
        let calls_after_foreign: Vec<_> = writer
            .calls()
            .into_iter()
            .filter(|c| !matches!(c, RecordedCall::GraphqlQuery(..)))
            .collect();
        assert_eq!(qa_calls.load(Ordering::SeqCst), 0);
        assert_eq!(diag_calls.load(Ordering::SeqCst), 0);
        assert!(calls_after_foreign.is_empty(), "{calls_after_foreign:?}");

        let owned_attempt = Uuid::new_v4().to_string();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                pr_number: Some(71),
                started_at: T0,
                ..starting_lane(&owned_attempt, REPO, 71, 1)
            })
            .await
            .unwrap();
        let mut live71 = MockPull::open("fix/71-local", HEAD_SHA, vec![71]);
        live71.node["baseRefOid"] = json!(BASE_SHA);
        live71.node["baseRefName"] = json!("main");
        writer.seed_pull(REPO, 71, live71);
        writer.override_response(Arc::new(|_, _, call| {
            let RecordedCall::RestGet(path) = call else {
                return None;
            };
            if path.as_str() == format!("/repos/{REPO}/pulls/71") {
                return Some(Ok(json!({
                    "number": 71,
                    "state": "open",
                    "head": { "sha": HEAD_SHA, "ref": "fix/71-local" },
                    "base": { "sha": BASE_SHA, "ref": "main" },
                })));
            }
            None
        }));
        wh.ok(
            "pull_request",
            "owned-vqa-71",
            json!({
                "action": "opened",
                "repository": { "full_name": REPO },
                "pull_request": {
                    "number": 71, "state": "open", "draft": false, "auto_merge": null,
                    "body": "Closes #71", "updated_at": format_rfc3339_utc(T0 + 10),
                    "head": { "sha": HEAD_SHA, "ref": "fix/71-local" },
                    "base": { "sha": BASE_SHA, "ref": "main" }
                }
            }),
        )
        .await;
        assert!(
            qa_calls.load(Ordering::SeqCst) > 0,
            "locally owned PR #71 should reconcile Visual QA"
        );
        assert_eq!(
            diag_calls.load(Ordering::SeqCst),
            0,
            "disable_pr_check must suppress all pr_check dispatches"
        );

        daemon.shutdown().await.unwrap();
    });
}

struct GatedProvenance {
    fail: AtomicBool,
    entered: Notify,
    release: Notify,
    gated_pr: std::sync::atomic::AtomicU64,
    inner: InMemoryReviewerProvenance,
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

#[tokio::test]
async fn exit_recovery_superseded_head_and_reviewer_outages_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(T0);
    let gated = Arc::new(GatedProvenance {
        fail: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        gated_pr: std::sync::atomic::AtomicU64::new(82),
        inner: InMemoryReviewerProvenance::new(),
    });

    let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
    cfg.wake_handling = WakeHandlingMode::QueueForResume;
    cfg.default_lane_args = vec!["-c".into(), "exit 0".into()];
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_delta_client(Arc::new(EmptyDeltaClient))
        .with_tracker_write(writer.clone())
        .with_reviewer_provenance(gated.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let sock = daemon.socket_path();

    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some(BASE_SHA.into()),
            config_yaml: Some(format!("{CFG_YAML}lanes:\n  max_parallel: 10\n")),
            ..make_repo(REPO)
        })
        .await
        .unwrap();

    for (num, path) in [(42, "src/e42.rs"), (43, "src/e43.rs"), (44, "src/e44.rs")] {
        core.store
            .upsert_issue(issue_row(
                num,
                &["area: core", "priority: p1", "spec: ready"],
                ready_body(path),
            ))
            .await
            .unwrap();
    }

    let mut events = core.subscribe_events();
    let wait_exit = async |events: &mut tokio::sync::broadcast::Receiver<
        foremand::PersistedWatchEvent,
    >,
                           target: &str| {
        loop {
            let ev = events.recv().await.unwrap();
            if matches!(&ev.event, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == target)
            {
                break;
            }
        }
    };

    let launched_foreign = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": REPO,
            "issues": [42],
            "command": "/bin/sh",
            "args": ["-c", "exec sleep 30"],
        }),
    )
    .await;
    let foreign_attempt = launched_foreign["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![42],
            ..make_pull(REPO, 80, HEAD_SHA, BASE_SHA)
        })
        .await
        .unwrap();
    let _ = rpc_ok(
        sock,
        "stop",
        json!({ "attempt_id": foreign_attempt, "action": "kill" }),
    )
    .await;
    wait_exit(&mut events, &foreign_attempt).await;
    let exited_foreign = core
        .store
        .get_lane(&foreign_attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(exited_foreign.state, LaneState::Exited);
    assert_eq!(
        exited_foreign.pr_number, None,
        "normal exit must never adopt an uncorroborated foreign open PR"
    );

    let mut dead_child = std::process::Command::new("/bin/sh")
        .args(["-c", "true"])
        .spawn()
        .unwrap();
    let dead_pid = dead_child.id();
    let _ = dead_child.wait().unwrap();
    let recovery_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::Running,
            pr_number: None,
            pid: Some(dead_pid),
            start_time_ns: Some(1),
            started_at: T0,
            ..starting_lane(&recovery_attempt, REPO, 42, 2)
        })
        .await
        .unwrap();
    daemon.shutdown().await.unwrap();
    let mut cfg_restart = test_daemon_config(tmp.path(), Some(SECRET));
    cfg_restart.wake_handling = WakeHandlingMode::QueueForResume;
    cfg_restart.default_lane_args = vec!["-c".into(), "exit 0".into()];
    let daemon = ForemandBuilder::new(cfg_restart)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_delta_client(Arc::new(EmptyDeltaClient))
        .with_tracker_write(writer.clone())
        .with_reviewer_provenance(gated.clone())
        .with_merge_planner(Arc::new(ApproveAllMergePlan))
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let sock = daemon.socket_path();
    let mut events = core.subscribe_events();
    let recovered = core
        .store
        .get_lane(&recovery_attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.state, LaneState::Exited);
    assert_eq!(
        recovered.pr_number, None,
        "restart recovery must never adopt an uncorroborated foreign open PR"
    );

    let launched_local = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": REPO,
            "issues": [43],
            "command": "/bin/sh",
            "args": ["-c", "exec sleep 30"],
        }),
    )
    .await;
    let local_attempt = launched_local["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![43],
            ..make_pull(REPO, 81, HEAD_SHA, BASE_SHA)
        })
        .await
        .unwrap();
    gated.inner.record(REPO, 81, HEAD_SHA, &local_attempt);
    let _ = rpc_ok(
        sock,
        "stop",
        json!({ "attempt_id": local_attempt, "action": "kill" }),
    )
    .await;
    wait_exit(&mut events, &local_attempt).await;
    let exited_local = core.store.get_lane(&local_attempt).await.unwrap().unwrap();
    assert_eq!(exited_local.state, LaneState::Exited);
    assert_eq!(exited_local.pr_number, Some(81));

    let head_a = "1".repeat(40);
    let head_b = "2".repeat(40);
    let race_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::Exited,
            pr_number: None,
            started_at: T0,
            ..starting_lane(&race_attempt, REPO, 44, 1)
        })
        .await
        .unwrap();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![44],
            updated_at: T0 + 10,
            ..make_pull(REPO, 82, &head_a, BASE_SHA)
        })
        .await
        .unwrap();
    gated.inner.record(REPO, 82, &head_a, &race_attempt);

    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    let wh_fut = wh.ok(
        "check_run",
        "race-head-a",
        json!({
            "action": "completed",
            "repository": { "full_name": REPO },
            "check_run": {
                "name": "CI", "status": "completed", "conclusion": "success",
                "head_sha": head_a, "pull_requests": [{ "number": 82 }]
            }
        }),
    );
    let advance_fut = async {
        gated.entered.notified().await;
        core.store
            .upsert_pull(PullRecord {
                closing_issues: vec![44],
                updated_at: T0 + 20,
                ..make_pull(REPO, 82, &head_b, BASE_SHA)
            })
            .await
            .unwrap();
        gated.release.notify_one();
    };
    let _ = tokio::join!(wh_fut, advance_fut);
    let after_race = core.store.get_lane(&race_attempt).await.unwrap().unwrap();
    assert_eq!(
        after_race.pr_number, None,
        "proof for superseded head A must not bind lane once PR moved to head B"
    );

    let wake_attempt = Uuid::new_v4().to_string();
    core.store
        .upsert_issue(issue_row(
            45,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/e45.rs"),
        ))
        .await
        .unwrap();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::ParkedArmed,
            pr_number: None,
            started_at: T0,
            ..starting_lane(&wake_attempt, REPO, 45, 1)
        })
        .await
        .unwrap();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![45],
            auto_merge: true,
            updated_at: T0 + 10,
            ..make_pull(REPO, 85, HEAD_SHA, BASE_SHA)
        })
        .await
        .unwrap();
    gated.inner.record(REPO, 85, HEAD_SHA, &wake_attempt);
    gated.fail.store(true, Ordering::SeqCst);
    wh.ok(
        "check_run",
        "outage-wake-85",
        json!({
            "action": "completed",
            "repository": { "full_name": REPO },
            "check_run": {
                "name": "Pair review", "status": "completed", "conclusion": "failure",
                "head_sha": HEAD_SHA, "pull_requests": [{ "number": 85 }]
            }
        }),
    )
    .await;
    let owed_during_outage = core.store.owed_follow_ups(REPO).await.unwrap();
    assert!(
        owed_during_outage.iter().any(|item| item.pr == 85),
        "reviewer outage must preserve owed wake follow-up: {owed_during_outage:?}"
    );
    for (pr_num, sha, file) in [
        (80, HEAD_SHA, "src/e42.rs"),
        (81, HEAD_SHA, "src/e43.rs"),
        (82, head_b.as_str(), "src/e44.rs"),
        (85, HEAD_SHA, "src/e45.rs"),
    ] {
        core.store
            .set_pr_files(PrFilesUpdate {
                repo: REPO,
                pr_number: pr_num,
                head_sha: sha,
                files: vec![file.into()],
                updated_at: T0 + 20,
            })
            .await
            .unwrap();
    }
    gated.fail.store(false, Ordering::SeqCst);
    clock.advance(600);
    daemon
        .delta_syncer()
        .unwrap()
        .sync_repo(daemon.sync_context().unwrap(), REPO)
        .await
        .unwrap();
    let notices_after_recovery = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        notices_after_recovery
            .iter()
            .any(|n| n.notice_id.starts_with(&format!("wake-{wake_attempt}-85-"))),
        "recovery without a new webhook must queue the wake once reviewer recovers: {notices_after_recovery:?}"
    );

    let exit_race_head_a = "3".repeat(40);
    let exit_race_head_b = "4".repeat(40);
    core.store
        .upsert_issue(issue_row(
            46,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/e46.rs"),
        ))
        .await
        .unwrap();
    let launched_exit_race = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": REPO,
            "issues": [46],
            "command": "/bin/sh",
            "args": ["-c", "exec sleep 30"],
        }),
    )
    .await;
    let exit_race_attempt = launched_exit_race["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![46],
            updated_at: T0 + 25,
            ..make_pull(REPO, 86, &exit_race_head_a, BASE_SHA)
        })
        .await
        .unwrap();
    gated
        .inner
        .record(REPO, 86, &exit_race_head_a, &exit_race_attempt);
    gated.gated_pr.store(86, Ordering::SeqCst);
    let mut exit_race_events = core.subscribe_events();
    let stop_fut = rpc_ok(
        sock,
        "stop",
        json!({ "attempt_id": exit_race_attempt, "action": "kill" }),
    );
    let advance_exit_fut = async {
        gated.entered.notified().await;
        core.store
            .upsert_pull(PullRecord {
                closing_issues: vec![46],
                updated_at: T0 + 26,
                ..make_pull(REPO, 86, &exit_race_head_b, BASE_SHA)
            })
            .await
            .unwrap();
        gated.release.notify_one();
    };
    let _ = tokio::join!(stop_fut, advance_exit_fut);
    let after_exit_race = core
        .store
        .get_lane(&exit_race_attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_exit_race.state, LaneState::Exited);
    assert_eq!(
        after_exit_race.pr_number, None,
        "exit transition must not adopt a PR whose head advanced while reviewer proof was in flight"
    );
    loop {
        let ev = exit_race_events.recv().await.unwrap();
        if let WatchEvent::LaneExited {
            attempt_id,
            pr,
            outcome,
            ..
        } = ev.event
            && attempt_id.to_string() == exit_race_attempt
        {
            assert_eq!(
                pr, None,
                "persisted/broadcast LaneExited event must match rejected open-PR binding"
            );
            assert_ne!(outcome.as_deref(), Some("exited_with_pr"));
            break;
        }
    }

    let wake_race_head_a = "5".repeat(40);
    let wake_race_head_b = "6".repeat(40);
    core.store
        .upsert_issue(issue_row(
            47,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/e47.rs"),
        ))
        .await
        .unwrap();
    let wake_race_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::ParkedArmed,
            pr_number: None,
            started_at: T0,
            ..starting_lane(&wake_race_attempt, REPO, 47, 1)
        })
        .await
        .unwrap();
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![47],
            auto_merge: true,
            updated_at: T0 + 30,
            ..make_pull(REPO, 87, &wake_race_head_a, BASE_SHA)
        })
        .await
        .unwrap();
    core.store
        .set_pr_files(PrFilesUpdate {
            repo: REPO,
            pr_number: 87,
            head_sha: &wake_race_head_a,
            files: vec!["src/e47.rs".into()],
            updated_at: T0 + 30,
        })
        .await
        .unwrap();
    gated
        .inner
        .record(REPO, 87, &wake_race_head_a, &wake_race_attempt);
    gated.gated_pr.store(87, Ordering::SeqCst);
    let wake_race_wh = wh.ok(
        "check_run",
        "wake-race-87",
        json!({
            "action": "completed",
            "repository": { "full_name": REPO },
            "check_run": {
                "name": "Pair review", "status": "completed", "conclusion": "failure",
                "head_sha": wake_race_head_a, "pull_requests": [{ "number": 87 }]
            }
        }),
    );
    let wake_race_advance = async {
        gated.entered.notified().await;
        core.store
            .upsert_pull(PullRecord {
                closing_issues: vec![47],
                auto_merge: true,
                updated_at: T0 + 31,
                ..make_pull(REPO, 87, &wake_race_head_b, BASE_SHA)
            })
            .await
            .unwrap();
        gated.release.notify_one();
    };
    let _ = tokio::join!(wake_race_wh, wake_race_advance);
    let wake_race_notices = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        !wake_race_notices.iter().any(|n| n
            .notice_id
            .starts_with(&format!("wake-{wake_race_attempt}-87-"))),
        "superseded wake proof must not queue a wake once PR moved to head B: {wake_race_notices:?}"
    );
    gated.gated_pr.store(0, Ordering::SeqCst);

    let arm_outage_head = "7".repeat(40);
    core.store
        .upsert_issue(issue_row(
            48,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/e48.rs"),
        ))
        .await
        .unwrap();
    let arm_outage_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::Running,
            pr_number: None,
            started_at: T0,
            ..starting_lane(&arm_outage_attempt, REPO, 48, 1)
        })
        .await
        .unwrap();
    let mut live88 = MockPull::open("fix/48-arm-outage", &arm_outage_head, vec![48]);
    live88.node["baseRefOid"] = json!(BASE_SHA);
    writer.seed_pull(REPO, 88, live88);
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![48],
            updated_at: T0 + 35,
            ..make_pull(REPO, 88, &arm_outage_head, BASE_SHA)
        })
        .await
        .unwrap();
    core.store
        .set_pr_files(PrFilesUpdate {
            repo: REPO,
            pr_number: 88,
            head_sha: &arm_outage_head,
            files: vec!["src/e48.rs".into()],
            updated_at: T0 + 35,
        })
        .await
        .unwrap();
    gated
        .inner
        .record(REPO, 88, &arm_outage_head, &arm_outage_attempt);
    gated.fail.store(true, Ordering::SeqCst);
    wh.ok(
        "check_run",
        "arm-outage-88",
        json!({
            "action": "completed",
            "repository": { "full_name": REPO },
            "check_run": {
                "name": "Pair review", "status": "completed", "conclusion": "success",
                "head_sha": arm_outage_head, "pull_requests": [{ "number": 88 }]
            }
        }),
    )
    .await;
    assert!(
        core.store
            .owed_follow_ups(REPO)
            .await
            .unwrap()
            .iter()
            .any(|item| item.pr == 88),
        "reviewer outage must preserve owed auto-arm follow-up"
    );
    assert!(
        !core
            .store
            .list_notices(Some(REPO), true)
            .await
            .unwrap()
            .iter()
            .any(|n| n.notice_id == format!("uncorroborated-pr:{REPO}#88")),
        "transient reviewer outage must not raise a false uncorroborated-pr notice"
    );
    gated.fail.store(false, Ordering::SeqCst);
    daemon
        .delta_syncer()
        .unwrap()
        .sync_repo(daemon.sync_context().unwrap(), REPO)
        .await
        .unwrap();
    let parked_after_arm = core
        .store
        .get_lane(&arm_outage_attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parked_after_arm.state, LaneState::ParkedArmed);
    assert_eq!(parked_after_arm.pr_number, Some(88));

    let trunc_rearm_head = "8".repeat(40);
    core.store
        .upsert_issue(issue_row(
            49,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/e49.rs"),
        ))
        .await
        .unwrap();
    let trunc_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            state: LaneState::Running,
            pr_number: Some(89),
            started_at: T0,
            ..starting_lane(&trunc_attempt, REPO, 49, 1)
        })
        .await
        .unwrap();
    let mut live89 = MockPull::open("fix/49-trunc", &trunc_rearm_head, vec![49]);
    live89.node["baseRefOid"] = json!(BASE_SHA);
    live89.node["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
    writer.seed_pull(REPO, 89, live89);
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![49],
            checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
            updated_at: T0 + 40,
            ..make_pull(REPO, 89, &trunc_rearm_head, BASE_SHA)
        })
        .await
        .unwrap();
    let writes_before_rearm = writer.write_count();
    let named_trunc = handle_rearm(
        core,
        RearmParams {
            repo: REPO.into(),
            pr: Some(89),
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: true.into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(named_trunc.results[0].action, RearmAction::Refused);
    assert!(
        named_trunc.results[0].reason.contains("incomplete"),
        "{:?}",
        named_trunc.results[0]
    );
    let sweep_trunc = handle_rearm(
        core,
        RearmParams {
            repo: REPO.into(),
            pr: None,
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: false.into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let sweep89 = sweep_trunc
        .results
        .iter()
        .find(|entry| entry.pr == 89)
        .expect("sweep should include PR #89");
    assert_eq!(sweep89.action, RearmAction::Refused);
    assert_eq!(writer.write_count(), writes_before_rearm);

    daemon.shutdown().await.unwrap();
}

#[test]
fn parked_wake_aborts_when_head_changes_during_live_label_read_in_both_modes() {
    let handoff_tmp = TempDir::new().unwrap();
    let relay_sock = handoff_tmp.path().join("relay.sock");
    let _relay = MockUnixRpcServer::start_at(relay_sock.clone(), |_op, _| {
        Ok(json!({ "status": "ok", "policy_version": 1, "pr_only": true }))
    });
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        for mode in [WakeHandlingMode::QueueForResume, WakeHandlingMode::AutoSpawn] {
        let tmp = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(1));
        let clock = AtomicClock::arc(T0);
        let provenance = Arc::new(InMemoryReviewerProvenance::new());

        let mut cfg = test_daemon_config(tmp.path(), Some(SECRET));
        cfg.wake_handling = mode;
        cfg.default_exclude_labels =
            BTreeMap::from([(REPO.to_owned(), vec!["perf-regression".to_owned()])]);
        let daemon = ForemandBuilder::new(cfg)
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_clock(clock.clone())
            .with_tracker_write(writer.clone())
            .with_reviewer_provenance(provenance.clone())
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        core.store
            .upsert_repo(RepoRecord {
                default_sha: Some(BASE_SHA.into()),
                config_yaml: Some(CFG_YAML.into()),
                ..make_repo(REPO)
            })
            .await
            .unwrap();
        core.store
            .upsert_issue(issue_row(
                61,
                &["area: core", "priority: p1", "spec: ready"],
                ready_body("src/w61.rs"),
            ))
            .await
            .unwrap();
        writer.seed_issue(
            REPO,
            61,
            MockIssue::task(
                61,
                &ready_body("src/w61.rs"),
                &["area: core", "priority: p1", "spec: ready"],
            ),
        );
        let attempt_id = Uuid::new_v4().to_string();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::ParkedArmed,
                pr_number: None,
                started_at: T0,
                ..starting_lane(&attempt_id, REPO, 61, 1)
            })
            .await
            .unwrap();
        let head_a = "a".repeat(39) + "1";
        let head_b = "a".repeat(39) + "2";
        core.store
            .upsert_pull(PullRecord {
                closing_issues: vec![61],
                auto_merge: true,
                updated_at: T0 + 10,
                ..make_pull(REPO, 91, &head_a, BASE_SHA)
            })
            .await
            .unwrap();
        core.store
            .set_pr_files(PrFilesUpdate {
                repo: REPO,
                pr_number: 91,
                head_sha: &head_a,
                files: vec!["src/w61.rs".into()],
                updated_at: T0 + 10,
            })
            .await
            .unwrap();
        provenance.record(REPO, 91, &head_a, &attempt_id);

        let entered = Arc::new(Notify::new());
        let entered_ref = Arc::clone(&entered);
        let release = Arc::new(Notify::new());
        let release_ref = Arc::clone(&release);
        let once = Arc::new(AtomicBool::new(true));
        writer.delay_answers(move |call| {
            if call.reads_issue() && once.swap(false, Ordering::SeqCst) {
                let entered = Arc::clone(&entered_ref);
                let release = Arc::clone(&release_ref);
                return Some(Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                }));
            }
            None
        });

        let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
        let wh_fut = wh.ok(
            "check_run",
            "wake-label-race-91",
            json!({
                "action": "completed",
                "repository": { "full_name": REPO },
                "check_run": {
                    "name": "Pair review", "status": "completed", "conclusion": "failure",
                    "head_sha": head_a, "pull_requests": [{ "number": 91 }]
                }
            }),
        );
        let advance_fut = async {
            entered.notified().await;
            core.store
                .upsert_pull(PullRecord {
                    closing_issues: vec![61],
                    auto_merge: true,
                    updated_at: T0 + 11,
                    ..make_pull(REPO, 91, &head_b, BASE_SHA)
                })
                .await
                .unwrap();
            release.notify_one();
        };
        let _ = tokio::join!(wh_fut, advance_fut);

        let notices = core.store.list_notices(Some(REPO), true).await.unwrap();
        assert!(
            !notices
                .iter()
                .any(|n| n.notice_id.starts_with(&format!("wake-{attempt_id}-91-"))),
            "mode={mode:?}: must not queue wake after head moved during live label read: {notices:?}"
        );
        let lane = core.store.get_lane(&attempt_id).await.unwrap().unwrap();
        assert_eq!(
            lane.state,
            LaneState::ParkedArmed,
            "mode={mode:?}: must not resume lane after head moved during live label read"
        );
        daemon.shutdown().await.unwrap();
    }

    let mut endpoints = SidecarEndpoints::with_broker(handoff_tmp.path().join("broker.sock"));
    endpoints.relay = relay_sock;
    let clock = AtomicClock::arc(T0);
    let gated = Arc::new(GatedProvenance {
        fail: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        gated_pr: std::sync::atomic::AtomicU64::new(92),
        inner: InMemoryReviewerProvenance::new(),
    });
    let mut gate = FifoRendezvous::open(handoff_tmp.path().join("clean-exit-gate")).unwrap();
    let harness_path = handoff_tmp.path().join("fake-codex-handback");
    std::fs::write(
        &harness_path,
        format!(
            "#!/bin/sh\nread -r _ < '{}'\nprintf '%s' '{{\"outcome\":\"hand_back\",\"cause\":\"founder_step\",\"notes\":\"Rotate\"}}' > \"$FOREMAN_RESULT\"\nexit 0\n",
            gate.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&harness_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = test_daemon_config(handoff_tmp.path(), Some(SECRET));
    std::fs::create_dir_all(cfg.roles_file_path.parent().unwrap()).unwrap();
    std::fs::write(
        &cfg.roles_file_path,
        r#"{"version":1,"revision":1,"updated_at":"2026-12-10T00:00:00Z","roles":{"implementer":{"model":"gpt-6.3-astra","effort":"high"},"designer":{"model":"fable","effort":"medium"}}}"#,
    )
    .unwrap();
    cfg.disable_auto_merge = true;
    cfg.visual_qa = foremand::VisualQaMode::Disabled;
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.harness_commands
        .insert(foreman_protocol::HarnessKind::Codex, harness_path);
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
        .with_clock(clock.clone())
        .with_sidecar_endpoints(endpoints)
        .with_reviewer_provenance(gated.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let sock = daemon.socket_path();
    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some(BASE_SHA.into()),
            config_yaml: Some(CFG_YAML.into()),
            ..make_repo(REPO)
        })
        .await
        .unwrap();
    core.store
        .upsert_issue(issue_row(
            62,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/h62.rs"),
        ))
        .await
        .unwrap();
    let launched = rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [62] })).await;
    let attempt_id = launched["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let head_a = "c".repeat(39) + "1";
    let head_b = "c".repeat(39) + "2";
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![62],
            checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
            updated_at: T0 + 10,
            ..make_pull(REPO, 92, &head_a, BASE_SHA)
        })
        .await
        .unwrap();
    gated.inner.record(REPO, 92, &head_a, &attempt_id);
    let mut events = core.subscribe_events();
    gate.signal().unwrap();
    gated.entered.notified().await;
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![62],
            checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
            updated_at: T0 + 11,
            ..make_pull(REPO, 92, &head_b, BASE_SHA)
        })
        .await
        .unwrap();
    core.store
        .set_pr_files(PrFilesUpdate {
            repo: REPO,
            pr_number: 92,
            head_sha: &head_b,
            files: vec!["src/h62.rs".into()],
            updated_at: T0 + 11,
        })
        .await
        .unwrap();
    gated.release.notify_one();
    loop {
        let ev = events.recv().await.unwrap();
        match ev.event {
            WatchEvent::NoticeEmitted { notice_id, .. } => {
                assert!(
                    !notice_id.starts_with("pr-only-handoff:"),
                    "rejected clean PR-only exit must never emit a handoff notice event: {notice_id}"
                );
            }
            WatchEvent::LaneExited {
                attempt_id: ev_id,
                pr,
                outcome,
                ..
            } if ev_id.to_string() == attempt_id => {
                assert_eq!(pr, None);
                assert_eq!(outcome.as_deref(), Some("failed"));
                break;
            }
            _ => {}
        }
    }
    let lane = core.store.get_lane(&attempt_id).await.unwrap().unwrap();
    assert_eq!(lane.state, LaneState::Exited);
    assert_eq!(lane.pr_number, None);
    assert!(
        !lane
            .exit_cause
            .as_deref()
            .unwrap_or_default()
            .contains("left to the founder"),
        "rejected PR-only exit must not keep founder hand-back marker: {:?}",
        lane.exit_cause
    );
    let notices = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        !notices
            .iter()
            .any(|n| n.notice_id.starts_with("pr-only-handoff:")),
        "PR-only exit race must not leave stale handoff notice: {notices:?}"
    );
    let gens_62 = core
        .store
        .list_lane_generations(
            GenerationFilter {
                attempt_id: Some(attempt_id.clone()),
                ..GenerationFilter::default()
            },
            i64::MAX,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(gens_62.len(), 1);
    assert_eq!(gens_62[0].first_observed_pr_ms, None);
    assert_eq!(gens_62[0].outcome, Some(GenerationOutcome::Failed));
    assert!(
        !gens_62[0]
            .exit_cause
            .as_deref()
            .unwrap_or_default()
            .contains("left to the founder")
    );

    core.store
        .upsert_issue(issue_row(
            63,
            &["area: core", "priority: p1", "spec: ready"],
            ready_body("src/h63.rs"),
        ))
        .await
        .unwrap();
    let mut gate63 = FifoRendezvous::open(handoff_tmp.path().join("inferred-exit-gate")).unwrap();
    let script63 = handoff_tmp.path().join("inferred-handback.sh");
    std::fs::write(
        &script63,
        format!("#!/bin/sh\nread -r _ < '{}'\nexit 0\n", gate63.path().display()),
    )
    .unwrap();
    let launched63 = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": REPO,
            "issues": [63],
            "command": "/bin/sh",
            "args": [script63.to_string_lossy()],
        }),
    )
    .await;
    let attempt63 = launched63["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let head_c = "d".repeat(40);
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![63],
            checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
            updated_at: T0 + 20,
            ..make_pull(REPO, 93, &head_c, BASE_SHA)
        })
        .await
        .unwrap();
    gated.inner.record(REPO, 93, &head_c, &attempt63);
    gated.gated_pr.store(93, Ordering::SeqCst);
    let mut events63 = core.subscribe_events();
    gate63.signal().unwrap();
    gated.entered.notified().await;
    core.store
        .upsert_pull(PullRecord {
            closing_issues: vec![63],
            checks_json: r#"[{"name":"Pair review","state":"FAILURE"}]"#.into(),
            updated_at: T0 + 21,
            ..make_pull(REPO, 93, &head_c, BASE_SHA)
        })
        .await
        .unwrap();
    gated.release.notify_one();
    loop {
        match events63.recv().await.unwrap().event {
            WatchEvent::NoticeEmitted { notice_id, .. } => {
                assert!(
                    !notice_id.starts_with("pr-only-handoff:"),
                    "same-head readiness flip must not emit handoff notice: {notice_id}"
                );
            }
            WatchEvent::LaneExited {
                attempt_id: ev_id,
                pr,
                outcome,
                details,
                ..
            } if ev_id.to_string() == attempt63 => {
                assert_eq!(pr, Some(93));
                assert_eq!(outcome.as_deref(), Some("exited_with_pr"));
                assert_eq!(details.cause, None);
                break;
            }
            _ => {}
        }
    }
    let lane63 = core.store.get_lane(&attempt63).await.unwrap().unwrap();
    assert_eq!(lane63.pr_number, Some(93));
    assert!(
        !lane63
            .exit_cause
            .as_deref()
            .unwrap_or_default()
            .contains("left to the founder")
    );
    let gens_63 = core
        .store
        .list_lane_generations(
            GenerationFilter {
                attempt_id: Some(attempt63.clone()),
                ..GenerationFilter::default()
            },
            i64::MAX,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(gens_63.len(), 1);
    assert_eq!(gens_63[0].outcome, Some(GenerationOutcome::ExitedWithPr));
    assert!(
        !gens_63[0]
            .exit_cause
            .as_deref()
            .unwrap_or_default()
            .contains("left to the founder")
    );
    let notices63 = core.store.list_notices(Some(REPO), true).await.unwrap();
    assert!(
        !notices63
            .iter()
            .any(|n| n.notice_id.starts_with("pr-only-handoff:")),
        "same-head readiness flip must not store handoff notice: {notices63:?}"
    );
    daemon.shutdown().await.unwrap();
    });
}
