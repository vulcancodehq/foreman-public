use std::sync::{Arc, Mutex};

use foreman_contract::body::{compute_spec_hash, valid_foreman_block};
use foreman_contract::schema::validate_command_result;
use foreman_contract::sha256::sha256_hex;
use foreman_github::GitHubError;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::observability::{
    ClosureFollowupResolution, ClosureReviewSummary, ClosureSourceKind,
};
use foreman_protocol::{
    AppendQuestionTarget, AuthorityAction, AuthorityBasis, AuthorityGrantParams, BlockerRef,
    DecideBodyStep, DecideGateStep, DecideParams, DecideStatus, DesignAction, DesignEligibility,
    DesignMode, DesignParams, DisarmAction, DisarmParams, DisarmResult, ERR_FORBIDDEN,
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, FilingBasis, HoldBodyStep, HoldLinkStep,
    HoldParams, HoldStatus, IssueCloseMode, IssueIntakeAction, IssueIntakeCreation,
    IssueIntakeParams, IssueIntakeResult, IssueIntakeTarget, IssueLinkage, IssueRelationKind,
    IssueWriteAction, IssueWriteBodyStep, IssueWriteGateStep, IssueWriteOp, IssueWriteParams,
    IssueWriteResult, LaneAccount, LaneExitOutcome, LaneState, LintParams, MAX_CONTROL_FRAME_BYTES,
    MergeableLocal, PrAttentionReason, PrCloseAction, PrCloseParams, PrReadyAction, PrReadyParams,
    QuestionOwner, RearmAction, RearmParams, RetireAction, RetireParams, TrackerKind,
};
use foreman_runtime::{
    BoxFuture, LaneRuntime, PortAllocator, PortPoolConfig, ProcessIdentity, RuntimeError,
    SignalAuthority, SpawnSpec, SpawnedLane, StopAction,
};
use foreman_store::{
    IssueRecord, IssueRelation, LaneRecord, PortLeaseRecord, PullRecord, RepoRecord, SchemaProfile,
    Store, StoreConfig, format_rfc3339_utc, parse_rfc3339_to_unix,
};
use foreman_test_support::AtomicClock as TestClock;
use foremand::admin::{handle_authority_grant, handle_lint};
use foremand::test_support::{
    InMemoryReviewerProvenance, MockIssue, MockPull, MockTrackerClient, REVIEWER_APP_ID,
    RecordedCall, complete_repo_catalog, seed_repo_catalog, test_daemon_config,
};
use foremand::tracker_ops::{
    handle_decide, handle_design, handle_disarm, handle_hold, handle_issue_intake,
    handle_issue_write, handle_pr_close, handle_pr_ready, handle_rearm, handle_retire,
};
use foremand::{
    Clock, DaemonCore, ForemandBuilder, ForemandError, InMemoryBrokerClient, LaneLifecycle,
    SidecarEndpoints, WriteMethod,
};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

const BASE_CONFIG_YAML: &str = "\
contract: 2
areas: [core, ui]
control_issue: 1
merge:
  method: squash
  auto: true
  required_checks: [Pair review]
visual_qa:
  scenario_dir: docs/scenarios
  ui_paths:
    - paths: ['src/ui/**']
      recipes: ['recipes/ui#main']
design:
  skill: visual-design
  sources: ['docs/design.md']
";

fn sample_body() -> String {
    "## Goal\nShip tracker writes.\n\n## Done when\n- [ ] Works end-to-end across live tracker writes.\n\n## Out of scope\nNone.\n\n## Choices made\n- Use REST and GraphQL.\n".to_owned()
}

fn make_core_with_provenance(
    dir: &TempDir,
    clock: Arc<TestClock>,
    writer: Option<Arc<MockTrackerClient>>,
    provenance: Arc<InMemoryReviewerProvenance>,
) -> Arc<DaemonCore> {
    let cfg = test_daemon_config(dir.path(), None);
    let store = Store::open_with_config(
        &cfg.db_path,
        StoreConfig {
            initial_now_unix: Some(clock.now_unix()),
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Foremand)
        },
    )
    .unwrap();
    let mut core = DaemonCore::new(
        cfg,
        store,
        Arc::new(InMemoryBrokerClient::new()),
        clock,
        SidecarEndpoints::in_dir(dir.path()),
    )
    .unwrap()
    .with_reviewer_provenance(provenance);
    if let Some(w) = writer {
        core = core.with_tracker_write(w);
    }
    Arc::new(core)
}

fn make_core(
    dir: &TempDir,
    clock: Arc<TestClock>,
    writer: Option<Arc<MockTrackerClient>>,
) -> Arc<DaemonCore> {
    make_core_with_provenance(
        dir,
        clock,
        writer,
        Arc::new(InMemoryReviewerProvenance::new()),
    )
}

fn missing_github_issue(writer: &MockTrackerClient, number: u64) {
    writer.override_response(Arc::new(move |_, _, call| {
        let RecordedCall::GraphqlQuery(query, variables) = call else {
            return None;
        };
        if !query.contains("issue(number:") || variables["number"].as_u64() != Some(number) {
            return None;
        }
        let errors = serde_json::from_value(json!([{
            "type": "NOT_FOUND",
            "path": ["repository", "issue"],
            "message": format!("Could not resolve to an Issue with the number of {number}.")
        }]))
        .unwrap();
        Some(Err(ForemandError::GitHub(GitHubError::GraphQl { errors })))
    }));
}

async fn seed_repo(core: &DaemonCore, repo: &str, config: Option<&str>) {
    core.store
        .upsert_repo(RepoRecord {
            repo: repo.to_owned(),
            checkout_path: None,
            default_branch: "main".to_owned(),
            default_sha: Some("abcdef1234567890abcdef1234567890abcdef12".to_owned()),
            config_yaml: config.map(ToOwned::to_owned),
            config_sha: config.map(|_| "1".repeat(40)),
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: None,
        })
        .await
        .unwrap();
    seed_repo_catalog(core, repo, "main", config);
}

async fn seed_issue(
    core: &DaemonCore,
    writer: Option<&MockTrackerClient>,
    (repo, number): (&str, u64),
    (issue_type, labels): (&str, &[&str]),
    body: &str,
) {
    let lbls: Vec<String> = labels.iter().map(|s| (*s).to_owned()).collect();
    core.store
        .upsert_issue(IssueRecord {
            repo: repo.to_owned(),
            number,
            state: "open".to_owned(),
            title: format!("Issue #{number}"),
            body: body.to_owned(),
            labels: lbls.clone(),
            milestone: Some("v1".to_owned()),
            issue_type: Some(issue_type.to_owned()),
            foreman_block_json: None,
            updated_at: core.clock.now_unix(),
        })
        .await
        .unwrap();
    if let Some(w) = writer {
        let title = format!("Issue #{number}");
        let mut issue = MockIssue::new(&title, body, Some(issue_type), Some("v1"), lbls);
        issue.node["updatedAt"] = json!(format_rfc3339_utc(core.clock.now_unix()));
        w.seed_issue(repo, number, issue);
    }
}

struct PullSeed<'a> {
    number: u64,
    issue: u64,
    state: &'a str,
    draft: bool,
    auto_merge: bool,
    checks_json: &'a str,
}

impl Default for PullSeed<'_> {
    fn default() -> Self {
        Self {
            number: 0,
            issue: 0,
            state: "open",
            draft: false,
            auto_merge: false,
            checks_json: "[]",
        }
    }
}

async fn seed_pull(
    core: &DaemonCore,
    writer: Option<&MockTrackerClient>,
    repo: &str,
    seed: PullSeed<'_>,
) {
    let PullSeed {
        number,
        issue,
        state,
        draft,
        auto_merge,
        checks_json,
    } = seed;
    let branch = format!("feat/{issue}-work");
    let head_sha = "b".repeat(40);
    core.store
        .upsert_pull(PullRecord {
            repo: repo.to_owned(),
            number,
            head_sha: head_sha.clone(),
            base_sha: "a".repeat(40),
            merge_base_sha: None,
            branch: branch.clone(),
            state: state.to_owned(),
            draft,
            auto_merge,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            checks_json: checks_json.to_owned(),
            reviews_json: "[]".to_owned(),
            closing_issues: vec![issue],
            updated_at: core.clock.now_unix(),
        })
        .await
        .unwrap();
    if let Some(w) = writer {
        let mut pull = MockPull::open(&branch, &head_sha, vec![issue]);
        pull.node["state"] = json!(state.to_ascii_uppercase());
        pull.node["isDraft"] = json!(draft);
        pull.node["autoMergeRequest"] =
            json!(auto_merge.then(|| json!({ "mergeMethod": "SQUASH" })));
        w.seed_pull(repo, number, pull);
    }
}

async fn seed_lane(
    core: &DaemonCore,
    (repo, issue): (&str, u64),
    state: LaneState,
    started_at: i64,
    exit_cause: Option<&str>,
) -> String {
    let attempt_id = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            attempt_id: attempt_id.clone(),
            repo: repo.to_owned(),
            issue,
            attempt_num: 1,
            state,
            route: "default".to_owned(),
            account: LaneAccount::Primary,
            skill: None,
            role_selection: None,
            pid: None,
            start_time_ns: None,
            thread_id: None,
            workspace_path: None,
            port_base: None,
            capability_id: None,
            token_sha256: None,
            token_exp_unix: None,
            pr_number: None,
            exit_cause: exit_cause.map(ToOwned::to_owned),
            started_at,
            ended_at: None,
            retirement: None,
            spawn_attempted: true,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();
    attempt_id
}

#[tokio::test]
async fn rearm_refuses_unresolved_evidence_from_the_live_pull() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let clock = TestClock::arc(1_800_000_000);
    let core = make_core_with_provenance(
        &tmp,
        clock.clone(),
        Some(writer.clone()),
        provenance.clone(),
    );
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(
        &core,
        Some(&writer),
        (repo, 42),
        ("Task", &[]),
        &sample_body(),
    )
    .await;
    let lane_id = seed_lane(&core, (repo, 42), LaneState::Running, clock.get(), None).await;
    let head = "c".repeat(40);
    provenance.record(repo, 7, &head, &lane_id);
    let earlier_head = "b".repeat(40);
    let config = format!("{BASE_CONFIG_YAML}\npair:\n  evidence_repeat: once-per-pr\n");

    use RearmAction::{Armed, Refused, Skipped};
    for (config, failure_sha, dry_run, auto_merge, expected) in [
        (BASE_CONFIG_YAML, head.as_str(), false, false, Refused),
        (BASE_CONFIG_YAML, head.as_str(), true, false, Refused),
        (BASE_CONFIG_YAML, earlier_head.as_str(), false, false, Armed),
        (
            config.as_str(),
            earlier_head.as_str(),
            false,
            false,
            Refused,
        ),
        (BASE_CONFIG_YAML, head.as_str(), false, true, Skipped),
    ] {
        seed_repo(&core, repo, Some(config)).await;
        seed_pull(
            &core,
            None,
            repo,
            PullSeed {
                number: 7,
                issue: 42,
                auto_merge,
                ..PullSeed::default()
            },
        )
        .await;
        let mut live = MockPull::open("feat/42-work", &head, vec![42]);
        live.node["body"] = json!(format!(
            "## Checks\nEvidence result: fail {failure_sha} cargo test red"
        ));
        live.node["autoMergeRequest"] =
            json!(auto_merge.then(|| json!({ "mergeMethod": "SQUASH" })));
        writer.seed_pull(repo, 7, live);
        writer.clear();
        let result = handle_rearm(
            &core,
            RearmParams {
                repo: repo.into(),
                pr: None,
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
                dry_run,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.results[0].action, expected);
        if expected == Refused {
            assert_eq!(result.exit_code, EXIT_FINDINGS, "{:?}", result.results);
            assert_eq!(
                result.results[0].reason,
                "evidence result failed: cargo test red"
            );
        } else {
            assert_eq!(result.exit_code, EXIT_OK, "{:?}", result.results);
        }
        if expected != Armed {
            assert_eq!(writer.write_count(), 0);
        }
    }
}

async fn seed_pull_for_rearm(core: &DaemonCore, writer: &MockTrackerClient, clock: &TestClock) {
    let repo = "acme/app";
    seed_issue(
        core,
        Some(writer),
        (repo, 42),
        ("Task", &[]),
        &sample_body(),
    )
    .await;
    seed_lane(core, (repo, 42), LaneState::Running, clock.get(), None).await;
    seed_pull(
        core,
        Some(writer),
        repo,
        PullSeed {
            number: 7,
            issue: 42,
            ..PullSeed::default()
        },
    )
    .await;
}

fn rearm_params() -> RearmParams {
    RearmParams {
        repo: "acme/app".into(),
        pr: Some(7),
        environment_resolved: false,
        performance_measured: false,
        confirm_unlinked: true.into(),
        dry_run: true,
    }
}

const OVERRIDE_CONFIG_YAML: &str =
    "contract: 2\nareas: [ui]\ncontrol_issue: 2\nmerge:\n  required_checks: [CI]\n";
const REGISTERED_CONFIG_YAML: &str =
    "contract: 2\nareas: [core, ui]\ncontrol_issue: 1\nmerge:\n  required_checks: [CI]\n";
const LIVE_CONFIG_YAML: &str =
    "contract: 2\nareas: [app]\ncontrol_issue: 1\nmerge:\n  required_checks: [Pair review]\n";

#[tokio::test]
async fn rearm_and_lint_fail_closed_when_catalog_is_unusable() {
    for (case, reply) in [
        ("failed read", None),
        (
            "incomplete response",
            Some(json!({ "repository": { "autoMergeAllowed": true } })),
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(1));
        let clock = TestClock::arc(1_800_000_000);
        let core = make_core(&tmp, clock.clone(), Some(writer.clone()));
        seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
        seed_pull_for_rearm(&core, &writer, &clock).await;

        writer.override_response(Arc::new(move |_, _, call| {
            let catalog_query =
                matches!(call, RecordedCall::GraphqlQuery(q, _) if q.contains("autoMergeAllowed"));
            let rules_query =
                matches!(call, RecordedCall::RestGet(path) if path.contains("/rules/branches/"));
            if !catalog_query && !rules_query {
                return None;
            }
            Some(match &reply {
                Some(reply) if catalog_query => Ok(reply.clone()),
                _ => Err(ForemandError::Plan("injected catalog failure".into())),
            })
        }));
        let lint = handle_lint(
            &core,
            LintParams {
                repo: "acme/app".into(),
                config_yaml: Some(OVERRIDE_CONFIG_YAML.into()),
            },
        )
        .await;
        assert!(
            matches!(lint, Err(ForemandError::Plan(ref message)) if message.contains("repo-catalog-unavailable")),
            "{case}: {lint:?}"
        );

        let rearm = handle_rearm(&core, rearm_params()).await.unwrap();
        assert_eq!(
            rearm.results[0].action,
            RearmAction::Refused,
            "{case}: {:?}",
            rearm.results
        );
        assert!(
            rearm.results[0].reason.contains("repo-catalog-unavailable"),
            "{case}: {:?}",
            rearm.results
        );
    }
}

#[tokio::test]
async fn lint_and_rearm_follow_live_catalog_over_registered_config() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let clock = TestClock::arc(1_800_000_000);
    let core = make_core(&tmp, clock.clone(), Some(writer.clone()));
    seed_repo(&core, "acme/app", Some(REGISTERED_CONFIG_YAML)).await;
    writer.state().catalog = Some(complete_repo_catalog("main", Some(LIVE_CONFIG_YAML)));
    seed_pull_for_rearm(&core, &writer, &clock).await;
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 1),
        ("Task", &[]),
        &sample_body(),
    )
    .await;

    let lint = handle_lint(
        &core,
        LintParams {
            repo: "acme/app".into(),
            config_yaml: Some(OVERRIDE_CONFIG_YAML.into()),
        },
    )
    .await
    .unwrap();
    assert!(
        lint.findings
            .iter()
            .any(|f| f.rule == "label-undefined" && f.message.contains("area: ui")),
        "{:?}",
        lint.findings
    );
    assert!(
        lint.findings
            .iter()
            .any(|f| f.rule == "merge-check-not-required" && f.message.contains("CI")),
        "{:?}",
        lint.findings
    );

    let rearm = handle_rearm(&core, rearm_params()).await.unwrap();
    assert_eq!(
        rearm.results[0].action,
        RearmAction::Refused,
        "{:?}",
        rearm.results
    );
    assert!(
        rearm.results[0].reason.contains("merge-check-not-required")
            && rearm.results[0].reason.contains("CI"),
        "{:?}",
        rearm.results
    );
}

#[tokio::test]
async fn rearm_requires_design_authority_on_the_linked_product_issue() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let clock = TestClock::arc(1_800_000_000);
    let core = make_core_with_provenance(
        &tmp,
        clock.clone(),
        Some(writer.clone()),
        provenance.clone(),
    );
    let repo = "acme/app";
    let (design, product, pr) = (42, 43, 7);
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(
        &core,
        Some(&writer),
        (repo, design),
        ("Task", &["spec: ready"]),
        &format!(
            "{}\n## Foreman\n```yaml\ndesign:\n  for: {product}\n```\n",
            sample_body()
        ),
    )
    .await;
    seed_issue(
        &core,
        Some(&writer),
        (repo, product),
        ("Task", &[]),
        &sample_body(),
    )
    .await;
    let lane_id = seed_lane(&core, (repo, design), LaneState::Running, clock.get(), None).await;
    seed_pull(
        &core,
        Some(&writer),
        repo,
        PullSeed {
            number: pr,
            issue: design,
            ..PullSeed::default()
        },
    )
    .await;
    let head = core
        .store
        .get_pull(repo, pr)
        .await
        .unwrap()
        .unwrap()
        .head_sha;
    provenance.record(repo, pr, &head, &lane_id);
    for (subject, expected) in [
        (design, RearmAction::Skipped),
        (product, RearmAction::Armed),
    ] {
        handle_authority_grant(
            &core,
            AuthorityGrantParams {
                repo: repo.into(),
                id: format!("design-{subject}"),
                allow: vec![AuthorityAction::DesignApproval],
                expires: format_rfc3339_utc(clock.get() + 86_400),
                actor: None,
                subjects: vec![subject],
                retry_allowance: None,
                intake_org: None,
                environment: None,
                workload: None,
                staging_reasons: vec![],
                expect_revision: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        let result = handle_rearm(
            &core,
            RearmParams {
                repo: repo.into(),
                pr: Some(pr),
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.results[0].action, expected, "{:?}", result.results);
        assert_eq!(
            core.store
                .get_pull(repo, pr)
                .await
                .unwrap()
                .unwrap()
                .auto_merge,
            expected == RearmAction::Armed
        );
    }
}

#[derive(Clone, Copy)]
enum LiveCheck {
    PairReviewPass,
    Missing,
    Pending,
    PendingWithConclusion,
    NonCompletedPass,
    CompletedWithoutConclusion,
    Failed,
    OtherAppFailed,
    OtherAppPassed,
    PairReviewStatusPassed,
    BlankName,
    StatusPass,
    StatusPending,
    UnsupportedStatus,
    MalformedStatus,
    StatusNotFound,
    MalformedStatusEnvelope,
    CheckReadError,
    StatusReadError,
    MalformedCheckEnvelope,
}

#[derive(Clone, Copy)]
enum ReadFault {
    None,
    Checks,
    Status,
    StatusNotFound,
    MalformedStatusEnvelope,
    MalformedCheckEnvelope,
}

impl LiveCheck {
    fn read_fault(self) -> ReadFault {
        match self {
            Self::CheckReadError => ReadFault::Checks,
            Self::StatusReadError => ReadFault::Status,
            Self::StatusNotFound => ReadFault::StatusNotFound,
            Self::MalformedStatusEnvelope => ReadFault::MalformedStatusEnvelope,
            Self::MalformedCheckEnvelope => ReadFault::MalformedCheckEnvelope,
            _ => ReadFault::None,
        }
    }
}

fn clean_status_cases() -> Vec<(&'static str, serde_json::Value, bool, i32, LiveCheck)> {
    let clean = json!({"type": "UNPROCESSABLE", "message": "Pull request is in CLEAN status"});
    let github_clean = json!({
        "type": "UNPROCESSABLE", "path": ["enablePullRequestAutoMerge"],
        "message": "Pull request Pull request is in clean status",
    });
    let conflict = json!({"type": "UNPROCESSABLE", "message": "Pull request has a merge conflict"});
    vec![
        (
            "GitHub clean status",
            json!([github_clean]),
            true,
            EXIT_OK,
            LiveCheck::PairReviewPass,
        ),
        (
            "clean",
            json!([clean]),
            true,
            EXIT_OK,
            LiveCheck::PairReviewPass,
        ),
        (
            "clean status with mixed case and padding",
            json!([{"type": "UNPROCESSABLE", "message": "  pull REQUEST Pull request is in CLEAN status\n"}]),
            true,
            EXIT_OK,
            LiveCheck::PairReviewPass,
        ),
        (
            "head changed during merge",
            json!([github_clean]),
            true,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "conflict",
            json!([conflict]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "multiple errors",
            json!([clean, conflict]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "wrong type",
            json!([{"type": "FORBIDDEN", "message": clean["message"]}]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "wrong operation",
            json!([{"type": "UNPROCESSABLE", "path": ["repository", "pullRequest"], "message": github_clean["message"]}]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "wrong message",
            json!([{"type": "UNPROCESSABLE", "message": "Pull request is in CLEAN status for another result"}]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "HTTP error",
            json!(null),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewPass,
        ),
        (
            "missing required check under clean status",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::Missing,
        ),
        (
            "pending required check under clean status",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::Pending,
        ),
        (
            "pending required check with success conclusion",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PendingWithConclusion,
        ),
        (
            "non-completed passing check status fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::NonCompletedPass,
        ),
        (
            "completed required check without conclusion",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::CompletedWithoutConclusion,
        ),
        (
            "failed required check under clean status",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::Failed,
        ),
        (
            "a failed review of another App is ignored",
            json!([github_clean]),
            true,
            EXIT_OK,
            LiveCheck::OtherAppFailed,
        ),
        (
            "a passed review of another App is no approval",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::OtherAppPassed,
        ),
        (
            "a commit status is no approval",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::PairReviewStatusPassed,
        ),
        (
            "blank required check name is ignored",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::BlankName,
        ),
        (
            "required check passes via commit status",
            json!([github_clean]),
            true,
            EXIT_OK,
            LiveCheck::StatusPass,
        ),
        (
            "pending commit status fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::StatusPending,
        ),
        (
            "unsupported commit status state fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::UnsupportedStatus,
        ),
        (
            "malformed commit status fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::MalformedStatus,
        ),
        (
            "missing commit status is empty",
            json!([github_clean]),
            true,
            EXIT_OK,
            LiveCheck::StatusNotFound,
        ),
        (
            "malformed commit status envelope fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::MalformedStatusEnvelope,
        ),
        (
            "check run read failure fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::CheckReadError,
        ),
        (
            "commit status read failure fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::StatusReadError,
        ),
        (
            "malformed check run envelope fails closed",
            json!([github_clean]),
            false,
            EXIT_USAGE_OR_ERROR,
            LiveCheck::MalformedCheckEnvelope,
        ),
    ]
}

fn seed_live_check(writer: &MockTrackerClient, head: &str, live: LiveCheck) {
    let push_run = |app: u64, name: &str, status: &str, conclusion: Option<&str>| {
        let mut state = writer.state();
        let id = 900 + state.check_runs.len();
        state.check_runs.push(json!({
            "id": id,
            "name": name,
            "head_sha": head,
            "status": status,
            "conclusion": conclusion,
            "app": { "id": app },
        }));
    };
    let review = |status: &str, conclusion: Option<&str>| {
        push_run(REVIEWER_APP_ID, "Pair review", status, conclusion);
    };
    let seed_status = |status: serde_json::Value| {
        let mut state = writer.state();
        state.commit_statuses.insert(head.to_owned(), vec![status]);
    };
    let ci_status = match live {
        LiveCheck::StatusPass => Some(json!({"context": "CI", "state": "success"})),
        LiveCheck::StatusPending => Some(json!({"context": "CI", "state": "pending"})),
        LiveCheck::UnsupportedStatus => Some(json!({"context": "CI", "state": "skipped"})),
        LiveCheck::MalformedStatus => Some(json!({"context": "CI"})),
        _ => None,
    };
    if let Some(status) = ci_status {
        writer.seed_pair_review(head, "success", "");
        return seed_status(status);
    }
    push_run(1, "CI", "completed", Some("success"));
    match live {
        LiveCheck::Missing | LiveCheck::CheckReadError | LiveCheck::MalformedCheckEnvelope => {}
        LiveCheck::Pending => review("in_progress", None),
        LiveCheck::PendingWithConclusion => review("in_progress", Some("success")),
        LiveCheck::NonCompletedPass => review("success", None),
        LiveCheck::CompletedWithoutConclusion => review("completed", None),
        LiveCheck::Failed => review("completed", Some("failure")),
        LiveCheck::BlankName => push_run(1, " ", "completed", Some("success")),
        LiveCheck::OtherAppFailed => {
            writer.seed_pair_review(head, "success", "");
            push_run(9, "Pair review", "completed", Some("failure"));
        }
        LiveCheck::OtherAppPassed => push_run(9, "Pair review", "completed", Some("success")),
        LiveCheck::PairReviewStatusPassed => {
            seed_status(json!({"context": "Pair review", "state": "success"}));
        }
        _ => writer.seed_pair_review(head, "success", ""),
    }
}

fn clean_status_merges(writer: &MockTrackerClient) -> Vec<serde_json::Value> {
    writer
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            RecordedCall::GraphqlMutation { query, variables }
                if query.contains("mergePullRequest") =>
            {
                assert!(query.contains("expectedHeadOid: $expectedHeadOid"));
                Some(variables)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rearm_merges_only_the_evaluated_head_after_a_clean_status_error() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let clock = TestClock::arc(1_800_000_000);
    let core = make_core_with_provenance(
        &tmp,
        clock.clone(),
        Some(writer.clone()),
        provenance.clone(),
    );
    let repo = "acme/app";
    let config = BASE_CONFIG_YAML.replace("[Pair review]", "[Pair review, CI]");
    seed_repo(&core, repo, Some(&config)).await;

    let cases = clean_status_cases();
    for (index, (case, errors, attempts_merge, exit, live)) in cases.into_iter().enumerate() {
        let pr = 20 + index as u64;
        let issue = 40 + index as u64;
        seed_issue(
            &core,
            Some(&writer),
            (repo, issue),
            ("Task", &[]),
            &sample_body(),
        )
        .await;
        let lane = seed_lane(&core, (repo, issue), LaneState::Running, clock.get(), None).await;
        seed_pull(
            &core,
            Some(&writer),
            repo,
            PullSeed {
                number: pr,
                issue,
                auto_merge: case == "GitHub clean status",
                ..PullSeed::default()
            },
        )
        .await;
        let before = core.store.get_pull(repo, pr).await.unwrap().unwrap();
        let head = format!("c{index:039x}");
        provenance.record(repo, pr, &head, &lane);
        writer.seed_pull(repo, pr, MockPull::open(&before.branch, &head, vec![issue]));
        seed_live_check(&writer, &head, live);
        clock.advance(1);
        writer.clear();
        refuse_rearm_enable(
            &writer,
            errors,
            case == "head changed during merge",
            live.read_fault(),
        );

        let result = handle_rearm(
            &core,
            RearmParams {
                repo: repo.into(),
                pr: Some(pr),
                environment_resolved: false,
                performance_measured: false,
                confirm_unlinked: false.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, exit, "{case}: {:?}", result.results);
        let merges = clean_status_merges(&writer);
        assert_eq!(merges.len(), usize::from(attempts_merge), "{case}");
        if let Some(merge) = merges.first() {
            assert_eq!(
                merge,
                &json!({"pullRequestId": format!("PR_{repo}#{pr}"), "expectedHeadOid": head, "mergeMethod": "SQUASH"})
            );
        }
        let bound = core.store.get_lane(&lane).await.unwrap().unwrap().pr_number;
        assert_eq!(bound, (exit == EXIT_OK).then_some(pr), "{case}");
        let after = core.store.get_pull(repo, pr).await.unwrap().unwrap();
        if exit == EXIT_OK {
            assert_eq!(result.results[0].action, RearmAction::Armed);
            assert_eq!(result.results[0].reason, "merged already-clean PR");
            assert_eq!(
                after,
                PullRecord {
                    head_sha: head,
                    auto_merge: false,
                    ..before
                }
            );
        } else {
            assert_eq!(result.results[0].action, RearmAction::Refused, "{case}");
            assert_eq!(after, before, "{case}");
        }
    }
}

fn refuse_rearm_enable(
    writer: &MockTrackerClient,
    errors: serde_json::Value,
    moved_head: bool,
    read_fault: ReadFault,
) {
    writer.override_response(Arc::new(move |_, _, call| {
        if let RecordedCall::RestGet(path) = call {
            match read_fault {
                ReadFault::MalformedStatusEnvelope if path.ends_with("/status") => {
                    return Some(Ok(json!({"statuses": null})));
                }
                ReadFault::MalformedCheckEnvelope if path.ends_with("/check-runs") => {
                    return Some(Ok(json!({"check_runs": null})));
                }
                _ => {}
            }
            let status = match read_fault {
                ReadFault::Checks if path.ends_with("/check-runs") => Some(500),
                ReadFault::Status if path.ends_with("/status") => Some(500),
                ReadFault::StatusNotFound if path.ends_with("/status") => Some(404),
                _ => None,
            };
            return status.map(|status| {
                Err(ForemandError::GitHub(GitHubError::Api {
                    status,
                    message: "injected read failure".into(),
                    body: None,
                }))
            });
        }
        let RecordedCall::GraphqlMutation { query, .. } = call else {
            return None;
        };
        let error = if query.contains("enablePullRequestAutoMerge") {
            if errors.is_null() {
                GitHubError::Api { status: 422, message: "Pull request is in clean status".into(), body: None }
            } else {
                GitHubError::GraphQl { errors: serde_json::from_value(errors.clone()).unwrap() }
            }
        } else if moved_head && query.contains("mergePullRequest") {
            GitHubError::GraphQl { errors: serde_json::from_value(json!([{
                "type": "UNPROCESSABLE", "message": "Head SHA was modified. Review and try the merge again."
            }])).unwrap() }
        } else {
            return None;
        };
        Some(Err(ForemandError::GitHub(error)))
    }));
}

async fn validated_intake(core: &DaemonCore, params: IssueIntakeParams) -> IssueIntakeResult {
    let result = handle_issue_intake(core, params).await.unwrap();
    validate_command_result("issue-intake", &serde_json::to_value(&result).unwrap())
        .unwrap_or_else(|error| panic!("{result:?}: {error}"));
    result
}

async fn grant(
    core: &DaemonCore,
    repo: &str,
    id: &str,
    actions: Vec<AuthorityAction>,
    intake_org: Option<&str>,
) {
    let exp = format_rfc3339_utc(core.clock.now_unix() + 86_400);
    handle_authority_grant(
        core,
        AuthorityGrantParams {
            repo: repo.into(),
            id: id.into(),
            allow: actions,
            expires: exp,
            actor: None,
            subjects: vec![],
            retry_allowance: None,
            intake_org: intake_org.map(ToOwned::to_owned),
            environment: None,
            workload: None,
            staging_reasons: vec![],
            expect_revision: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn lane_socket_hard_refuses_every_tracker_write_op() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    let lane_sock = dir.path().join("run/foremand-lane.sock");
    cfg.lane_socket_path = Some(lane_sock.clone());

    let daemon = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .start()
        .await
        .unwrap();

    let tracker_ops = [
        "tracker.issue_write",
        "tracker.decide",
        "tracker.hold",
        "tracker.pr_close",
        "tracker.pr_ready",
        "tracker.rearm",
        "tracker.disarm",
        "tracker.retire",
        "tracker.design",
        "tracker.issue_intake",
    ];

    tokio::task::spawn_blocking(move || {
        for op in tracker_ops {
            let mut client = SyncUnixRpcClient::connect(
                &lane_sock,
                SyncRpcConfig {
                    max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
                    ..SyncRpcConfig::default()
                },
            )
            .unwrap();
            let err = client.call(op, json!({})).unwrap_err();
            assert!(
                err.to_string().contains(ERR_FORBIDDEN),
                "expected {ERR_FORBIDDEN} on lane socket for {op}, got: {err}"
            );
        }
    })
    .await
    .unwrap();

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn issue_write_lifecycle_dry_run_url_encoding_conflict_and_unconfigured_writer() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let writer = Arc::new(MockTrackerClient::new(50));
    writer.state().milestones = vec![(7, "v1".into())];
    let core = make_core(&dir, Arc::clone(&clock), Some(Arc::clone(&writer)));
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 1),
        ("Task", &["area: core", "priority: p1", "needs: decision"]),
        &sample_body(),
    )
    .await;
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 2),
        ("Task", &["area: core", "priority: p2"]),
        &sample_body(),
    )
    .await;

    let create = |dry_run, parent| IssueWriteParams {
        repo: "acme/app".into(),
        dry_run,
        op: IssueWriteOp::Create {
            basis: FilingBasis::Blocking,
            title: "New Task".into(),
            issue_type: "Task".into(),
            labels: vec!["area: core".into(), "priority: p1".into()],
            milestone: Some("v1".into()),
            linkage: IssueLinkage::BlockedBy {
                blocker: BlockerRef {
                    number: 1,
                    repo: None,
                },
            },
            parent,
            remediation_for: None,
            gap_kind: None,
            leaked_stage: None,
            body: sample_body(),
        },
    };
    let dry_create = handle_issue_write(&core, create(true, None)).await.unwrap();
    assert_eq!(dry_create.action, IssueWriteAction::Created);
    assert!(writer.calls().is_empty());

    let created = handle_issue_write(&core, create(false, Some(2)))
        .await
        .unwrap();
    assert_eq!(created.action, IssueWriteAction::Created);
    assert_eq!(created.issue, Some(50));
    writer.assert_stored(&core.store, "acme/app", 50).await;
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::Rest {
            method: WriteMethod::Post,
            path,
            body: Some(b),
        } if path == "/repos/acme/app/issues" && b.get("milestone") == Some(&json!(7))
    )));
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::GraphqlMutation { query, variables }
        if query.contains("addBlockedBy") && variables.get("issueId").is_some()
    )));
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::GraphqlMutation { query, .. } if query.contains("addSubIssue")
    )));

    writer.clear();
    let duplicate = handle_issue_write(&core, create(false, Some(2)))
        .await
        .unwrap();
    assert_eq!(duplicate.action, IssueWriteAction::Refused);
    assert_eq!(duplicate.issue, Some(50));
    assert_eq!(
        duplicate.url.as_deref(),
        Some("https://github.com/acme/app/issues/50")
    );
    assert_eq!(writer.write_count(), 0);

    let bad_ms = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Create {
                basis: FilingBasis::Blocking,
                title: "Closed milestone task".into(),
                issue_type: "Task".into(),
                labels: vec!["area: core".into(), "priority: p1".into()],
                milestone: Some("closed-v0".into()),
                linkage: IssueLinkage::None,
                parent: None,
                remediation_for: None,
                gap_kind: None,
                leaked_stage: None,
                body: sample_body(),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(bad_ms.action, IssueWriteAction::Refused);
    assert_eq!(writer.write_count(), 0);

    writer.clear();
    let conflict = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 1,
                body: Some(sample_body()),
                expect_revision: Some("0".repeat(64)),
                add_label: None,
                remove_label: None,
                set_labels: vec![],
                issue_type: None,
                milestone: None,
                add_blocked_by: None,
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await;
    assert!(matches!(conflict, Err(ForemandError::Conflict(_))));
    assert_eq!(writer.write_count(), 0);

    let edit_res = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 1,
                body: None,
                expect_revision: None,
                add_label: None,
                remove_label: Some("needs: decision".into()),
                set_labels: vec!["priority: p0".into()],
                issue_type: None,
                milestone: None,
                add_blocked_by: Some(BlockerRef {
                    number: 2,
                    repo: None,
                }),
                remove_blocked_by: Some(BlockerRef {
                    number: 2,
                    repo: None,
                }),
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(edit_res.action, IssueWriteAction::Edited);
    writer.assert_stored(&core.store, "acme/app", 1).await;
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::Rest { method: WriteMethod::Delete, path, .. }
        if path == "/repos/acme/app/issues/1/labels/needs%3A%20decision"
    )));
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::Rest { method: WriteMethod::Delete, path, .. }
        if path == "/repos/acme/app/issues/1/labels/priority%3A%20p1"
    )));

    let q_res = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::AppendQuestion {
                issue: 1,
                target: AppendQuestionTarget::Founder {
                    basis: AuthorityBasis::Founder,
                },
                body: "Should we use A or B?".into(),
                expect_revision: None,
                add_label: Some("needs: decision".into()),
                remove_label: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(q_res.action, IssueWriteAction::Appended);
    writer.assert_stored(&core.store, "acme/app", 1).await;
    assert_eq!(q_res.remaining, vec!["Q1".to_owned()]);
    let steps = q_res.steps.unwrap();
    assert_eq!(steps.body, IssueWriteBodyStep::Written);
    assert_eq!(steps.gate, IssueWriteGateStep::Added);

    let legacy_body = format!(
        "{}\n### Decision needed, 2026-12-01\nLegacy question?\n",
        sample_body()
    );
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 3),
        ("Task", &["area: core", "priority: p1"]),
        &legacy_body,
    )
    .await;
    let mig = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::MigrateQuestion {
                issue: 3,
                heading: "### Decision needed, 2026-12-01".into(),
                question: "Q1".into(),
                owner: QuestionOwner::Coordinator,
                expect_revision: None,
                add_label: None,
                remove_label: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(mig.action, IssueWriteAction::Appended);
    writer.assert_stored(&core.store, "acme/app", 3).await;
    assert_eq!(
        mig.heading.as_deref(),
        Some("### Decision needed, 2026-12-01 (Q1; coordinator)")
    );

    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 10,
            issue: 2,
            state: "merged",
            ..PullSeed::default()
        },
    )
    .await;
    let closed = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Close {
                issue: 2,
                close_mode: IssueCloseMode::MergedPr { merged_pr: 10 },
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(closed.action, IssueWriteAction::Closed);
    writer.assert_stored(&core.store, "acme/app", 2).await;

    let already_mismatch = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Close {
                issue: 2,
                close_mode: IssueCloseMode::NotPlanned {
                    decision: "2026-12-12".into(),
                    basis: AuthorityBasis::Founder,
                },
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(already_mismatch.action, IssueWriteAction::Refused);

    let dated_body = format!(
        "{}\n### Decision, 2026-12-12 (founder; D1): Close duplicate\nApproved.\n",
        sample_body()
    );
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 5),
        ("Task", &["area: core", "priority: p1"]),
        &dated_body,
    )
    .await;
    missing_github_issue(&writer, 999);
    for (target, expected) in [
        (999, IssueWriteAction::Refused),
        (1, IssueWriteAction::Closed),
        (2, IssueWriteAction::Refused),
        (1, IssueWriteAction::AlreadyClosed),
    ] {
        writer.clear();
        let result = handle_issue_write(
            &core,
            IssueWriteParams {
                repo: "acme/app".into(),
                dry_run: false,
                op: IssueWriteOp::Close {
                    issue: 5,
                    close_mode: IssueCloseMode::Duplicate {
                        duplicate_of: target,
                        decision: "2026-12-12".into(),
                        basis: AuthorityBasis::Founder,
                    },
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(result.action, expected, "target #{target}");
        if target == 999 {
            assert_eq!(result.reasons, ["duplicate target #999 does not exist"]);
            assert_eq!(writer.write_count(), 0);
        }
        if expected == IssueWriteAction::Closed {
            writer.assert_stored(&core.store, "acme/app", 5).await;
            assert!(writer.calls().iter().any(|c| matches!(
                c,
                RecordedCall::GraphqlMutation { query, variables }
                if query.contains("closeIssue")
                    && variables.get("duplicateIssueId") == Some(&json!("I_acme/app#1"))
            )));
            assert!(!writer.calls().iter().any(|c| matches!(
                c,
                RecordedCall::Rest { body: Some(b), .. } if b.get("duplicate_of").is_some()
            )));
        }
    }
    writer.clear_faults();

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 4),
        ("Task", &["area: core", "priority: p1", "needs: human"]),
        &dated_body,
    )
    .await;
    let reclass_denied = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::ReclassifyAgent {
                issue: 4,
                decision: "2026-12-12".into(),
                basis: AuthorityBasis::Action {
                    action: AuthorityAction::IssueReclassification,
                },
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(reclass_denied.action, IssueWriteAction::Refused);

    let reclass_ok = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::ReclassifyAgent {
                issue: 4,
                decision: "2026-12-12".into(),
                basis: AuthorityBasis::Founder,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(reclass_ok.action, IssueWriteAction::Reclassified);
    writer.assert_stored(&core.store, "acme/app", 4).await;

    let dir2 = TempDir::new().unwrap();
    let core_no_writer = make_core(&dir2, Arc::clone(&clock), None);
    seed_repo(&core_no_writer, "acme/app", Some(BASE_CONFIG_YAML)).await;
    seed_issue(
        &core_no_writer,
        None,
        ("acme/app", 1),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let no_writer_err = handle_issue_write(
        &core_no_writer,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 1,
                body: None,
                expect_revision: None,
                add_label: Some("needs: decision".into()),
                remove_label: None,
                set_labels: vec![],
                issue_type: None,
                milestone: None,
                add_blocked_by: None,
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await;
    assert!(matches!(
        no_writer_err,
        Err(ForemandError::InvalidConfig { .. })
    ));
}

#[tokio::test]
async fn issue_writes_keep_what_changed_on_github_during_the_command() {
    let dir = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(50));
    let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(&core, Some(&writer), (repo, 9), ("Task", &[]), "Original").await;
    let body = format!(
        "{}\n### Decision, 2026-12-12 (founder; D1): Close it\nApproved.\n",
        sample_body()
    );
    let edit = |issue, issue_type: Option<&str>, set_labels| IssueWriteOp::Edit {
        issue,
        body: None,
        expect_revision: None,
        add_label: None,
        remove_label: None,
        set_labels,
        issue_type: issue_type.map(Into::into),
        milestone: None,
        add_blocked_by: None,
        remove_blocked_by: None,
        add_sub_issue: None,
        parent: None,
        gap_kind: None,
        leaked_stage: None,
    };
    let close = |issue, close_mode| IssueWriteOp::Close { issue, close_mode };
    let decision = || "2026-12-12".to_owned();
    let basis = AuthorityBasis::Founder;
    for (number, op, action) in [
        (1, edit(1, Some("Bug"), vec![]), IssueWriteAction::Edited),
        (
            2,
            edit(2, None, vec!["priority: p0".into()]),
            IssueWriteAction::Edited,
        ),
        (
            3,
            close(
                3,
                IssueCloseMode::NotPlanned {
                    decision: decision(),
                    basis,
                },
            ),
            IssueWriteAction::Closed,
        ),
        (
            4,
            close(
                4,
                IssueCloseMode::Duplicate {
                    duplicate_of: 9,
                    decision: decision(),
                    basis,
                },
            ),
            IssueWriteAction::Closed,
        ),
    ] {
        let labels = vec!["area: core".into(), "priority: p1".into()];
        let unknown_to_foremand = MockIssue::new("Before", &body, Some("Task"), Some("v1"), labels);
        writer.seed_issue(repo, number, unknown_to_foremand);
        writer.override_response(Arc::new(move |state, _, call| {
            use RecordedCall::{GraphqlMutation, Rest};
            if matches!(call, Rest { .. } | GraphqlMutation { .. }) {
                let issue = state.issues.get_mut(&format!("I_acme/app#{number}"));
                issue.unwrap().node["title"] = json!("Renamed meanwhile");
            }
            None
        }));
        let written = handle_issue_write(
            &core,
            IssueWriteParams {
                repo: repo.into(),
                dry_run: false,
                op,
            },
        )
        .await
        .unwrap();
        assert_eq!(written.action, action, "{written:?}");
        let stored = core.store.get_issue(repo, number).await.unwrap().unwrap();
        assert_eq!(stored.title, "Renamed meanwhile", "#{number}");
        writer.assert_stored(&core.store, repo, number).await;
    }
}

const DECIDED_AT: i64 = 1_800_000_010;

fn unanswered_body() -> String {
    format!(
        "{}\n### Decision needed, 2026-12-12 (Q1; coordinator)\nPick X or Y?\n",
        sample_body()
    )
}

async fn answer_question(
    core: &DaemonCore,
    writer: &MockTrackerClient,
    issue: u64,
    labels: &[&str],
) -> DecideStep {
    let body = unanswered_body();
    seed_issue(
        core,
        Some(writer),
        ("acme/app", issue),
        ("Task", labels),
        &body,
    )
    .await;
    let decided = handle_decide(
        core,
        DecideParams {
            repo: "acme/app".into(),
            issue,
            question: "Q1".into(),
            summary: "Pick X".into(),
            body: "X is safer.".into(),
            basis: AuthorityBasis::Founder,
            expect_revision: Some(sha256_hex(body.as_bytes())),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    (decided.status, decided.steps.body, decided.steps.gate)
}

type DecideStep = (DecideStatus, DecideBodyStep, DecideGateStep);

#[tokio::test]
async fn a_gate_added_while_the_decision_is_written_is_still_removed() {
    let dir = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(50));
    let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    writer.change_issue_after_patch("acme/app", 1, |node| {
        node["title"] = json!("Renamed meanwhile");
        let labels = node["labels"]["nodes"].as_array_mut().unwrap();
        labels.push(json!({ "name": "needs: decision" }));
        let patched_at = parse_rfc3339_to_unix(node["updatedAt"].as_str().unwrap()).unwrap();
        node["updatedAt"] = json!(format_rfc3339_utc(patched_at + 1));
    });
    let steps = answer_question(&core, &writer, 1, &["area: core", "priority: p1"]).await;
    assert_eq!(
        steps,
        (
            DecideStatus::Answered,
            DecideBodyStep::Written,
            DecideGateStep::Removed
        )
    );
    let stored = core.store.get_issue("acme/app", 1).await.unwrap().unwrap();
    assert_eq!(stored.title, "Renamed meanwhile");
    assert_eq!(stored.labels, ["area: core", "priority: p1"]);
}

#[tokio::test]
async fn a_gate_step_succeeds_only_if_the_stored_issue_shows_it() {
    let labels = ["area: core", "priority: p1", "needs: decision"];
    let repo = "acme/app";
    for (case, comparison_fails) in [("gate is back", false), ("comparison fails", true)] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(50));
        let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
        seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;

        writer.state().issue_write_time = Some(format_rfc3339_utc(DECIDED_AT));
        let (github, store) = (Arc::downgrade(&writer), core.store.clone());
        let interrupted = Mutex::new(false);
        writer.delay_answers(move |call| {
            let github = github.upgrade().unwrap();
            let removed = |call: &RecordedCall| {
                matches!(
                    call,
                    RecordedCall::Rest {
                        method: WriteMethod::Delete,
                        ..
                    }
                )
            };
            if !call.reads_issue() || !github.calls().iter().any(removed) {
                return None;
            }
            if std::mem::replace(&mut *interrupted.lock().unwrap(), true) {
                return None;
            }
            if comparison_fails {
                github.fail_when(RecordedCall::reads_issue);
            }
            let mut state = github.state();
            let node = &mut state.issues.get_mut("I_acme/app#1").unwrap().node;
            let gates = node["labels"]["nodes"].as_array_mut().unwrap();
            gates.push(json!({ "name": "needs: decision" }));
            let store = store.clone();
            Some(Box::pin(async move {
                let repeated = store.get_issue(repo, 1).await.unwrap().unwrap();
                assert_eq!(repeated.updated_at, DECIDED_AT);
                store.store_issue_versions(vec![repeated]).await.unwrap();
            }))
        });
        let steps = answer_question(&core, &writer, 1, &labels).await;
        let partial = (
            DecideStatus::Partial,
            DecideBodyStep::Written,
            DecideGateStep::Failed,
        );
        assert_eq!(steps, partial, "{case}");
        let stored = core.store.get_issue(repo, 1).await.unwrap().unwrap();
        assert_eq!(stored.labels, labels, "{case}");
    }
}

fn is_write(call: &RecordedCall, wanted: WriteMethod, suffix: &str) -> bool {
    matches!(call, RecordedCall::Rest { method, path, .. }
        if *method == wanted && path.ends_with(suffix))
}

#[tokio::test]
async fn an_answer_overwritten_on_github_never_counts_as_a_cleared_gate() {
    let labels = ["area: core", "priority: p1", "needs: decision"];
    let repo = "acme/app";
    for (case, overwritten_after, expected) in [
        (
            "before the versions are compared",
            WriteMethod::Patch,
            (
                DecideStatus::Failed,
                DecideBodyStep::Failed,
                DecideGateStep::Kept,
            ),
        ),
        (
            "while the gate is removed",
            WriteMethod::Delete,
            (
                DecideStatus::Partial,
                DecideBodyStep::Written,
                DecideGateStep::Failed,
            ),
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(50));
        let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
        seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
        writer.state().issue_write_time = Some(format_rfc3339_utc(DECIDED_AT));

        let (github, store) = (Arc::downgrade(&writer), core.store.clone());
        writer.delay_answers(move |call| {
            let github = github.upgrade().unwrap();
            let done = |method| {
                let calls = github.calls();
                calls.iter().any(|call| {
                    matches!(call, RecordedCall::Rest { method: done, .. } if *done == method)
                })
            };
            let before_comparison = overwritten_after == WriteMethod::Patch;
            if !done(overwritten_after) || (before_comparison && !call.reads_issue()) {
                return None;
            }
            let mut state = github.state();
            let node = &mut state.issues.get_mut("I_acme/app#1").unwrap().node;
            node["body"] = json!(unanswered_body());
            let store = store.clone();
            before_comparison.then(|| -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    let mut from_webhook = store.get_issue(repo, 1).await.unwrap().unwrap();
                    from_webhook.updated_at = DECIDED_AT;
                    from_webhook.body = unanswered_body();
                    store
                        .store_issue_versions(vec![from_webhook])
                        .await
                        .unwrap();
                })
            })
        });
        let steps = answer_question(&core, &writer, 1, &labels).await;
        assert_eq!(steps, expected, "{case}");
        let stored = core.store.get_issue(repo, 1).await.unwrap().unwrap();
        assert_eq!(stored.body, unanswered_body(), "{case}");
        writer.assert_stored(&core.store, repo, 1).await;
        if overwritten_after == WriteMethod::Patch {
            let calls = writer.calls();
            let removals = calls
                .iter()
                .filter(|call| is_write(call, WriteMethod::Delete, ""));
            assert_eq!(removals.count(), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_gate_stays_once_the_body_that_cleared_it_was_overwritten() {
    let repo = "acme/app";
    let edit = |issue_type: Option<&str>, set_labels| IssueWriteOp::Edit {
        issue: 1,
        body: None,
        expect_revision: None,
        add_label: None,
        remove_label: Some("needs: decision".into()),
        set_labels,
        issue_type: issue_type.map(Into::into),
        milestone: None,
        add_blocked_by: None,
        remove_blocked_by: None,
        add_sub_issue: None,
        parent: None,
        gap_kind: None,
        leaked_stage: None,
    };
    let reclassify = IssueWriteOp::ReclassifyAgent {
        issue: 1,
        decision: "2026-12-12".into(),
        basis: AuthorityBasis::Founder,
    };
    for (case, op, gate, overwritten_after, removals) in [
        (
            "after adding a label",
            edit(None, vec!["priority: p0".into()]),
            "needs: decision",
            WriteMethod::Post,
            0,
        ),
        (
            "after setting the type",
            edit(Some("Bug"), vec![]),
            "needs: decision",
            WriteMethod::Patch,
            0,
        ),
        (
            "while the human gate is removed",
            reclassify,
            "needs: human",
            WriteMethod::Delete,
            1,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(50));
        let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
        seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
        let body = format!(
            "{}\n### Decision, 2026-12-12 (founder; D1): Agent work\nApproved.\n",
            sample_body()
        );
        let labels = ["area: core", "priority: p1", gate];
        seed_issue(&core, Some(&writer), (repo, 1), ("Task", &labels), &body).await;
        writer.override_response(Arc::new(move |state, _, call| {
            let overwrites = state.issues["I_acme/app#1"].node["body"] != json!(unanswered_body());
            let (RecordedCall::Rest { method, .. }, true) = (call, overwrites) else {
                return None;
            };
            if *method == overwritten_after {
                let issue = state.issues.get_mut("I_acme/app#1").unwrap();
                issue.node["body"] = json!(unanswered_body());
            }
            None
        }));
        let written = handle_issue_write(
            &core,
            IssueWriteParams {
                repo: repo.into(),
                dry_run: false,
                op,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            written.action,
            IssueWriteAction::Failed,
            "{case}: {written:?}"
        );
        assert!(
            written.reasons[0].starts_with("concurrent-edit"),
            "{case}: {written:?}"
        );
        let calls = writer.calls();
        let sent = calls
            .iter()
            .filter(|call| is_write(call, WriteMethod::Delete, ""));
        assert_eq!(sent.count(), removals, "{case}");
        let stored = core.store.get_issue(repo, 1).await.unwrap().unwrap();
        assert_eq!(stored.body, unanswered_body(), "{case}");
        writer.assert_stored(&core.store, repo, 1).await;
    }
}

#[tokio::test]
async fn issue_writes_undone_on_github_are_not_reported_as_done() {
    let dir = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(50));
    writer.state().milestones = vec![(7, "v1".into()), (8, "v2".into())];
    let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(&core, Some(&writer), (repo, 9), ("Task", &[]), "Original").await;
    seed_pull(
        &core,
        Some(&writer),
        repo,
        PullSeed {
            number: 10,
            issue: 1,
            state: "merged",
            ..PullSeed::default()
        },
    )
    .await;
    let body = format!(
        "{}\n### Decision, 2026-12-12 (founder; D1): Close it\nApproved.\n",
        sample_body()
    );
    let edit = |issue, issue_type: Option<&str>, milestone: Option<&str>| IssueWriteOp::Edit {
        issue,
        body: None,
        expect_revision: None,
        add_label: None,
        remove_label: None,
        set_labels: vec![],
        issue_type: issue_type.map(Into::into),
        milestone: milestone.map(Into::into),
        add_blocked_by: None,
        remove_blocked_by: None,
        add_sub_issue: None,
        parent: None,
        gap_kind: None,
        leaked_stage: None,
    };
    let merged = IssueCloseMode::MergedPr { merged_pr: 10 };
    let duplicate = IssueCloseMode::Duplicate {
        duplicate_of: 9,
        decision: "2026-12-12".into(),
        basis: AuthorityBasis::Founder,
    };
    for (number, op) in [
        (
            1,
            IssueWriteOp::Close {
                issue: 1,
                close_mode: merged,
            },
        ),
        (
            2,
            IssueWriteOp::Close {
                issue: 2,
                close_mode: duplicate,
            },
        ),
        (3, edit(3, Some("Bug"), None)),
        (4, edit(4, None, Some("v2"))),
    ] {
        let labels: &[&str] = &["area: core", "priority: p1"];
        seed_issue(
            &core,
            Some(&writer),
            (repo, number),
            ("Task", labels),
            &body,
        )
        .await;
        writer.state().issue_write_time = Some(format_rfc3339_utc(DECIDED_AT));
        let (github, store) = (Arc::downgrade(&writer), core.store.clone());
        writer.delay_answers(move |call| {
            use RecordedCall::{GraphqlMutation, Rest};
            if !matches!(call, Rest { .. } | GraphqlMutation { .. }) {
                return None;
            }
            let github = github.upgrade().unwrap();
            let mut state = github.state();
            let issue = state.issues.get_mut(&format!("I_acme/app#{number}"));
            let node = &mut issue.unwrap().node;
            node["state"] = json!("OPEN");
            node["issueType"] = json!({ "name": "Task" });
            node["milestone"] = json!({ "title": "v1" });
            let store = store.clone();
            Some(Box::pin(async move {
                let mut from_webhook = store.get_issue(repo, number).await.unwrap().unwrap();
                from_webhook.updated_at = DECIDED_AT;
                store
                    .store_issue_versions(vec![from_webhook])
                    .await
                    .unwrap();
            }))
        });
        let written = handle_issue_write(
            &core,
            IssueWriteParams {
                repo: repo.into(),
                dry_run: false,
                op,
            },
        )
        .await
        .unwrap();
        assert_eq!(written.action, IssueWriteAction::Failed, "{written:?}");
        assert_eq!(written.reasons.len(), 1, "{written:?}");
        writer.assert_stored(&core.store, repo, number).await;
        writer.clear_faults();
    }
}

#[tokio::test]
async fn a_new_issue_keeps_the_version_a_webhook_brought_first() {
    let dir = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(50));
    let core = make_core(&dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    writer.state().issue_write_time = Some(format_rfc3339_utc(DECIDED_AT));
    let from_webhook = IssueRecord {
        repo: "acme/app".into(),
        number: 50,
        state: "open".into(),
        title: "New Task".into(),
        body: sample_body(),
        labels: vec!["area: core".into()],
        milestone: Some("v1".into()),
        issue_type: Some("Task".into()),
        foreman_block_json: None,
        updated_at: DECIDED_AT,
    };
    let (store, webhook) = (core.store.clone(), from_webhook.clone());
    writer.delay_answers(move |call| {
        let (store, webhook) = (store.clone(), webhook.clone());
        matches!(call, RecordedCall::Rest { .. }).then(|| -> BoxFuture<'static, ()> {
            Box::pin(async move {
                store.store_issue_versions(vec![webhook]).await.unwrap();
            })
        })
    });
    let created = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Create {
                basis: FilingBasis::Blocking,
                title: "New Task".into(),
                issue_type: "Task".into(),
                labels: vec!["area: core".into(), "priority: p1".into()],
                milestone: Some("v1".into()),
                linkage: IssueLinkage::None,
                parent: None,
                remediation_for: None,
                gap_kind: None,
                leaked_stage: None,
                body: sample_body(),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(created.issue, Some(50), "{created:?}");
    assert_eq!(created.action, IssueWriteAction::Created);
    let stored = core.store.get_issue("acme/app", 50).await.unwrap();
    assert_eq!(stored, Some(from_webhook));
}

#[tokio::test]
async fn live_issue_shape_takes_precedence_over_cached_sub_issues() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let writer = Arc::new(MockTrackerClient::new(100));
    let core = make_core(&dir, clock, Some(Arc::clone(&writer)));
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(
        &core,
        Some(&writer),
        (repo, 5),
        ("Task", &[]),
        &sample_body(),
    )
    .await;
    let mut child = core.store.get_issue(repo, 5).await.unwrap().unwrap();
    child.state = "closed".into();
    core.store.upsert_issue(child).await.unwrap();

    let dated = format!(
        "{}\n### Decision, 2026-12-12 (founder; D1): Approved\n\n\
         ## Closure review\nReviewed 2026-12-12.\nNo gaps found.\n",
        sample_body()
    );
    for (issue, kind, op, expected) in [
        (
            2,
            "Epic",
            IssueWriteOp::Close {
                issue: 2,
                close_mode: IssueCloseMode::CompletedEpic,
            },
            IssueWriteAction::Refused,
        ),
        (
            3,
            "Task",
            IssueWriteOp::ReclassifyAgent {
                issue: 3,
                decision: "2026-12-12".into(),
                basis: AuthorityBasis::Founder,
            },
            IssueWriteAction::Reclassified,
        ),
    ] {
        seed_issue(
            &core,
            Some(&writer),
            (repo, issue),
            (
                kind,
                if kind == "Epic" {
                    &[]
                } else {
                    &["needs: human"]
                },
            ),
            &dated,
        )
        .await;
        core.store
            .upsert_issue_relation(
                repo,
                IssueRelation {
                    parent_or_blocked: issue,
                    child_or_blocker: 5,
                    kind: IssueRelationKind::SubIssue,
                },
            )
            .await
            .unwrap();
        writer.clear();
        let out = handle_issue_write(
            &core,
            IssueWriteParams {
                repo: repo.into(),
                dry_run: false,
                op,
            },
        )
        .await
        .unwrap();
        assert_eq!(out.action, expected, "#{}: {:?}", issue, out.reasons);
        assert_eq!(
            writer.write_count() > 0,
            expected == IssueWriteAction::Reclassified
        );
    }
}

async fn write_op(core: &DaemonCore, dry_run: bool, op: IssueWriteOp) -> IssueWriteResult {
    let params = IssueWriteParams {
        repo: "acme/app".into(),
        dry_run,
        op,
    };
    handle_issue_write(core, params).await.unwrap()
}

async fn seed_tracker(
    dir: &TempDir,
    issues: &[(u64, &str, &str)],
) -> (Arc<MockTrackerClient>, Arc<DaemonCore>) {
    let writer = Arc::new(MockTrackerClient::new(50));
    let core = make_core(dir, TestClock::arc(1_800_000_000), Some(writer.clone()));
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    for &(number, kind, body) in issues {
        let issue = ("acme/app", number);
        seed_issue(&core, Some(&writer), issue, (kind, &[]), body).await;
    }
    (writer, core)
}

async fn edit_reviewed(core: &DaemonCore, field: &str, value: serde_json::Value) {
    let op = json!({ "mode": "edit", "issue": 2, field: value });
    let out = write_op(core, false, serde_json::from_value(op).unwrap()).await;
    assert_eq!(out.action, IssueWriteAction::Edited);
}

async fn close_seeded_issue(
    core: &DaemonCore,
    writer: &MockTrackerClient,
    number: u64,
    reason: &str,
) {
    let id = format!("I_acme/app#{number}");
    let reason = (!reason.is_empty()).then_some(reason);
    {
        let mut state = writer.state();
        let issue = state.issues.get_mut(&id).unwrap();
        issue.node["state"] = json!("CLOSED");
        issue.node["stateReason"] = json!(reason);
    }
    let stored = core.store.get_issue("acme/app", number).await.unwrap();
    let mut issue = stored.unwrap();
    issue.state = "closed".into();
    core.store.upsert_issue(issue).await.unwrap();
}

#[tokio::test]
async fn completed_epic_requires_completed_direct_product_sub_issues() {
    use IssueWriteAction::{AlreadyClosed, Closed, Refused};
    for (resolution, reason, epic_closed, dry_run, expected) in [
        ("#6", "COMPLETED", false, false, Closed),
        ("#6", "NOT_PLANNED", false, false, Refused),
        ("#6", "DUPLICATE", false, false, Refused),
        ("#6", "", false, false, Refused),
        ("#7", "COMPLETED", false, false, Refused),
        ("#7", "COMPLETED", false, true, Refused),
        ("#6", "NOT_PLANNED", false, true, Closed),
        ("#7", "COMPLETED", true, false, AlreadyClosed),
        ("#7", "COMPLETED", true, true, AlreadyClosed),
        ("accepted D1", "NOT_PLANNED", false, false, Closed),
    ] {
        let dir = TempDir::new().unwrap();
        let body = sample_body();
        let epic = format!(
            "{body}\n### Decision, 2026-12-12 (founder; D1): Accepted\nShip without it.\n\n\
             ## Closure review\nReviewed 2026-12-12.\n- product: gap. Resolved: {resolution}\n"
        );
        let issues = [
            (2, "Epic", epic.as_str()),
            (6, "Task", &body),
            (7, "Task", &body),
        ];
        let (writer, core) = seed_tracker(&dir, &issues).await;
        edit_reviewed(&core, "add_sub_issue", json!(6)).await;
        close_seeded_issue(&core, &writer, 6, reason).await;
        close_seeded_issue(&core, &writer, 7, "COMPLETED").await;
        if epic_closed {
            close_seeded_issue(&core, &writer, 2, "COMPLETED").await;
        }
        let close = IssueWriteOp::Close {
            issue: 2,
            close_mode: IssueCloseMode::CompletedEpic,
        };
        let out = write_op(&core, dry_run, close).await;
        let case = format!("{resolution} {reason} {epic_closed} {dry_run}");
        assert_eq!(out.action, expected, "{case}");
        assert_eq!(out.reasons.len() == 1, expected == Refused, "{case}");
        let recorded = usize::from(expected == Closed && !dry_run);
        assert_eq!(closure_reviews(&core).await.len(), recorded, "{case}");
    }
}

async fn closure_reviews(core: &DaemonCore) -> Vec<ClosureReviewSummary> {
    let listed = core
        .store
        .list_closure_reviews((None, None), i64::MAX, None, 100);
    listed.await.unwrap()
}

async fn closure_followups(core: &DaemonCore) -> Vec<(u64, u64, ClosureFollowupResolution)> {
    let listed = core
        .store
        .list_closure_followups((None, None), i64::MAX, None, 100);
    let rows = listed.await.unwrap().into_iter();
    rows.map(|row| (row.source_issue, row.followup_issue, row.resolution))
        .collect()
}

fn json_op(op: serde_json::Value) -> IssueWriteOp {
    serde_json::from_value(op).unwrap()
}

#[tokio::test]
async fn closing_an_epic_records_its_closure_review() {
    for (rfc, items, gaps, production) in [
        ("", "No gaps found.", 0, 0),
        (
            "docs/rfcs/plan.md",
            "- product: a. Resolved: #6\n- product: b. Resolved: #7\n- production: c. Resolved: observed 2026-12-12 logs\n- foreman: d",
            2,
            1,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let body = sample_body();
        let epic = format!("{body}\n{rfc}\n\n## Closure review\nReviewed 2026-12-12.\n{items}\n");
        let issues = [
            (2, "Epic", epic.as_str()),
            (6, "Task", &body),
            (7, "Task", &body),
        ];
        let (writer, core) = seed_tracker(&dir, &issues).await;
        for child in [6, 7] {
            edit_reviewed(&core, "add_sub_issue", json!(child)).await;
            close_seeded_issue(&core, &writer, child, "COMPLETED").await;
        }
        assert!(closure_followups(&core).await.is_empty());
        let close = IssueWriteOp::Close {
            issue: 2,
            close_mode: IssueCloseMode::CompletedEpic,
        };
        let out = write_op(&core, false, close).await;
        assert_eq!(out.action, IssueWriteAction::Closed, "{:?}", out.reasons);
        let reviews = closure_reviews(&core).await;
        let [review] = reviews.as_slice() else {
            panic!("{reviews:?}");
        };
        assert_eq!(
            (review.source_issue, review.source_kind),
            (2, ClosureSourceKind::Epic)
        );
        assert_eq!(
            (review.reviewed_leaves, review.has_rfc),
            (2, !rfc.is_empty())
        );
        assert_eq!(
            (review.product_gaps, review.production_items),
            (gaps, production)
        );
    }
}

#[tokio::test]
async fn a_goal_closure_review_is_recorded_once_on_its_carrier() {
    use IssueWriteAction::{AlreadyRecorded, Appended};
    let review = "goal closure review";
    for (epic, text, gaps, production) in [
        ("Goal", "Covers: #2, #3.\nNo gaps found.", 0, 0),
        (
            "See docs/rfcs/plan.md",
            "Covers: #2, #3.\n- product: a. Resolved: #9\n- production: b. Resolved: #8",
            1,
            1,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let body = format!("{}\n## Notes\n- product: not a gap\n", sample_body());
        let issues = [
            (2, "Task", body.as_str()),
            (3, "Task", &body),
            (4, "Epic", epic),
        ];
        let (_, core) = seed_tracker(&dir, &issues).await;
        let child = json!({ "mode": "edit", "issue": 4, "add_sub_issue": 2 });
        write_op(&core, false, json_op(child)).await;
        for (issue, summary, text, dry_run, action, recorded) in [
            (2, review, text, true, Appended, 0),
            (2, "another choice", text, false, Appended, 0),
            (2, review, "Covers: #2, #3.", false, Appended, 0),
            (2, review, "Covers: #3.\nNo gaps found.", false, Appended, 0),
            (2, review, "Covers: #2.\n- product: a", false, Appended, 0),
            (2, review, "Covers: #2.\n- other: a", false, Appended, 0),
            (2, review, text, false, Appended, 1),
            (2, review, text, false, AlreadyRecorded, 1),
            (3, review, "See #2.", false, Appended, 1),
        ] {
            let op = json!({
                "mode": "append-decision", "issue": issue, "by": "coordinator",
                "summary": summary, "body": text,
            });
            let out = write_op(&core, dry_run, json_op(op)).await;
            assert_eq!(out.action, action, "{:?}", out.reasons);
            assert_eq!(
                closure_reviews(&core).await.len(),
                recorded,
                "{summary}: {text}"
            );
        }
        let review = &closure_reviews(&core).await[0];
        assert_eq!(
            (review.source_issue, review.source_kind),
            (2, ClosureSourceKind::Goal)
        );
        assert_eq!(
            (review.reviewed_leaves, review.has_rfc),
            (2, epic != "Goal")
        );
        assert_eq!(
            (review.product_gaps, review.production_items),
            (gaps, production)
        );
    }
}

#[tokio::test]
async fn attributed_followups_are_recorded_once_per_source() {
    use ClosureFollowupResolution::{Created, Reused};
    let dir = TempDir::new().unwrap();
    let body = sample_body();
    let issues = [(2, "Epic", body.as_str()), (6, "Task", &body)];
    let (writer, core) = seed_tracker(&dir, &issues).await;
    let op = |fields: serde_json::Value, attribution: serde_json::Value| {
        let mut op = fields;
        let attribution = attribution.as_object().unwrap().clone();
        op.as_object_mut().unwrap().extend(attribution);
        json_op(op)
    };
    let both = || json!({ "gap_kind": "impl_escape", "leaked_stage": "pair_reviewer" });
    let create = |title: &str, carrier: Option<u64>| {
        json!({
            "mode": "create", "basis": "blocking", "title": title, "issue_type": "Task",
            "labels": ["area: core", "priority: p1"], "remediation_for": carrier, "body": body,
        })
    };
    let edit =
        |field: &str, value: serde_json::Value| json!({ "mode": "edit", "issue": 2, field: value });
    for (fields, attribution) in [
        (create("Gap", Some(2)), json!({ "gap_kind": "hygiene" })),
        (create("Gap", Some(2)), json!({ "leaked_stage": "refiner" })),
        (create("Gap", None), both()),
        (
            edit("add_sub_issue", json!(6)),
            json!({ "gap_kind": "hygiene" }),
        ),
        (edit("add_label", json!("needs: decision")), both()),
    ] {
        let refused = write_op(&core, false, op(fields, attribution)).await;
        assert_eq!(refused.action, IssueWriteAction::Refused);
        assert_eq!(refused.reasons.len(), 1, "{:?}", refused.reasons);
    }
    assert_eq!(writer.write_count(), 0);

    let attach = || op(edit("add_sub_issue", json!(6)), both());
    write_op(&core, true, op(create("Gap", Some(2)), both())).await;
    write_op(&core, true, attach()).await;
    write_op(&core, false, op(create("Other", Some(2)), json!({}))).await;
    assert!(closure_followups(&core).await.is_empty());

    let mut expected = vec![(2, 51, Created)];
    for _ in 0..2 {
        write_op(&core, false, op(create("Gap", Some(2)), both())).await;
        assert_eq!(closure_followups(&core).await, expected);
    }
    write_op(&core, true, op(create("Other", Some(2)), both())).await;
    assert_eq!(closure_followups(&core).await, expected);
    write_op(&core, false, op(create("Other", Some(2)), both())).await;
    expected.push((2, 50, Reused));
    assert_eq!(closure_followups(&core).await, expected);
    for _ in 0..2 {
        assert_eq!(
            write_op(&core, false, attach()).await.action,
            IssueWriteAction::Edited
        );
    }
    expected.push((2, 6, Reused));
    assert_eq!(closure_followups(&core).await, expected);
}

#[tokio::test]
async fn closure_remediation_stamps_the_carrier_and_refuses_a_second_round() {
    use IssueWriteAction::{Created, Refused};
    let gap = |title: &str, basis, carrier: Option<u64>, body: &str| IssueWriteOp::Create {
        basis,
        title: title.into(),
        issue_type: "Task".into(),
        labels: vec!["area: core".into(), "priority: p1".into()],
        milestone: None,
        linkage: IssueLinkage::None,
        parent: None,
        remediation_for: carrier,
        gap_kind: None,
        leaked_stage: None,
        body: body.into(),
    };
    let plain = sample_body();
    let stamped = format!("<!-- foreman-closure-remediation: carrier=#2 -->\n\n{plain}");
    let blocking = FilingBasis::Blocking;
    for (kind, review) in [
        ("Epic", "## Closure review\nReviewed 2026-12-12."),
        (
            "Task",
            "### Decision, 2026-12-12 (coordinator; D1): goal closure review\nCovers: #2, #3.",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let sibling = format!(
            "{plain}\n### Decision, 2026-12-12 (coordinator; D1): goal closure review\nSee #2.\n"
        );
        let issues = [(2, kind, plain.as_str()), (3, "Task", &sibling)];
        let (writer, core) = seed_tracker(&dir, &issues).await;

        let first = gap("Gap A", blocking, Some(2), &plain);
        let out = write_op(&core, false, first.clone()).await;
        assert_eq!((out.action, out.issue), (Created, Some(50)));
        let stored = core.store.get_issue("acme/app", 50).await.unwrap().unwrap();
        assert_eq!(stored.body, stamped);
        let out = write_op(&core, false, first).await;
        assert_eq!((out.action, out.issue), (Refused, Some(50)));

        let reviewed = format!("{plain}\n{review}\n- product: gap A. Resolved: #50\n");
        edit_reviewed(&core, "body", json!(reviewed)).await;
        let out = write_op(&core, false, gap("B", blocking, Some(2), &stamped)).await;
        assert_eq!((out.action, out.issue), (Created, Some(51)));
        let stored = core.store.get_issue("acme/app", 51).await.unwrap().unwrap();
        assert_eq!(stored.body, stamped);

        close_seeded_issue(&core, &writer, 50, "COMPLETED").await;
        writer.clear();
        for (carrier, body, reason) in [
            (
                Some(2),
                &plain,
                "closure remediation round already completed for #2",
            ),
            (Some(3), &plain, "#3 points to"),
            (Some(51), &plain, "#51 is itself"),
            (Some(99), &plain, "remediation carrier #99 is not found"),
            (Some(3), &stamped, "body marker does not match"),
            (None, &stamped, "body marker does not match"),
        ] {
            for dry_run in [true, false] {
                let op = gap("Gap C", blocking, carrier, body);
                let refused = write_op(&core, dry_run, op).await;
                assert_eq!(refused.action, Refused, "{kind} {carrier:?}");
                assert!(refused.reasons[0].starts_with(reason), "{reason}");
            }
        }
        assert_eq!(writer.write_count(), 0);
        let founder = gap("C", FilingBasis::FounderRequest, Some(2), &plain);
        assert_eq!(write_op(&core, false, founder).await.action, Created);
    }
}

#[tokio::test]
async fn failed_retirement_preserves_the_port_lease() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let core = make_core(&dir, clock, None);
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    seed_issue(&core, None, (repo, 2), ("Task", &[]), &sample_body()).await;
    let attempt = seed_lane(
        &core,
        (repo, 2),
        LaneState::Running,
        core.clock.now_unix(),
        None,
    )
    .await;
    let lease = PortLeaseRecord {
        slot: 1,
        attempt_id: attempt.clone(),
        port_base: 55000,
        port_count: 16,
        leased_at: format_rfc3339_utc(core.clock.now_unix()),
    };
    core.store.upsert_port_lease(lease.clone()).await.unwrap();
    core.store
        .write_tx(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER reject_retirement BEFORE UPDATE OF state ON lanes
             WHEN NEW.state = 'retired'
             BEGIN SELECT RAISE(ABORT, 'reject retirement'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let request = || RetireParams {
        repo: repo.into(),
        issue: 2,
        basis: AuthorityBasis::Founder,
        dry_run: false,
    };
    let result = handle_retire(&core, None, request()).await;
    assert!(matches!(result, Err(ForemandError::Store(_))));
    assert_eq!(
        core.store.get_lane(&attempt).await.unwrap().unwrap().state,
        LaneState::Running
    );
    assert_eq!(core.store.list_port_leases().await.unwrap(), [lease]);
    core.store
        .write_tx(|tx| {
            tx.execute_batch("DROP TRIGGER reject_retirement")?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        handle_retire(&core, None, request()).await.unwrap().action,
        RetireAction::Retired
    );
    assert!(core.store.list_port_leases().await.unwrap().is_empty());
}

#[tokio::test]
async fn hold_keeps_a_fresh_spec_ready_after_the_blocker_closes_and_preserves_existing_staleness() {
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(100));
    let core = make_core(&tmp, TestClock::arc(1_800_000_000), Some(writer.clone()));
    let repo = "acme/app";
    seed_repo(&core, repo, Some(BASE_CONFIG_YAML)).await;
    core.set_relation_completeness(repo, foremand::RelationCompleteness::complete());
    seed_issue(
        &core,
        Some(&writer),
        (repo, 11),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let spec = sample_body();
    let fresh_hash = compute_spec_hash(&spec);
    let stale_hash = compute_spec_hash(&spec.replace("tracker writes", "only tracker reads"));
    for (issue, hash) in [(12, &fresh_hash), (13, &stale_hash)] {
        let body = format!(
            "{spec}\n## Foreman\n~~~yaml\nlane:\n  base: \"abcdef1234567890abcdef1234567890abcdef12\"\n  refreshed_at: 2027-01-15T00:00:00Z\n  touches: [src/{issue}.rs]\n  spec_hash: {hash}\n~~~\n"
        );
        seed_issue(
            &core,
            Some(&writer),
            (repo, issue),
            ("Task", &["area: core", "priority: p1", "spec: ready"]),
            &body,
        )
        .await;
        let result = handle_hold(
            &core,
            HoldParams {
                repo: repo.into(),
                issue,
                until: 11,
                reason: "wait for schema".into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.status, HoldStatus::Held);
        let stored = core.store.get_issue(repo, issue).await.unwrap().unwrap();
        let recorded = valid_foreman_block(&stored.body)
            .unwrap()
            .lane
            .unwrap()
            .spec_hash
            .unwrap();
        let expected = if issue == 12 {
            compute_spec_hash(&stored.body)
        } else {
            stale_hash.clone()
        };
        assert_eq!(recorded, expected);
    }

    let mut blocker = core.store.get_issue(repo, 11).await.unwrap().unwrap();
    blocker.state = "closed".into();
    core.store.upsert_issue(blocker).await.unwrap();
    let plan = core.plan_repo(repo, None, None).await.unwrap().plan;
    assert!(plan.ready.iter().any(|issue| issue.number == 12));
    assert!(plan.refinable.iter().any(|issue| issue.number == 13));
    core.shutdown().await.unwrap();
}

const DISARMED_ALERT_SECS: i64 = 31 * 60;

async fn disarm_for_late_conflict(
    core: &DaemonCore,
    pr: u64,
    blocker: u64,
) -> Result<DisarmResult, ForemandError> {
    let params = DisarmParams {
        repo: "acme/app".into(),
        pr: Some(pr),
        late_conflict: Some(blocker),
        dry_run: false,
    };
    handle_disarm(core, params).await
}

fn disables_auto_merge(call: &RecordedCall) -> bool {
    matches!(call, RecordedCall::GraphqlMutation { query, .. }
        if query.contains("disablePullRequestAutoMerge"))
}

async fn execute_sql(core: &DaemonCore, sql: String) {
    let run = core.store.write_tx(move |tx| {
        tx.execute(&sql, [])?;
        Ok(())
    });
    run.await.unwrap();
}

async fn disarm_alerts(core: &DaemonCore, pr: u64) -> Vec<PrAttentionReason> {
    let computed = core
        .plan_repo("acme/app", None, Some("2026-12-10"))
        .await
        .unwrap();
    let findings = computed.pr_attention.iter().filter(|found| found.pr == pr);
    findings.map(|found| found.reason()).collect()
}

#[tokio::test]
async fn decide_hold_pr_close_pr_ready_rearm_disarm_retire_design_and_intake() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let writer = Arc::new(MockTrackerClient::new(100));
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let core = make_core_with_provenance(
        &dir,
        Arc::clone(&clock),
        Some(Arc::clone(&writer)),
        Arc::clone(&provenance),
    );
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    seed_repo(&core, "acme/other", Some(BASE_CONFIG_YAML)).await;

    let q_body = format!(
        "{}\n### Decision needed, 2026-12-12 (Q1; coordinator)\nPick A or B?\n",
        sample_body()
    );
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 10),
        ("Task", &["area: core", "priority: p1", "needs: decision"]),
        &q_body,
    )
    .await;
    let rev = sha256_hex(q_body.as_bytes());

    let denied = handle_decide(
        &core,
        DecideParams {
            repo: "acme/app".into(),
            issue: 10,
            question: "Q1".into(),
            summary: "Use A".into(),
            body: "Option A is simpler.".into(),
            basis: AuthorityBasis::Action {
                action: AuthorityAction::ImplementationChoice,
            },
            expect_revision: Some(rev.clone()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(denied.status, DecideStatus::Refused);
    assert_eq!(writer.write_count(), 0);

    grant(
        &core,
        "acme/app",
        "g-impl",
        vec![AuthorityAction::ImplementationChoice],
        None,
    )
    .await;
    let allowed = handle_decide(
        &core,
        DecideParams {
            repo: "acme/app".into(),
            issue: 10,
            question: "Q1".into(),
            summary: "Use A".into(),
            body: "Option A is simpler.".into(),
            basis: AuthorityBasis::Action {
                action: AuthorityAction::ImplementationChoice,
            },
            expect_revision: Some(rev),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(allowed.status, DecideStatus::Answered);
    assert_eq!(allowed.steps.body, DecideBodyStep::Written);
    assert_eq!(allowed.steps.gate, DecideGateStep::Removed);

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 11),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    writer.clear();
    for (dry_run, expected) in [
        (true, HoldStatus::Held),
        (false, HoldStatus::Held),
        (false, HoldStatus::AlreadyHeld),
    ] {
        let hold = handle_hold(
            &core,
            HoldParams {
                repo: "acme/app".into(),
                issue: 10,
                until: 11,
                reason: "wait for schema".into(),
                dry_run,
            },
        )
        .await
        .unwrap();
        assert_eq!(hold.status, expected);
        if dry_run {
            assert!(writer.calls().is_empty());
        }
    }

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 12),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let lane12 = seed_lane(
        &core,
        ("acme/app", 12),
        LaneState::Running,
        1_799_999_000,
        None,
    )
    .await;
    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 20,
            issue: 12,
            draft: true,
            ..PullSeed::default()
        },
    )
    .await;

    let not_ready = handle_pr_ready(
        &core,
        PrReadyParams {
            repo: "acme/app".into(),
            pr: 20,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(not_ready.action, PrReadyAction::Refused);

    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 20,
            issue: 12,
            draft: true,
            checks_json: r#"[{"name":"Pair review","state":"SUCCESS","app_id":5678}]"#,
            ..PullSeed::default()
        },
    )
    .await;
    let ready = handle_pr_ready(
        &core,
        PrReadyParams {
            repo: "acme/app".into(),
            pr: 20,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(ready.action, PrReadyAction::Ready);
    let pr20_head = core
        .store
        .get_pull("acme/app", 20)
        .await
        .unwrap()
        .unwrap()
        .head_sha;
    provenance.record("acme/app", 20, &pr20_head, &lane12);

    let rearm = handle_rearm(
        &core,
        RearmParams {
            repo: "acme/app".into(),
            pr: Some(20),
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: false.into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(rearm.exit_code, EXIT_OK);
    assert_eq!(rearm.results[0].action, RearmAction::Armed);
    let armed = core.store.get_lane(&lane12).await.unwrap().unwrap();
    assert_eq!(armed.pr_number, Some(20));

    let _lane11 = seed_lane(
        &core,
        ("acme/app", 11),
        LaneState::Running,
        1_799_998_000,
        None,
    )
    .await;
    let alerting = [
        PrAttentionReason::Disarmed,
        PrAttentionReason::CleanDisarmed,
    ];
    let armed = PullRecord {
        checks_json: r#"[{"name":"Pair review","state":"SUCCESS","app_id":5678}]"#.to_owned(),
        ..core.store.get_pull("acme/app", 20).await.unwrap().unwrap()
    };
    let disarmed = PullRecord {
        auto_merge: false,
        ..armed.clone()
    };
    for (case, invalidating) in [
        (
            "new head",
            PullRecord {
                head_sha: "c".repeat(40),
                ..disarmed.clone()
            },
        ),
        ("re-arm", armed.clone()),
        (
            "close",
            PullRecord {
                state: "closed".to_owned(),
                ..disarmed.clone()
            },
        ),
    ] {
        core.store.upsert_pull(armed.clone()).await.unwrap();
        writer.arm_pull("acme/app", 20);
        assert_eq!(disarm_alerts(&core, 20).await, [], "{case}");
        let disarm = disarm_for_late_conflict(&core, 20, 11).await.unwrap();
        assert_eq!(disarm.results[0].action, DisarmAction::Disarmed, "{case}");
        assert_eq!(disarm_alerts(&core, 20).await, [], "{case}");
        clock.advance(DISARMED_ALERT_SECS);
        assert_eq!(disarm_alerts(&core, 20).await, [], "{case}");

        core.store.upsert_pull(invalidating).await.unwrap();
        core.store.upsert_pull(disarmed.clone()).await.unwrap();
        assert_eq!(disarm_alerts(&core, 20).await, alerting, "{case}");
    }

    for refused_write in [
        "UPDATE ON repo_watch_state WHEN 0",
        "UPDATE ON repo_watch_state WHEN NEW.repo LIKE 'late-conflicts:%' AND NEW.state_json = '{}'",
    ] {
        core.store.upsert_pull(armed.clone()).await.unwrap();
        writer.arm_pull("acme/app", 20);
        disarm_alerts(&core, 20).await;
        writer.fail_when(disables_auto_merge);
        execute_sql(
            &core,
            format!(
                "CREATE TRIGGER refuse_cleanup BEFORE {refused_write}
                 BEGIN SELECT RAISE(ABORT, 'refused'); END"
            ),
        )
        .await;
        assert!(disarm_for_late_conflict(&core, 20, 11).await.is_err());
        execute_sql(&core, "DROP TRIGGER refuse_cleanup".to_owned()).await;
        writer.clear_faults();
        core.store.upsert_pull(disarmed.clone()).await.unwrap();
        disarm_alerts(&core, 20).await;
        clock.advance(DISARMED_ALERT_SECS);
        assert_eq!(
            disarm_alerts(&core, 20).await,
            alerting,
            "failed disable, {refused_write}"
        );
    }

    let before_push = PullRecord {
        mergeable_local: MergeableLocal::Conflicting,
        conflicting_files: Some(vec!["src/lib.rs".to_owned()]),
        ..armed.clone()
    };
    core.store.upsert_pull(before_push.clone()).await.unwrap();
    writer.arm_pull("acme/app", 20);
    writer.update_pull("acme/app", 20, |pull| {
        pull["headRefOid"] = json!("e".repeat(40));
    });
    writer.fail_when(disables_auto_merge);
    assert!(disarm_for_late_conflict(&core, 20, 11).await.is_err());
    writer.clear_faults();
    writer.update_pull("acme/app", 20, |pull| {
        pull["headRefOid"] = json!(armed.head_sha);
    });
    assert_eq!(
        core.store.get_pull("acme/app", 20).await.unwrap(),
        Some(before_push),
        "a refused disable must leave a pushed head for ingress to report"
    );

    core.store.upsert_pull(armed.clone()).await.unwrap();
    writer.arm_pull("acme/app", 20);
    disarm_alerts(&core, 20).await;
    execute_sql(
        &core,
        "CREATE TRIGGER refuse_hold BEFORE UPDATE ON repo_watch_state
         WHEN NEW.repo LIKE 'late-conflicts:%' AND NEW.state_json LIKE '%\"held\"%'
         BEGIN SELECT RAISE(ABORT, 'refused'); END"
            .to_owned(),
    )
    .await;
    assert!(
        disarm_for_late_conflict(&core, 20, 11).await.is_err(),
        "a hold that was not stored must be reported"
    );
    execute_sql(&core, "DROP TRIGGER refuse_hold".to_owned()).await;
    let stored = core.store.get_pull("acme/app", 20).await.unwrap().unwrap();
    assert!(
        stored.auto_merge,
        "the disarmed pull is stored only with its hold"
    );
    writer.arm_pull("acme/app", 20);
    writer.override_response(Arc::new(|_, _, call| {
        disables_auto_merge(call).then(|| {
            Ok(json!({ "disablePullRequestAutoMerge": { "pullRequest": {
                "id": "PR_acme/app#20", "updatedAt": "2027-01-15T08:00:00Z",
                "headRefOid": "d".repeat(40)
            } } }))
        })
    }));
    disarm_for_late_conflict(&core, 20, 11).await.unwrap();
    writer.clear_faults();
    disarm_alerts(&core, 20).await;
    clock.advance(DISARMED_ALERT_SECS);
    assert_eq!(
        disarm_alerts(&core, 20).await,
        alerting,
        "a push right before GitHub disables auto-merge"
    );
    core.store.upsert_pull(armed).await.unwrap();
    writer.arm_pull("acme/app", 20);
    disarm_alerts(&core, 20).await;
    disarm_for_late_conflict(&core, 20, 11).await.unwrap();
    disarm_alerts(&core, 20).await;
    clock.advance(DISARMED_ALERT_SECS);
    writer.arm_pull("acme/app", 20);
    let during_request = Arc::new(Mutex::new(None));
    writer.delay_answers({
        let (core, during_request) = (Arc::clone(&core), Arc::clone(&during_request));
        move |call| {
            let (core, during_request) = (Arc::clone(&core), Arc::clone(&during_request));
            disables_auto_merge(call).then(|| {
                Box::pin(async move {
                    let alerts = disarm_alerts(&core, 20).await;
                    *during_request.lock().unwrap() = Some(alerts);
                }) as _
            })
        }
    });
    disarm_for_late_conflict(&core, 20, 11).await.unwrap();
    writer.clear_faults();
    assert_eq!(
        during_request.lock().unwrap().take(),
        Some(Vec::new()),
        "a second disarm after an unobserved re-arm"
    );
    disarm_alerts(&core, 20).await;
    writer.arm_pull("acme/app", 20);
    let gated = ("Task", &["area: core", "needs: approval"][..]);
    let ungated = ("Task", &["area: core"][..]);
    let issue = ("acme/app", 12);
    seed_issue(&core, Some(&writer), issue, gated, &sample_body()).await;
    let gate_params = || DisarmParams {
        repo: "acme/app".into(),
        pr: Some(20),
        late_conflict: None,
        dry_run: false,
    };
    execute_sql(
        &core,
        "CREATE TRIGGER refuse_cleanup BEFORE UPDATE ON repo_watch_state
         WHEN NEW.repo LIKE 'late-conflicts:%'
         BEGIN SELECT RAISE(ABORT, 'refused'); END"
            .to_owned(),
    )
    .await;
    let writes = writer.write_count();
    assert!(handle_disarm(&core, gate_params()).await.is_err());
    assert_eq!(
        writer.write_count(),
        writes,
        "GitHub must stay armed while the earlier hold cannot be dropped"
    );
    execute_sql(&core, "DROP TRIGGER refuse_cleanup".to_owned()).await;
    let gate_disarm = handle_disarm(&core, gate_params()).await.unwrap();
    assert_eq!(gate_disarm.results[0].action, DisarmAction::Disarmed);
    seed_issue(&core, Some(&writer), issue, ungated, &sample_body()).await;
    clock.advance(DISARMED_ALERT_SECS);
    assert_eq!(
        disarm_alerts(&core, 20).await,
        alerting,
        "an unobserved re-arm and an ordinary disarm"
    );

    let rearm = || RearmParams {
        pr: Some(20),
        dry_run: false,
        ..rearm_params()
    };
    for observer in [
        "skipped re-arm",
        "skipped approval gate",
        "refused late conflict",
        "skipped ready",
        "re-arm that is not stored",
    ] {
        writer.arm_pull("acme/app", 20);
        disarm_for_late_conflict(&core, 20, 11).await.unwrap();
        disarm_alerts(&core, 20).await;
        clock.advance(DISARMED_ALERT_SECS);
        assert_eq!(disarm_alerts(&core, 20).await, [], "{observer}");
        if observer == "re-arm that is not stored" {
            execute_sql(
                &core,
                "CREATE TRIGGER refuse_armed BEFORE UPDATE ON pulls WHEN NEW.auto_merge = 1
                 BEGIN SELECT RAISE(ABORT, 'refused'); END"
                    .to_owned(),
            )
            .await;
            let writes = writer.write_count();
            assert!(handle_rearm(&core, rearm()).await.is_err());
            assert_eq!(writer.write_count(), writes + 1, "GitHub armed the PR");
            execute_sql(&core, "DROP TRIGGER refuse_armed".to_owned()).await;
        } else {
            writer.arm_pull("acme/app", 20);
            match observer {
                "skipped re-arm" => {
                    let result = handle_rearm(&core, rearm()).await.unwrap();
                    assert_eq!(result.results[0].action, RearmAction::Skipped);
                }
                "skipped approval gate" => {
                    let result = handle_disarm(&core, gate_params()).await.unwrap();
                    assert_eq!(result.results[0].action, DisarmAction::Skipped);
                }
                "refused late conflict" => {
                    let result = disarm_for_late_conflict(&core, 20, 999).await.unwrap();
                    assert_eq!(result.results[0].action, DisarmAction::Refused);
                }
                _ => {
                    let params = PrReadyParams {
                        repo: "acme/app".into(),
                        pr: 20,
                        dry_run: false,
                    };
                    let result = handle_pr_ready(&core, params).await.unwrap();
                    assert_eq!(result.action, PrReadyAction::Skipped);
                }
            }
            assert_eq!(disarm_alerts(&core, 20).await, [], "{observer}");
        }
        core.store.upsert_pull(disarmed.clone()).await.unwrap();
        disarm_alerts(&core, 20).await;
        clock.advance(DISARMED_ALERT_SECS);
        assert_eq!(disarm_alerts(&core, 20).await, alerting, "{observer}");
    }

    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 21,
            issue: 10,
            auto_merge: true,
            ..PullSeed::default()
        },
    )
    .await;
    grant(
        &core,
        "acme/app",
        "g-pr",
        vec![AuthorityAction::PrClosure],
        None,
    )
    .await;
    let pr_closed = handle_pr_close(
        &core,
        PrCloseParams {
            repo: "acme/app".into(),
            pr: 21,
            basis: AuthorityBasis::Action {
                action: AuthorityAction::PrClosure,
            },
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(pr_closed.action, PrCloseAction::Closed);
    assert!(pr_closed.disarmed);
    assert!(pr_closed.decision_heading.is_some());

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 13),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let lane13 = seed_lane(
        &core,
        ("acme/app", 13),
        LaneState::Running,
        1_799_999_500,
        None,
    )
    .await;
    for (basis, expected) in [
        (
            AuthorityBasis::Action {
                action: AuthorityAction::RecoveryFollowup,
            },
            RetireAction::Refused,
        ),
        (AuthorityBasis::Founder, RetireAction::Retired),
    ] {
        let retirement = handle_retire(
            &core,
            None,
            RetireParams {
                repo: "acme/app".into(),
                issue: 13,
                basis,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(retirement.action, expected);
        if expected == RetireAction::Retired {
            assert!(retirement.stopped_active_lane);
            assert_eq!(
                core.store.get_lane(&lane13).await.unwrap().unwrap().state,
                LaneState::Retired
            );
        }
    }

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 14),
        ("Feature", &["area: ui", "priority: p1", "spec: draft"]),
        &sample_body(),
    )
    .await;
    let d_rep = handle_design(
        &core,
        DesignParams {
            repo: "acme/app".into(),
            product: 14,
            mode: DesignMode::Report,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert!(d_rep.configured);
    assert_eq!(d_rep.eligibility, DesignEligibility::Eligible);
    assert_eq!(d_rep.action, DesignAction::Reported);

    let d_file = handle_design(
        &core,
        DesignParams {
            repo: "acme/app".into(),
            product: 14,
            mode: DesignMode::File { basis: None },
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(d_file.action, DesignAction::Created);
    assert!(
        d_file
            .design_issues
            .iter()
            .any(|d| d.blocks_product && d.trusted)
    );
    let design = d_file.design_issues[0].number;
    writer.assert_stored(&core.store, "acme/app", design).await;

    let filed = core.store.get_issue("acme/app", design).await.unwrap();
    let body = filed.unwrap().body;
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", design),
        ("Feature", &["area: ui", "spec: draft"]),
        &body,
    )
    .await;
    let adopt = || DesignParams {
        repo: "acme/app".into(),
        product: 14,
        mode: DesignMode::Adopt {
            adopt_issue: design,
            basis: AuthorityBasis::Founder,
        },
        dry_run: false,
    };
    core.store
        .delete_issue_relation("acme/app", 14, design, IssueRelationKind::BlockedBy)
        .await
        .unwrap();
    for (method, suffix) in [
        (WriteMethod::Post, "/labels"),
        (WriteMethod::Delete, "/labels/spec%3A%20draft"),
    ] {
        writer.clear();
        writer.override_response(Arc::new(move |_, _, call| {
            is_write(call, method, suffix).then(|| Ok(json!([])))
        }));
        let refused = handle_design(&core, adopt()).await;
        assert!(refused.is_err(), "{suffix}: {refused:?}");
        let linked = writer.calls().iter().any(|call| {
            matches!(call, RecordedCall::GraphqlMutation { query, .. }
                if query.contains("addBlockedBy"))
        });
        assert!(!linked, "{suffix}");
        writer.clear_faults();
        seed_issue(
            &core,
            Some(&writer),
            ("acme/app", design),
            ("Feature", &["area: ui", "spec: draft"]),
            &body,
        )
        .await;
    }
    let adopted = handle_design(&core, adopt()).await.unwrap();
    assert_eq!(adopted.action, DesignAction::Adopted, "{adopted:?}");
    writer.assert_stored(&core.store, "acme/app", design).await;

    let intake_denied = validated_intake(
        &core,
        IssueIntakeParams {
            repo: "acme/app".into(),
            subject: 14,
            destination: "acme/other".into(),
            key: "dep-api".into(),
            action: AuthorityAction::OrganizationIssueIntake,
            target: IssueIntakeTarget::Create {
                title: "Expose API".into(),
                body: sample_body(),
                issue_type: Some("Task".into()),
                labels: vec!["area: core".into(), "priority: p1".into()],
                milestone: None,
                tracker: TrackerKind::Managed,
            },
            dry_run: false,
        },
    )
    .await;
    assert_eq!(intake_denied.action, IssueIntakeAction::Refused);
    assert_eq!(intake_denied.exit_code, EXIT_FINDINGS);

    grant(
        &core,
        "acme/app",
        "g-intake",
        vec![AuthorityAction::OrganizationIssueIntake],
        Some("acme"),
    )
    .await;
    let intake_ok = validated_intake(
        &core,
        IssueIntakeParams {
            repo: "acme/app".into(),
            subject: 14,
            destination: "acme/other".into(),
            key: "dep-api".into(),
            action: AuthorityAction::OrganizationIssueIntake,
            target: IssueIntakeTarget::Create {
                title: "Expose API".into(),
                body: sample_body(),
                issue_type: Some("Task".into()),
                labels: vec!["area: core".into(), "priority: p1".into()],
                milestone: None,
                tracker: TrackerKind::Managed,
            },
            dry_run: false,
        },
    )
    .await;
    assert_eq!(intake_ok.action, IssueIntakeAction::Completed);
    assert!(intake_ok.link_confirmed);
    assert_eq!(intake_ok.exit_code, EXIT_OK);
    let created_dest = intake_ok.issue.unwrap();

    let intake_again = validated_intake(
        &core,
        IssueIntakeParams {
            repo: "acme/app".into(),
            subject: 14,
            destination: "acme/other".into(),
            key: "dep-api".into(),
            action: AuthorityAction::OrganizationIssueIntake,
            target: IssueIntakeTarget::Existing {
                existing: created_dest,
            },
            dry_run: false,
        },
    )
    .await;
    assert_eq!(intake_again.action, IssueIntakeAction::AlreadyLinked);
    assert!(intake_again.link_confirmed);
    assert_eq!(intake_again.exit_code, EXIT_OK);
}

#[tokio::test]
async fn live_reads_concurrent_edit_detection_null_gql_ids_and_partial_step_persistence() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let writer = Arc::new(MockTrackerClient::new(300));
    let core = make_core(&dir, Arc::clone(&clock), Some(Arc::clone(&writer)));
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;

    let orig_body = format!(
        "{}\n### Decision needed, 2026-12-12 (Q1; coordinator)\nPick X or Y?\n",
        sample_body()
    );
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 1),
        ("Task", &["area: core", "priority: p1", "needs: decision"]),
        &orig_body,
    )
    .await;
    let stale_rev = sha256_hex(orig_body.as_bytes());

    let newer_body = format!("{orig_body}\nExternal human edit.\n");
    let labels = vec![
        "area: core".into(),
        "priority: p1".into(),
        "needs: decision".into(),
    ];
    let issue = MockIssue::new("Issue #1", &newer_body, Some("Task"), Some("v1"), labels);
    writer.seed_issue("acme/app", 1, issue);
    let live_conflict = handle_decide(
        &core,
        DecideParams {
            repo: "acme/app".into(),
            issue: 1,
            question: "Q1".into(),
            summary: "Pick X".into(),
            body: "X is safer.".into(),
            basis: AuthorityBasis::Founder,
            expect_revision: Some(stale_rev),
            dry_run: false,
        },
    )
    .await;
    assert!(matches!(live_conflict, Err(ForemandError::Conflict(_))));

    let live_rev = sha256_hex(newer_body.as_bytes());
    writer.override_response(Arc::new(|state, _, call| {
        let RecordedCall::Rest {
            method: WriteMethod::Patch,
            path,
            body: Some(body),
        } = call
        else {
            return None;
        };
        assert_eq!(path, "/repos/acme/app/issues/1");
        let issue = state.issues.get_mut("I_acme/app#1").unwrap();
        issue.node["updatedAt"] = json!(format_rfc3339_utc(1_800_000_010));
        issue.node["body"] = body["body"].clone();
        let reply = issue.rest();
        issue.node["body"] = json!("overwritten externally");
        Some(Ok(reply))
    }));
    let concurrent = handle_decide(
        &core,
        DecideParams {
            repo: "acme/app".into(),
            issue: 1,
            question: "Q1".into(),
            summary: "Pick X".into(),
            body: "X is safer.".into(),
            basis: AuthorityBasis::Founder,
            expect_revision: Some(live_rev),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(concurrent.status, DecideStatus::Failed);
    assert!(
        concurrent.reasons[0].starts_with("concurrent-edit"),
        "{concurrent:?}"
    );
    assert_eq!(concurrent.steps.body, DecideBodyStep::Failed);
    assert!(!writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::Rest {
            method: WriteMethod::Delete,
            ..
        }
    )));
    writer.clear_faults();

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 2),
        ("Task", &["area: core", "priority: p1", "needs: decision"]),
        &orig_body,
    )
    .await;
    writer.fail_rest(WriteMethod::Delete, "/labels/");
    let partial = handle_decide(
        &core,
        DecideParams {
            repo: "acme/app".into(),
            issue: 2,
            question: "Q1".into(),
            summary: "Pick X".into(),
            body: "X is safer.".into(),
            basis: AuthorityBasis::Founder,
            expect_revision: Some(sha256_hex(orig_body.as_bytes())),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(partial.status, DecideStatus::Partial);
    assert_eq!(partial.steps.body, DecideBodyStep::Written);
    assert_eq!(partial.steps.gate, DecideGateStep::Failed);
    assert!(
        core.store
            .get_issue("acme/app", 2)
            .await
            .unwrap()
            .unwrap()
            .body
            .contains("Pick X")
    );
    writer.clear_faults();

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 3),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 4),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    writer.fail_rest(WriteMethod::Patch, "/issues/3");
    let hold_partial = handle_hold(
        &core,
        HoldParams {
            repo: "acme/app".into(),
            issue: 3,
            until: 4,
            reason: "wait for 4".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(hold_partial.status, HoldStatus::Partial);
    assert_eq!(hold_partial.steps.link, HoldLinkStep::Added);
    assert_eq!(hold_partial.steps.body, HoldBodyStep::Failed);
    assert!(
        core.store
            .list_issue_relations("acme/app", Some(IssueRelationKind::BlockedBy))
            .await
            .unwrap()
            .iter()
            .any(|r| r.parent_or_blocked == 3 && r.child_or_blocker == 4)
    );
    writer.clear_faults();

    writer.override_response(Arc::new(|_, _, call| {
        matches!(call, RecordedCall::GraphqlMutation { query, .. } if query.contains("addBlockedBy"))
            .then(|| Ok(json!({ "addBlockedBy": { "issue": { "id": null } } })))
    }));
    let null_id_res = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 4,
                body: None,
                expect_revision: None,
                add_label: None,
                remove_label: None,
                set_labels: vec![],
                issue_type: None,
                milestone: None,
                add_blocked_by: Some(BlockerRef {
                    number: 3,
                    repo: None,
                }),
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(null_id_res.action, IssueWriteAction::Failed);
    writer.clear_faults();

    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 40,
            issue: 4,
            auto_merge: true,
            ..PullSeed::default()
        },
    )
    .await;
    grant(
        &core,
        "acme/app",
        "g-pr-fail",
        vec![AuthorityAction::PrClosure],
        None,
    )
    .await;
    writer.fail_rest(WriteMethod::Patch, "/pulls/40");
    let pr_fail = handle_pr_close(
        &core,
        PrCloseParams {
            repo: "acme/app".into(),
            pr: 40,
            basis: AuthorityBasis::Action {
                action: AuthorityAction::PrClosure,
            },
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(pr_fail.action, PrCloseAction::Failed);
    assert!(pr_fail.disarmed);
    assert!(
        !core
            .store
            .get_pull("acme/app", 40)
            .await
            .unwrap()
            .unwrap()
            .auto_merge
    );
    writer.clear_faults();
}

#[tokio::test]
async fn scope_amendment_slashes_prereq_resume_rearm_design_sweep_retire_and_intake_edge_cases() {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_800_000_000));
    let writer = Arc::new(MockTrackerClient::new(400));
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let core = make_core_with_provenance(
        &dir,
        Arc::clone(&clock),
        Some(Arc::clone(&writer)),
        Arc::clone(&provenance),
    );
    seed_repo(&core, "acme/app", Some(BASE_CONFIG_YAML)).await;
    seed_repo(&core, "acme/other", Some(BASE_CONFIG_YAML)).await;

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 1),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let deleted_dw =
        sample_body().replace("- [ ] Works end-to-end across live tracker writes.\n", "");
    let after = format!(
        "{deleted_dw}\n### Decision, 2026-12-12 (founder; D1): narrow\n\nDeferred \"Works end-to-end across live tracker writes.\" out of scope.\n\nAuthority: founder in session\n"
    );
    writer.clear();
    let refusal = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 1,
                body: Some(after),
                expect_revision: None,
                add_label: None,
                remove_label: None,
                set_labels: vec![],
                issue_type: None,
                milestone: None,
                add_blocked_by: None,
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(refusal.action, IssueWriteAction::Refused);
    assert!(
        refusal
            .reasons
            .iter()
            .any(|r| r.starts_with("scope-amendment-missing-receipt")),
        "{refusal:?}"
    );
    assert_eq!(writer.write_count(), 0);

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 2),
        (
            "Task",
            &["area: core", "priority: p1", "spec: custom/slash"],
        ),
        &sample_body(),
    )
    .await;
    writer.clear();
    let slash_res = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Edit {
                issue: 2,
                body: None,
                expect_revision: None,
                add_label: None,
                remove_label: None,
                set_labels: vec!["spec: draft".into()],
                issue_type: None,
                milestone: None,
                add_blocked_by: None,
                remove_blocked_by: None,
                add_sub_issue: None,
                parent: None,
                gap_kind: None,
                leaked_stage: None,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(slash_res.action, IssueWriteAction::Edited);
    assert!(writer.calls().iter().any(|c| matches!(
        c,
        RecordedCall::Rest { method: WriteMethod::Put, path, .. }
        if path == "/repos/acme/app/issues/2/labels"
    )));

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 3),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let prereq_resumed = handle_issue_write(
        &core,
        IssueWriteParams {
            repo: "acme/app".into(),
            dry_run: false,
            op: IssueWriteOp::Create {
                basis: FilingBasis::Blocking,
                title: "Issue #3".into(),
                issue_type: "Task".into(),
                labels: vec!["area: core".into(), "priority: p1".into()],
                milestone: Some("v1".into()),
                linkage: IssueLinkage::PrerequisiteOf {
                    issue: 1,
                    reason: "must land first".into(),
                },
                parent: None,
                remediation_for: None,
                gap_kind: None,
                leaked_stage: None,
                body: sample_body(),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(prereq_resumed.action, IssueWriteAction::Created);
    assert_eq!(prereq_resumed.issue, Some(3));
    assert_eq!(prereq_resumed.hold.unwrap().status, HoldStatus::Held);

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 20),
        ("Feature", &["area: ui", "priority: p1", "spec: ready"]),
        &sample_body(),
    )
    .await;
    let design_body = "## Goal\nDesign #20.\n\n## Foreman\n\n```yaml\ndesign:\n  for: 20\nlane:\n  base: abcdef1\n  refreshed_at: '2026-12-12T00:00:00Z'\n  touches: ['docs/']\n  reads: []\n  resources: []\n  run_surface: none\n```\n";
    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 21),
        ("Task", &["area: ui", "priority: p1", "spec: ready"]),
        design_body,
    )
    .await;
    core.store
        .upsert_issue_relation(
            "acme/app",
            IssueRelation {
                parent_or_blocked: 20,
                child_or_blocker: 21,
                kind: IssueRelationKind::BlockedBy,
            },
        )
        .await
        .unwrap();
    let _lane20 = seed_lane(
        &core,
        ("acme/app", 20),
        LaneState::Running,
        1_799_999_000,
        None,
    )
    .await;
    seed_pull(
        &core,
        Some(&writer),
        "acme/app",
        PullSeed {
            number: 60,
            issue: 20,
            ..PullSeed::default()
        },
    )
    .await;
    let rearm_design = handle_rearm(
        &core,
        RearmParams {
            repo: "acme/app".into(),
            pr: Some(60),
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: false.into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(rearm_design.exit_code, EXIT_FINDINGS);
    assert_eq!(rearm_design.results[0].action, RearmAction::Refused);
    assert!(rearm_design.results[0].reason.contains("design_pending"));

    for (issue, number) in [(22, 61), (23, 62)] {
        seed_issue(
            &core,
            Some(&writer),
            ("acme/app", issue),
            ("Task", &["area: core", "priority: p1"]),
            &sample_body(),
        )
        .await;
        let lane_id = seed_lane(
            &core,
            ("acme/app", issue),
            LaneState::Running,
            1_799_999_000,
            None,
        )
        .await;
        seed_pull(
            &core,
            Some(&writer),
            "acme/app",
            PullSeed {
                issue,
                number,
                ..PullSeed::default()
            },
        )
        .await;
        let head = core
            .store
            .get_pull("acme/app", number)
            .await
            .unwrap()
            .unwrap()
            .head_sha;
        provenance.record("acme/app", number, &head, &lane_id);
    }
    writer.fail_when(|call| matches!(call, RecordedCall::GraphqlMutation { query, variables }
        if query.contains("enablePullRequestAutoMerge") && variables["pullRequestId"] == "PR_acme/app#61"));
    let sweep_rearm = handle_rearm(
        &core,
        RearmParams {
            repo: "acme/app".into(),
            pr: None,
            environment_resolved: false,
            performance_measured: false,
            confirm_unlinked: false.into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(sweep_rearm.exit_code, EXIT_USAGE_OR_ERROR);
    assert!(
        sweep_rearm
            .results
            .iter()
            .any(|e| e.pr == 61 && e.action == RearmAction::Refused)
    );
    assert!(
        sweep_rearm
            .results
            .iter()
            .any(|e| e.pr == 62 && e.action == RearmAction::Armed)
    );
    writer.clear_faults();

    for (issue, number) in [(24, 63), (25, 64)] {
        seed_issue(
            &core,
            Some(&writer),
            ("acme/app", issue),
            ("Task", &["area: core", "priority: p1", "needs: approval"]),
            &sample_body(),
        )
        .await;
        seed_pull(
            &core,
            Some(&writer),
            "acme/app",
            PullSeed {
                issue,
                number,
                auto_merge: true,
                ..PullSeed::default()
            },
        )
        .await;
    }
    writer.fail_when(|call| matches!(call, RecordedCall::GraphqlMutation { query, variables }
        if query.contains("disablePullRequestAutoMerge") && variables["pullRequestId"] == "PR_acme/app#63"));
    let sweep_disarm = handle_disarm(
        &core,
        DisarmParams {
            repo: "acme/app".into(),
            pr: None,
            late_conflict: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(sweep_disarm.exit_code, EXIT_USAGE_OR_ERROR);
    assert!(
        sweep_disarm
            .results
            .iter()
            .any(|e| e.pr == 63 && e.action == DisarmAction::Refused)
    );
    assert!(
        sweep_disarm
            .results
            .iter()
            .any(|e| e.pr == 64 && e.action == DisarmAction::Disarmed)
    );
    writer.clear_faults();

    let bad_design_action = handle_design(
        &core,
        DesignParams {
            repo: "acme/app".into(),
            product: 1,
            mode: DesignMode::File {
                basis: Some(AuthorityBasis::Action {
                    action: AuthorityAction::ImplementationChoice,
                }),
            },
            dry_run: true,
        },
    )
    .await;
    assert!(matches!(
        bad_design_action,
        Err(ForemandError::InvalidParams(_))
    ));

    seed_issue(
        &core,
        Some(&writer),
        ("acme/app", 30),
        ("Task", &["area: core", "priority: p1"]),
        &sample_body(),
    )
    .await;
    let live_pid_attempt = Uuid::new_v4().to_string();
    core.store
        .insert_lane(LaneRecord {
            attempt_id: live_pid_attempt.clone(),
            repo: "acme/app".into(),
            issue: 30,
            attempt_num: 1,
            state: LaneState::Running,
            route: "default".into(),
            account: LaneAccount::Primary,
            skill: None,
            role_selection: None,
            pid: Some(42424),
            start_time_ns: Some(12345),
            thread_id: None,
            workspace_path: None,
            port_base: None,
            capability_id: None,
            token_sha256: None,
            token_exp_unix: None,
            pr_number: None,
            exit_cause: None,
            started_at: 1_799_999_000,
            ended_at: None,
            retirement: None,
            spawn_attempted: true,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();
    let fail_closed_retire = handle_retire(
        &core,
        None,
        RetireParams {
            repo: "acme/app".into(),
            issue: 30,
            basis: AuthorityBasis::Founder,
            dry_run: false,
        },
    )
    .await;
    assert!(matches!(
        fail_closed_retire,
        Err(ForemandError::NotImplemented { .. })
    ));

    struct RecordingRuntime {
        ports: PortAllocator,
        stopped_pids: Mutex<Vec<u32>>,
    }
    impl RecordingRuntime {
        fn new() -> Self {
            Self {
                ports: PortAllocator::new(PortPoolConfig {
                    base_port: 55_000,
                    stride: 16,
                    max_slots: 4,
                })
                .unwrap(),
                stopped_pids: Mutex::new(Vec::new()),
            }
        }
    }
    impl LaneRuntime for RecordingRuntime {
        fn spawn(&self, _spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
            Box::pin(async { Err(RuntimeError::ProcessNotFound { pid: 0 }) })
        }
        fn stop(
            &self,
            id: ProcessIdentity,
            _act: StopAction,
        ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
            Box::pin(async move {
                self.stopped_pids.lock().unwrap().push(id.pid);
                Ok(LaneExitOutcome::Unknown)
            })
        }
        fn watch_existing(
            &self,
            id: ProcessIdentity,
        ) -> BoxFuture<'_, Result<tokio::sync::oneshot::Receiver<LaneExitOutcome>, RuntimeError>>
        {
            Box::pin(async move { Err(RuntimeError::ProcessNotFound { pid: id.pid }) })
        }
        fn register_signal_authority(
            &self,
            _id: ProcessIdentity,
            _auth: SignalAuthority,
        ) -> Result<(), RuntimeError> {
            Ok(())
        }
        fn port_allocator(&self) -> &PortAllocator {
            &self.ports
        }
    }
    let rt = Arc::new(RecordingRuntime::new());
    let lc = Arc::new(
        LaneLifecycle::new(
            Arc::clone(&core),
            Arc::clone(&rt) as Arc<dyn LaneRuntime>,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    let settled_pr = PullRecord {
        repo: "acme/app".into(),
        number: 3099,
        head_sha: "e".repeat(40),
        base_sha: "a".repeat(40),
        merge_base_sha: None,
        branch: "feat/30-settled".into(),
        state: "open".into(),
        draft: false,
        auto_merge: false,
        mergeable_local: MergeableLocal::Clean,
        conflicting_files: None,
        checks_json: "[]".into(),
        reviews_json: "[]".into(),
        closing_issues: vec![30],
        updated_at: 1_799_999_100,
    };
    core.store
        .upsert_pull_with_effects(
            settled_pr.clone(),
            foreman_store::tracker::PullEffects {
                base_ref: Some("main".into()),
                ..Default::default()
            },
            1_799_999_100,
        )
        .await
        .unwrap();
    core.store
        .upsert_pull_with_effects(
            PullRecord {
                state: "merged".into(),
                updated_at: 1_799_999_500,
                ..settled_pr
            },
            foreman_store::tracker::PullEffects {
                base_ref: Some("main".into()),
                ..Default::default()
            },
            1_799_999_500,
        )
        .await
        .unwrap();
    let retired_via_lc = handle_retire(
        &core,
        Some(&lc),
        RetireParams {
            repo: "acme/app".into(),
            issue: 30,
            basis: AuthorityBasis::Founder,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(retired_via_lc.action, RetireAction::Retired);
    assert!(retired_via_lc.stopped_active_lane);
    assert!(rt.stopped_pids.lock().unwrap().contains(&42424));
    let retired_row = core
        .store
        .get_lane(&live_pid_attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retired_row.state, LaneState::Retired);
    assert_eq!(retired_row.pr_number, None);
    let retired_events = core
        .store
        .query_events_since(Some("acme/app"), 0, 200)
        .await
        .unwrap();
    let lane_exited = retired_events
        .iter()
        .find(|ev| ev.event_type == "lane_exited" && ev.payload_json.contains(&live_pid_attempt))
        .expect("retire_lane should emit lane_exited");
    assert_eq!(lane_exited.pr, None);
    let payload: serde_json::Value = serde_json::from_str(&lane_exited.payload_json).unwrap();
    assert!(payload["pr"].is_null(), "{payload}");

    grant(
        &core,
        "acme/app",
        "g-intake-edge",
        vec![AuthorityAction::OrganizationIssueIntake],
        Some("acme"),
    )
    .await;
    core.store
        .upsert_issue(IssueRecord {
            repo: "acme/app".into(),
            number: 31,
            state: "closed".into(),
            title: "Closed source".into(),
            body: sample_body(),
            labels: vec!["area: core".into()],
            milestone: None,
            issue_type: Some("Task".into()),
            foreman_block_json: None,
            updated_at: clock.now_unix(),
        })
        .await
        .unwrap();
    for (subject, key, title, issue_type) in [
        (31, "closed-src", "Should refuse", Some("Task".into())),
        (1, "no-type", "Missing type", None),
    ] {
        let refusal = validated_intake(
            &core,
            IssueIntakeParams {
                repo: "acme/app".into(),
                subject,
                destination: "acme/other".into(),
                key: key.into(),
                action: AuthorityAction::OrganizationIssueIntake,
                target: IssueIntakeTarget::Create {
                    title: title.into(),
                    body: sample_body(),
                    issue_type,
                    labels: vec!["area: core".into(), "priority: p1".into()],
                    milestone: None,
                    tracker: TrackerKind::Managed,
                },
                dry_run: true,
            },
        )
        .await;
        assert_eq!(refusal.action, IssueIntakeAction::Refused, "{key}");
        assert_eq!(refusal.exit_code, EXIT_FINDINGS, "{key}");
    }

    writer.fail_when(|call| {
        matches!(call, RecordedCall::GraphqlMutation { query, .. }
        if query.contains("addBlockedBy"))
    });
    let partial_link = IssueIntakeParams {
        repo: "acme/app".into(),
        subject: 1,
        destination: "acme/other".into(),
        key: "partial-link".into(),
        action: AuthorityAction::OrganizationIssueIntake,
        target: IssueIntakeTarget::Create {
            title: "Created before link fails".into(),
            body: sample_body(),
            issue_type: Some("Task".into()),
            labels: vec!["area: core".into(), "priority: p1".into()],
            milestone: None,
            tracker: TrackerKind::Managed,
        },
        dry_run: false,
    };
    let intake_partial = validated_intake(&core, partial_link.clone()).await;
    assert_eq!(intake_partial.action, IssueIntakeAction::Partial);
    assert_eq!(intake_partial.exit_code, EXIT_USAGE_OR_ERROR);
    assert_eq!(intake_partial.issue, Some(400));
    assert!(intake_partial.url.is_some());
    assert_eq!(intake_partial.creation, Some(IssueIntakeCreation::Created));
    assert!(!intake_partial.link_confirmed);
    writer.clear_faults();

    let planned = validated_intake(
        &core,
        IssueIntakeParams {
            key: "planned".into(),
            dry_run: true,
            ..partial_link.clone()
        },
    )
    .await;
    assert_eq!(planned.creation, Some(IssueIntakeCreation::Planned));
    assert!(!planned.planned_ops.is_empty());

    let marked = core.store.get_issue("acme/other", 400).await.unwrap();
    core.store
        .upsert_issue(IssueRecord {
            number: 401,
            state: "closed".into(),
            ..marked.unwrap()
        })
        .await
        .unwrap();
    let ambiguous = validated_intake(&core, partial_link).await;
    assert_eq!(ambiguous.action, IssueIntakeAction::Refused);
    assert_eq!(ambiguous.candidates.len(), 2);
}
