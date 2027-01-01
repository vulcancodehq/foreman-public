use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use foreman_contract::body::{compute_spec_hash, valid_foreman_block};
use foreman_contract::schema::validate_command_result;
use foreman_contract::sha256::sha256_hex;
use foreman_git::{BaseTreeManager, RepoSlug};
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::observability::{RefineAttemptSummary, RefineFailureCode, RefineOutcome};
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, AuthorityGrantParams, AuthorityRevokeParams, DesignMode,
    DesignParams, ERR_FORBIDDEN, IssueRelationKind, LaneState, MAX_CONTROL_FRAME_BYTES,
    MeasureAction, MeasureClaimParams, MeasureConfirmationNext, MeasureImportParams,
    MeasureOpenVerificationAction, MeasureOpenVerificationParams, MeasureRefreshAction,
    MeasureRefreshParams, MeasureStage, MeasureTicketParams, MeasureVerdictKind, MergeableLocal,
    OpenPrRefinement, RefineAction, RefineApplyParams, RefineBriefAction, RefineBriefParams,
    RefineDecisionCounts, RefineDisposition, RefineGapSection, RefineNextParams,
    RefineRefreshParams, StagingReason, TrackerIssueState,
};
use foreman_store::test_support::{make_pull, starting_lane};
use foreman_store::{
    IssueRecord, IssueRelation, MeasureTicketStatus, PullRecord, RepoRecord, SchemaProfile, Store,
    StoreConfig, format_rfc3339_utc, parse_rfc3339_to_unix,
};
use foreman_test_support::{AtomicClock as TestClock, rpc_call};
use foremand::admin::{handle_authority_check, handle_authority_grant, handle_authority_revoke};
use foremand::measure::{
    handle_measure_claim, handle_measure_import, handle_measure_open_verification,
    handle_measure_refresh, handle_measure_ticket,
};
use foremand::refine::{
    handle_refine_apply, handle_refine_brief, handle_refine_next, handle_refine_refresh,
};
use foremand::test_support::{
    MockIssue, MockPull, MockTrackerClient, RecordedCall, WhClient, seed_repo_catalog,
    test_daemon_config,
};
use foremand::tracker_ops::handle_design;
use foremand::{
    Clock, DaemonCore, ForemandBuilder, ForemandDaemon, InMemoryBrokerClient, RelationCompleteness,
    SidecarEndpoints, TrackerWriteClient, WriteMethod,
};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::core_rpc::{admission_log, list};

const TEST_CONFIG_YAML: &str = "\
contract: 2
control_issue: 99
merge:
  method: squash
  required_checks:
    - check
areas:
  - core
  - ui
visual_qa:
  scenario_dir: docs/scenarios
  ui_paths:
    - paths:
        - 'src/ui/**'
      recipes:
        - 'recipes/ui#main'
design:
  skill: visual-design
  sources:
    - docs/design.md
verification:
  production_environments:
    - prod
performance:
  workloads:
    - id: hot-query
      boundary: statement
      measure:
        - ./bench.sh
      input_classes:
        - medium
      budgets:
        medium:
          metric: latency
          unit: ms
          statistic: p95
          ceiling: 200
          samples: 2
          warmup: 1
          load: quiet
";

async fn build_core_and_repo(
    now_unix: i64,
    main_sha: &str,
) -> (
    TempDir,
    Arc<DaemonCore>,
    Arc<TestClock>,
    Arc<MockTrackerClient>,
) {
    let dir = TempDir::new().unwrap();
    let cfg = test_daemon_config(dir.path(), None);
    let store = Store::open_with_config(
        &cfg.db_path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
    )
    .unwrap();
    let clock = Arc::new(TestClock::new(now_unix));
    let writer = Arc::new(MockTrackerClient::new(500));
    writer.state().config_yaml = Some(TEST_CONFIG_YAML.into());
    let core = DaemonCore::new(
        cfg,
        store,
        Arc::new(InMemoryBrokerClient::new()),
        clock.clone(),
        SidecarEndpoints::in_dir(dir.path()),
    )
    .unwrap()
    .with_tracker_write(writer.clone());
    let core = Arc::new(core);

    register_app(&core, &writer, main_sha).await;

    (dir, core, clock, writer)
}

async fn register_app(core: &DaemonCore, writer: &MockTrackerClient, main_sha: &str) {
    core.store
        .upsert_repo(RepoRecord {
            repo: "acme/app".to_owned(),
            checkout_path: Some("/tmp/acme-app".to_owned()),
            default_branch: "main".to_owned(),
            default_sha: Some(main_sha.to_owned()),
            config_yaml: Some(TEST_CONFIG_YAML.to_owned()),
            config_sha: Some(sha256_hex(TEST_CONFIG_YAML.as_bytes())),
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: Some(core.clock.now_unix()),
        })
        .await
        .unwrap();
    seed_repo_catalog(core, "acme/app", "main", Some(TEST_CONFIG_YAML));

    core.set_relation_completeness("acme/app", RelationCompleteness::complete());
    seed_issue_both(
        core,
        writer,
        (99, "Control Issue"),
        "## Goal\nControl.\n",
        (Some("Task"), &[]),
    )
    .await;
}

async fn seed_issue_both(
    core: &DaemonCore,
    writer: &MockTrackerClient,
    (num, title): (u64, &str),
    body: &str,
    (issue_type, labels): (Option<&str>, &[&str]),
) {
    let lbls: Vec<String> = labels.iter().map(|s| (*s).to_owned()).collect();
    core.store
        .upsert_issue(IssueRecord {
            repo: "acme/app".to_owned(),
            number: num,
            state: "open".to_owned(),
            title: title.to_owned(),
            body: body.to_owned(),
            labels: lbls.clone(),
            milestone: Some("v1".to_owned()),
            issue_type: issue_type.map(ToOwned::to_owned),
            foreman_block_json: None,
            updated_at: core.clock.now_unix(),
        })
        .await
        .unwrap();
    let mut issue = MockIssue::new(title, body, issue_type, Some("v1"), lbls);
    issue.node["updatedAt"] = json!(format_rfc3339_utc(core.clock.now_unix()));
    writer.seed_issue("acme/app", num, issue);
}

const VISUAL_BASE: &str = "abcdef1234567890abcdef1234567890abcdef12";
const VISUAL_SCENARIO_PATH: &str = "docs/scenarios/home.json";
const DESIGN_DIRECTORY: &str = "docs/scenarios/designs/60-small-change/";
const DESIGN_SCENARIO_PATH: &str = "docs/scenarios/designs/60-small-change/screen.json";
const FOREIGN_DESIGN_PATH: &str = "docs/scenarios/designs/60-small-change/later.json";
const VISUAL_CHECKS_JSON: &[u8] = br#"{"checks":[{"id":"main"}]}"#;
const VISUAL_SCENARIO_JSON: &[u8] = br#"{
    "recipe": { "reference": "recipes/ui#main" },
    "reference": { "path": "home.png" },
    "viewport": { "width": 720, "height": 720, "scale": 1 }
}"#;
const VISUAL_ISSUE_BODY: &str = "## Goal
Deliver a small change.

## Done when
- [ ] The feature works.

## Out of scope
None.

## Choices made
- Existing note.
Source: synthetic tracker #42
Filed on 2026-01-02 at the founder's request
";

async fn attempts(core: &DaemonCore) -> Vec<RefineAttemptSummary> {
    let listed = (core.store).list_refine_attempts((None, None), i64::MAX, None, 100);
    listed.await.unwrap()
}

/// Removes and returns the outcomes of the recorded attempts, in no particular order.
async fn take_outcomes(core: &DaemonCore) -> Vec<(RefineOutcome, Option<RefineFailureCode>)> {
    let rows = attempts(core).await;
    core.store
        .write_tx(|tx| Ok(tx.execute("DELETE FROM refine_attempts", [])?))
        .await
        .unwrap();
    rows.iter()
        .map(|row| (row.outcome, row.failure_code))
        .collect()
}

async fn apply_verified(
    core: &Arc<DaemonCore>,
    mut request: RefineApplyParams,
) -> foremand::error::ForemandResult<foreman_protocol::RefineResult> {
    request.verified_sha256 = Some(sha256_hex(request.draft_body.as_bytes()));
    if !request.dry_run && request.expect_revision.is_none() {
        let held = core.store.get_issue(&request.repo, request.issue).await;
        request.expect_revision = held.unwrap().map(|issue| sha256_hex(issue.body.as_bytes()));
    }
    handle_refine_apply(core, request).await
}

fn visual_apply_request(dry_run: bool, touch: &str, declared: &[&str]) -> RefineApplyParams {
    let scenarios: String = declared
        .iter()
        .map(|path| format!("- Visual scenario: {path}\n  Rendered element: home header\n"))
        .collect();
    visual_apply_request_with_choices(dry_run, touch, &scenarios)
}

fn visual_apply_request_with_choices(
    dry_run: bool,
    touch: &str,
    choices: &str,
) -> RefineApplyParams {
    RefineApplyParams {
        repo: "acme/app".into(),
        issue: 60,
        draft_body: format!(
            "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
{choices}- Done-when coverage:
  - Item 1: implements the feature

## Foreman
```yaml
lane:
  base: \"{VISUAL_BASE}\"
  touches: [{touch}]
  reads: []
  resources: []
  run_surface: none
```
"
        ),
        verified_sha256: None,
        validate_visual: true,
        expect_revision: None,
        dry_run,
        basis: None,
        goal: None,
        today: None,
        open_pr: None,
    }
}

async fn seed_visual_apply_issue(core: &DaemonCore, writer: &MockTrackerClient) {
    seed_draft_issue(core, writer, "Task", VISUAL_ISSUE_BODY).await;
}

async fn seed_draft_issue(core: &DaemonCore, writer: &MockTrackerClient, kind: &str, body: &str) {
    let labels = ["area: ui", "priority: p1", "spec: draft"];
    let title = (60, "Small change");
    seed_issue_both(core, writer, title, body, (Some(kind), &labels)).await;
}

#[tokio::test]
async fn refine_apply_refuses_unverified_drafts_and_unconfirmed_revisions()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let writes_before = writer.write_count();
    let request = |dry_run| visual_apply_request(dry_run, "src/core/engine.rs", &[]);
    let draft = request(false).draft_body;
    let verified = sha256_hex(draft.as_bytes());
    let edited = format!("{draft}\n");
    let live = sha256_hex(VISUAL_ISSUE_BODY.as_bytes());
    let stale = "0".repeat(64);
    for (name, dry_run, revision, rule) in [
        ("live, no revision", false, None, "revision-unverified: "),
        (
            "live, stale revision",
            false,
            Some(&stale),
            "stale issue body: ",
        ),
        (
            "preview, stale revision",
            true,
            Some(&stale),
            "stale issue body: ",
        ),
    ] {
        let mut request = request(dry_run);
        request.verified_sha256 = Some(verified.clone());
        request.expect_revision = revision.cloned();
        let result = handle_refine_apply(&core, request).await?;
        assert_eq!(result.action, RefineAction::Refused, "{name}");
        assert!(result.reasons[0].starts_with(rule), "{name}: {result:?}");
        assert_eq!(writer.write_count(), writes_before, "{name}");
        let code = if revision.is_some() {
            RefineFailureCode::RevisionStale
        } else {
            RefineFailureCode::RevisionUnverified
        };
        let expected = [(RefineOutcome::RefusedConflict, Some(code))];
        assert_eq!(take_outcomes(&core).await, expected, "{name}");
    }

    for (name, dry_run, body, digest, expected) in [
        (
            "live, no digest",
            false,
            &draft,
            None,
            RefineAction::Refused,
        ),
        (
            "live, edited draft",
            false,
            &edited,
            Some(&verified),
            RefineAction::Refused,
        ),
        (
            "preview, edited draft",
            true,
            &edited,
            Some(&verified),
            RefineAction::Refused,
        ),
        (
            "preview, no digest",
            true,
            &draft,
            None,
            RefineAction::Applied,
        ),
        (
            "preview, verified",
            true,
            &draft,
            Some(&verified),
            RefineAction::Applied,
        ),
        (
            "live, verified",
            false,
            &draft,
            Some(&verified),
            RefineAction::Applied,
        ),
    ] {
        let result = handle_refine_apply(
            &core,
            RefineApplyParams {
                draft_body: body.clone(),
                verified_sha256: digest.cloned(),
                expect_revision: (!dry_run).then(|| live.clone()),
                ..request(dry_run)
            },
        )
        .await?;
        assert_eq!(result.action, expected, "{name}: {result:?}");
        assert_eq!(
            result
                .reasons
                .iter()
                .any(|reason| reason.starts_with("draft-unverified: ")),
            expected == RefineAction::Refused,
            "{name}: {result:?}"
        );
        let wrote = writer.write_count() > writes_before;
        assert_eq!(
            wrote,
            expected == RefineAction::Applied && !dry_run,
            "{name}"
        );
        let recorded = attempts(&core).await.remove(0);
        assert_eq!(
            (recorded.dry_run, recorded.apply_ms.is_some()),
            (dry_run, wrote),
            "{name}"
        );
        let expected = match (expected, dry_run) {
            (RefineAction::Refused, _) => (
                RefineOutcome::VerifierRejected,
                Some(RefineFailureCode::DraftUnverified),
            ),
            (_, true) => (RefineOutcome::DryRunOk, None),
            (_, false) => (RefineOutcome::Applied, None),
        };
        assert_eq!(take_outcomes(&core).await, [expected], "{name}");
    }
    Ok(())
}

thread_local! {
    static REFINE_EVENTS: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
}

struct RefineEvents;

impl RefineEvents {
    fn record() {
        static SUBSCRIBER: Once = Once::new();
        SUBSCRIBER.call_once(|| tracing::subscriber::set_global_default(Self).unwrap());
        REFINE_EVENTS.take();
    }
}

impl tracing::Subscriber for RefineEvents {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "foremand::refine"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(Value);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0[field.name()] = json!(format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0[field.name()] = json!(value);
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.0[field.name()] = json!(value);
            }
            fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                self.0[field.name()] = json!(value);
            }
        }
        let mut fields = Fields(json!({}));
        event.record(&mut fields);
        REFINE_EVENTS.with_borrow_mut(|events| events.push(fields.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn refine_apply_logs_counts_and_fixed_words_for_each_reviewed_draft() {
    let path_line = "Refinement path: routine";
    for (name, pr_only, dry_run, (from, to), expected) in [
        ("preview", false, true, ("", ""), Some(("routine", 0, true))),
        ("live", false, false, ("", ""), Some(("routine", 0, true))),
        (
            "PR-only host",
            true,
            true,
            ("", ""),
            Some(("routine", 0, true)),
        ),
        (
            "gap",
            false,
            true,
            ("- Evidence plan (other): Done-when checks verify.\n", ""),
            Some(("routine", 1, false)),
        ),
        (
            "path outside the fixed words",
            false,
            true,
            (path_line, "Refinement path: src/private.rs"),
            Some(("unknown", 1, false)),
        ),
        (
            "open question",
            false,
            true,
            ("## Foreman", "## Open questions\nWhich?\n\n## Foreman"),
            Some(("routine", 0, false)),
        ),
        ("malformed", false, true, ("## Foreman", "## Other"), None),
        (
            "malformed with an open question",
            false,
            true,
            ("## Foreman", "## Open questions\nWhich?\n\n## Other"),
            None,
        ),
        ("unverified", false, false, ("## Foreman", "## Other"), None),
    ] {
        let (_dir, mut core, _clock, writer) =
            build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
        Arc::get_mut(&mut core).unwrap().config.disable_auto_merge = pr_only;
        seed_visual_apply_issue(&core, &writer).await;
        let mut request = visual_apply_request(dry_run, "src/core/engine.rs", &[]);
        request.draft_body = request
            .draft_body
            .replace("reads: []", "reads: [src/core/a.rs, src/core/b.rs]")
            .replacen(from, to, 1);
        RefineEvents::record();
        let mut failing = request.clone();
        failing.goal = Some(json!({}));
        assert!(apply_verified(&core, failing).await.is_err());
        assert_eq!(REFINE_EVENTS.take().len(), 1, "{name}");
        let failed = (RefineOutcome::Error, Some(RefineFailureCode::InvalidParams));
        assert_eq!(take_outcomes(&core).await, [failed], "{name}");
        let result = if name == "unverified" {
            handle_refine_apply(&core, request).await.unwrap()
        } else {
            apply_verified(&core, request).await.unwrap()
        };
        let parsed = usize::from(expected.is_some());
        let (path, gaps, applied) = expected.unwrap_or(("unknown", 0, false));
        let findings = match name {
            "malformed" => 3,
            "malformed with an open question" => 4,
            "open question" => 1,
            _ => gaps,
        };
        let expected = [json!({
            "message": "reviewed a draft",
            "coordinator_route": if pr_only { "unattributed" } else { "interactive_roles" },
            "issue": 60,
            "dry_run": dry_run,
            "refinement_path": path,
            "parse_failed": parsed == 0,
            "touches_count": parsed,
            "unique_touch_files": parsed,
            "touched_crates_count": parsed,
            "scope_fanout_triggered": false,
            "reads_count": 2 * parsed,
            "gaps_count": gaps,
            "findings_count": findings,
            "applied": applied,
        })];
        assert_eq!(REFINE_EVENTS.take(), expected, "{name}: {result:?}");
        let code = match name {
            "malformed" | "malformed with an open question" => RefineFailureCode::DraftMalformed,
            "open question" => RefineFailureCode::DraftFindings,
            "gap" | "path outside the fixed words" => RefineFailureCode::DraftGaps,
            _ => continue,
        };
        let refused = [(RefineOutcome::RefusedGaps, Some(code))];
        assert_eq!(take_outcomes(&core).await, refused, "{name}");
    }
}

#[tokio::test]
async fn refine_apply_runs_every_check_but_never_publishes_an_unresolved_question() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    mock_visual_evidence(&writer, &[("README.md", b"# App\n")]);
    let asked = "\n## Open questions\n- Which cache?\n";
    let undecided =
        "### Decision needed, 2025-10-10 (Q1; founder)\n\nWhich delivery mode should we use?\n";
    let answered = format!(
        "{undecided}\n### Decision, 2025-10-11 (founder; D1; answers Q1)\n\nSend it once.\n"
    );
    let carried = |decisions: &str| format!("\n## Decisions\n\n{decisions}");
    let question = "open questions: ";
    let findings = Some(RefineFailureCode::DraftFindings);
    let gaps = Some(RefineFailureCode::DraftGaps);
    let ready = "priority: p1";
    for (name, recorded, footer, priority, read, code, expected) in [
        (
            "question",
            "",
            asked.to_owned(),
            ready,
            "",
            findings,
            &[question][..],
        ),
        (
            "question and a lint error",
            "",
            asked.to_owned(),
            "area: ui",
            "",
            findings,
            &[question, "priority-missing: "],
        ),
        (
            "question and a missing read",
            "",
            asked.to_owned(),
            ready,
            "docs/absent.md",
            gaps,
            &[question, "Foreman: lane-path-missing: "],
        ),
        (
            "undecided",
            undecided,
            carried(undecided),
            ready,
            "",
            findings,
            &[question, "decision-ungated: "],
        ),
        (
            "decided",
            &answered,
            carried(&answered),
            ready,
            "",
            None,
            &[],
        ),
        (
            "none",
            "",
            "\n## Open questions\nNone.\n".to_owned(),
            ready,
            "",
            None,
            &[],
        ),
        (
            "design only",
            "",
            "\n## Open questions\n- Design needed: report panel\n".to_owned(),
            ready,
            "",
            gaps,
            &["design-needed"],
        ),
    ] {
        let body = format!("{VISUAL_ISSUE_BODY}\n{recorded}");
        let labels = (Some("Task"), &["area: ui", priority, "spec: draft"][..]);
        seed_issue_both(&core, &writer, (60, "Small change"), &body, labels).await;
        let writes_before = writer.write_count();
        for dry_run in [true, false] {
            let mut request = visual_apply_request(dry_run, "README.md#install", &[]);
            request.validate_visual = false;
            request.draft_body = request
                .draft_body
                .replace("reads: []", &format!("reads: [{read}]"));
            request.draft_body.push_str(&footer);
            request.expect_revision = Some(sha256_hex(body.as_bytes()));
            let result = apply_verified(&core, request).await.unwrap();
            let name = format!("{name}, dry run {dry_run}: {result:?}");
            let revision = sha256_hex(body.as_bytes());
            assert_eq!(result.revision_before, Some(revision), "{name}");
            let anchor = "lane-anchor-unverified: ";
            assert!(
                result.warnings.iter().any(|text| text.starts_with(anchor)),
                "{name}"
            );
            assert_eq!(result.gaps.is_empty(), code != gaps, "{name}");
            assert_eq!(result.findings.len(), expected.len(), "{name}");
            for text in expected {
                let mut found = result.findings.iter();
                assert!(found.any(|finding| finding.contains(text)), "{name}");
            }
            let outcome = match (code, dry_run) {
                (Some(_), _) => RefineOutcome::RefusedGaps,
                (None, true) => RefineOutcome::DryRunOk,
                (None, false) => RefineOutcome::Applied,
            };
            assert_eq!(take_outcomes(&core).await, [(outcome, code)], "{name}");
            let wrote = writer.write_count() > writes_before;
            assert_eq!(wrote, code.is_none() && !dry_run, "{name}");
        }
    }
}

#[tokio::test]
async fn refine_apply_records_a_malformed_draft_despite_its_other_findings() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let writes_before = writer.write_count();
    let design = "\n## Open questions\n- Design needed: report panel\n- Which cache?\n";
    let question = "open questions: ";
    let heading = "malformed decision heading: ";
    let impossible = "- Existing note.\n\n### Decision needed, 2025-02-30 (Q1; founder)\n";
    let undecided = "\n## Decisions\n### Decision needed, 2025-1-1\n";
    for (name, (from, to), footer, gaps, expected) in [
        (
            "design, question and heading",
            ("", ""),
            format!("{design}{undecided}"),
            1,
            &["design-needed", question, heading][..],
        ),
        (
            "design, question and missing Foreman",
            ("## Foreman", "## Other"),
            design.to_owned(),
            1,
            &["design-needed", question, "missing Foreman"],
        ),
        (
            "impossible date in Choices made",
            (
                "- Done-when coverage:\n  - Item 1: implements the feature\n",
                impossible,
            ),
            String::new(),
            0,
            &[question, heading],
        ),
    ] {
        for dry_run in [true, false] {
            let mut request = visual_apply_request(dry_run, "README.md", &[]);
            request.draft_body = request.draft_body.replacen(from, to, 1) + &footer;
            let result = apply_verified(&core, request).await.unwrap();
            assert!(result.revision_before.is_none(), "{name}: {result:?}");
            assert_eq!(result.gaps.len(), gaps, "{name}: {result:?}");
            for text in expected {
                let mut found = result.findings.iter();
                assert!(
                    found.any(|finding| finding.contains(text)),
                    "{name}, {text}: {result:?}"
                );
            }
            let code = Some(RefineFailureCode::DraftMalformed);
            let refused = [(RefineOutcome::RefusedGaps, code)];
            assert_eq!(take_outcomes(&core).await, refused, "{name}");
            assert_eq!(writer.write_count(), writes_before, "{name}");
        }
    }
}

#[tokio::test]
async fn refine_apply_previews_every_independent_defect_in_one_pass() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let body = VISUAL_ISSUE_BODY
        .replace(
            "- [ ] The feature works.\n",
            "- [ ] The feature works for every saved report.\n- [ ] The report loads.\n",
        )
        .replace("Existing note.", "Check the budget before release.");
    let labels = (Some("Task"), &["area: ui", "spec: draft"][..]);
    seed_issue_both(&core, &writer, (60, "Small change"), &body, labels).await;
    let mut request = visual_apply_request_with_choices(
        true,
        "src/ui/home.tsx",
        "- Check the budget after release.\n- Alternatives: one or two.\n",
    );
    for (from, to) in [
        (
            "Refinement path: routine",
            "Check the budget before release.",
        ),
        ("- Existing note.\n", ""),
        (
            "implements the feature",
            "narrowed: \"works for every saved report\" partly",
        ),
    ] {
        request.draft_body = request.draft_body.replace(from, to);
    }
    request.draft_body += "\n## Open questions\nDesign needed: report panel\n";
    let result = apply_verified(&core, request).await.unwrap();
    assert_eq!(result.action, RefineAction::Refused);
    for rule in [
        "design-needed",
        "refinement-path",
        "selected-shape",
        "visual-scenario-missing",
        "visual-scenario-unvalidated",
        "done-when-unmapped",
        "choice-contradiction",
        "scope-amendment-unauthorized",
    ] {
        let gaps: Vec<_> = result.gaps.iter().filter(|gap| gap.rule == rule).collect();
        let [gap] = gaps.as_slice() else {
            panic!("{rule}: {result:?}");
        };
        let finding = format!("{}: {}", gap.section.as_str(), gap.message);
        assert!(result.findings.contains(&finding), "{rule}: {result:?}");
    }
    let has = |list: &[String], rule: &str| list.iter().any(|text| text.starts_with(rule));
    assert!(has(&result.findings, "priority-missing: "), "{result:?}");
    let warning = "done-when-amendment-unauthorized: ";
    assert!(has(&result.warnings, warning) && !has(&result.findings, warning));
    assert_eq!(writer.write_count(), 0);
}

#[tokio::test]
async fn refine_apply_reads_wrapped_labels_and_stores_them_plain() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let png = foreman_test_support::make_seeded_png(1, 1, 42);
    mock_visual_evidence(
        &writer,
        &[
            (VISUAL_SCENARIO_PATH, VISUAL_SCENARIO_JSON),
            ("docs/scenarios/home.png", &png),
            ("recipes/ui/checks.json", VISUAL_CHECKS_JSON),
        ],
    );
    for (marker, path, evidence) in [
        ("-", "**Refinement path:** bug", "`Evidence plan (bug):`"),
        ("*", "`Refinement path`: `bug`", "**Evidence plan (bug)**:"),
        (
            "+",
            "__Refinement path: bug__",
            "**`Evidence plan (bug):`**",
        ),
    ] {
        let body = VISUAL_ISSUE_BODY.replace("- Existing", "- **Limit:** Existing");
        seed_draft_issue(&core, &writer, "Bug", &body).await;
        let mut request = visual_apply_request_with_choices(
            false,
            "`src/ui/home.tsx`",
            &format!(
                "{marker} {path}\n{marker} **Callers:** `src/ui/app.tsx#App`\n{marker} **Visual scenario:** `{VISUAL_SCENARIO_PATH}`\n  **Rendered element:** header\n"
            ),
        );
        request.draft_body = request
            .draft_body
            .replace("- Refinement path: routine\n", "")
            .replace("- Existing", "- **Limit:** Existing")
            .replace("Evidence plan (other):", evidence)
            .replace("Done-when coverage:", "**Done-when coverage:**")
            .replace("Item 1:", "**Item 1:**");
        let result = apply_verified(&core, request).await.unwrap();
        assert_eq!(result.action, RefineAction::Applied, "{path}: {result:?}");
        let stored = core.store.get_issue("acme/app", 60).await.unwrap();
        let stored = stored.unwrap().body;
        for text in [
            "Refinement path: ",
            "- Evidence plan (bug): Done-when",
            "- Limit: Existing note.",
            "Callers: `src/ui/app.tsx#App`",
            "- Done-when coverage:\n  - Item 1: implements the feature",
        ] {
            assert!(stored.contains(text), "{text}: {stored}");
        }
        let lane = valid_foreman_block(&stored).unwrap().lane.unwrap();
        assert_eq!(lane.touches, ["src/ui/home.tsx"]);
    }
}

#[tokio::test]
async fn refine_apply_keeps_every_item_of_an_indented_done_when() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let done = "## Done when\n  - [ ] The feature works.\n  - [ ] The report loads.\n";
    let mut request = visual_apply_request(false, "src/core/engine.rs", &[]);
    request.draft_body = request.draft_body.replace(
        "implements the feature\n",
        "implements the feature\n  - Item 2: loads the report\n",
    );
    request.draft_body += &format!(
        "\n{done}\n## Decisions\n### Decision, 2025-10-12 (founder)\n\nLoad the report.\n"
    );
    let result = apply_verified(&core, request).await.unwrap();
    assert_eq!(result.action, RefineAction::Applied, "{result:?}");
    let stored = core.store.get_issue("acme/app", 60).await.unwrap();
    let stored = stored.unwrap().body;
    assert!(stored.contains(done), "{stored}");
}

#[tokio::test]
async fn refine_apply_counts_a_wrapped_narrowing_as_a_scope_amendment() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let body = VISUAL_ISSUE_BODY.replace("The feature works.", "The feature works for reports.");
    seed_draft_issue(&core, &writer, "Task", &body).await;
    let row = "**Item 1:** `narrowed:` \"The feature works for reports.\" partly";
    let mut request = visual_apply_request(true, "src/core/engine.rs", &[]);
    request.draft_body = request
        .draft_body
        .replace("Item 1: implements the feature", row);
    let refusals = draft_refusals(&core, request).await;
    assert_eq!(refusals, ["scope-amendment-unauthorized"]);
}

#[tokio::test]
async fn refine_apply_ignores_only_unchanged_read_only_sections() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let body = format!(
        "## Why\nReports  matter &amp; help.\n\n{VISUAL_ISSUE_BODY}\n## Production effects\nNone.\n"
    );
    seed_draft_issue(&core, &writer, "Task", &body).await;
    let copies = "## Why\nReports  matter &amp; help.\n\n## Out of scope\nNone.\n\n## Production effects\nNone.\n";
    for (copied, changed) in [
        ("## Goal\r\n\r\nDeliver a small change.  \r\n", None),
        (copies, None),
        ("## Goal\nMore.\n", Some("Goal")),
        ("## Goal\n    Deliver a small change.\n", Some("Goal")),
        ("## Why\n", Some("Why")),
        (
            "## Out of scope\nNone. Except tests.\n",
            Some("Out of scope"),
        ),
        ("## Production effects\n", Some("Production effects")),
        ("## Goal\nMore.\n\n## Notes\n", Some("Goal")),
    ] {
        let malformed = copied.contains("## Notes");
        let mut request = visual_apply_request(true, "src/core/engine.rs", &[]);
        request.draft_body = format!("{copied}\n{}", request.draft_body);
        let result = apply_verified(&core, request).await.unwrap();
        let prefix = "read-only section changed: ";
        let findings = result.findings.iter();
        let found: Vec<_> = findings.filter_map(|f| f.strip_prefix(prefix)).collect();
        assert_eq!(found.len(), changed.iter().len(), "{result:?}");
        assert!(
            found
                .iter()
                .zip(changed)
                .all(|(f, name)| f.starts_with(name))
        );
        assert_eq!(result.findings.len() > found.len(), malformed, "{result:?}");
        let applied = result.action == RefineAction::Applied;
        assert_eq!(applied, changed.is_none(), "{result:?}");
    }
}

#[tokio::test]
async fn refine_brief_scaffolds_a_draft_from_the_issue() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let choices = "- Existing note.\n  Continued\nlazily.\n- Done-when coverage:\n  - Item 1: old row\n- Usage sketch:\n  ```rust\n  run();\n  ```\nSource: synthetic tracker #42\n";
    let body = format!(
        "## Goal\nLoad.\n\n## Done when\n- [ ] It loads.\n- [x] It saves.\n\n## Out of scope\nNone.\n\n## Choices made\n{choices}"
    );
    let indented = body
        .replace(
            "- Existing note.\n  Continued\nlazily.",
            "  - Existing note.",
        )
        .replace("- Done-when", "  - Done-when")
        .replace("  - Item", "    - Item")
        .replace(
            "- Usage sketch:\n  ```rust\n  run();\n  ```",
            "  - Limit: one.",
        );
    let with_intro = indented.replace("  - Existing", "  Intro.\n\n  - Existing");
    let full = [
        "Existing note. Continued lazily.",
        "Usage sketch: ```rust run(); ```",
    ];
    let short = ["Existing note.", "Limit: one."];
    for (issue_type, body, choices) in [
        ("Bug", &body, full),
        ("Task", &body, full),
        ("Bug", &indented, short),
        ("Bug", &with_intro, short),
    ] {
        seed_draft_issue(&core, &writer, issue_type, body).await;
        let result = handle_refine_brief(
            &core,
            RefineBriefParams {
                repo: "acme/app".into(),
                issue: 60,
                goal: None,
                force: false,
                today: None,
                open_pr: None,
            },
        )
        .await
        .unwrap();
        let context = result.context.unwrap();
        assert_eq!(context.body, *body);
        assert_eq!(context.body_revision, sha256_hex(body.as_bytes()));
        assert_eq!(context.issue_type.as_deref(), Some(issue_type));
        assert!(context.visual_qa.is_some());
        assert!(json!(context).get("production_effect_paths").is_none());
        let brief = result.brief.unwrap();
        assert_eq!(context.main, VISUAL_BASE);
        assert_eq!(brief.main, VISUAL_BASE[..7]);
        assert_eq!(brief.issue.issue_type.as_deref(), Some(issue_type));
        assert_eq!(brief.issue.done_when_count, Some(2));
        assert_eq!(brief.issue.existing_choices, choices);
        let mut payload = json!(brief);
        validate_command_result("refine", &payload).unwrap();
        for field in ["issue_type", "existing_choices", "done_when_count"] {
            payload["issue"].as_object_mut().unwrap().remove(field);
        }
        validate_command_result("refine", &payload).unwrap();
        serde_json::from_value::<foreman_protocol::RefineBriefPayload>(payload).unwrap();

        let bug = issue_type == "Bug";
        let template = brief.template;
        for (text, present) in [
            ("<!-- Bug: ", bug),
            ("- Evidence plan (bug):\n", bug),
            ("- Callers:\n", true),
            ("  base: \"abcdef1\"\n  touches: []\n", true),
            ("old row", false),
        ] {
            assert_eq!(template.contains(text), present, "{text}: {template}");
        }

        let apply = |draft_body: String| {
            let request = RefineApplyParams {
                draft_body,
                validate_visual: false,
                ..visual_apply_request(true, "", &[])
            };
            apply_verified(&core, request)
        };
        let unfilled = apply(template.clone()).await.unwrap();
        assert_eq!(unfilled.action, RefineAction::Refused, "{unfilled:?}");
        let touched = template.replace("touches: []", "touches: [src/core/a.rs]");
        let unfilled = apply(touched.clone()).await.unwrap();
        let rules: Vec<_> = unfilled.gaps.iter().map(|gap| gap.rule.as_str()).collect();
        let mut missing = if bug {
            vec!["evidence-plan", "callers-required"]
        } else {
            vec!["refinement-path"]
        };
        missing.extend(["done-when-unmapped"; 2]);
        assert_eq!(rules, missing);
        let filled = touched
            .replace("<routine|feature|bug|refactor|architecture>", "feature")
            .replace("<bug|refactor|risky change|other>", "other")
            .replace("):\n", "): it fails\n")
            .replace("- Callers:\n", "- Callers: src/core/a.rs#load\n")
            .replace("Item 1:", "Item 1: loads")
            .replace("Item 2:", "Item 2: saves");
        let applied = apply(filled).await.unwrap();
        assert_eq!(applied.action, RefineAction::Applied, "{applied:?}");
        assert_eq!(applied.choices.kept, brief.issue.existing_choices);
    }
}

async fn draft_refusals(core: &Arc<DaemonCore>, request: RefineApplyParams) -> Vec<String> {
    let result = apply_verified(core, request).await.unwrap();
    let refusals: Vec<_> = if result.gaps.is_empty() {
        result
            .findings
            .iter()
            .map(|finding| finding.split(':').next().unwrap_or(finding).to_owned())
            .collect()
    } else {
        result.gaps.iter().map(|gap| gap.rule.clone()).collect()
    };
    assert_eq!(
        result.action == RefineAction::Applied,
        refusals.is_empty(),
        "{result:?}"
    );
    refusals
}

#[tokio::test]
async fn refine_apply_requires_a_scope_rationale_beyond_the_fanout_limits() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let files = |count: usize| -> Vec<String> {
        (0..count)
            .map(|index| format!("crates/a/src/f{index}.rs"))
            .collect()
    };
    let anchored: Vec<_> = files(12)
        .into_iter()
        .chain((0..3).map(|index| format!("crates/a/src/f0.rs#symbol{index}")))
        .collect();
    let paths = |paths: &[&str]| -> Vec<String> { paths.iter().map(|p| (*p).to_owned()).collect() };
    for (touches, unique_files, buckets, fanout) in [
        (anchored, 12, 1, false),
        (files(13), 13, 1, true),
        (
            paths(&[
                "crates/a/x.rs",
                "packages/b/y.ts",
                "AGENTS.md",
                "Cargo.toml",
            ]),
            4,
            3,
            false,
        ),
        (
            paths(&[
                "crates/a/x.rs",
                "crates/b/x.rs",
                "packages/b/y.ts",
                "AGENTS.md",
            ]),
            4,
            4,
            true,
        ),
    ] {
        for rationale in ["", "- Scope rationale: one indivisible rename\n"] {
            RefineEvents::record();
            let refusals = draft_refusals(
                &core,
                visual_apply_request_with_choices(true, &touches.join(", "), rationale),
            )
            .await;
            let expected: &[&str] = if fanout && rationale.is_empty() {
                &["scope-fanout"]
            } else {
                &[]
            };
            assert_eq!(refusals, expected, "{touches:?} {rationale}");
            let events = REFINE_EVENTS.take();
            let [event] = events.as_slice() else {
                panic!("expected one event: {events:?}");
            };
            assert_eq!(event["unique_touch_files"], unique_files, "{touches:?}");
            assert_eq!(event["touched_crates_count"], buckets, "{touches:?}");
            assert_eq!(event["scope_fanout_triggered"], fanout, "{touches:?}");
        }
    }
}

#[tokio::test]
async fn refine_apply_requires_callers_on_non_routine_paths() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let shape = "- Usage sketch:\n  ```rust\n  engine.run();\n  ```\n- Settled by: AGENTS.md\n- Commit boundary: none (read-only)\n";
    for (path, evidence, extra) in [
        ("routine", "other", ""),
        ("feature", "other", ""),
        ("bug", "bug", ""),
        ("refactor", "refactor", ""),
        ("architecture", "risky change", shape),
    ] {
        for (callers, accepted) in [
            ("", false),
            ("- Callers: none.\n", false),
            ("- Callers: none (isolated new module)\n", true),
            ("- Callers: src/foo.rs#bar\n", true),
        ] {
            let choices = format!("{callers}{extra}");
            let mut request = visual_apply_request_with_choices(true, "src/core/a.rs", &choices);
            request.draft_body = request
                .draft_body
                .replace("path: routine", &format!("path: {path}"))
                .replace("plan (other)", &format!("plan ({evidence})"));
            let refusals = draft_refusals(&core, request).await;
            let expected: &[&str] = if accepted || path == "routine" {
                &[]
            } else {
                &["callers-required"]
            };
            assert_eq!(refusals, expected, "{path} {callers:?}");
        }
    }
}

#[tokio::test]
async fn refine_apply_accepts_scope_and_commit_markers_only_in_choices() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let wide = visual_apply_request(
        true,
        "crates/a/x.rs, crates/b/x.rs, crates/c/x.rs, docs/x.md",
        &[],
    );
    let mut architecture = visual_apply_request_with_choices(
        true,
        "src/core/engine.rs",
        "- Callers: src/core/engine.rs#run\n- Usage sketch:\n  ```rust\n  engine.run();\n  ```\n- Settled by: AGENTS.md\n",
    );
    architecture.draft_body = architecture
        .draft_body
        .replace("path: routine", "path: architecture")
        .replace("plan (other)", "plan (risky change)");
    for (request, marker, rule) in [
        (wide, "Scope rationale:", "scope-fanout"),
        (
            architecture,
            "Commit boundary:",
            "architecture-commit-boundary",
        ),
    ] {
        let bullet = format!("- {marker} none (read-only)\n");
        let dated = format!("\n### Decision, 2025-10-12 (founder; D1)\n\n{bullet}");
        for (name, choices, footer, expected) in [
            ("absent", String::new(), String::new(), Some(rule)),
            (
                "blank",
                format!("- {marker}   \n"),
                String::new(),
                Some(rule),
            ),
            ("present", bullet.clone(), String::new(), None),
            (
                "dated decision in Choices made",
                dated.clone(),
                String::new(),
                Some("choices-after-decision"),
            ),
            (
                "dated decision in Decisions",
                String::new(),
                format!("\n## Decisions\n{dated}"),
                Some(rule),
            ),
        ] {
            let mut request = request.clone();
            request.draft_body = request
                .draft_body
                .replace("\n## Foreman", &format!("{choices}\n## Foreman"))
                + &footer;
            let refusals = draft_refusals(&core, request).await;
            assert_eq!(
                refusals,
                expected.into_iter().collect::<Vec<_>>(),
                "{marker} {name}"
            );
        }
    }
}

#[tokio::test]
async fn refine_apply_preserves_carried_decisions() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let decisions = "\
### Decision needed, 2025-10-10 (Q1; founder)

Which delivery mode should we use?

### Decision needed, 2025-10-10 (Q2; founder)

Who should receive the report?

### Decision, 2025-10-11 (founder; D1; answers Q1, Q2)

Send the report to the operator at the end of each run.

### Resolved by #42

The operator can already receive reports.
";
    let original = format!("{VISUAL_ISSUE_BODY}\n{decisions}");
    let new_decision = "### Decision, 2025-10-12 (founder; D2)\n\nRetain reports for one week.\n";
    let new_question = "Decision needed, 2025-10-10 (Q3; founder)";
    let new_resolution = "Resolved by #43";
    for (name, footer, expected) in [
        ("carried", format!("\n## Decisions\n\n{decisions}"), Ok(0)),
        ("omitted", String::new(), Ok(0)),
        (
            "new dated decision",
            format!("\n## Decisions\n\n{decisions}\n{new_decision}"),
            Ok(1),
        ),
        (
            "unrecorded question on the same date, resolved in the draft",
            format!(
                "\n## Decisions\n\n{decisions}\n### {new_question}\n\nWhere should we store reports?\n\n### Decision, 2025-10-12 (founder; D2; answers Q3)\n\nStore reports locally.\n"
            ),
            Err(new_question),
        ),
        (
            "unrecorded resolution marker",
            format!("\n## Decisions\n\n{decisions}\n### {new_resolution}\n"),
            Err(new_resolution),
        ),
    ] {
        seed_issue_both(
            &core,
            &writer,
            (60, "Small change"),
            &original,
            (Some("Task"), &["area: ui", "priority: p1", "spec: draft"]),
        )
        .await;

        let writes_before = writer.write_count();
        let mut request = visual_apply_request(true, "src/core/engine.rs", &[]);
        request.draft_body.push_str(&footer);
        let preview = apply_verified(&core, request.clone()).await?;
        assert_eq!(writer.write_count(), writes_before, "{name}");

        request.dry_run = false;
        let applied = apply_verified(&core, request).await?;
        let stored = core
            .store
            .get_issue("acme/app", 60)
            .await?
            .ok_or("missing issue")?;
        match expected {
            Ok(added) => {
                let expected_counts = RefineDecisionCounts { kept: 4, added };
                for result in [&preview, &applied] {
                    assert_eq!(result.action, RefineAction::Applied, "{name}: {result:?}");
                    assert_eq!(result.decisions.as_ref(), Some(&expected_counts), "{name}");
                }
                assert_eq!(preview.revision_after, applied.revision_after, "{name}");
                assert!(stored.body.contains(decisions), "{name}: {}", stored.body);
                assert_eq!(stored.body.matches(new_decision).count(), added, "{name}");
                for heading in decisions.lines().filter(|line| line.starts_with("### ")) {
                    assert_eq!(stored.body.matches(heading).count(), 1, "{name}: {heading}");
                }
            }
            Err(heading) => {
                for result in [&preview, &applied] {
                    assert_eq!(result.action, RefineAction::Refused, "{name}: {result:?}");
                    assert!(
                        result
                            .findings
                            .iter()
                            .any(|finding| finding.contains(heading)),
                        "{name}: {result:?}"
                    );
                }
                assert_eq!(writer.write_count(), writes_before, "{name}");
                assert_eq!(stored.body, original, "{name}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn refine_apply_requires_a_dated_decision_to_change_done_when()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let resolution = "### Resolved by #42\n\nThe operator can already receive reports.\n";
    let original = format!("{VISUAL_ISSUE_BODY}\n{resolution}");
    seed_issue_both(
        &core,
        &writer,
        (60, "Small change"),
        &original,
        (Some("Task"), &["area: ui", "priority: p1", "spec: draft"]),
    )
    .await;
    let addition = "- [ ] The operator receives a report.";
    for (decision, expected) in [
        ("", RefineAction::Refused),
        (
            "### Decision, 2025-10-12 (founder) ###\n\nRequire sending the report.\n",
            RefineAction::Applied,
        ),
    ] {
        let writes_before = writer.write_count();
        let mut request = visual_apply_request(false, "src/core/engine.rs", &[]);
        request.draft_body = request.draft_body.replace(
            "  - Item 1: implements the feature\n",
            "  - Item 1: implements the feature\n  - Item 2: sends the report\n",
        );
        request.draft_body.push_str(&format!(
            "\n## Done when\n\n- [ ] The feature works.\n{addition}\n\n## Decisions\n\n{resolution}\n{decision}"
        ));
        let result = apply_verified(&core, request).await?;
        assert_eq!(result.action, expected, "{result:?}");
        if expected == RefineAction::Refused {
            assert!(
                result
                    .gaps
                    .iter()
                    .any(|gap| gap.rule == "done-when-decision")
            );
            assert_eq!(writer.write_count(), writes_before);
        } else {
            let stored = core
                .store
                .get_issue("acme/app", 60)
                .await?
                .ok_or("missing issue")?;
            assert!(stored.body.contains(addition), "{}", stored.body);
        }
    }
    Ok(())
}

#[tokio::test]
async fn spec_hash_marks_a_widened_ready_issue_refinable() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let marker = format!("<!-- foreman-intake: {} -->", "a".repeat(64));
    let body = VISUAL_ISSUE_BODY.replace(
        "## Done when",
        &format!("~~~text\n{marker}\n~~~\n\n## Done when"),
    );
    seed_issue_both(
        &core,
        &writer,
        (60, "Small change"),
        &format!("{marker}\n\n{body}"),
        (Some("Task"), &["area: ui", "priority: p1", "spec: draft"]),
    )
    .await;
    let applied = apply_verified(
        &core,
        visual_apply_request(false, "src/core/engine.rs", &[]),
    )
    .await
    .unwrap();
    assert_eq!(applied.action, RefineAction::Applied, "{applied:?}");
    let stored = core.store.get_issue("acme/app", 60).await.unwrap().unwrap();
    let hash = compute_spec_hash(&stored.body);
    let lane = valid_foreman_block(&stored.body).unwrap().lane.unwrap();
    assert_eq!(lane.spec_hash.as_deref(), Some(hash.as_str()));
    let plan = core.plan_repo("acme/app", None, None).await.unwrap().plan;
    assert!(plan.ready.iter().any(|issue| issue.number == 60));

    seed_issue_both(
        &core,
        &writer,
        (60, "Small change"),
        &stored.body.replace(
            "Deliver a small change.",
            "Deliver a small change and support batch operation.",
        ),
        (Some("Task"), &["area: ui", "priority: p1", "spec: ready"]),
    )
    .await;
    let plan = core.plan_repo("acme/app", None, None).await.unwrap().plan;
    assert!(plan.refinable.iter().any(|issue| issue.number == 60));
    assert!(!plan.ready.iter().any(|issue| issue.number == 60));

    let next = handle_refine_next(
        &core,
        serde_json::from_value(json!({ "repo": "acme/app", "count": 1 })).unwrap(),
    )
    .await
    .unwrap();
    assert!(
        next.next
            .iter()
            .any(|entry| entry.issue == 60 && entry.disposition == RefineDisposition::Redraft)
    );

    let head = "b".repeat(40);
    let repo = RepoRecord {
        default_sha: Some(head.clone()),
        ..core.store.get_repo("acme/app").await.unwrap().unwrap()
    };
    core.store.upsert_repo(repo).await.unwrap();
    writer.state().compare_responses.insert(
        format!("{}...{head}", lane.base),
        json!({
            "status": "ahead",
            "files": [{ "filename": "src/core/engine.rs" }],
            "total_commits": 1
        }),
    );
    let refreshed = handle_refine_refresh(
        &core,
        serde_json::from_value(json!({ "repo": "acme/app", "issue": 60 })).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(refreshed.action, RefineAction::Refreshed, "{refreshed:?}");
    assert_eq!(refreshed.cleared.len(), 1);
    let stored = core.store.get_issue("acme/app", 60).await.unwrap().unwrap();
    let lane = valid_foreman_block(&stored.body).unwrap().lane.unwrap();
    assert_eq!(lane.base, &head[..7]);
    assert_eq!(lane.spec_hash.as_deref(), Some(hash.as_str()));
    assert_ne!(hash, compute_spec_hash(&stored.body));
    let plan = core.plan_repo("acme/app", None, None).await.unwrap().plan;
    assert!(plan.refinable.iter().any(|issue| issue.number == 60));
}

#[tokio::test]
async fn refine_visual_validation_accepts_acceptance_inputs_under_ui_globs()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let mut repo = core
        .store
        .get_repo("acme/app")
        .await?
        .ok_or("missing repo")?;
    let config = TEST_CONFIG_YAML
        .replace("docs/scenarios", "web/scenarios")
        .replace("src/ui/**", "web/**");
    repo.config_sha = Some(sha256_hex(config.as_bytes()));
    repo.config_yaml = Some(config.clone());
    core.store.upsert_repo(repo).await?;
    writer.state().config_yaml = Some(config);
    seed_visual_apply_issue(&core, &writer).await;
    for dry_run in [true, false] {
        let request = visual_apply_request(dry_run, "web/scenarios/new-screen.json#state", &[]);
        let result = apply_verified(&core, request).await?;
        assert_eq!(result.action, RefineAction::Applied, "{result:?}");
        if dry_run {
            assert_eq!(writer.write_count(), 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn refine_apply_previews_what_would_withhold_an_acceptance_only_pull()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let mut repo = core.store.get_repo("acme/app").await?.ok_or("no repo")?;
    let companion = "  generated_acceptance:\n    - path: e2e/seed.json\n      recipes: ['recipes/ui#main']\ndesign:\n";
    let config = TEST_CONFIG_YAML.replace("design:\n", companion);
    repo.config_sha = Some(sha256_hex(config.as_bytes()));
    repo.config_yaml = Some(config.clone());
    core.store.upsert_repo(repo).await?;
    writer.state().config_yaml = Some(config);
    seed_visual_apply_issue(&core, &writer).await;
    let unpaired = "visual-companion-unpaired: e2e/seed.json: also touch the associated recipes/ui/checks.json";
    let unmatched = "visual-acceptance-unmatched: src/x.rs: ";
    let unmatched_glob = "visual-acceptance-unmatched: recipes/ui/*: ";
    let allowlist = "visual-allowlist-modified: .github/foreman.yml: ";
    let rules = ["visual-companion-unpaired", "visual-acceptance-unmatched"];
    for (touches, gaps, warned) in [
        ("e2e/seed.json, recipes/ui/checks.json", &[][..], false),
        ("e2e/seed.json, 'recipes/ui/*'", &[unmatched_glob], false),
        ("e2e/seed.json", &[unpaired], false),
        ("'e2e/*.json'", &[unpaired], false),
        ("'e2e/**#seed'", &[unpaired], false),
        ("'e2e/*.json', 'recipes/ui/*'", &[], false),
        ("'e2e/*.yml'", &[], false),
        ("'.github/*'", &[], true),
        (
            "e2e/seed.json, recipes/ui/checks.json, src/x.rs",
            &[unmatched],
            false,
        ),
        ("e2e/seed.json, src/x.rs", &[unpaired, unmatched], false),
        (".github/foreman.yml", &[], true),
        (".github/foreman.yml, src/x.rs", &[unmatched], true),
        (
            "'e2e/*.json', 'recipes/ui/*', src/x.rs",
            &[unmatched],
            false,
        ),
        ("'recipes/*/SKILL.md', src/x.rs", &[unmatched], false),
        ("'.github/*', src/x.rs", &[unmatched], true),
        ("'docs/scenarios/*', src/x.rs", &[unmatched], false),
        ("'docs/**', src/x.rs", &[], false),
        ("'src/ui/**', src/x.rs", &[], false),
        ("src/x.rs", &[], false),
    ] {
        let mut request = visual_apply_request(true, touches, &[]);
        for validate_visual in [true, false] {
            request.validate_visual = validate_visual;
            let result = apply_verified(&core, request.clone()).await?;
            let found: Vec<_> = result
                .gaps
                .iter()
                .filter(|gap| rules.contains(&gap.rule.as_str()))
                .collect();
            assert_eq!(found.len(), gaps.len(), "{touches}: {result:?}");
            for (gap, expected) in found.iter().zip(gaps) {
                assert!(gap.message.starts_with(expected), "{touches}: {gap:?}");
            }
            let warnings = result.warnings.iter();
            let warnings = warnings.filter(|text| text.starts_with(allowlist)).count();
            assert_eq!(warnings, usize::from(warned), "{touches}: {result:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn refine_apply_previews_the_screen_rejections_that_a_ui_pull_would_meet()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let checks = ("recipes/ui/checks.json", VISUAL_CHECKS_JSON);
    let missing = "visual-screen-rejected: recipes/ui#main: no_eligible_scenario";
    let unsupported = "visual-screen-rejected: docs/scenarios/home.json: unsupported_scenario";
    for (files, touch, expected) in [
        (vec![checks], "src/ui/home.tsx", &[missing][..]),
        (
            vec![checks, (VISUAL_SCENARIO_PATH, VISUAL_SCENARIO_JSON)],
            "src/ui/home.tsx",
            &[unsupported, missing],
        ),
        (vec![checks], "src/core/engine.rs", &[]),
    ] {
        mock_visual_evidence(&writer, &files);
        let request = visual_apply_request(true, touch, &[]);
        let warnings = apply_verified(&core, request).await?.warnings;
        let screens = warnings.iter().filter(|w| w.starts_with("visual-screen"));
        assert_eq!(
            screens.collect::<Vec<_>>(),
            expected,
            "{touch}: {warnings:?}"
        );
    }
    Ok(())
}

const GITLINK: &[u8] = b"gitlink";

fn mock_visual_evidence(writer: &MockTrackerClient, files: &[(&str, &[u8])]) {
    let mut trees = BTreeMap::<String, BTreeMap<String, Value>>::new();
    let mut blobs = BTreeMap::new();
    let text = |bytes: &[u8]| json!({"text": String::from_utf8_lossy(bytes), "isTruncated": false});
    let texts = files
        .iter()
        .map(|(path, bytes)| ((*path).to_owned(), text(bytes)));
    let texts: BTreeMap<_, _> = texts.collect();
    let lists_root = files.iter().any(|(path, _)| !path.contains('/'));
    for (index, (path, bytes)) in files.iter().enumerate() {
        let oid = format!("{:040x}", index + 1);
        let (mut directory, name) = path.rsplit_once('/').unwrap_or(("", path));
        trees.entry(directory.into()).or_default().insert(
            name.into(),
            json!({
                "name": name, "mode": if *bytes == GITLINK { 0o160000 } else { 0o100644 }, "oid": oid, "size": bytes.len()
            }),
        );
        blobs.insert(oid.clone(), json!({
            "encoding": "base64", "sha": oid, "size": bytes.len(), "content": STANDARD.encode(bytes)
        }));
        while let Some((parent, name)) = directory.rsplit_once('/') {
            trees.entry(parent.into()).or_default().insert(
                name.into(),
                json!({
                    "name": name, "mode": 0o040000, "oid": VISUAL_BASE, "size": 0
                }),
            );
            directory = parent;
        }
        if lists_root && !directory.is_empty() {
            trees.entry(String::new()).or_default().insert(
                directory.into(),
                json!({
                    "name": directory, "mode": 0o040000, "oid": VISUAL_BASE, "size": 0
                }),
            );
        }
    }
    writer.override_response(Arc::new(move |_, _, call| match call {
        RecordedCall::GraphqlQuery(query, variables)
            if query.starts_with("query VisualQaScenarios") =>
        {
            let paths = variables.as_object().unwrap().iter();
            let entries: serde_json::Map<_, _> = paths
                .filter_map(|(name, expr)| {
                    let index = name.strip_prefix("path")?;
                    let (_, path) = expr.as_str().unwrap().split_once(':').unwrap();
                    Some((format!("entry{index}"), texts.get(path)?.clone()))
                })
                .collect();
            Some(Ok(json!({ "repository": entries })))
        }
        RecordedCall::GraphqlQuery(query, variables)
            if query.starts_with("query RefineVisualTree")
                || query.starts_with("query VisualQaTree") =>
        {
            let expr = variables["expr"].as_str().unwrap();
            let (sha, path) = expr.split_once(':').unwrap();
            assert_eq!(sha, VISUAL_BASE);
            let object = trees
                .get(path)
                .map(|tree| json!({ "entries": tree.values().rev().collect::<Vec<_>>() }));
            Some(Ok(json!({ "repository": { "object": object } })))
        }
        RecordedCall::RestGet(path) => {
            let oid = path.strip_prefix("/repos/acme/app/git/blobs/")?;
            blobs.get(oid).cloned().map(Ok)
        }
        _ => None,
    }));
}

#[tokio::test]
async fn refine_apply_checks_lane_paths_in_the_pinned_tree() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let files: &[(&str, &[u8])] = &[
        ("README.md", b"# App\n\n## Usage\n"),
        (
            "crates/foreman-contract/src/lib.rs",
            b"pub fn parse_config() {}\n",
        ),
        ("cmd/main.go", b"func (s *Server) Run() {}\n"),
        ("src/[id].ts", b"export const page = 1;\n"),
        (
            ".gitmodules",
            b"[submodule \"x\"]\n\tpath = \"vendor/x\"\n[submodule \"old\"]\n\tpath = vendor/old\n",
        ),
        ("vendor/x", GITLINK),
    ];
    let slug = RepoSlug::parse("acme/app").unwrap();
    let local = BaseTreeManager::new(&core.config.bases_root)
        .base_tree_path(&slug, VISUAL_BASE)
        .unwrap();
    let typo = "crates/foremand-contract/src/lib.rs";
    let lib = "crates/foreman-contract/src/lib.rs";
    let missing = "lane-path-missing: ";
    let anchor = "lane-anchor-unverified: ";
    let glob = "lane-path-unverified: ";
    let macro_made = "crates/foreman-contract/src/lib.rs#generated_by_macro";
    let anchors = "crates/foreman-contract/src/lib.rs#parse_config, cmd/main.go#Server.Run";
    let spaced = "docs/Guide (v2).md";
    let page = "'src/[new].ts'";
    for (name, touches, reads, new_file, refusals, warning) in [
        ("typo", typo, "", "", 1, ""),
        ("typo and read", typo, typo, "", 2, ""),
        ("existing", lib, "README.md", "", 0, ""),
        ("dot prefix", "./README.md", "", "", 0, ""),
        ("directory", "crates/foreman-contract/", "", "", 0, ""),
        ("slash on a file", "README.md/", "", "", 1, ""),
        ("wrong case", "readme.md", "", "", 1, ""),
        ("parent traversal", "../README.md", "", "", 1, ""),
        ("located anchors", anchors, "README.md#usage", "", 0, ""),
        ("unlocated Rust anchor", macro_made, "", "", 0, anchor),
        ("unlocated section", "README.md#install", "", "", 0, anchor),
        ("new file", "src/new.rs", "", "src/new.rs", 0, ""),
        ("new file elsewhere", typo, "", "src/new.rs", 1, ""),
        ("read of a new file", lib, "src/new.rs", "src/new.rs", 1, ""),
        ("new file with a space", spaced, "", spaced, 0, ""),
        ("prefix of a new file", "docs/Guide", "", spaced, 1, ""),
        ("bracket glob", "'src/[ab].rs'", "", "", 0, glob),
        ("literal brackets", "'src/[id].ts#page'", "", "", 0, ""),
        ("new brackets", page, "", "src/[new].ts", 0, ""),
        ("read of new brackets", page, page, "src/[new].ts", 1, ""),
        ("slash on a new file", "docs/a.md/", "", "docs/a.md", 1, ""),
        ("new directory", "docs/a.md", "", "docs/a.md/", 1, ""),
        ("submodule", "vendor/x", "vendor/x/", "", 0, ""),
        ("stale submodule", lib, "vendor/old", "", 1, ""),
    ] {
        for (base, materialized) in [(VISUAL_BASE, false), (&VISUAL_BASE[..7], true)] {
            if materialized {
                for (path, bytes) in files.iter().filter(|(_, bytes)| *bytes != GITLINK) {
                    std::fs::create_dir_all(local.join(path).parent().unwrap()).unwrap();
                    std::fs::write(local.join(path), bytes).unwrap();
                }
            } else if local.exists() {
                std::fs::remove_dir_all(&local).unwrap();
            }
            mock_visual_evidence(&writer, files);
            let choices = match new_file {
                "" => String::new(),
                path => format!("- **New file:** `{path}`, holds the parser\n"),
            };
            let mut request = visual_apply_request_with_choices(true, touches, &choices);
            request.validate_visual = false;
            request.draft_body = request
                .draft_body
                .replace(VISUAL_BASE, base)
                .replace("reads: []", &format!("reads: [{reads}]"));
            let result = apply_verified(&core, request).await.unwrap();
            let found = result.findings.iter();
            let found = found.filter(|text| text.contains(missing)).count();
            assert_eq!(found, refusals, "{name}: {result:?}");
            let applied = result.action == RefineAction::Applied;
            assert_eq!(applied, refusals == 0, "{name}: {result:?}");
            let mut lane = result.warnings;
            lane.retain(|text| text.starts_with("lane-"));
            let expected = usize::from(!warning.is_empty());
            assert_eq!(lane.len(), expected, "{name}: {lane:?}");
            assert!(
                lane.iter().all(|text| text.starts_with(warning)),
                "{name}: {lane:?}"
            );
        }
    }

    writer.fail_when(|call| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.starts_with("query RefineVisualTree")));
    let mut request = visual_apply_request(true, typo, &[]);
    request.validate_visual = false;
    let result = apply_verified(&core, request).await.unwrap();
    assert_eq!(result.action, RefineAction::Applied, "{result:?}");
    assert!(result.warnings.iter().any(|text| text.starts_with(glob)));
}

#[tokio::test]
async fn refine_apply_saves_lane_paths_as_the_planner_compares_them() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let touches = "./README.md#usage, ././docs//a.md, docs/./, src/lib.rs#sym";
    let mut request = visual_apply_request(false, touches, &[]);
    request.draft_body = request.draft_body.replace("reads: []", "reads: [./b.md]");
    let result = apply_verified(&core, request).await.unwrap();
    assert_eq!(result.action, RefineAction::Applied, "{result:?}");
    let issue = core.store.get_issue("acme/app", 60).await.unwrap().unwrap();
    let lane = valid_foreman_block(&issue.body).unwrap().lane.unwrap();
    let saved = ["README.md#usage", "docs/a.md", "docs/", "src/lib.rs#sym"];
    assert_eq!(lane.touches, saved);
    assert_eq!(lane.reads.unwrap(), ["b.md"]);
}

#[tokio::test]
async fn refine_apply_reports_work_a_lane_cannot_finish() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
    let config = format!(
        "{TEST_CONFIG_YAML}lanes:\n  unsupported_commands: [docker]\n  production_effect_paths: ['src/gated/**']\n"
    );
    repo.config_sha = Some(sha256_hex(config.as_bytes()));
    repo.config_yaml = Some(config.clone());
    core.store.upsert_repo(repo).await.unwrap();
    writer.state().config_yaml = Some(config);
    let effects = "\n## Production effects\nRuns a migration.\n";
    let none = "\n## Production effects\nNone.\n";
    let command = "- Evidence plan (risky change): `docker compose up` works.\n";
    let limit = "- Limit: `docker` is unavailable to the lane.\n";
    let workflow = "workflow-founder-push: ";
    let sign_off = "production-effects-sign-off: ";
    let unsupported = "unsupported-command: ";
    let undeclared = "production-effects-undeclared: ";
    for (touch, section, choices, expected) in [
        ("src/a.rs", "", "", None),
        ("src/a.rs", none, limit, None),
        (".github/workflows/ci.yml", "", "", Some(workflow)),
        (".GITHUB/Workflows/release.yml", "", "", Some(workflow)),
        ("./.github/workflows/ci.yml", "", "", Some(workflow)),
        ("src/a.rs", effects, "", Some(sign_off)),
        ("src/a.rs", "", command, Some(unsupported)),
        ("./src/gated/a.rs#run", "", "", Some(undeclared)),
        ("src/x/../gated/a.rs", "", "", Some(undeclared)),
        ("src/gated/a.rs", none, "", None),
        ("src/gated/a.rs", effects, "", Some(sign_off)),
    ] {
        let body = format!("{VISUAL_ISSUE_BODY}{section}");
        seed_draft_issue(&core, &writer, "Task", &body).await;
        let request = visual_apply_request_with_choices(true, touch, choices);
        let result = apply_verified(&core, request).await.unwrap();
        let is_gap = result
            .gaps
            .iter()
            .any(|gap| gap.message.starts_with(undeclared));
        assert_eq!(is_gap, expected == Some(undeclared), "{touch}: {result:?}");
        let applied = result.action == RefineAction::Applied;
        assert_eq!(applied, !is_gap, "{touch}: {result:?}");
        let mut found = vec![workflow, sign_off, unsupported];
        found.retain(|rule| result.warnings.iter().any(|text| text.starts_with(rule)));
        found.extend(is_gap.then_some(undeclared));
        assert_eq!(found, Vec::from_iter(expected), "{touch}: {result:?}");
    }
    let params = open_pr_brief(None);
    let brief = handle_refine_brief(&core, params).await.unwrap();
    let context = brief.context.unwrap();
    assert_eq!(context.production_effect_paths, ["src/gated/**"]);
}

const OPEN_PR_HEAD: &str = "1111111111111111111111111111111111111111";
const MOVED_PR_HEAD: &str = "2222222222222222222222222222222222222222";

fn closing_pull(number: u64) -> PullRecord {
    PullRecord {
        closing_issues: vec![60],
        ..make_pull("acme/app", number, OPEN_PR_HEAD, VISUAL_BASE)
    }
}

fn running_lane() -> foreman_store::LaneRecord {
    foreman_store::LaneRecord {
        state: LaneState::Running,
        ..starting_lane("attempt-60", "acme/app", 60, 1)
    }
}

async fn open_pr_fixture(
    pulls: Vec<PullRecord>,
) -> (TempDir, Arc<DaemonCore>, Arc<MockTrackerClient>) {
    let (dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    for pull in pulls {
        let mut live = MockPull::open(&pull.branch, &pull.head_sha, pull.closing_issues.clone());
        if pull.auto_merge {
            live.node["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" });
        }
        writer.seed_pull("acme/app", pull.number, live);
        core.store.upsert_pull(pull).await.unwrap();
    }
    (dir, core, writer)
}

fn open_pr_apply(dry_run: bool, open_pr: Option<OpenPrRefinement>) -> RefineApplyParams {
    RefineApplyParams {
        open_pr,
        ..visual_apply_request(dry_run, "src/core/engine.rs", &[])
    }
}

fn open_pr_brief(open_pr: Option<OpenPrRefinement>) -> RefineBriefParams {
    RefineBriefParams {
        repo: "acme/app".into(),
        issue: 60,
        goal: None,
        force: false,
        today: None,
        open_pr,
    }
}

fn open_pr_target() -> OpenPrRefinement {
    OpenPrRefinement {
        pr_number: 70,
        head_sha: OPEN_PR_HEAD.into(),
    }
}

#[tokio::test]
async fn refinement_of_an_in_flight_issue_needs_its_one_unarmed_pull_at_the_named_head() {
    let target = open_pr_target();
    let armed = PullRecord {
        auto_merge: true,
        ..closing_pull(70)
    };
    let closed = PullRecord {
        state: "closed".into(),
        ..closing_pull(70)
    };
    let moved = PullRecord {
        head_sha: MOVED_PR_HEAD.into(),
        ..closing_pull(70)
    };
    let two = vec![closing_pull(70), closing_pull(71)];
    for (pulls, running, open_pr, refusal) in [
        (vec![closing_pull(70)], false, Some(&target), None),
        (
            vec![closing_pull(70)],
            false,
            None,
            Some("open PR closes issue"),
        ),
        (
            vec![closing_pull(70)],
            true,
            Some(&target),
            Some("running lane"),
        ),
        (
            two,
            false,
            Some(&target),
            Some("multiple open PRs close issue"),
        ),
        (
            vec![],
            false,
            Some(&target),
            Some("open PR target not found"),
        ),
        (
            vec![closed],
            false,
            Some(&target),
            Some("open PR target not found"),
        ),
        (
            vec![closing_pull(71)],
            false,
            Some(&target),
            Some("another open PR closes issue"),
        ),
        (
            vec![armed],
            false,
            Some(&target),
            Some("open PR is armed for auto-merge"),
        ),
        (
            vec![moved],
            false,
            Some(&target),
            Some("open PR head moved"),
        ),
    ] {
        let (_dir, core, writer) = open_pr_fixture(pulls).await;
        if running {
            core.store.insert_lane(running_lane()).await.unwrap();
        }
        let reasons: Vec<_> = refusal.into_iter().collect();
        let brief = handle_refine_brief(&core, open_pr_brief(open_pr.cloned()))
            .await
            .unwrap();
        assert_eq!(brief.reasons, reasons);
        assert_eq!(brief.brief.is_some(), refusal.is_none(), "{refusal:?}");
        let forced = RefineBriefParams {
            force: true,
            ..open_pr_brief(open_pr.cloned())
        };
        let forced = handle_refine_brief(&core, forced).await.unwrap();
        let expected = if open_pr.is_some() { &reasons[..] } else { &[] };
        assert_eq!(forced.reasons, expected, "forced");
        assert_eq!(
            forced.brief.is_some(),
            expected.is_empty(),
            "forced: {refusal:?}"
        );
        for dry_run in [true, false] {
            let request = open_pr_apply(dry_run, open_pr.cloned());
            let result = apply_verified(&core, request).await.unwrap();
            assert_eq!(result.reasons, reasons, "dry_run={dry_run}: {result:?}");
            let applied = result.action == RefineAction::Applied;
            assert_eq!(applied, refusal.is_none(), "dry_run={dry_run}: {result:?}");
            assert_eq!(writer.write_count() > 0, applied && !dry_run, "{refusal:?}");
        }
    }
}

#[tokio::test]
async fn refinement_refuses_the_observations_issue_from_either_copy_of_its_body() {
    let config = format!("{TEST_CONFIG_YAML}observations_issue: 60\n");
    let marked = format!("{VISUAL_ISSUE_BODY}\n<!-- foreman: observations issue -->\n");
    for (stored, live, refused) in [
        (VISUAL_ISSUE_BODY, VISUAL_ISSUE_BODY, false),
        (&marked, &marked, true),
        (VISUAL_ISSUE_BODY, &marked, true),
    ] {
        let (_dir, core, writer) = open_pr_fixture(vec![]).await;
        let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
        repo.config_yaml = Some(config.clone());
        repo.config_sha = Some(sha256_hex(config.as_bytes()));
        core.store.upsert_repo(repo).await.unwrap();
        seed_repo_catalog(&core, "acme/app", "main", Some(&config));
        writer.state().config_yaml = Some(config.clone());
        seed_draft_issue(&core, &writer, "Task", stored).await;
        writer.state().issues.get_mut("I_acme/app#60").unwrap().node["body"] = json!(live);

        let mut request = open_pr_apply(false, None);
        request.expect_revision = Some(sha256_hex(live.as_bytes()));
        let result = apply_verified(&core, request).await.unwrap();
        assert_eq!(
            result.action == RefineAction::Refused,
            refused,
            "{result:?}"
        );
        assert_eq!(result.reasons.is_empty(), !refused, "{result:?}");
        assert_eq!(writer.write_count() == 0, refused, "{result:?}");
    }
}

#[tokio::test]
async fn refinement_rejects_a_malformed_open_pull_target() {
    let (_dir, core, writer) = open_pr_fixture(vec![closing_pull(70)]).await;
    let uppercase = "A".repeat(40);
    for (pr_number, head_sha) in [
        (0, OPEN_PR_HEAD),
        (70, ""),
        (70, "1111111"),
        (70, uppercase.as_str()),
        (70, "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
    ] {
        let open_pr = Some(OpenPrRefinement {
            pr_number,
            head_sha: head_sha.into(),
        });
        let mut brief = open_pr_brief(open_pr.clone());
        brief.force = true;
        let brief = handle_refine_brief(&core, brief).await.unwrap_err();
        let preview = apply_verified(&core, open_pr_apply(true, open_pr.clone())).await;
        let live = apply_verified(&core, open_pr_apply(false, open_pr)).await;
        for error in [brief, preview.unwrap_err(), live.unwrap_err()] {
            let code = error.to_rpc_error().code;
            assert_eq!(
                code,
                foreman_protocol::ERR_INVALID_PARAMS,
                "{pr_number} {head_sha:?}"
            );
        }
    }
    assert_eq!(writer.write_count(), 0);
}

#[tokio::test]
async fn live_apply_rechecks_the_open_pull_and_lanes_right_before_it_writes() {
    #[derive(Clone, Copy, Debug)]
    enum Race {
        None,
        Armed,
        Pushed,
        HeadMissing,
        Closed,
        Unlinked,
        IncompleteLinks,
        LaneStarted,
        SecondPullStored,
        StoredArmed,
        StoredPushed,
        StoredClosed,
        StoredUnlinked,
    }
    let armed = Some("open PR is armed for auto-merge");
    let moved = Some("open PR head moved");
    let missing = Some("open PR target not found");
    let incomplete = Some("open PR closing issues are incomplete");
    let cases = [
        (Race::None, None),
        (Race::Armed, armed),
        (Race::Pushed, moved),
        (Race::HeadMissing, moved),
        (Race::Closed, missing),
        (Race::Unlinked, missing),
        (Race::IncompleteLinks, incomplete),
        (Race::LaneStarted, Some("running lane")),
        (
            Race::SecondPullStored,
            Some("multiple open PRs close issue"),
        ),
        (Race::StoredArmed, armed),
        (Race::StoredPushed, moved),
        (Race::StoredClosed, missing),
        (Race::StoredUnlinked, missing),
    ];
    for ((race, refusal), stored_later) in cases.into_iter().flat_map(|case| [(case, 0), (case, 1)])
    {
        let label = format!("{race:?}, stored {stored_later}s after GitHub's version");
        let (_dir, core, writer) = open_pr_fixture(vec![closing_pull(70)]).await;
        if matches!(race, Race::Unlinked) {
            let unlinked = MockPull::open("feat/70", OPEN_PR_HEAD, vec![]);
            writer.seed_pull("acme/app", 70, unlinked);
        }
        writer.update_pull("acme/app", 70, |pull| {
            pull["updatedAt"] = json!(format_rfc3339_utc(closing_pull(70).updated_at));
            match race {
                Race::Armed => pull["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" }),
                Race::Pushed => pull["headRefOid"] = json!(MOVED_PR_HEAD),
                Race::HeadMissing => pull["headRefOid"] = Value::Null,
                Race::Closed => pull["state"] = json!("CLOSED"),
                Race::IncompleteLinks => {
                    pull["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
                }
                _ => {}
            }
        });
        let store = core.store.clone();
        writer.delay_answers(move |call| {
            let reads_pull = matches!(call, RecordedCall::GraphqlQuery(query, vars)
                if query.contains("pullRequest(number:") && vars["number"] == 70);
            let store = store.clone();
            reads_pull.then(|| {
                Box::pin(async move {
                    let mut pull = closing_pull(70);
                    pull.updated_at += stored_later;
                    match race {
                        Race::LaneStarted => store.insert_lane(running_lane()).await.unwrap(),
                        Race::SecondPullStored => {
                            store.upsert_pull(closing_pull(71)).await.unwrap();
                        }
                        Race::StoredArmed => pull.auto_merge = true,
                        Race::StoredPushed => pull.head_sha = MOVED_PR_HEAD.into(),
                        Race::StoredClosed => pull.state = "closed".into(),
                        Race::StoredUnlinked => pull.closing_issues.clear(),
                        _ => {}
                    }
                    store.upsert_pull(pull).await.unwrap();
                }) as _
            })
        });
        let request = |dry_run| open_pr_apply(dry_run, Some(open_pr_target()));
        let preview = apply_verified(&core, request(true)).await.unwrap();
        assert_eq!(
            preview.action,
            RefineAction::Applied,
            "{label}: {preview:?}"
        );
        let live = apply_verified(&core, request(false)).await.unwrap();
        assert_eq!(live.reasons, Vec::from_iter(refusal), "{label}");
        let applied = live.action == RefineAction::Applied;
        assert_eq!(applied, refusal.is_none(), "{label}: {live:?}");
        assert_eq!(live.revision_after.is_some(), applied, "{label}");
        assert_eq!(writer.write_count() > 0, applied, "{label}");
    }
}

#[tokio::test]
async fn refine_refresh_declares_missing_design_scenarios_on_in_flight_products() {
    let (_dir, core, clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let root = "docs/scenarios/designs";
    let owned = "a".repeat(40);
    let foreign = "b".repeat(40);
    writer.override_response(Arc::new(move |state, _, call| {
        let files = [("screen.json", &owned, "{}"), ("later.json", &foreign, r#"{"issue":999}"#)];
        match call {
            RecordedCall::GraphqlQuery(query, variables) if query.starts_with("query RefineVisualTree") => {
                let path = variables["expr"].as_str()?.strip_prefix(&format!("{VISUAL_BASE}:"))?;
                let entries: Vec<_> = if path == root {
                    [60, 61, 62, 63].map(|issue| json!({
                        "name": format!("{issue}-screen"), "mode": 0o040000, "oid": owned, "size": 0
                    })).into()
                } else {
                    if path == format!("{root}/63-screen") {
                        let node = &mut state.issues.get_mut("I_acme/app#63").unwrap().node;
                        node["body"] = json!(format!("{}\nConcurrent edit\n", node["body"].as_str().unwrap()));
                    }
                    files.iter().map(|(name, oid, content)| json!({
                        "name": name, "mode": 0o100644, "oid": oid, "size": content.len()
                    })).collect()
                };
                Some(Ok(json!({"repository": {"object": {"entries": entries}}})))
            }
            RecordedCall::RestGet(path) => {
                let id = path.strip_prefix("/repos/acme/app/git/blobs/")?;
                let (_, oid, content) = files.iter().find(|(_, oid, _)| oid.as_str() == id)?;
                Some(Ok(json!({
                    "encoding": "base64", "sha": oid, "size": content.len(), "content": STANDARD.encode(content)
                })))
            }
            _ => None,
        }
    }));

    let decision = "### Decision, 2025-01-01 (founder): keep keyboard navigation";
    for (issue, running, gate) in [
        (60, true, None),
        (61, false, None),
        (62, true, Some("needs: human")),
        (63, true, None),
    ] {
        let spec = format!("{VISUAL_ISSUE_BODY}\n{decision}\n\nKeep existing shortcuts.\n");
        let hash = if issue == 61 {
            "c".repeat(64)
        } else {
            compute_spec_hash(&spec)
        };
        let body = format!(
            "{spec}\n## Foreman\n~~~yaml\nlane: {{base: \"{VISUAL_BASE}\", refreshed_at: \"2025-10-01T00:00:00Z\", touches: [src/ui/home.tsx], spec_hash: {hash}}}\n~~~\n"
        );
        let labels = ["area: ui", "priority: p1", "spec: ready"]
            .into_iter()
            .chain(gate)
            .collect::<Vec<_>>();
        seed_issue_both(
            &core,
            &writer,
            (issue, "Product issue"),
            &body,
            (Some("Task"), &labels),
        )
        .await;
        if running {
            let mut lane = starting_lane(&format!("attempt-{issue}"), "acme/app", issue, 1);
            lane.state = LaneState::Running;
            core.store.insert_lane(lane).await.unwrap();
        } else {
            let mut pull = make_pull("acme/app", 70, VISUAL_BASE, VISUAL_BASE);
            pull.closing_issues = vec![issue];
            core.store.upsert_pull(pull).await.unwrap();
        }
        let params = RefineRefreshParams {
            repo: "acme/app".into(),
            issue,
            expect_revision: Some(sha256_hex(body.as_bytes())),
            dry_run: true,
            goal: None,
            today: None,
        };
        let writes = writer.write_count();
        if issue == 63 {
            let result = handle_refine_refresh(
                &core,
                RefineRefreshParams {
                    dry_run: false,
                    ..params
                },
            )
            .await
            .unwrap();
            assert_eq!(result.action, RefineAction::Refused);
            assert_eq!(writer.write_count(), writes);
            continue;
        }
        let preview = handle_refine_refresh(&core, params.clone()).await.unwrap();
        assert_eq!(writer.write_count(), writes);
        if gate.is_some() {
            assert_eq!(preview.action, RefineAction::Refused);
            assert!(preview.changes.is_empty());
            continue;
        }

        let path = format!("{root}/{issue}-screen/screen.json");
        assert_eq!(preview.action, RefineAction::DesignDeclared);
        assert_eq!(preview.refreshed_at, Some(format_rfc3339_utc(clock.get())));
        assert_eq!(preview.warnings.len(), 1);
        assert!(preview.warnings[0].contains(&path));
        assert!(matches!(preview.changes.as_slice(), [change] if change.section == "Choices made"));
        let declared = &preview.changes[0].after;
        assert!(
            declared
                .find(&format!("- Visual scenario: {path}"))
                .unwrap()
                < declared.find(decision).unwrap()
        );
        assert!(!declared.contains("later.json"));
        let published = handle_refine_refresh(
            &core,
            RefineRefreshParams {
                dry_run: false,
                ..params.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(published.action, RefineAction::DesignDeclared);
        assert_eq!(published.changes, preview.changes);
        assert_eq!(writer.write_count(), writes + 1);
        let stored = core
            .store
            .get_issue("acme/app", issue)
            .await
            .unwrap()
            .unwrap();
        let lane = valid_foreman_block(&stored.body).unwrap().lane.unwrap();
        let expected = if issue == 61 {
            hash
        } else {
            compute_spec_hash(&stored.body)
        };
        assert_eq!(lane.spec_hash, Some(expected));
        assert_eq!(lane.base, VISUAL_BASE);

        let no_missing = handle_refine_refresh(
            &core,
            RefineRefreshParams {
                expect_revision: None,
                ..params
            },
        )
        .await
        .unwrap();
        assert_eq!(no_missing.action, RefineAction::Refused);
        assert!(no_missing.changes.is_empty());
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn refine_visual_validation_checks_pinned_ui_evidence_on_preview_and_apply()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let png = foreman_test_support::make_seeded_png(1, 1, 42);
    let large_png = foreman_test_support::make_seeded_png(720, 720, 42);
    assert!(large_png.len() > 1024 * 1024);
    for (scenario, image, declare, expected) in [
        (
            Some(VISUAL_SCENARIO_JSON),
            Some(large_png.as_slice()),
            true,
            RefineAction::Applied,
        ),
        (None, Some(png.as_slice()), true, RefineAction::Refused),
        (
            Some(VISUAL_SCENARIO_JSON),
            None,
            true,
            RefineAction::Refused,
        ),
        (
            Some(b"{".as_slice()),
            Some(png.as_slice()),
            true,
            RefineAction::Refused,
        ),
        (
            Some(VISUAL_SCENARIO_JSON),
            Some(b"not a PNG".as_slice()),
            true,
            RefineAction::Refused,
        ),
        (
            Some(VISUAL_SCENARIO_JSON),
            Some(png.as_slice()),
            false,
            RefineAction::Refused,
        ),
    ] {
        let files = [
            (VISUAL_SCENARIO_PATH, scenario),
            ("docs/scenarios/home.png", image),
            ("docs/scenarios/unrelated.json", Some(b"{".as_slice())),
            ("recipes/ui/checks.json", Some(VISUAL_CHECKS_JSON)),
        ];
        let files: Vec<_> = files
            .into_iter()
            .filter_map(|(path, bytes)| bytes.map(|b| (path, b)))
            .collect();
        mock_visual_evidence(&writer, &files);
        seed_visual_apply_issue(&core, &writer).await;
        writer.clear();
        let declared = [VISUAL_SCENARIO_PATH];
        for dry_run in [true, false] {
            let result = apply_verified(
                &core,
                visual_apply_request(
                    dry_run,
                    "src/ui/home.tsx",
                    if declare { &declared } else { &[] },
                ),
            )
            .await?;
            assert_eq!(result.action, expected, "{result:?}");
            assert_eq!(
                result
                    .gaps
                    .iter()
                    .any(|gap| gap.rule == "visual-scenario-unvalidated"),
                expected == RefineAction::Refused,
                "{result:?}"
            );
            let missing = result
                .gaps
                .iter()
                .filter(|gap| gap.rule == "visual-scenario-missing")
                .count();
            assert!(declare || missing == 1, "{result:?}");
            if dry_run || expected == RefineAction::Refused {
                assert_eq!(writer.write_count(), 0);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn refine_brief_lists_pinned_visual_scenarios_and_designs() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let alternate = "docs/scenarios/designs/60-z-previous/missing-note.json";
    let design_scenario: &[u8] = br#"{
            "issue": null,
            "recipe": { "reference": "recipes/ui#main" },
            "reference": { "kind": "approved_design" },
            "acceptance": { "details": ["Keep the heading visible", "Name the link"] }
        }"#;
    mock_visual_evidence(
        &writer,
        &[
            (VISUAL_SCENARIO_PATH, VISUAL_SCENARIO_JSON),
            (DESIGN_SCENARIO_PATH, design_scenario),
            (FOREIGN_DESIGN_PATH, br#"{"issue": 61}"#),
            (alternate, br#"{"issue": 60}"#),
            (
                "docs/scenarios/designs/60-small-change/NOTE.md",
                b"Design note",
            ),
        ],
    );
    let params = RefineBriefParams {
        repo: "acme/app".into(),
        issue: 60,
        goal: None,
        force: false,
        today: None,
        open_pr: None,
    };
    let result = handle_refine_brief(&core, params.clone()).await.unwrap();
    assert_eq!(result.action, RefineBriefAction::Brief);
    let brief = result.brief.unwrap();
    validate_command_result("refine-brief-payload", &json!(&brief)).unwrap();
    let visual = brief.visual_qa.unwrap();
    assert_eq!(
        visual["scenarios"],
        json!([
            { "path": FOREIGN_DESIGN_PATH, "recipe": null, "reference_kind": null, "issue": 61, "acceptance_details": [] },
            { "path": DESIGN_SCENARIO_PATH, "recipe": "recipes/ui#main", "reference_kind": "approved_design", "issue": null,
              "acceptance_details": ["Keep the heading visible", "Name the link"] },
            { "path": alternate, "recipe": null, "reference_kind": null, "issue": 60, "acceptance_details": [] },
            { "path": VISUAL_SCENARIO_PATH, "recipe": "recipes/ui#main", "reference_kind": null, "issue": null, "acceptance_details": [] },
        ])
    );
    assert_eq!(
        visual["design"],
        json!({
            "directory": DESIGN_DIRECTORY,
            "note": "docs/scenarios/designs/60-small-change/NOTE.md",
            "directories": [
                { "directory": DESIGN_DIRECTORY, "note": "docs/scenarios/designs/60-small-change/NOTE.md" },
                { "directory": "docs/scenarios/designs/60-z-previous/", "note": null },
            ],
            "scenarios": [
                { "path": DESIGN_SCENARIO_PATH, "recipe": "recipes/ui#main" },
                { "path": alternate, "recipe": null },
            ],
        })
    );

    writer.fail_when(|call| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.starts_with("query RefineVisualTree")));
    let result = handle_refine_brief(&core, params.clone()).await.unwrap();
    assert_eq!(result.action, RefineBriefAction::Brief);
    let brief = result.brief.unwrap();
    validate_command_result("refine-brief-payload", &json!(&brief)).unwrap();
    let visual = brief.visual_qa.unwrap();
    assert_eq!(visual["scenario_dir"], "docs/scenarios");
    assert!(visual.get("scenarios").is_none());
    assert!(visual.get("design").is_none());

    let repo_slug = foreman_git::RepoSlug::parse("acme/app").unwrap();
    let local_base = foreman_git::BaseTreeManager::new(&core.config.bases_root)
        .base_tree_path(&repo_slug, VISUAL_BASE)
        .unwrap();
    for (rel, content) in [
        (VISUAL_SCENARIO_PATH, VISUAL_SCENARIO_JSON),
        (DESIGN_SCENARIO_PATH, design_scenario),
        (
            "docs/scenarios/designs/60-small-change/NOTE.md",
            b"# Design\n".as_slice(),
        ),
    ] {
        let target = local_base.join(rel);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, content).unwrap();
    }
    let result = handle_refine_brief(&core, params.clone()).await.unwrap();
    let brief = result.brief.unwrap();
    let visual = brief.visual_qa.unwrap();
    assert_eq!(
        visual["scenarios"],
        json!([
            { "path": DESIGN_SCENARIO_PATH, "recipe": "recipes/ui#main", "reference_kind": "approved_design", "issue": null,
              "acceptance_details": ["Keep the heading visible", "Name the link"] },
            { "path": VISUAL_SCENARIO_PATH, "recipe": "recipes/ui#main", "reference_kind": null, "issue": null, "acceptance_details": [] },
        ])
    );
    assert_eq!(
        visual["design"],
        json!({
            "directory": DESIGN_DIRECTORY,
            "note": "docs/scenarios/designs/60-small-change/NOTE.md",
            "directories": [
                { "directory": DESIGN_DIRECTORY, "note": "docs/scenarios/designs/60-small-change/NOTE.md" },
            ],
            "scenarios": [
                { "path": DESIGN_SCENARIO_PATH, "recipe": "recipes/ui#main" },
            ],
        })
    );

    let other_sha = "f".repeat(40);
    let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
    repo.default_sha = Some(other_sha);
    core.store.upsert_repo(repo).await.unwrap();
    let result = handle_refine_brief(&core, params).await.unwrap();
    let visual = result.brief.unwrap().visual_qa.unwrap();
    assert!(visual.get("scenarios").is_none());
    assert!(visual.get("design").is_none());
}

#[tokio::test]
async fn refine_brief_resolves_cited_rfcs_at_the_pinned_commit() {
    const SHARED: &str = "docs/rfcs/2026-01-01-shared.md";
    const PARENT: &str = "docs/rfcs/2026-01-02-parent.md";
    const GONE: &str = "docs/rfcs/2026-01-03-gone.md";
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let relation = IssueRelation {
        parent_or_blocked: 50,
        child_or_blocker: 60,
        kind: IssueRelationKind::SubIssue,
    };
    let epic_body = |cited: &[&str]| {
        let cited = cited.join("\n- ");
        format!("## Background\n- {cited}\n\n## Goal\nShip.\n\n## Done when\n- [ ] Shipped.\n")
    };
    let leaf_body = |cited: &str| {
        VISUAL_ISSUE_BODY.replace("- Existing note.", &format!("- Existing note. {cited}"))
    };
    let missing = format!("rfc-path-missing: {GONE}");
    let unavailable = format!("rfc-lookup-unavailable: {SHARED} (");
    let tree: &[(&str, &[u8])] = &[("README.md", b"# App"), (SHARED, b"# S"), (PARENT, b"# P")];
    let no_root: &[(&str, &[u8])] = &[(SHARED, b"# S")];
    let all: &[&str] = &[SHARED, PARENT];
    let none: &[&str] = &[];
    let sha = Some(VISUAL_BASE);
    for (name, epic_state, epic, leaf, sha, files, paths, warning) in [
        (
            "parent only",
            "open",
            &[PARENT][..],
            "",
            sha,
            Some(tree),
            &all[1..],
            None,
        ),
        (
            "overlap",
            "open",
            &[PARENT, SHARED],
            SHARED,
            sha,
            Some(tree),
            all,
            None,
        ),
        (
            "closed parent",
            "closed",
            &[PARENT],
            SHARED,
            sha,
            Some(tree),
            all,
            None,
        ),
        (
            "missing",
            "open",
            &[GONE, PARENT],
            "",
            sha,
            Some(tree),
            &all[1..],
            Some(&missing),
        ),
        (
            "failed read",
            "open",
            none,
            SHARED,
            sha,
            None,
            none,
            Some(&unavailable),
        ),
        (
            "unreadable commit",
            "open",
            none,
            SHARED,
            sha,
            Some(no_root),
            none,
            Some(&unavailable),
        ),
        (
            "no commit",
            "open",
            none,
            SHARED,
            None,
            Some(tree),
            none,
            Some(&unavailable),
        ),
        ("uncited", "open", none, "", sha, Some(tree), none, None),
    ] {
        let epic_labels: &[&str] = &["area: core", "priority: p1"];
        let epic_kind = (Some("Epic"), epic_labels);
        seed_issue_both(&core, &writer, (50, "Epic"), &epic_body(epic), epic_kind).await;
        let mut stored = core.store.get_issue("acme/app", 50).await.unwrap().unwrap();
        stored.state = epic_state.to_owned();
        core.store.upsert_issue(stored).await.unwrap();
        seed_draft_issue(&core, &writer, "Task", &leaf_body(leaf)).await;
        (core.store)
            .upsert_issue_relation("acme/app", relation)
            .await
            .unwrap();
        let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
        repo.default_sha = sha.map(ToOwned::to_owned);
        core.store.upsert_repo(repo).await.unwrap();
        match files {
            Some(files) => mock_visual_evidence(&writer, files),
            None => writer.fail_when(|call| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.starts_with("query RefineVisualTree"))),
        }

        let params = RefineBriefParams {
            repo: "acme/app".into(),
            issue: 60,
            goal: None,
            force: true,
            today: None,
            open_pr: None,
        };
        let result = handle_refine_brief(&core, params).await.unwrap();
        let brief = result.brief.unwrap();
        assert_eq!(
            brief.epic.as_ref().map(|epic| epic.number),
            Some(50),
            "{name}"
        );
        assert_eq!(brief.rfc_paths, paths, "{name}: {:?}", brief.rfc_warnings);
        assert_eq!(
            brief.rfc_warnings.len(),
            usize::from(warning.is_some()),
            "{name}"
        );
        for (found, expected) in brief.rfc_warnings.iter().zip(warning) {
            assert!(found.starts_with(expected.as_str()), "{name}: {found}");
        }
        assert!(brief.template.contains("  reads: []\n"), "{name}");
        assert!(brief.lane.is_none(), "{name}");
        let rendered = result.rendered.unwrap();
        for row in brief.rfc_paths.iter().chain(&brief.rfc_warnings) {
            assert!(rendered.contains(&format!("\n- {row}\n")), "{name}: {row}");
        }

        let payload = json!(&brief);
        validate_command_result("refine-brief-payload", &payload).unwrap();
        assert_eq!(
            payload.get("rfc_paths").is_some(),
            !paths.is_empty(),
            "{name}"
        );
        assert_eq!(
            payload.get("rfc_warnings").is_some(),
            warning.is_some(),
            "{name}"
        );
        let read: foreman_protocol::RefineBriefPayload = serde_json::from_value(payload).unwrap();
        assert_eq!(read, brief, "{name}");
    }
}

#[tokio::test]
async fn design_reports_only_product_owned_scenarios_in_path_order() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    seed_visual_apply_issue(&core, &writer).await;
    let first = "docs/scenarios/designs/60-small-change/first.json";
    let params = DesignParams {
        repo: "acme/app".into(),
        product: 60,
        mode: DesignMode::Report,
        dry_run: false,
    };
    for (files, expected) in [
        (&[][..], &[][..]),
        (
            &[
                (DESIGN_SCENARIO_PATH, VISUAL_SCENARIO_JSON),
                (first, br#"{"issue": null}"#.as_slice()),
                (FOREIGN_DESIGN_PATH, br#"{"issue": 61}"#.as_slice()),
                (
                    "docs/scenarios/designs/600-other/screen.json",
                    b"{}".as_slice(),
                ),
            ][..],
            &[first, DESIGN_SCENARIO_PATH][..],
        ),
    ] {
        mock_visual_evidence(&writer, files);
        let result = handle_design(&core, params.clone()).await.unwrap();
        assert_eq!(result.design_directory.as_deref(), Some(DESIGN_DIRECTORY));
        assert_eq!(result.scenarios, expected);
    }
    assert_eq!(writer.write_count(), 0);
}

#[tokio::test]
async fn refine_visual_validation_checks_design_ownership_and_each_required_recipe() {
    let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
    let config = TEST_CONFIG_YAML.replace(
        "design:\n",
        "    - paths: ['src/detail/**']\n      recipes: ['recipes/detail#detail']\ndesign:\n",
    );
    let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
    repo.config_sha = Some(sha256_hex(config.as_bytes()));
    repo.config_yaml = Some(config.clone());
    core.store.upsert_repo(repo).await.unwrap();
    writer.state().config_yaml = Some(config);
    seed_visual_apply_issue(&core, &writer).await;
    let png = foreman_test_support::make_seeded_png(1, 1, 42);
    let undeclared = format!("visual-design-undeclared: {DESIGN_SCENARIO_PATH}");
    let owner = format!("visual-scenario-invalid: {VISUAL_SCENARIO_PATH}: names_other_issue");
    let recipe_gap =
        format!("visual-recipe-unresolved: {VISUAL_SCENARIO_PATH}: recipes/ui#unknown");
    let missing_main = "visual-scenario-missing: recipes/ui#main";
    let wrong_owner = [owner.as_str(), missing_main];
    let unresolved = [recipe_gap.as_str(), missing_main];
    let missing_detail = ["visual-scenario-missing: recipes/detail#detail"];
    let core_touch = "src/core/engine.rs";
    let ui_touch = "src/ui/home.tsx";
    let both_areas = "src/ui/home.tsx, src/detail/page.tsx";
    let home = Some(VISUAL_SCENARIO_PATH);
    let design = Some(DESIGN_SCENARIO_PATH);
    for (declared, issue, check, touches, expected) in [
        (None, None, "main", core_touch, &[undeclared.as_str()][..]),
        (design, Some(json!(60)), "main", core_touch, &[]),
        (design, Some(Value::Null), "main", core_touch, &[]),
        (home, Some(json!(0)), "main", ui_touch, &[]),
        (home, Some(json!(61)), "main", ui_touch, &wrong_owner),
        (home, None, "unknown", ui_touch, &unresolved),
        (home, None, "main", both_areas, &missing_detail),
    ] {
        let path = declared.unwrap_or(DESIGN_SCENARIO_PATH);
        let recipe = format!("recipes/ui#{check}");
        let mut scenario =
            json!({ "recipe": { "reference": recipe }, "reference": { "path": "home.png" } });
        if let Some(issue) = issue {
            scenario["issue"] = issue;
        }
        let bytes = serde_json::to_vec(&scenario).unwrap();
        let image = format!("{}/home.png", path.rsplit_once('/').unwrap().0);
        mock_visual_evidence(
            &writer,
            &[
                (path, &bytes),
                (&image, &png),
                ("recipes/ui/checks.json", VISUAL_CHECKS_JSON),
                (
                    "recipes/detail/checks.json",
                    br#"{"checks":[{"id":"detail"}]}"#,
                ),
            ],
        );
        let result = apply_verified(
            &core,
            visual_apply_request(true, touches, declared.as_slice()),
        )
        .await
        .unwrap();
        let gaps: Vec<_> = result.gaps.iter().map(|gap| gap.message.as_str()).collect();
        assert_eq!(gaps, expected, "{path}: {recipe}");
        assert_eq!(
            result.action,
            if expected.is_empty() {
                RefineAction::Applied
            } else {
                RefineAction::Refused
            },
            "{result:?}"
        );
    }
    assert_eq!(writer.write_count(), 0);
}

#[tokio::test]
async fn refine_visual_validation_gates_extending_foreign_approved_design() {
    const ISSUE: u64 = 3422;
    const EXPLORE: &str = "docs/scenarios/explore-populated.json";
    const SOURCE_HEALTH: &str = "docs/scenarios/designs/system-observability/source-health.json";
    const EARLIER_DESIGN: &str = "docs/scenarios/designs/3396-other/source-health.json";
    const SIMILAR_ISSUE: &str = "docs/scenarios/designs/34220-other/source-health.json";
    const NESTED_DESIGN: &str = "docs/scenarios/designs/3422-current/sub/screen.json";
    const REGRESSION: &str = "  Rendered element: none (regression check)\n";
    const CAPACITY: &str =
        "  Rendered element: Continuous connector Source health cards capacity block\n";
    const BASELINE: &str = "accepted_regression_baseline";

    #[derive(Clone, Copy)]
    enum DesignGate {
        Enabled,
        ExistingDesign,
        NoDesignPolicy,
        NoVisualValidation,
    }

    #[derive(Clone, Copy)]
    struct Case<'a> {
        path: &'a str,
        reference_kind: &'a str,
        owner: Option<&'a Value>,
        issue_type: &'a str,
        elements: &'a str,
        live_decision: &'a str,
        draft_footer: &'a str,
        gate: DesignGate,
        refusal_detail: Option<&'a str>,
    }

    let extension = Case {
        path: SOURCE_HEALTH,
        reference_kind: "approved_design",
        owner: None,
        issue_type: "Feature",
        elements: CAPACITY,
        live_decision: "",
        draft_footer: "",
        gate: DesignGate::Enabled,
        refusal_detail: Some(SOURCE_HEALTH),
    };
    let applied = Case {
        refusal_detail: None,
        ..extension
    };
    let coordinator_decision =
        "### Decision, 2026-12-21 (coordinator; D1): keep source-health layout";
    let waiver = format!("For `{SOURCE_HEALTH}`, the existing design holds.");
    let decisions = [
        (
            "live coordinator decision",
            format!("{coordinator_decision}\n\n{waiver}"),
            applied,
        ),
        (
            "superseded decision",
            format!(
                "{coordinator_decision}\n\n{waiver}\n\n### Decision, 2026-12-22 (founder; D2; supersedes D1): require a design"
            ),
            extension,
        ),
        (
            "duplicate decision identity",
            format!(
                "{coordinator_decision}\n\n{waiver}\n\n### Decision, 2026-12-22 (founder; D1): require a design"
            ),
            extension,
        ),
        (
            "missing superseded decision",
            format!("### Decision, 2026-12-21 (coordinator; D1; supersedes D2)\n\n{waiver}"),
            extension,
        ),
        (
            "malformed decision identity",
            format!("### Decision, 2026-12-21 (coordinator; D0): keep layout\n\n{waiver}"),
            extension,
        ),
        (
            "line-wrapped waiver",
            format!(
                "{coordinator_decision}\n\nFor `{SOURCE_HEALTH}`, the existing\n  design   holds."
            ),
            applied,
        ),
        (
            "case-insensitive founder decision",
            format!(
                "### dEcIsIoN, 2024-02-29 (FoUnDeR): `{SOURCE_HEALTH}`\n\nExisting DESIGN holds."
            ),
            applied,
        ),
        (
            "case-mismatched path",
            format!(
                "{coordinator_decision}\n\n{}",
                waiver.replace("source-health.json", "Source-Health.json")
            ),
            extension,
        ),
        (
            "deeper decision heading",
            format!("#{coordinator_decision}\n\n{waiver}"),
            extension,
        ),
        (
            "different scenario",
            format!("{coordinator_decision}\n\nExisting design holds for `{EXPLORE}`."),
            extension,
        ),
        (
            "path embedded in another path",
            format!(
                "{coordinator_decision}\n\nExisting design holds for `{SOURCE_HEALTH}.backup`."
            ),
            extension,
        ),
        (
            "fenced decision",
            format!("~~~markdown\n{coordinator_decision}\n\n{waiver}\n~~~"),
            extension,
        ),
        (
            "fenced waiver text",
            format!("{coordinator_decision}\n\n```text\n{waiver}\n```"),
            extension,
        ),
        (
            "waiver outside decision subsection",
            format!("{coordinator_decision}\n\n### Notes\n\n{waiver}"),
            extension,
        ),
        (
            "unauthorized role",
            format!("### Decision, 2026-12-21 (implementer): keep layout\n\n{waiver}"),
            extension,
        ),
        (
            "invalid calendar date",
            format!("### Decision, 2026-02-29 (coordinator): keep layout\n\n{waiver}"),
            extension,
        ),
    ];
    let png = foreman_test_support::make_seeded_png(1, 1, 42);
    let baseline = serde_json::to_vec(&json!({
        "recipe": { "reference": "recipes/ui#main" },
        "reference": { "kind": BASELINE, "path": "home.png" }
    }))
    .unwrap();
    let cases = [
        ("feature extends source health", extension),
        (
            "regression baseline with changed element",
            Case {
                reference_kind: BASELINE,
                ..applied
            },
        ),
        (
            "bug",
            Case {
                issue_type: "Bug",
                ..applied
            },
        ),
        (
            "regression only",
            Case {
                elements: REGRESSION,
                ..applied
            },
        ),
        (
            "missing rendered element",
            Case {
                elements: "",
                ..extension
            },
        ),
        (
            "owned directory",
            Case {
                path: "docs/scenarios/designs/3422-current/screen.json",
                ..applied
            },
        ),
        (
            "nested under an owned directory",
            Case {
                path: NESTED_DESIGN,
                refusal_detail: Some(NESTED_DESIGN),
                ..extension
            },
        ),
        (
            "explicit owner",
            Case {
                owner: Some(&json!(ISSUE)),
                ..applied
            },
        ),
        (
            "null owner under earlier design",
            Case {
                path: EARLIER_DESIGN,
                owner: Some(&Value::Null),
                refusal_detail: Some(EARLIER_DESIGN),
                ..extension
            },
        ),
        (
            "directory with a similar issue number",
            Case {
                path: SIMILAR_ISSUE,
                refusal_detail: Some(SIMILAR_ISSUE),
                ..extension
            },
        ),
        (
            "existing design issue",
            Case {
                gate: DesignGate::ExistingDesign,
                ..applied
            },
        ),
        (
            "draft decision only",
            Case {
                draft_footer: &format!(
                    "## Decisions\n\n### Decision, 2026-12-21 (coordinator): existing design holds for `{SOURCE_HEALTH}`"
                ),
                ..extension
            },
        ),
        (
            "duplicate declarations with a changed element",
            Case {
                elements: &format!(
                    "{REGRESSION}- Visual scenario: {SOURCE_HEALTH}\n{CAPACITY}- Visual scenario: {SOURCE_HEALTH}\n{CAPACITY}"
                ),
                ..extension
            },
        ),
        (
            "explicit design need emits one refusal",
            Case {
                draft_footer: "## Open questions\n\n- Design needed: Source health capacity block",
                refusal_detail: Some("Source health capacity block"),
                ..extension
            },
        ),
        (
            "no design policy",
            Case {
                gate: DesignGate::NoDesignPolicy,
                ..applied
            },
        ),
        (
            "visual validation omitted",
            Case {
                gate: DesignGate::NoVisualValidation,
                ..applied
            },
        ),
    ];
    let decision_cases = decisions.iter().map(|(name, decision, case)| {
        (
            *name,
            Case {
                live_decision: decision,
                ..*case
            },
        )
    });
    for (name, case) in decision_cases.chain(cases) {
        let (_dir, core, _clock, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
        let path = case.path;
        match case.gate {
            DesignGate::ExistingDesign => {
                seed_issue_both(
                    &core,
                    &writer,
                    (3423, "Design the capacity block"),
                    "## Foreman\n```yaml\ndesign: { for: 3422 }\n```\n",
                    (Some("Task"), &["area: ui", "priority: p1", "spec: draft"]),
                )
                .await;
            }
            DesignGate::NoDesignPolicy => {
                let config = TEST_CONFIG_YAML.replace(
                    "design:\n  skill: visual-design\n  sources:\n    - docs/design.md\n",
                    "",
                );
                let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
                repo.config_sha = Some(sha256_hex(config.as_bytes()));
                repo.config_yaml = Some(config.clone());
                core.store.upsert_repo(repo).await.unwrap();
                writer.state().config_yaml = Some(config);
            }
            DesignGate::Enabled | DesignGate::NoVisualValidation => {}
        }
        let live_body = format!("{VISUAL_ISSUE_BODY}\n{}\n", case.live_decision);
        seed_issue_both(
            &core,
            &writer,
            (ISSUE, "Show connector capacity"),
            &live_body,
            (
                Some(case.issue_type),
                &["area: ui", "priority: p1", "spec: draft"],
            ),
        )
        .await;
        let mut scenario = json!({
            "recipe": { "reference": "recipes/ui#main" },
            "reference": { "kind": case.reference_kind, "path": "home.png" },
            "acceptance": { "details": ["Keep the heading visible"] }
        });
        if let Some(owner) = case.owner {
            scenario["issue"] = owner.clone();
        }
        let bytes = serde_json::to_vec(&scenario).unwrap();
        let image = format!("{}/home.png", path.rsplit_once('/').unwrap().0);
        mock_visual_evidence(
            &writer,
            &[
                (EXPLORE, &baseline),
                ("docs/scenarios/home.png", &png),
                (path, &bytes),
                (&image, &png),
                ("recipes/ui/checks.json", VISUAL_CHECKS_JSON),
            ],
        );
        let mut choices = format!(
            "- Visual scenario: {EXPLORE}\n{REGRESSION}- Visual scenario: {path}\n{}",
            case.elements
        );
        if case.issue_type == "Bug" {
            choices.insert_str(
                0,
                &format!(
                    "- Evidence plan (bug): Visual QA reproduction {path} shows stale capacity.\n"
                ),
            );
        }
        for dry_run in [true, false] {
            if !dry_run && !case.live_decision.is_empty() {
                let mut stored = core
                    .store
                    .get_issue("acme/app", ISSUE)
                    .await
                    .unwrap()
                    .unwrap();
                stored.body = VISUAL_ISSUE_BODY.to_owned();
                core.store.upsert_issue(stored).await.unwrap();
            }
            let mut request =
                visual_apply_request_with_choices(dry_run, "src/ui/home.tsx", &choices);
            request.issue = ISSUE;
            request.expect_revision = Some(sha256_hex(live_body.as_bytes()));
            request.validate_visual = !matches!(case.gate, DesignGate::NoVisualValidation);
            request.draft_body.push('\n');
            request.draft_body.push_str(case.draft_footer);
            let result = apply_verified(&core, request).await.unwrap();
            if let Some(detail) = case.refusal_detail {
                assert_eq!(result.action, RefineAction::Refused, "{name}: {result:?}");
                let [gap] = result.gaps.as_slice() else {
                    panic!("{name}: {result:?}");
                };
                assert_eq!(gap.section, RefineGapSection::ChoicesMade, "{name}");
                assert_eq!(gap.rule, "design-needed", "{name}");
                assert!(gap.message.contains(detail), "{name}: {gap:?}");
                assert!(
                    gap.message.contains("foreman design acme/app 3422 --file"),
                    "{name}: {gap:?}"
                );
            } else {
                assert_eq!(result.action, RefineAction::Applied, "{name}: {result:?}");
            }
            if dry_run || case.refusal_detail.is_some() {
                assert_eq!(writer.write_count(), 0, "{name}");
            } else {
                assert!(writer.write_count() > 0, "{name}");
            }
        }
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn lane_socket_hard_refuses_all_nine_refine_and_measure_ops() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    cfg.lane_socket_path = Some(dir.path().join("run/foremand-lane.sock"));
    let lane_sock = cfg.lane_socket_path.clone().unwrap();
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_webhook_enabled(false)
        .start()
        .await
        .unwrap();

    let ops = [
        "refine.next",
        "refine.brief",
        "refine.apply",
        "refine.refresh",
        "measure.ticket",
        "measure.claim",
        "measure.import",
        "measure.open_verification",
        "measure.refresh",
    ];
    let handle = tokio::task::spawn_blocking(move || {
        for op in ops {
            let mut client = SyncUnixRpcClient::connect(
                &lane_sock,
                SyncRpcConfig {
                    max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
                    ..SyncRpcConfig::default()
                },
            )
            .unwrap();
            let err = client.call(op, json!({})).unwrap_err();
            match err {
                foreman_ipc::IpcError::Remote { code, .. } => {
                    assert_eq!(
                        code, ERR_FORBIDDEN,
                        "op {op} must be ERR_FORBIDDEN on lane socket"
                    );
                }
                other => panic!("expected Remote ERR_FORBIDDEN for {op}, got {other:?}"),
            }
        }
    });
    handle.await.unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn refine_next_brief_apply_and_refresh_end_to_end() {
    let now = 1_760_000_000i64;
    let main_sha = "abcdef1234567890abcdef1234567890abcdef12";
    let main_short = "abcdef1";
    let old_short = "1111111";
    let (_dir, core, _clock, writer) = build_core_and_repo(now, main_sha).await;

    seed_issue_both(
        &core,
        &writer,
        (1, "Core Epic"),
        "## Goal\nDeliver core.\n\n## Done when\n- [ ] Leaves merged.\n\n## Out of scope\nNone.\n\n## Choices made\nDirect.\n",
        (Some("Epic"), &["area: core", "priority: p1"]),
    )
    .await;

    let issue2_body = "\
## Goal
Add widget support.

## Done when
- [ ] Widget renders cleanly with bounded output

## Out of scope
None.

## Choices made
- Existing choice stays intact.
";
    seed_issue_both(
        &core,
        &writer,
        (2, "Add widget"),
        issue2_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;

    let old_yaml = format!(
        "\
not_before: \"2025-01-01\"
lane:
  base: \"{old_short}\"
  refreshed_at: 2025-09-01T00:00:00Z
  touches:
    - src/mod.rs
  reads: []
  resources: []
  run_surface: none
"
    );
    let issue3_body = format!(
        "\
## Goal
Refresh target.

## Done when
- [ ] Passes checks.

## Out of scope
None.

## Choices made
- Refinement path: routine
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: direct implementation

## Foreman
```text
{old_yaml}```

~~~yaml
{old_yaml}~~~
"
    );
    seed_issue_both(
        &core,
        &writer,
        (3, "Ready stale base"),
        &issue3_body,
        (Some("Task"), &["area: core", "priority: p2", "spec: ready"]),
    )
    .await;

    let issue4_body = "\
## Goal
Design widget.

## Done when
- [ ] Design scenarios recorded.

## Out of scope
None.

## Choices made
- Design sketch.

## Foreman
```yaml
design:
  for: 2
```
";
    seed_issue_both(
        &core,
        &writer,
        (4, "Design for #2"),
        issue4_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;

    for child in [2u64, 3, 4] {
        core.store
            .upsert_issue_relation(
                "acme/app",
                IssueRelation {
                    parent_or_blocked: 1,
                    child_or_blocker: child,
                    kind: IssueRelationKind::SubIssue,
                },
            )
            .await
            .unwrap();
    }

    let next = handle_refine_next(
        &core,
        RefineNextParams {
            repo: "acme/app".into(),
            tried: vec![],
            written: vec![],
            in_progress: vec![],
            count: Some(3),
            goal: Some(json!({ "version": 1, "select": { "under": 1 } })),
            limit: None,
            today: Some("2025-10-10".into()),
        },
    )
    .await
    .unwrap();
    assert!(!next.complete, "unexpected complete next: {next:?}");
    assert!(
        next.next.iter().any(|e| e.issue == 4
            && e.disposition == RefineDisposition::Adopt
            && e.command.is_some()),
        "expected #4 Adopt in {next:?}"
    );
    assert!(next.next.iter().any(|e| e.issue == 2
        && e.disposition == RefineDisposition::Redraft
        && e.draft_path.is_some()));

    let next_after_write = handle_refine_next(
        &core,
        RefineNextParams {
            repo: "acme/app".into(),
            tried: vec![2],
            written: vec![2],
            in_progress: vec![],
            count: Some(2),
            goal: Some(json!({ "version": 1, "select": { "under": 1 } })),
            limit: None,
            today: Some("2025-10-10".into()),
        },
    )
    .await
    .unwrap();
    assert!(!next_after_write.complete);
    assert_eq!(next_after_write.reason, None);
    let selected: Vec<u64> = next_after_write.next.iter().map(|e| e.issue).collect();
    assert_eq!(selected, [4]);

    for (path, text) in [
        ("lane-note", "Prefer the existing widget harness.\n"),
        (
            "production-gates",
            "Check the widget rollout after merge.\n",
        ),
    ] {
        writer.state().file_at_ref.insert(
            format!("{main_sha}:.github/foreman/{path}.md"),
            Some(text.to_owned()),
        );
    }
    let brief_res = handle_refine_brief(
        &core,
        RefineBriefParams {
            repo: "acme/app".into(),
            issue: 2,
            goal: Some(json!({ "version": 1, "select": { "under": 1 } })),
            force: false,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(brief_res.action, RefineBriefAction::Brief);
    let rendered = brief_res.rendered.unwrap();
    let brief = brief_res.brief.unwrap();
    for (guidance, expected) in [
        (
            brief.lane_note.as_deref(),
            "Prefer the existing widget harness.\n",
        ),
        (
            brief.production_gates.as_deref(),
            "Check the widget rollout after merge.\n",
        ),
    ] {
        assert_eq!(guidance, Some(expected));
        assert!(rendered.contains(expected));
    }
    assert_eq!(brief.main, main_short);
    assert_eq!(brief.epic.as_ref().map(|e| e.number), Some(1));
    assert!(
        brief
            .instructions
            .contains("gh issue view 2 --repo acme/app")
    );

    let design_brief = handle_refine_brief(
        &core,
        RefineBriefParams {
            repo: "acme/app".into(),
            issue: 4,
            goal: None,
            force: false,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(design_brief.action, RefineBriefAction::Refused);

    let bad_draft_missing_choice = format!(
        "\
## Choices made
- Refinement path: routine — small widget
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders widget

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/widget.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let res_missing = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 2,
            draft_body: bad_draft_missing_choice,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(res_missing.action, RefineAction::Refused);
    assert!(!res_missing.findings.is_empty());
    assert_eq!(writer.write_count(), 0);

    let spoofed_amendment_draft = format!(
        "\
## Choices made
- Refinement path: routine — small widget
- Existing choice stays intact.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: narrowed: \"Widget renders cleanly with bounded\" deferred follow-up
  Authority: founder in session

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/widget.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let res_spoof = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 2,
            draft_body: spoofed_amendment_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: false,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(res_spoof.action, RefineAction::Refused);
    assert!(
        res_spoof
            .gaps
            .iter()
            .any(|g| g.rule == "scope-amendment-unauthorized")
    );
    assert_eq!(writer.write_count(), 0);

    let valid_draft = format!(
        "\
## Choices made
- Refinement path: routine — small widget
- Existing choice stays intact.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders widget in src/widget.rs

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/widget.rs
  reads: []
  resources: []
  run_surface: none
```

## Open questions
None.
"
    );
    let rev_mismatch = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 2,
            draft_body: valid_draft.clone(),
            verified_sha256: None,
            validate_visual: false,
            expect_revision: Some("0".repeat(64)),
            dry_run: false,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rev_mismatch.action, RefineAction::Refused);
    assert_eq!(writer.write_count(), 0);

    for (draft_base, fence, action) in [
        (main_short, "```", RefineAction::Applied),
        (main_sha, "~~~", RefineAction::Applied),
        (
            "0000000000000000000000000000000000000000",
            "```",
            RefineAction::Refused,
        ),
    ] {
        let dry_ok = apply_verified(
            &core,
            RefineApplyParams {
                repo: "acme/app".into(),
                issue: 2,
                draft_body: valid_draft
                    .replace(main_short, draft_base)
                    .replace("```", fence),
                verified_sha256: None,
                validate_visual: false,
                expect_revision: Some(sha256_hex(issue2_body.as_bytes())),
                dry_run: true,
                basis: None,
                goal: None,
                today: Some("2025-10-10".into()),
                open_pr: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(dry_ok.action, action, "{draft_base}, {fence}: {dry_ok:?}");
        assert!(dry_ok.dry_run);
        if action == RefineAction::Applied {
            assert_eq!(dry_ok.labels.add, vec!["spec: ready"]);
            assert_eq!(dry_ok.labels.remove, vec!["spec: draft"]);
        } else {
            assert_eq!(dry_ok.findings, ["draft lane needs a quoted base SHA"]);
        }
    }
    assert_eq!(writer.write_count(), 0);

    seed_issue_both(
        &core,
        &writer,
        (6, "Widget variant"),
        issue2_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;
    for (issue, suffix, rule) in [
        (2, "", "design-needed-existing"),
        (2, "\n## Unknown section\n", "design-needed-existing"),
        (6, "", "design-needed"),
    ] {
        let reply = apply_verified(
            &core,
            RefineApplyParams {
                repo: "acme/app".into(),
                issue,
                draft_body: valid_draft.replace("None.", "Design needed: widget panel") + suffix,
                verified_sha256: None,
                validate_visual: false,
                expect_revision: None,
                dry_run: true,
                basis: None,
                goal: None,
                today: None,
                open_pr: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(reply.action, RefineAction::Refused);
        assert!(reply.gaps.iter().any(|gap| gap.rule == rule), "{reply:?}");
    }

    let live_ok = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 2,
            draft_body: valid_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: Some(sha256_hex(issue2_body.as_bytes())),
            dry_run: false,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(live_ok.action, RefineAction::Applied);
    assert!(!live_ok.dry_run);
    writer.assert_stored(&core.store, "acme/app", 2).await;
    let stored2 = core.store.get_issue("acme/app", 2).await.unwrap().unwrap();
    assert!(stored2.labels.iter().any(|l| l == "spec: ready"));
    assert!(!stored2.labels.iter().any(|l| l == "spec: draft"));
    assert!(stored2.body.contains("src/widget.rs"));

    let refresh_ok = handle_refine_refresh(
        &core,
        RefineRefreshParams {
            repo: "acme/app".into(),
            issue: 3,
            expect_revision: None,
            dry_run: false,
            goal: None,
            today: Some("2025-10-10".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(refresh_ok.action, RefineAction::Refreshed);
    writer.assert_stored(&core.store, "acme/app", 3).await;
    let stored3 = core.store.get_issue("acme/app", 3).await.unwrap().unwrap();
    assert!(stored3.body.contains(&format!("base: \"{main_short}\"")));
    assert!(stored3.body.contains("not_before: \"2025-01-01\""));

    assert!(stored3.body.contains(&format!("```text\n{old_yaml}```")));
    let refreshed = foreman_contract::body::valid_foreman_block(&stored3.body).unwrap();
    assert_eq!(refreshed.lane.unwrap().base, main_short);
    assert!(stored3.body.contains("~~~yaml\n"));

    let refresh_cur = handle_refine_refresh(
        &core,
        RefineRefreshParams {
            repo: "acme/app".into(),
            issue: 3,
            expect_revision: None,
            dry_run: false,
            goal: None,
            today: Some("2025-10-10".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(refresh_cur.action, RefineAction::Current);

    for (base, expected) in [
        (main_sha, RefineAction::Current),
        (&main_sha[..12], RefineAction::Current),
        ("abcdef19", RefineAction::Refreshed),
    ] {
        let mut issue = stored3.clone();
        issue.body = issue3_body.replace(old_short, base);
        core.store.upsert_issue(issue).await.unwrap();
        let preview = handle_refine_refresh(
            &core,
            RefineRefreshParams {
                repo: "acme/app".into(),
                issue: 3,
                expect_revision: None,
                dry_run: true,
                goal: None,
                today: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(preview.action, expected, "base {base}");
    }

    seed_issue_both(
        &core,
        &writer,
        (5, "Partial label test"),
        issue2_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;
    let partial_draft = format!(
        "\
## Choices made
- Refinement path: routine — partial check
- Existing choice stays intact.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders widget

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/p5.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let label_added = |call: &RecordedCall| {
        matches!(call, RecordedCall::Rest { method: WriteMethod::Post, path, .. }
            if path.ends_with("/issues/5/labels"))
    };
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Interruption {
        LabelWriteFails,
        ComparisonFails,
        BodyOverwritten,
    }
    for interruption in [
        Interruption::LabelWriteFails,
        Interruption::ComparisonFails,
        Interruption::BodyOverwritten,
    ] {
        writer.clear_faults();
        writer.clear();
        seed_issue_both(
            &core,
            &writer,
            (5, "Partial label test"),
            issue2_body,
            (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
        )
        .await;
        match interruption {
            Interruption::LabelWriteFails => {
                writer.fail_rest(WriteMethod::Post, "/issues/5/labels");
            }
            Interruption::ComparisonFails => {
                writer.state().issue_write_time = Some(format_rfc3339_utc(4_100_000_000));
                let (github, store) = (Arc::downgrade(&writer), core.store.clone());
                writer.delay_answers(move |call| {
                    let github = github.upgrade().unwrap();
                    if !call.reads_issue() || !github.calls().iter().any(label_added) {
                        return None;
                    }
                    github.fail_when(RecordedCall::reads_issue);
                    let store = store.clone();
                    Some(Box::pin(async move {
                        let repeated = store.get_issue("acme/app", 5).await.unwrap().unwrap();
                        assert_eq!(repeated.updated_at, 4_100_000_000);
                        store.store_issue_versions(vec![repeated]).await.unwrap();
                    }))
                });
            }
            Interruption::BodyOverwritten => {
                writer.override_response(Arc::new(move |state, _, call| {
                    if label_added(call) {
                        let issue = state.issues.get_mut("I_acme/app#5").unwrap();
                        issue.node["body"] = json!("Overwritten");
                    }
                    None
                }));
            }
        }
        let partial_res = apply_verified(
            &core,
            RefineApplyParams {
                repo: "acme/app".into(),
                issue: 5,
                draft_body: partial_draft.clone(),
                verified_sha256: None,
                validate_visual: false,
                expect_revision: None,
                dry_run: false,
                basis: None,
                goal: None,
                today: Some("2025-10-10".into()),
                open_pr: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            partial_res.action,
            RefineAction::Partial,
            "{interruption:?}: {partial_res:?}"
        );
        let recorded = attempts(&core).await;
        assert!(
            recorded.iter().any(|row| row.apply_ms.is_some()
                && (row.outcome, row.failure_code)
                    == (
                        RefineOutcome::Partial,
                        Some(RefineFailureCode::LabelWriteFailed)
                    )),
            "{interruption:?}: {recorded:?}"
        );
        assert!(
            partial_res
                .reasons
                .iter()
                .any(|r| r.contains("spec-label-write-failed")),
            "{interruption:?}"
        );
        assert!(
            !writer.calls().iter().any(|call| matches!(
                call,
                RecordedCall::Rest {
                    method: WriteMethod::Delete,
                    ..
                }
            )),
            "{interruption:?}"
        );
        let stored = core.store.get_issue("acme/app", 5).await.unwrap().unwrap();
        assert_eq!(
            stored.body == "Overwritten",
            interruption == Interruption::BodyOverwritten,
            "{interruption:?}"
        );
    }
}

#[tokio::test]
async fn measure_lifecycle_authority_atomic_claim_publish_and_open_verification() {
    let now = 1_760_000_000i64;
    let main_sha = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
    let pr_head = "9999888877776666555544443333222211110000";
    let (_dir, core, clock, writer) = build_core_and_repo(now, main_sha).await;

    let issue10_body = "\
## Goal
Speed up hot query.

## Done when
- [ ] Hot query stays under 200ms p95.

## Out of scope
None.

## Choices made
- Direct optimization.

## Foreman
```yaml
lane:
  base: \"aaaa111\"
  refreshed_at: 2025-10-01T00:00:00Z
  touches:
    - src/query.rs
  reads: []
  resources: []
  run_surface: none
  performance:
    - id: hot-query-p95
      workload: hot-query
      input_class: medium
      purpose: regression
      baseline:
        value: 350
        bound: exact
        environment: prod
        at: \"2025-09-20\"
        source: bench
      environment: prod
      pre_arm: measured
      confirm:
        activation: rollout-flag
        source: prod-metrics
        window_days: 2
        owner: ops
        on_fail: fix-forward
        gates:
          - 11
```
";
    seed_issue_both(
        &core,
        &writer,
        (10, "Optimize hot query"),
        issue10_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    seed_issue_both(
        &core,
        &writer,
        (11, "Downstream gated issue"),
        "## Goal\nFollow-up.\n\n## Done when\n- [ ] Done.\n\n## Out of scope\nNone.\n\n## Choices made\nWait.\n",
        (Some("Task"), &["area: core", "priority: p2", "spec: draft"]),
    )
    .await;

    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 20,
            head_sha: pr_head.into(),
            base_sha: main_sha.into(),
            merge_base_sha: None,
            branch: "feat/10-query".into(),
            state: "open".into(),
            draft: false,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            closing_issues: vec![10],
            updated_at: now,
        })
        .await
        .unwrap();
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::open("feat/10-query", pr_head, vec![10]),
    );
    writer.seed_pair_review(pr_head, "success", "Approved.");

    let refused_no_grant = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 10,
            obligation: "hot-query-p95".into(),
            stage: MeasureStage::Candidate,
            pr: Some(20),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"tenant":"t1"}"#.into()),
            capture_output: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(refused_no_grant.action, MeasureAction::Refused);
    assert!(
        core.store
            .list_measure_tickets("acme/app", None)
            .await
            .unwrap()
            .is_empty()
    );

    let grant = handle_authority_grant(
        &core,
        AuthorityGrantParams {
            repo: "acme/app".into(),
            id: "prod-meas-10".into(),
            allow: vec![AuthorityAction::ProductionMeasurement],
            expires: format_rfc3339_utc(now + 7200),
            actor: Some("founder".into()),
            subjects: vec![10],
            retry_allowance: None,
            intake_org: None,
            environment: Some("prod".into()),
            workload: Some("hot-query".into()),
            staging_reasons: vec![],
            expect_revision: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert!(grant.grant.is_some());

    let dry_ticket = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 10,
            obligation: "hot-query-p95".into(),
            stage: MeasureStage::Candidate,
            pr: Some(20),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"tenant":"t1"}"#.into()),
            capture_output: None,
            dry_run: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(dry_ticket.action, MeasureAction::Issued);
    assert!(dry_ticket.dry_run);
    assert!(
        core.store
            .list_measure_tickets("acme/app", None)
            .await
            .unwrap()
            .is_empty()
    );

    let issued = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 10,
            obligation: "hot-query-p95".into(),
            stage: MeasureStage::Candidate,
            pr: Some(20),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"tenant":"t1"}"#.into()),
            capture_output: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(issued.action, MeasureAction::Issued);
    let ticket_val = issued.ticket.unwrap();
    let ticket_id = ticket_val["id"].as_str().unwrap().to_owned();
    let param_id = ticket_val["parameter_set"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let param_ver = ticket_val["parameter_set"]["version"].as_u64().unwrap();

    let mut futs = Vec::new();
    for idx in 0..6usize {
        let c = Arc::clone(&core);
        let tid = ticket_id.clone();
        futs.push(tokio::spawn(async move {
            handle_measure_claim(
                &c,
                MeasureClaimParams {
                    repo: "acme/app".into(),
                    ticket_id: tid,
                    claimer: Some(format!("runner-{idx}")),
                    ttl_secs: Some(600),
                    dry_run: false,
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut claim_nonce = None;
    let mut refused_claims = 0usize;
    for h in futs {
        let res = h.await.unwrap();
        match res.action {
            MeasureAction::Claimed => {
                assert!(claim_nonce.is_none());
                claim_nonce = res
                    .environment
                    .as_ref()
                    .and_then(|e| e.get("FOREMAN_MEASURE_CLAIM"))
                    .cloned();
            }
            MeasureAction::Refused => {
                assert!(res.reasons.iter().any(|r| r == "budget-spent"));
                refused_claims += 1;
            }
            other => panic!("unexpected claim action: {other:?}"),
        }
    }
    let claim_nonce = claim_nonce.expect("exactly one claim succeeded");
    assert_eq!(refused_claims, 5);

    let observation = json!({
        "version": 1,
        "public": {
            "ticket": ticket_id,
            "claim": claim_nonce,
            "workload": "hot-query",
            "input_class": "medium",
            "parameter_set": { "id": param_id, "version": param_ver },
            "unit": "ms",
            "run_conditions": { "load": "quiet", "environment": "prod" },
            "attempts": [
                { "n": 1, "warmup": true, "outcome": "ok", "elapsed_ms": 210.0 },
                { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 120.0 },
                { "n": 3, "warmup": false, "outcome": "ok", "elapsed_ms": 140.0 }
            ]
        },
        "private": {}
    });

    let mut invalid_observations: Vec<_> = [
        (r#"{"version":2,"public":{},"private":{}}"#, None),
        (
            r#"{"version":1,"public":{"attempts":[{"elapsed_ms":1e309}]},"private":{}}"#,
            Some("/"),
        ),
        (
            r#"{"version":1,"public":{"attempts":[{"elapsed_ms":NaN}]},"private":{}}"#,
            Some("/"),
        ),
        ("null", Some("/")),
        ("[]", Some("/")),
        ("123", Some("/")),
    ]
    .into_iter()
    .map(|(raw, path)| (raw.to_owned(), path))
    .collect();
    let invalid_integers = ["1.0", "1.5", "18446744073709551616"];
    for (path, numbers) in [
        ("/version", &invalid_integers[..1]),
        ("/public/parameter_set/version", &invalid_integers[..]),
        ("/public/attempts/1/n", &invalid_integers[..]),
    ] {
        for number in numbers {
            let mut invalid_observation = observation.clone();
            *invalid_observation.pointer_mut(path).unwrap() =
                serde_json::from_str::<Value>(number).unwrap();
            invalid_observations.push((invalid_observation.to_string(), Some(path)));
        }
    }
    for (observation_json, path) in invalid_observations {
        let bad_obs = handle_measure_import(
            &core,
            MeasureImportParams {
                repo: "acme/app".into(),
                ticket_id: ticket_id.clone(),
                observation_json,
                publish: false,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(bad_obs.action, MeasureAction::Refused, "{path:?}");
        assert_eq!(bad_obs.reasons, ["schema-invalid"]);
        if let Some(path) = path {
            assert_eq!(bad_obs.fields, [path]);
        } else {
            assert!(bad_obs.fields.iter().any(|field| field == "/version"));
        }
    }
    assert_eq!(
        core.store
            .get_measure_ticket(&ticket_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MeasureTicketStatus::Claimed,
    );
    let obs_json = observation.to_string();

    let imported = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: ticket_id.clone(),
            observation_json: obs_json.clone(),
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(imported.action, MeasureAction::Imported);
    assert_eq!(
        imported.decision.as_ref().map(|d| d.verdict),
        Some(MeasureVerdictKind::Passed)
    );
    assert!(imported.publication.is_some());
    assert_eq!(writer.state().check_runs.len(), 1);

    clock.advance(3600);
    let decl_id = sha256_hex(TEST_CONFIG_YAML.replace("\r\n", "\n").as_bytes());
    let stored_dec = core
        .store
        .get_measure_decision("acme/app", 20, pr_head, &decl_id)
        .await
        .unwrap()
        .expect("SHA-anchored measure_decision persisted");
    assert_eq!(stored_dec.head_sha, pr_head);

    let reimport = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: ticket_id.clone(),
            observation_json: obs_json,
            publish: false,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(reimport.action, MeasureAction::Unchanged);
    assert_eq!(
        core.store
            .get_measure_ticket(&ticket_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MeasureTicketStatus::Imported
    );

    let writes_before = writer.write_count();
    let preview = handle_measure_refresh(
        &core,
        MeasureRefreshParams {
            repo: "acme/app".into(),
            pr: 20,
            publish: false,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(preview.action, MeasureRefreshAction::Previewed);
    assert!(preview.dry_run);
    assert_eq!(writer.write_count(), writes_before);

    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 20,
            head_sha: pr_head.into(),
            base_sha: main_sha.into(),
            merge_base_sha: None,
            branch: "feat/10-query".into(),
            state: "merged".into(),
            draft: false,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            closing_issues: vec![10],
            updated_at: core.clock.now_unix(),
        })
        .await
        .unwrap();
    let merge_sha = "7777666655554444333322221111000099998888";
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::merged(
            "feat/10-query",
            pr_head,
            merge_sha,
            &format_rfc3339_utc(core.clock.now_unix()),
            vec![10],
        ),
    );

    let denied_ov = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 20,
            publish: true,
            dry_run: false,
            basis: Some(AuthorityBasis::Action {
                action: AuthorityAction::IssueIntake,
            }),
        },
    )
    .await
    .unwrap();
    assert_eq!(denied_ov.action, MeasureOpenVerificationAction::Refused);

    let filed_ov = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 20,
            publish: true,
            dry_run: false,
            basis: Some(AuthorityBasis::Founder),
        },
    )
    .await
    .unwrap();
    assert_eq!(filed_ov.action, MeasureOpenVerificationAction::Filed);
    assert_eq!(filed_ov.issues.len(), 1);
    let ver_issue_num = filed_ov.issues[0].verification_issue.unwrap();
    writer
        .assert_stored(&core.store, "acme/app", ver_issue_num)
        .await;
    assert_eq!(filed_ov.issues[0].gates, vec![11]);

    let rerun_ov = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 20,
            publish: true,
            dry_run: false,
            basis: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rerun_ov.action, MeasureOpenVerificationAction::AlreadyFiled);

    let conf_ticket = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: ver_issue_num,
            obligation: "hot-query-p95".into(),
            stage: MeasureStage::Confirm,
            pr: Some(20),
            root_issue: Some(10),
            deployed: Some(pr_head.into()),
            parameters_json: None,
            capture_output: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(conf_ticket.action, MeasureAction::Issued);
    let conf_tid = conf_ticket.ticket.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let conf_claim = handle_measure_claim(
        &core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: conf_tid.clone(),
            claimer: Some("ops".into()),
            ttl_secs: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(conf_claim.action, MeasureAction::Claimed);
    let conf_nonce = conf_claim.environment.unwrap()["FOREMAN_MEASURE_CLAIM"].clone();

    let conf_obs = json!({
        "version": 1,
        "public": {
            "ticket": conf_tid,
            "claim": conf_nonce,
            "workload": "hot-query",
            "input_class": "medium",
            "parameter_set": { "id": param_id, "version": param_ver },
            "unit": "ms",
            "run_conditions": { "load": "quiet", "environment": "prod" },
            "window": {
                "from": format_rfc3339_utc(now),
                "to": format_rfc3339_utc(now + 3 * 86_400)
            },
            "attempts": [
                { "n": 1, "warmup": true, "outcome": "ok", "elapsed_ms": 180.0 },
                { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 110.0 },
                { "n": 3, "warmup": false, "outcome": "ok", "elapsed_ms": 130.0 }
            ]
        },
        "private": {}
    })
    .to_string();

    writer.change_issue_after_patch("acme/app", ver_issue_num, |node| {
        node["title"] = json!("Renamed meanwhile");
        node["updatedAt"] = json!(format_rfc3339_utc(4_100_000_000));
    });
    let conf_pub = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: conf_tid,
            observation_json: conf_obs,
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(conf_pub.action, MeasureAction::Imported);
    let confirmation = conf_pub.confirmation.expect("confirmation view returned");
    assert_eq!(confirmation.verdict, MeasureVerdictKind::Passed);
    assert!(confirmation.closed);
    assert_eq!(writer.state().comments.len(), 1);
    assert!(
        writer.state().comments[0]["body"]
            .as_str()
            .unwrap()
            .starts_with("Confirmation result: ")
    );
    writer
        .assert_stored(&core.store, "acme/app", ver_issue_num)
        .await;
    assert_eq!(
        core.store
            .get_issue("acme/app", ver_issue_num)
            .await
            .unwrap()
            .unwrap()
            .state,
        "closed"
    );

    let staged_body = "\
## Goal
Staged query check.

## Done when
- [ ] Staged obligation tracked.

## Out of scope
None.

## Choices made
- Staged.

## Foreman
```yaml
lane:
  base: \"aaaa111\"
  refreshed_at: 2025-10-01T00:00:00Z
  touches:
    - src/staged.rs
  reads: []
  resources: []
  run_surface: none
  performance:
    - id: staged-q
      workload: hot-query
      input_class: medium
      purpose: regression
      baseline:
        value: 300
        bound: exact
        environment: prod
        at: \"2025-09-20\"
        source: bench
      environment: prod
      pre_arm: staged
      staged:
        reason: production-only-boundary
        grant: stage-grant-30
```
";
    seed_issue_both(
        &core,
        &writer,
        (30, "Staged perf"),
        staged_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 31,
            head_sha: pr_head.into(),
            base_sha: main_sha.into(),
            merge_base_sha: None,
            branch: "feat/30-staged".into(),
            state: "open".into(),
            draft: false,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            closing_issues: vec![30],
            updated_at: core.clock.now_unix(),
        })
        .await
        .unwrap();

    handle_authority_grant(
        &core,
        AuthorityGrantParams {
            repo: "acme/app".into(),
            id: "stage-grant-30".into(),
            allow: vec![AuthorityAction::StagedVerification],
            expires: format_rfc3339_utc(core.clock.now_unix() + 7200),
            actor: Some("founder".into()),
            subjects: vec![30],
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: vec![StagingReason::ProductionOnlyBoundary],
            expect_revision: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let staged_active = handle_measure_refresh(
        &core,
        MeasureRefreshParams {
            repo: "acme/app".into(),
            pr: 31,
            publish: false,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        staged_active.decision.as_ref().map(|d| d.verdict),
        Some(MeasureVerdictKind::Staged)
    );

    handle_authority_revoke(
        &core,
        AuthorityRevokeParams {
            repo: "acme/app".into(),
            id: "stage-grant-30".into(),
            expect_revision: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let _ = handle_authority_check(
        &core,
        foreman_protocol::AuthorityCheckParams {
            repo: "acme/app".into(),
            action: AuthorityAction::StagedVerification,
            subject: Some(30),
            destination: None,
            environment: None,
            workload: None,
            staging_reason: Some(StagingReason::ProductionOnlyBoundary),
        },
    )
    .await
    .unwrap();
    let staged_revoked = handle_measure_refresh(
        &core,
        MeasureRefreshParams {
            repo: "acme/app".into(),
            pr: 31,
            publish: false,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        staged_revoked.decision.as_ref().map(|d| d.verdict),
        Some(MeasureVerdictKind::Blocked)
    );
    assert_eq!(
        staged_revoked.decision.unwrap().issues[0].obligations[0].reasons,
        vec!["grant-revoked"]
    );
}

#[tokio::test]
async fn measure_security_gates_ancestry_idempotency_and_multi_root_confirm_regressions() {
    let now = 1_760_000_000i64;
    let main_sha = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
    let pr_head = "1111222233334444555566667777888899990000";
    let merge_sha = "abcdef0123456789abcdef0123456789abcdef01";
    let deployed_sha = "fedcba9876543210fedcba9876543210fedcba98";
    let (_dir, core, clock, writer) = build_core_and_repo(now, main_sha).await;

    let capture_cfg = "\
contract: 2
control_issue: 99
merge:
  method: squash
  required_checks:
    - check
areas:
  - core
verification:
  production_environments: []
performance:
  workloads:
    - id: cap-bench
      boundary: statement
      capture:
        - ./capture.sh
      measure:
        - ./bench.sh
      input_classes:
        - small
      budgets:
        small:
          metric: latency
          unit: ms
          statistic: p95
          ceiling: 150
          samples: 2
          warmup: 0
          load: quiet
";
    core.store
        .upsert_repo(RepoRecord {
            repo: "acme/app".to_owned(),
            checkout_path: Some("/tmp/acme-app".to_owned()),
            default_branch: "main".to_owned(),
            default_sha: Some(main_sha.to_owned()),
            config_yaml: Some(capture_cfg.to_owned()),
            config_sha: Some(sha256_hex(capture_cfg.as_bytes())),
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: Some(now),
        })
        .await
        .unwrap();
    writer.state().config_yaml = Some(capture_cfg.to_owned());

    let multi_root_body = "\
## Goal
Optimize two capture workloads.

## Done when
- [ ] Both obligations stay under 150ms.

## Out of scope
None.

## Choices made
- Direct.

## Foreman
```yaml
lane:
  base: \"aaaa111\"
  refreshed_at: 2025-10-01T00:00:00Z
  touches:
    - src/cap.rs
  reads: []
  resources: []
  run_surface: none
  performance:
    - id: cap-a
      workload: cap-bench
      input_class: small
      purpose: regression
      baseline:
        value: 200
        bound: exact
        environment: isolated
        at: \"2025-09-20\"
        source: bench
      environment: isolated
      pre_arm: measured
      confirm:
        activation: rollout-a
        source: metrics-a
        window_days: 1
        owner: ops
        on_fail: fix-forward
    - id: cap-b
      workload: cap-bench
      input_class: small
      purpose: regression
      baseline:
        value: 200
        bound: exact
        environment: isolated
        at: \"2025-09-20\"
        source: bench
      environment: isolated
      pre_arm: measured
      confirm:
        activation: rollout-b
        source: metrics-b
        window_days: 1
        owner: ops
        on_fail: fix-forward
```
";
    seed_issue_both(
        &core,
        &writer,
        (40, "Multi-root perf"),
        multi_root_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;

    let mut wrong_base = MockPull::open("feat/40", pr_head, vec![40]);
    wrong_base.node["baseRefName"] = json!("release");
    let zero_head = "0000000000000000000000000000000000000000";
    for (pull, review, reason) in [
        (wrong_base, None, "pr-target-mismatch"),
        (
            MockPull::open("feat/40", zero_head, vec![40]),
            None,
            "head-unavailable",
        ),
        (
            MockPull::open("feat/40", pr_head, vec![40]),
            None,
            "head-not-approved",
        ),
        (
            MockPull::open("feat/40", pr_head, vec![40]),
            Some("Approved without digest marker."),
            "reviewer-digest-unavailable",
        ),
    ] {
        writer.seed_pull("acme/app", 41, pull);
        if let Some(summary) = review {
            writer.seed_pair_review(pr_head, "success", summary);
        }
        let result = handle_measure_ticket(
            &core,
            MeasureTicketParams {
                repo: "acme/app".into(),
                issue: 40,
                obligation: "cap-a".into(),
                stage: MeasureStage::Candidate,
                pr: Some(41),
                root_issue: None,
                deployed: None,
                parameters_json: Some(r#"{"k":1}"#.into()),
                capture_output: Some("cap-out".into()),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.action, MeasureAction::Refused);
        assert_eq!(result.reasons, [reason]);
    }

    let decl_id = sha256_hex(capture_cfg.replace("\r\n", "\n").as_bytes());
    let expected_cap_digest =
        sha256_hex(format!("foreman-workload-v1\ncap-bench\nsmall\n{decl_id}\ncap-out").as_bytes());
    writer.seed_pair_review(
        pr_head,
        "success",
        &format!(
            "Approved.\nPerformance workload digest: #40 cap-a {expected_cap_digest}\nPerformance workload digest: #40 cap-b {expected_cap_digest}"
        ),
    );
    writer.state().file_at_ref.insert(
        format!("{pr_head}:.github/foreman.yml"),
        Some(capture_cfg.replace("ceiling: 150", "ceiling: 999")),
    );
    let r_budget = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 40,
            obligation: "cap-a".into(),
            stage: MeasureStage::Candidate,
            pr: Some(41),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"k":1}"#.into()),
            capture_output: Some("cap-out".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_budget.action, MeasureAction::Refused);
    assert_eq!(r_budget.reasons, vec!["budget-mismatch"]);

    writer.state().file_at_ref.clear();
    let r_wd_mismatch = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 40,
            obligation: "cap-a".into(),
            stage: MeasureStage::Candidate,
            pr: Some(41),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"k":1}"#.into()),
            capture_output: Some("tampered-output".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_wd_mismatch.action, MeasureAction::Refused);
    assert_eq!(r_wd_mismatch.reasons, vec!["workload-digest-mismatch"]);

    let issued = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: 40,
            obligation: "cap-a".into(),
            stage: MeasureStage::Candidate,
            pr: Some(41),
            root_issue: None,
            deployed: None,
            parameters_json: Some(r#"{"k":1}"#.into()),
            capture_output: Some("cap-out".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(issued.action, MeasureAction::Issued);
    let tid = issued.ticket.as_ref().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ps_id = issued.ticket.as_ref().unwrap()["parameter_set"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ps_ver = issued.ticket.as_ref().unwrap()["parameter_set"]["version"]
        .as_u64()
        .unwrap();

    let claimed = handle_measure_claim(
        &core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: tid.clone(),
            claimer: Some("runner".into()),
            ttl_secs: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(claimed.action, MeasureAction::Claimed);
    let nonce = claimed.environment.unwrap()["FOREMAN_MEASURE_CLAIM"].clone();

    let obs = json!({
        "version": 1,
        "public": {
            "ticket": tid,
            "claim": nonce,
            "workload": "cap-bench",
            "input_class": "small",
            "parameter_set": { "id": ps_id, "version": ps_ver },
            "unit": "ms",
            "run_conditions": { "load": "quiet", "environment": "isolated" },
            "attempts": [
                { "n": 1, "warmup": false, "outcome": "ok", "elapsed_ms": 90.0 },
                { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 100.0 }
            ]
        },
        "private": { "capture_output": "cap-out" }
    })
    .to_string();

    let pub1 = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: tid.clone(),
            observation_json: obs.clone(),
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(pub1.action, MeasureAction::Imported);
    assert_eq!(writer.state().check_runs.len(), 1);
    let first_cr_id = pub1.publication.as_ref().unwrap().check_run_id;

    let pub2 = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: tid.clone(),
            observation_json: obs,
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(pub2.action, MeasureAction::Unchanged);
    assert_eq!(writer.state().check_runs.len(), 1);
    assert_eq!(pub2.publication.as_ref().unwrap().check_run_id, first_cr_id);

    writer.seed_pair_review(pr_head, "success", "Re-approved without digest marker.");
    let refreshed_no_digest = handle_measure_refresh(
        &core,
        MeasureRefreshParams {
            repo: "acme/app".into(),
            pr: 41,
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(refreshed_no_digest.action, MeasureRefreshAction::Published);
    let ob_a = &refreshed_no_digest.decision.unwrap().issues[0].obligations[0];
    assert_eq!(ob_a.verdict, MeasureVerdictKind::Inconclusive);
    assert!(
        ob_a.reasons
            .iter()
            .any(|r| r == "reviewer-digest-unavailable")
    );

    let mut trunc_pull = MockPull::open("feat/40", pr_head, vec![40]);
    trunc_pull.node["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
    writer.seed_pull("acme/app", 41, trunc_pull);
    let r_trunc = handle_measure_refresh(
        &core,
        MeasureRefreshParams {
            repo: "acme/app".into(),
            pr: 41,
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_trunc.action, MeasureRefreshAction::Refused);
    assert_eq!(r_trunc.reasons, vec!["closing-issues-truncated"]);

    let r_bad_action = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 41,
            publish: true,
            dry_run: false,
            basis: Some(AuthorityBasis::Action {
                action: AuthorityAction::ScopeAmendment,
            }),
        },
    )
    .await
    .unwrap();
    assert_eq!(r_bad_action.action, MeasureOpenVerificationAction::Refused);
    assert_eq!(r_bad_action.reasons, vec!["action-not-permitted"]);

    let mut merged_no_mc = MockPull::open("feat/40", pr_head, vec![40]);
    merged_no_mc.node["state"] = json!("MERGED");
    writer.seed_pull("acme/app", 41, merged_no_mc);
    let r_no_mc = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 41,
            publish: true,
            dry_run: false,
            basis: Some(AuthorityBasis::Founder),
        },
    )
    .await
    .unwrap();
    assert_eq!(r_no_mc.action, MeasureOpenVerificationAction::Refused);
    assert_eq!(r_no_mc.reasons, vec!["pr-not-merged"]);

    writer.seed_pull(
        "acme/app",
        41,
        MockPull::merged(
            "feat/40",
            pr_head,
            merge_sha,
            &format_rfc3339_utc(clock.now_unix()),
            vec![40],
        ),
    );
    let filed = handle_measure_open_verification(
        &core,
        MeasureOpenVerificationParams {
            repo: "acme/app".into(),
            pr: 41,
            publish: true,
            dry_run: false,
            basis: Some(AuthorityBasis::Founder),
        },
    )
    .await
    .unwrap();
    assert_eq!(filed.action, MeasureOpenVerificationAction::Filed);
    let ver_num = filed.issues[0].verification_issue.unwrap();

    writer.state().compare_responses.insert(
        format!("{merge_sha}...{deployed_sha}"),
        json!({ "status": "diverged", "files": [] }),
    );
    let r_ancestry = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            repo: "acme/app".into(),
            issue: ver_num,
            obligation: "cap-a".into(),
            stage: MeasureStage::Confirm,
            pr: Some(41),
            root_issue: Some(40),
            deployed: Some(deployed_sha.into()),
            parameters_json: None,
            capture_output: Some("cap-out".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_ancestry.action, MeasureAction::Refused);
    assert_eq!(r_ancestry.reasons, vec!["deployed-missing-merge"]);

    writer.state().compare_responses.clear();
    let mut confirm_tickets = Vec::new();
    for ob_name in ["cap-a", "cap-b"] {
        let ct = handle_measure_ticket(
            &core,
            MeasureTicketParams {
                repo: "acme/app".into(),
                issue: ver_num,
                obligation: ob_name.into(),
                stage: MeasureStage::Confirm,
                pr: Some(41),
                root_issue: Some(40),
                deployed: Some(deployed_sha.into()),
                parameters_json: None,
                capture_output: Some("cap-out".into()),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(ct.action, MeasureAction::Issued);
        let ctid = ct.ticket.unwrap()["id"].as_str().unwrap().to_owned();
        let cc = handle_measure_claim(
            &core,
            MeasureClaimParams {
                repo: "acme/app".into(),
                ticket_id: ctid.clone(),
                claimer: Some("ops".into()),
                ttl_secs: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        let cnonce = cc.environment.unwrap()["FOREMAN_MEASURE_CLAIM"].clone();
        let cobs = json!({
            "version": 1,
            "public": {
                "ticket": ctid,
                "claim": cnonce,
                "workload": "cap-bench",
                "input_class": "small",
                "parameter_set": { "id": ps_id, "version": ps_ver },
                "unit": "ms",
                "run_conditions": { "load": "quiet", "environment": "isolated" },
                "window": {
                    "from": format_rfc3339_utc(now),
                    "to": format_rfc3339_utc(now + 2 * 86_400)
                },
                "attempts": [
                    { "n": 1, "warmup": false, "outcome": "ok", "elapsed_ms": 80.0 },
                    { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 85.0 }
                ]
            },
            "private": { "capture_output": "cap-out" }
        })
        .to_string();
        confirm_tickets.push((ctid, cobs));
    }

    let first_conf = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: confirm_tickets[0].0.clone(),
            observation_json: confirm_tickets[0].1.clone(),
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let conf1 = first_conf.confirmation.unwrap();
    assert!(!conf1.closed);
    assert_eq!(conf1.next, MeasureConfirmationNext::Wait);
    assert_eq!(writer.state().comments.len(), 1);

    let first_conf_retry = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: confirm_tickets[0].0.clone(),
            observation_json: confirm_tickets[0].1.clone(),
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(first_conf_retry.action, MeasureAction::Unchanged);
    assert_eq!(
        first_conf_retry.confirmation.unwrap().receipt,
        conf1.receipt
    );
    assert_eq!(writer.state().comments.len(), 1);

    let second_conf = handle_measure_import(
        &core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: confirm_tickets[1].0.clone(),
            observation_json: confirm_tickets[1].1.clone(),
            publish: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let conf2 = second_conf.confirmation.unwrap();
    assert!(conf2.closed);
    assert_eq!(conf2.next, MeasureConfirmationNext::Done);
    assert_eq!(writer.state().comments.len(), 2);
}

#[tokio::test]
async fn refine_visual_base_compare_live_type_label_persistence_and_brief_regressions() {
    let now = 1_760_000_000i64;
    let main_sha = "abcdef1234567890abcdef1234567890abcdef12";
    let main_short = "abcdef1";
    let old_short = "2222222";
    let (_dir, core, _clock, writer) = build_core_and_repo(now, main_sha).await;

    let base_issue_body = "\
## Goal
Refine visual and structural edge cases.

## Done when
- [ ] First deliverable renders cleanly with bounded output

## Out of scope
None.

## Choices made
- Existing note.
";
    seed_issue_both(
        &core,
        &writer,
        (60, "Visual check target"),
        base_issue_body,
        (Some("Task"), &["area: ui", "priority: p1", "spec: draft"]),
    )
    .await;

    let no_ui_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Visual scenario: `docs/scenarios/home.json`
  Rendered element: home header
- Done-when coverage:
  - Item 1: renders cleanly

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/core/engine.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let r_no_ui = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 60,
            draft_body: no_ui_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_no_ui.action, RefineAction::Refused);
    assert!(
        r_no_ui
            .gaps
            .iter()
            .any(|g| g.rule == "visual-scenario-no-ui")
    );

    let mixed_acc_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Visual scenario: `docs/scenarios/home.json`
  Rendered element: home header
- Done-when coverage:
  - Item 1: renders cleanly

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/ui/page.tsx
    - docs/scenarios/home.json
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let r_mixed = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 60,
            draft_body: mixed_acc_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_mixed.action, RefineAction::Refused);
    assert!(
        r_mixed
            .gaps
            .iter()
            .any(|g| g.rule == "visual-acceptance-mixed")
    );

    let ui_missing_sc_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders cleanly

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/ui/page.tsx
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let r_missing_sc = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 60,
            draft_body: ui_missing_sc_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_missing_sc.action, RefineAction::Refused);
    assert!(
        r_missing_sc
            .gaps
            .iter()
            .any(|g| g.rule == "visual-scenario-missing")
    );

    let older_base_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders cleanly

## Foreman
```yaml
lane:
  base: \"{old_short}\"
  touches:
    - src/core/engine.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let release_base = "3333333";
    let apply = RefineApplyParams {
        repo: "acme/app".into(),
        issue: 60,
        draft_body: older_base_draft.replace(old_short, release_base),
        verified_sha256: None,
        validate_visual: false,
        expect_revision: None,
        dry_run: true,
        basis: None,
        goal: None,
        today: Some("2025-10-10".into()),
        open_pr: None,
    };
    writer.state().compare_responses.insert(
        format!("{release_base}...{main_sha}"),
        json!({
            "status": "ahead",
            "files": [
                { "filename": "CHANGELOG.md" },
                { "filename": "Cargo.lock" },
                { "filename": "Cargo.toml" },
                { "filename": "package.json" }
            ],
            "total_commits": 1
        }),
    );
    let is_comparison_read = |call: &RecordedCall| matches!(call, RecordedCall::RestGet(path) if path.contains("/compare/"));
    let comparison_reads = |writer: &MockTrackerClient| {
        writer
            .calls()
            .iter()
            .filter(|call| is_comparison_read(call))
            .count()
    };
    let sqlite_changes = async |core: &DaemonCore| {
        core.store
            .write_conn(|conn| Ok(conn.total_changes()))
            .await
            .unwrap()
    };
    writer.clear();
    let changes_before = sqlite_changes(&core).await;
    let release_preview = apply_verified(&core, apply.clone()).await.unwrap();
    assert_eq!(
        release_preview.action,
        RefineAction::Applied,
        "{:?}",
        release_preview.gaps
    );
    assert_eq!(comparison_reads(&writer), 1);
    assert_eq!(writer.write_count(), 0);
    let stored = attempts(&core).await.len() as u64;
    let attempts_only = async || {
        let recorded = attempts(&core).await.len() as u64 - stored + 1;
        sqlite_changes(&core).await == changes_before + recorded
    };
    assert!(attempts_only().await);

    let watched_comparison = json!({
        "status": "ahead",
        "files": [{ "filename": "src/core/engine.rs" }],
        "total_commits": 2
    });
    writer.state().compare_responses.insert(
        format!("{old_short}...{main_sha}"),
        watched_comparison.clone(),
    );
    for (unavailable, reads) in [(true, 2), (false, 1)] {
        writer.clear();
        if unavailable {
            writer.fail_when(is_comparison_read);
        }
        for dry_run in [true, false] {
            let result = apply_verified(
                &core,
                RefineApplyParams {
                    draft_body: older_base_draft.clone(),
                    dry_run,
                    ..apply.clone()
                },
            )
            .await
            .unwrap();
            assert_eq!(result.action, RefineAction::Refused);
            let gap = result
                .gaps
                .iter()
                .find(|gap| gap.rule == "draft-stale")
                .unwrap();
            assert_eq!(
                gap.message
                    .contains("lane base freshness comparison unavailable"),
                unavailable,
                "{gap:?}"
            );
        }
        writer.clear_faults();
        assert_eq!(comparison_reads(&writer), reads);
        assert_eq!(writer.write_count(), 0);
        assert!(attempts_only().await);
        let stale = (
            RefineOutcome::RefusedGaps,
            Some(RefineFailureCode::DraftStale),
        );
        let newest = attempts(&core).await;
        assert!(
            newest
                .iter()
                .any(|row| (row.outcome, row.failure_code) == stale)
        );
    }

    writer.state().issues.get_mut("I_acme/app#60").unwrap().node["issueType"] =
        json!({ "name": "Bug" });
    let routine_non_bug_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: renders cleanly

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/core/engine.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let r_live_bug = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 60,
            draft_body: routine_non_bug_draft.clone(),
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: false,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_live_bug.action, RefineAction::Refused);
    assert!(
        r_live_bug
            .gaps
            .iter()
            .any(|g| g.rule == "bug-evidence-plan")
    );

    writer.state().issues.get_mut("I_acme/app#60").unwrap().node["issueType"] =
        json!({ "name": "Task" });
    let mut task = core.store.get_issue("acme/app", 60).await.unwrap().unwrap();
    assert_eq!(task.issue_type.as_deref(), Some("Bug"));
    task.issue_type = Some("Task".to_owned());
    core.store.upsert_issue(task).await.unwrap();

    let bad_narrow_draft = format!(
        "\
## Choices made
- Refinement path: routine
- Existing note.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: narrowed: \"First deliverable renders cleanly\"no-space-reason

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/core/engine.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let r_bad_narrow = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 60,
            draft_body: bad_narrow_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_bad_narrow.action, RefineAction::Refused);
    assert!(
        r_bad_narrow
            .gaps
            .iter()
            .any(|g| g.rule == "done-when-coverage-invalid")
    );

    let broken_yaml_body = format!(
        "{base_issue_body}\n## Foreman\n```yaml\nnot_before: \"2025-05-01\"\nlane: [unclosed\n```\n"
    );
    seed_issue_both(
        &core,
        &writer,
        (61, "Salvage and step labels"),
        &broken_yaml_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;
    writer.fail_rest(WriteMethod::Delete, "/issues/61/labels/");
    let r_step = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 61,
            draft_body: routine_non_bug_draft,
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: false,
            basis: None,
            goal: None,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_step.action, RefineAction::Partial);
    let stored61 = core.store.get_issue("acme/app", 61).await.unwrap().unwrap();
    assert!(stored61.body.contains("not_before:"));
    assert!(stored61.body.contains("2025-05-01"));
    assert!(stored61.labels.iter().any(|l| l == "spec: ready"));
    assert!(stored61.labels.iter().any(|l| l == "spec: draft"));
    writer.clear_faults();

    let r_nf = handle_refine_refresh(
        &core,
        RefineRefreshParams {
            repo: "acme/app".into(),
            issue: 9999,
            expect_revision: None,
            dry_run: false,
            goal: None,
            today: Some("2025-10-10".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(r_nf.action, RefineAction::Refused);
    assert_eq!(r_nf.reasons, vec!["issue is not open"]);

    let commented_lane_body = format!(
        "\
## Goal
Commented fence refresh.

## Done when
- [ ] Refreshed cleanly.

## Out of scope
None.

## Choices made
- Refinement path: routine
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: direct

## Foreman
```yaml
lane:
# a comment at column 0 inside lane must not terminate lane parsing
  base: \"{old_short}\"
  refreshed_at: 2025-09-01T00:00:00Z
  touches:
    - src/core/engine.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let mut preview_cleared = Vec::new();
    for dry_run in [true, false] {
        let (_dir, refresh_core, _, refresh_writer) = build_core_and_repo(now, main_sha).await;
        seed_issue_both(
            &refresh_core,
            &refresh_writer,
            (62, "Commented lane"),
            &commented_lane_body,
            (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
        )
        .await;
        refresh_writer.state().compare_responses.insert(
            format!("{old_short}...{main_sha}"),
            watched_comparison.clone(),
        );
        let first_compare = AtomicBool::new(true);
        refresh_writer.fail_when(move |call| {
            is_comparison_read(call) && first_compare.swap(false, Ordering::Relaxed)
        });
        let changes_before = sqlite_changes(&refresh_core).await;
        let result = handle_refine_refresh(
            &refresh_core,
            RefineRefreshParams {
                repo: "acme/app".into(),
                issue: 62,
                expect_revision: None,
                dry_run,
                goal: None,
                today: Some("2025-10-10".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.action, RefineAction::Refreshed);
        assert!(!result.cleared.is_empty());
        assert_eq!(comparison_reads(&refresh_writer), 2);
        if dry_run {
            assert_eq!(refresh_writer.write_count(), 0);
            assert_eq!(sqlite_changes(&refresh_core).await, changes_before);
            preview_cleared = result.cleared;
        } else {
            assert_eq!(result.cleared, preview_cleared);
        }
    }

    core.store
        .upsert_issue(IssueRecord {
            repo: "acme/app".into(),
            number: 70,
            state: "closed".into(),
            title: "Closed Epic".into(),
            body: "## Goal\nClosed parent.\n".into(),
            labels: vec!["area: core".into()],
            milestone: Some("v1".into()),
            issue_type: Some("Epic".into()),
            foreman_block_json: None,
            updated_at: now,
        })
        .await
        .unwrap();
    seed_issue_both(
        &core,
        &writer,
        (71, "Open child A"),
        base_issue_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;
    seed_issue_both(
        &core,
        &writer,
        (72, "Open child B"),
        base_issue_body,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;
    for child in [71u64, 72] {
        core.store
            .upsert_issue_relation(
                "acme/app",
                IssueRelation {
                    parent_or_blocked: 70,
                    child_or_blocker: child,
                    kind: IssueRelationKind::SubIssue,
                },
            )
            .await
            .unwrap();
    }
    let closed_parent_brief = handle_refine_brief(
        &core,
        RefineBriefParams {
            repo: "acme/app".into(),
            issue: 71,
            goal: None,
            force: false,
            today: Some("2025-10-10".into()),
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(closed_parent_brief.action, RefineBriefAction::Brief);
    let b = closed_parent_brief.brief.unwrap();
    let epic = b.epic.expect("closed epic populated");
    assert_eq!(epic.number, 70);
    assert_eq!(epic.state, TrackerIssueState::Closed);
    assert_eq!(b.siblings.len(), 1);
    assert_eq!(b.siblings[0].number, 72);
    assert_eq!(b.siblings[0].state, TrackerIssueState::Open);
}

const CLAIM_TEST_SHA: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
const CLAIM_TEST_HEAD: &str = "bbbb1111bbbb2222cccc3333dddd4444eeee5555";
const CLAIM_TEST_SPEC: &str = r#"
## Goal
Measure the query.

## Done when
- [ ] The query meets its accepted budget.

## Out of scope
None.

## Choices made
- Keep the existing workload.

## Foreman
~~~yaml
lane:
  base: aaaa111
  refreshed_at: 2025-10-01T00:00:00Z
  touches: [src/query.rs]
  performance:
    - id: query
      workload: hot-query
      input_class: medium
      purpose: regression
      baseline: {value: 300, bound: exact, environment: isolated, at: "2025-10-01", source: baseline}
      environment: isolated
      pre_arm: measured
      confirm:
        activation: after deploy
        source: metrics
        window_days: 1
        owner: ops
        on_fail: fix-forward
~~~
"#;

fn candidate_request() -> MeasureTicketParams {
    MeasureTicketParams {
        repo: "acme/app".into(),
        issue: 10,
        obligation: "query".into(),
        stage: MeasureStage::Candidate,
        pr: Some(20),
        root_issue: None,
        deployed: None,
        parameters_json: Some(r#"{"tenant":"t1"}"#.into()),
        capture_output: None,
        dry_run: false,
    }
}

#[tokio::test]
async fn measure_claim_environment_and_parameter_digests_follow_raw_file_bytes() {
    let (dir, core, _, writer) = build_core_and_repo(1_760_000_000, CLAIM_TEST_SHA).await;
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        CLAIM_TEST_SPEC,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::open("feat/10", CLAIM_TEST_HEAD, vec![10]),
    );
    writer.seed_pair_review(CLAIM_TEST_HEAD, "success", "Approved.");

    let first_raw = " { \"tenant\" : \"t1\" } ";
    let issued = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            parameters_json: Some(first_raw.to_owned()),
            ..candidate_request()
        },
    )
    .await
    .unwrap();
    assert_eq!(issued.action, MeasureAction::Issued);
    let ticket = issued.ticket.unwrap();
    let ticket_id = ticket["id"].as_str().unwrap().to_owned();
    assert_eq!(
        ticket["parameter_set"]["digest"],
        sha256_hex(first_raw.as_bytes())
    );

    let claimed = handle_measure_claim(
        &core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: ticket_id.clone(),
            claimer: None,
            ttl_secs: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(claimed.action, MeasureAction::Claimed);
    let environment = claimed.environment.unwrap();
    let private = dir.path().join("control/measure/private");
    assert_eq!(
        environment
            .get("FOREMAN_MEASURE_PARAMETERS")
            .map(String::as_str),
        Some(
            private
                .join("parameters")
                .join(format!("{ticket_id}.json"))
                .to_str()
                .unwrap()
        )
    );
    assert_eq!(
        environment
            .get("FOREMAN_MEASURE_OUTPUT")
            .map(String::as_str),
        Some(
            private
                .join("observations")
                .join(format!("{ticket_id}.json"))
                .to_str()
                .unwrap()
        )
    );
    for key in [
        "FOREMAN_MEASURE_CLAIM",
        "FOREMAN_MEASURE_INPUT_CLASS",
        "FOREMAN_MEASURE_WARMUP",
        "FOREMAN_MEASURE_SAMPLES",
        "FOREMAN_MEASURE_TICKET",
    ] {
        assert!(environment.contains_key(key), "{key}");
    }

    let second_raw = r#"{"tenant":"t1"}"#;
    let second = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            parameters_json: Some(second_raw.to_owned()),
            ..candidate_request()
        },
    )
    .await
    .unwrap();
    assert_eq!(second.action, MeasureAction::Issued);
    let second_ticket = second.ticket.unwrap();
    assert_eq!(
        second_ticket["parameter_set"]["digest"],
        sha256_hex(second_raw.as_bytes())
    );
    assert_eq!(
        second_ticket["parameter_set"]["version"].as_u64(),
        ticket["parameter_set"]["version"].as_u64().map(|v| v + 1)
    );
}

async fn claim_candidate(
    core: &Arc<DaemonCore>,
    ticket_id: &str,
    dry_run: bool,
) -> foreman_protocol::MeasureTicketResult {
    handle_measure_claim(
        core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: ticket_id.into(),
            claimer: None,
            ttl_secs: None,
            dry_run,
        },
    )
    .await
    .unwrap()
}

async fn issue_candidate(
    core: &Arc<DaemonCore>,
    parameters_json: Option<&str>,
    dry_run: bool,
) -> foreman_protocol::MeasureTicketResult {
    handle_measure_ticket(
        core,
        MeasureTicketParams {
            parameters_json: parameters_json.map(str::to_owned),
            dry_run,
            ..candidate_request()
        },
    )
    .await
    .unwrap()
}

async fn refused_import(core: &Arc<DaemonCore>, dry_run: bool) -> MeasureAction {
    handle_measure_import(
        core,
        MeasureImportParams {
            repo: "acme/app".into(),
            ticket_id: "missing-ticket".into(),
            observation_json: "{}".into(),
            publish: false,
            dry_run,
        },
    )
    .await
    .unwrap()
    .action
}

fn assert_refused(result: &foreman_protocol::MeasureTicketResult, reason: &str) {
    assert_eq!(result.action, MeasureAction::Refused);
    assert_eq!(result.reasons, [reason]);
}

async fn measure_fixture(
    now: i64,
) -> (
    TempDir,
    Arc<DaemonCore>,
    Arc<TestClock>,
    Arc<MockTrackerClient>,
) {
    let (dir, core, clock, writer) = build_core_and_repo(now, CLAIM_TEST_SHA).await;
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        CLAIM_TEST_SPEC,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    let mut pull = make_pull("acme/app", 20, CLAIM_TEST_HEAD, CLAIM_TEST_SHA);
    pull.branch = "feat/10".into();
    pull.closing_issues = vec![10];
    pull.updated_at = now;
    core.store.upsert_pull(pull).await.unwrap();
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::open("feat/10", CLAIM_TEST_HEAD, vec![10]),
    );
    writer.seed_pair_review(CLAIM_TEST_HEAD, "success", "Approved.");
    (dir, core, clock, writer)
}

#[tokio::test]
async fn candidate_approval_requires_exact_head_pinned_pair_review_check_run() {
    const REVIEWER_APP: u64 = 5678;
    const FOREIGN_APP: u64 = 9001;
    const OTHER_HEAD: &str = "cccc1111bbbb2222cccc3333dddd4444eeee5555";
    let run = |id: u64, head: Option<&str>, conclusion: &str, app: Option<u64>| {
        let mut run = json!({
            "id": id,
            "name": "Pair review",
            "status": "completed",
            "conclusion": conclusion,
            "output": { "summary": "Approved.", "text": "" }
        });
        if let Some(head) = head {
            run["head_sha"] = json!(head);
        }
        if let Some(app) = app {
            run["app"] = json!({ "id": app });
        }
        run
    };
    let pinned = run(1, Some(CLAIM_TEST_HEAD), "success", Some(REVIEWER_APP));
    let cases: Vec<(&str, Value, Option<Value>, MeasureAction, &str)> = vec![
        (
            "missing app",
            json!({"check_runs": [run(8, Some(CLAIM_TEST_HEAD), "success", None)]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "foreign app",
            json!({"check_runs": [run(8, Some(CLAIM_TEST_HEAD), "success", Some(FOREIGN_APP))]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "missing head sha",
            json!({"check_runs": [run(8, None, "success", Some(REVIEWER_APP))]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "empty head sha",
            json!({"check_runs": [run(8, Some(""), "success", Some(REVIEWER_APP))]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "mismatched head sha",
            json!({"check_runs": [run(8, Some(OTHER_HEAD), "success", Some(REVIEWER_APP))]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "pinned exact head",
            json!({"check_runs": [pinned.clone()]}),
            None,
            MeasureAction::Issued,
            "",
        ),
        (
            "newer pinned failure overrides approval",
            json!({"check_runs": [
                pinned.clone(),
                run(9, Some(CLAIM_TEST_HEAD), "failure", Some(REVIEWER_APP))
            ]}),
            None,
            MeasureAction::Refused,
            "head-not-approved",
        ),
        (
            "foreign run does not shadow pinned approval",
            json!({"check_runs": [
                pinned.clone(),
                run(9, Some(CLAIM_TEST_HEAD), "failure", Some(FOREIGN_APP))
            ]}),
            Some(json!({"check_runs": [
                run(9, Some(CLAIM_TEST_HEAD), "failure", Some(FOREIGN_APP))
            ]})),
            MeasureAction::Issued,
            "",
        ),
    ];
    for (name, all, plain, action, reason) in cases {
        let (_dir, core, _clock, writer) = measure_fixture(1_760_000_000).await;
        let plain = plain.unwrap_or_else(|| all.clone());
        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::RestGet(path) if path.contains("/check-runs") => {
                let payload = if path.contains("filter=all") {
                    &all
                } else {
                    &plain
                };
                Some(Ok(payload.clone()))
            }
            _ => None,
        }));
        let result = handle_measure_ticket(&core, candidate_request())
            .await
            .unwrap();
        assert_eq!(result.action, action, "{name}: {:?}", result.reasons);
        if !reason.is_empty() {
            assert_eq!(result.reasons, [reason], "{name}");
        }
        let check_paths: Vec<_> = writer
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                RecordedCall::RestGet(path) if path.contains("/check-runs") => Some(path),
                _ => None,
            })
            .collect();
        assert!(!check_paths.is_empty(), "{name}");
        assert!(
            check_paths
                .iter()
                .all(|path| path.ends_with("/check-runs?filter=all")),
            "{name}: {check_paths:?}"
        );
    }
}

#[tokio::test]
async fn candidate_approval_fails_closed_without_reviewer_app_id() {
    for (name, reviewer_app_id) in [("absent", None), ("zero", Some(0))] {
        let (_dir, core, _clock, writer) = measure_fixture(1_760_000_000).await;
        writer.state().reviewer_app_id = reviewer_app_id;
        writer.clear();
        let err = handle_measure_ticket(&core, candidate_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, foremand::ForemandError::Plan(_)),
            "{name}: {err:?}"
        );
        assert!(
            writer.calls().iter().all(|call| !matches!(
                call,
                RecordedCall::RestGet(path) if path.contains("/check-runs")
            )),
            "{name}: check runs must not be queried"
        );
    }
}

#[test]
fn measure_re_exports_workload_digest() {
    let declaration = sha256_hex(b"decl");
    assert_eq!(
        foremand::measure::workload_digest("query", "small", &declaration, "a\r\nb"),
        foreman_contract::performance::workload_digest("query", "small", &declaration, "a\nb")
    );
}

#[tokio::test]
async fn measure_private_evidence_paths_dry_runs_and_retention() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, SystemTime};

    let now = 1_760_000_000i64;
    let (dir, core, _clock, _writer) = measure_fixture(now).await;
    assert!(!dir.path().join("control/measure").exists());
    let raw = r#"{"tenant":"t1"}"#;
    assert_eq!(
        issue_candidate(&core, Some(raw), true).await.action,
        MeasureAction::Issued
    );
    assert!(!dir.path().join("control/measure").exists());

    let ticket_id = issue_candidate(&core, Some(raw), false)
        .await
        .ticket
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let private = dir.path().join("control/measure/private");
    let parameters_dir = private.join("parameters");
    let parameter_path = parameters_dir.join(format!("{ticket_id}.json"));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(fs::read(&parameter_path).unwrap(), raw.as_bytes());
    assert_eq!(mode(&parameter_path), 0o600);
    let set_mtime = |path: &Path, unix: i64| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(unix as u64))
            .unwrap();
    };
    set_mtime(&parameter_path, now);

    let observations_dir = private.join("observations");
    let dry_claim = claim_candidate(&core, &ticket_id, true).await;
    assert_eq!(
        (dry_claim.action, dry_claim.dry_run),
        (MeasureAction::Claimed, true)
    );
    assert!(!observations_dir.exists());
    let stored = core
        .store
        .get_measure_ticket(&ticket_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, MeasureTicketStatus::Issued);
    assert_eq!(
        claim_candidate(&core, &ticket_id, false).await.action,
        MeasureAction::Claimed
    );

    let cutoff = now - 7 * 86_400;
    let write_aged = |path: &Path, bytes: &[u8], unix: i64| {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        set_mtime(path, unix);
    };
    for dir_path in [&parameters_dir, &observations_dir] {
        write_aged(&dir_path.join("old.json"), b"old", cutoff - 1);
        write_aged(&dir_path.join("boundary.json"), b"boundary", cutoff);
    }
    let victim = dir.path().join("victim");
    write_aged(&victim, b"keep", cutoff - 1);
    symlink(&victim, parameters_dir.join("link.json")).unwrap();
    symlink(&victim, observations_dir.join("link.json")).unwrap();

    assert_eq!(refused_import(&core, true).await, MeasureAction::Refused);
    for dir_path in [&parameters_dir, &observations_dir] {
        assert!(dir_path.join("old.json").exists());
    }
    assert_eq!(refused_import(&core, false).await, MeasureAction::Refused);
    for dir_path in [&parameters_dir, &observations_dir] {
        assert!(!dir_path.join("old.json").exists());
        assert!(dir_path.join("boundary.json").exists());
        assert!(dir_path.join("link.json").symlink_metadata().is_ok());
    }
}

#[tokio::test]
async fn measure_claim_refuses_unsafe_or_tampered_parameters_and_copies_verified_bytes() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, SystemTime};

    let now = 1_760_000_000i64;
    let (dir, core, clock, _writer) = measure_fixture(now).await;
    let raw = r#"{"tenant":"t1"}"#;
    let ticket = issue_candidate(&core, Some(raw), false)
        .await
        .ticket
        .unwrap();
    let ticket_id = ticket["id"].as_str().unwrap().to_owned();
    let parameters_dir = dir.path().join("control/measure/private/parameters");
    let parameter_path = parameters_dir.join(format!("{ticket_id}.json"));
    let victim = dir.path().join("victim.json");
    let set_fresh = |path: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(now as u64))
            .unwrap();
    };
    let restore = || {
        let _ = fs::remove_file(&parameter_path);
        fs::write(&parameter_path, raw).unwrap();
        fs::set_permissions(&parameter_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&parameters_dir, fs::Permissions::from_mode(0o700)).unwrap();
        set_fresh(&parameter_path);
    };
    restore();
    fs::write(&parameter_path, r#"{"tenant":"t2"}"#).unwrap();
    set_fresh(&parameter_path);
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameter-set-changed",
    );
    restore();
    fs::remove_file(&parameter_path).unwrap();
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameters-unavailable",
    );
    restore();
    fs::set_permissions(&parameter_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameters-unavailable",
    );
    restore();
    fs::remove_file(&parameter_path).unwrap();
    fs::write(&victim, raw).unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&victim, &parameter_path).unwrap();
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameters-unavailable",
    );
    restore();
    fs::write(&parameter_path, vec![b'x'; 1_048_577]).unwrap();
    fs::set_permissions(&parameter_path, fs::Permissions::from_mode(0o600)).unwrap();
    set_fresh(&parameter_path);
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameters-unavailable",
    );
    restore();
    let stored = core
        .store
        .get_measure_ticket(&ticket_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, MeasureTicketStatus::Issued);

    clock.advance(1);
    let copied = issue_candidate(&core, None, false).await;
    assert_eq!(copied.action, MeasureAction::Issued);
    let copied_ticket = copied.ticket.unwrap();
    let copied_id = copied_ticket["id"].as_str().unwrap().to_owned();
    let copied_path = parameters_dir.join(format!("{copied_id}.json"));
    fs::remove_file(&copied_path).unwrap();
    assert_refused(
        &issue_candidate(&core, None, false).await,
        "parameters-unavailable",
    );
    fs::write(&copied_path, raw).unwrap();
    fs::set_permissions(&copied_path, fs::Permissions::from_mode(0o600)).unwrap();
    set_fresh(&copied_path);
    let observations_dir = dir.path().join("control/measure/private/observations");
    fs::create_dir(&observations_dir).unwrap();
    fs::set_permissions(&observations_dir, fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(
        claim_candidate(&core, &ticket_id, false).await.action,
        MeasureAction::Claimed
    );
    assert_eq!(
        fs::metadata(&observations_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        issue_candidate(&core, Some(r#"{"tenant":"t3"}"#), false)
            .await
            .action,
        MeasureAction::Issued
    );
    assert_refused(
        &claim_candidate(&core, &copied_id, false).await,
        "parameter-set-changed",
    );
    let kept = core
        .store
        .get_measure_ticket(&copied_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.status, MeasureTicketStatus::Issued);
}

#[tokio::test]
async fn candidate_claim_rechecks_private_parameters_after_live_reads() {
    let (dir, core, _clock, writer) = measure_fixture(1_760_000_000).await;
    let issued = issue_candidate(&core, Some(r#"{"tenant":"t1"}"#), false).await;
    let ticket_id = issued.ticket.unwrap()["id"].as_str().unwrap().to_owned();
    let path = dir
        .path()
        .join("control/measure/private/parameters")
        .join(format!("{ticket_id}.json"));
    writer.override_response(Arc::new(move |_, _, call| {
        if matches!(call, RecordedCall::GraphqlQuery(query, vars) if query.contains("pullRequest(number:") && vars["number"] == 20) {
            std::fs::write(&path, r#"{"tenant":"t2"}"#).unwrap();
        }
        None
    }));
    assert_refused(
        &claim_candidate(&core, &ticket_id, false).await,
        "parameter-set-changed",
    );
    let stored = core
        .store
        .get_measure_ticket(&ticket_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, MeasureTicketStatus::Issued);
}

#[tokio::test]
async fn refine_apply_without_a_default_sha_returns_no_draft_gaps() {
    let (_dir, core, _, writer) = build_core_and_repo(1_760_000_000, CLAIM_TEST_SHA).await;
    let mut repo = core.store.get_repo("acme/app").await.unwrap().unwrap();
    repo.default_sha = None;
    core.store.upsert_repo(repo).await.unwrap();
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        CLAIM_TEST_SPEC,
        (Some("Task"), &["area: core", "priority: p1", "spec: draft"]),
    )
    .await;

    let draft = "\
## Choices made
- Keep the existing workload.

## Foreman
~~~yaml
lane:
  base: aaaa111
  touches: [src/query.rs]
~~~

## Open questions
Design needed: query panel
";
    let result = apply_verified(
        &core,
        RefineApplyParams {
            repo: "acme/app".into(),
            issue: 10,
            draft_body: draft.into(),
            verified_sha256: None,
            validate_visual: false,
            expect_revision: None,
            dry_run: true,
            basis: None,
            goal: None,
            today: None,
            open_pr: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.action, RefineAction::Refused);
    assert!(!result.reasons.is_empty());
    assert!(result.base.is_empty());
    assert!(result.gaps.is_empty());
    assert!(result.findings.is_empty());
    assert_eq!(writer.write_count(), 0);
}

#[tokio::test]
async fn candidate_head_must_commit_the_ceiling_declared_by_the_obligation() {
    let (_dir, core, _, writer) = build_core_and_repo(1_760_000_000, CLAIM_TEST_SHA).await;
    let body = CLAIM_TEST_SPEC.replace(
        "      purpose: regression\n",
        "      purpose: regression\n      budget: 150\n",
    );
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        &body,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::open("feat/10", CLAIM_TEST_HEAD, vec![10]),
    );
    writer.seed_pair_review(CLAIM_TEST_HEAD, "success", "Approved.");

    for (head_ceiling, action) in [
        (200, MeasureAction::Refused),
        (175, MeasureAction::Refused),
        (150, MeasureAction::Issued),
    ] {
        writer.state().file_at_ref.insert(
            format!("{CLAIM_TEST_HEAD}:.github/foreman.yml"),
            Some(TEST_CONFIG_YAML.replace("ceiling: 200", &format!("ceiling: {head_ceiling}"))),
        );
        let result = handle_measure_ticket(&core, candidate_request())
            .await
            .unwrap();
        assert_eq!(result.action, action, "ceiling {head_ceiling}");
        if action == MeasureAction::Issued {
            assert_eq!(
                result.ticket.unwrap()["budget"]["ceiling"].as_f64(),
                Some(150.0)
            );
        } else {
            assert_eq!(result.reasons, ["budget-mismatch"]);
        }
    }
}

#[tokio::test]
async fn candidate_claim_refuses_expiry_during_live_pull_read() {
    let (_dir, core, clock, writer) = build_core_and_repo(1_760_000_000, CLAIM_TEST_SHA).await;
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        CLAIM_TEST_SPEC,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    writer.seed_pull(
        "acme/app",
        20,
        MockPull::open("feat/10", CLAIM_TEST_HEAD, vec![10]),
    );
    writer.seed_pair_review(CLAIM_TEST_HEAD, "success", "Approved.");

    let issued = handle_measure_ticket(&core, candidate_request())
        .await
        .unwrap();
    assert_eq!(issued.action, MeasureAction::Issued);
    let issued = issued.ticket.unwrap();
    let id = issued["id"].as_str().unwrap();
    let expires = parse_rfc3339_to_unix(issued["expires_at"].as_str().unwrap()).unwrap();
    assert!(clock.now_unix() < expires);
    let during_read = clock.clone();
    writer.override_response(Arc::new(move |_, _, call| {
        if matches!(call, RecordedCall::GraphqlQuery(query, vars) if query.contains("pullRequest(number:") && vars["number"] == 20) {
            during_read.set(expires + 1);
        }
        None
    }));
    let result = handle_measure_claim(
        &core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: id.into(),
            claimer: None,
            ttl_secs: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert!(clock.now_unix() > expires);
    assert_eq!(result.action, MeasureAction::Refused);
    assert_eq!(result.reasons, ["expired"]);
    let durable = core.store.get_measure_ticket(id).await.unwrap().unwrap();
    assert_eq!(durable.status, MeasureTicketStatus::Issued);
    assert_eq!(result.ticket.unwrap()["claims_spent"], 0);
}

#[tokio::test]
async fn baseline_ticket_refuses_an_all_zero_source_revision() {
    let zero = "0".repeat(40);
    let (_dir, core, _, writer) = build_core_and_repo(1_760_000_000, &zero).await;
    seed_issue_both(
        &core,
        &writer,
        (10, "Query"),
        CLAIM_TEST_SPEC,
        (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
    )
    .await;
    let result = handle_measure_ticket(
        &core,
        MeasureTicketParams {
            stage: MeasureStage::Baseline,
            pr: None,
            ..candidate_request()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.action, MeasureAction::Refused);
    assert!(result.ticket.is_none());
    assert!(
        core.store
            .list_measure_tickets("acme/app", None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn confirmation_applies_declared_policy_after_distinct_failures() {
    for (policy, expected) in [
        ("fix-forward", "Fix performance shortfall"),
        ("revert", "Revert PR #20"),
    ] {
        let (_dir, core, clock, writer) = build_core_and_repo(1_760_000_000, CLAIM_TEST_SHA).await;
        let spec = CLAIM_TEST_SPEC.replace("on_fail: fix-forward", &format!("on_fail: {policy}"));
        seed_issue_both(
            &core,
            &writer,
            (10, "Query"),
            &spec,
            (Some("Task"), &["area: core", "priority: p1", "spec: ready"]),
        )
        .await;
        writer.seed_pull(
            "acme/app",
            20,
            MockPull::merged(
                "feat/10",
                CLAIM_TEST_HEAD,
                CLAIM_TEST_SHA,
                &format_rfc3339_utc(clock.now_unix()),
                vec![10],
            ),
        );
        writer.state().milestones.push((1, "v1".to_owned()));

        let filed = handle_measure_open_verification(
            &core,
            MeasureOpenVerificationParams {
                repo: "acme/app".into(),
                pr: 20,
                publish: true,
                dry_run: false,
                basis: Some(AuthorityBasis::Founder),
            },
        )
        .await
        .unwrap();
        assert_eq!(filed.action, MeasureOpenVerificationAction::Filed);
        let verification = filed.issues[0].verification_issue.unwrap();
        let request = MeasureTicketParams {
            stage: MeasureStage::Confirm,
            issue: verification,
            root_issue: Some(10),
            deployed: Some(CLAIM_TEST_SHA.into()),
            ..candidate_request()
        };

        let first = failed_confirmation(&core, request.clone()).await;
        let first_result = handle_measure_import(&core, first.clone())
            .await
            .unwrap()
            .confirmation
            .unwrap();
        assert_eq!(first_result.verdict, MeasureVerdictKind::Failed);
        assert_eq!(first_result.next, MeasureConfirmationNext::Rerun);
        assert!(first_result.bug.is_none());
        let retry = handle_measure_import(&core, first)
            .await
            .unwrap()
            .confirmation
            .unwrap();
        assert_eq!(retry.receipt, first_result.receipt);
        assert!(retry.bug.is_none());

        clock.advance(1);
        let second = failed_confirmation(&core, request).await;
        let result = handle_measure_import(&core, second.clone())
            .await
            .unwrap()
            .confirmation
            .unwrap();
        assert_eq!(result.verdict, MeasureVerdictKind::Failed);
        assert!(!result.closed);
        assert_eq!(result.next, MeasureConfirmationNext::Wait);
        let bug = result.bug.unwrap();
        let issue = core
            .store
            .get_issue("acme/app", bug)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(issue.issue_type.as_deref(), Some("Bug"));
        assert_eq!(issue.milestone.as_deref(), Some("v1"));
        assert!(issue.title.starts_with(expected));
        if policy == "revert" {
            assert!(issue.body.contains(CLAIM_TEST_SHA));
        }
        let relations = core
            .store
            .list_issue_relations("acme/app", Some(IssueRelationKind::BlockedBy))
            .await
            .unwrap();
        assert!(
            relations
                .iter()
                .any(|r| r.parent_or_blocked == verification && r.child_or_blocker == bug)
        );
        let retry = handle_measure_import(&core, second)
            .await
            .unwrap()
            .confirmation
            .unwrap();
        assert_eq!(retry.bug, Some(bug));
        assert_eq!(retry.receipt, result.receipt);
        assert_eq!(writer.state().comments.len(), 2);
    }
}

async fn failed_confirmation(
    core: &Arc<DaemonCore>,
    request: MeasureTicketParams,
) -> MeasureImportParams {
    let issued = handle_measure_ticket(core, request).await.unwrap();
    assert_eq!(issued.action, MeasureAction::Issued, "{issued:?}");
    let ticket = issued.ticket.unwrap();
    let id = ticket["id"].as_str().unwrap().to_owned();
    let claimed = handle_measure_claim(
        core,
        MeasureClaimParams {
            repo: "acme/app".into(),
            ticket_id: id.clone(),
            claimer: None,
            ttl_secs: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(claimed.action, MeasureAction::Claimed);
    let nonce = &claimed.environment.as_ref().unwrap()["FOREMAN_MEASURE_CLAIM"];
    let mut parameter_set = ticket["parameter_set"].clone();
    parameter_set.as_object_mut().unwrap().remove("digest");
    let now = core.clock.now_unix();
    let observation = json!({
        "version": 1,
        "public": {
            "ticket": id, "claim": nonce, "workload": "hot-query", "input_class": "medium",
            "parameter_set": parameter_set, "unit": "ms",
            "run_conditions": { "load": "quiet", "environment": "isolated" },
            "window": { "from": format_rfc3339_utc(now - 86_400), "to": format_rfc3339_utc(now) },
            "attempts": [
                { "n": 1, "warmup": true, "outcome": "ok", "elapsed_ms": 100.0 },
                { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 300.0 },
                { "n": 3, "warmup": false, "outcome": "ok", "elapsed_ms": 310.0 }
            ],
        },
        "private": {},
    });
    MeasureImportParams {
        repo: "acme/app".into(),
        ticket_id: id,
        observation_json: observation.to_string(),
        publish: true,
        dry_run: false,
    }
}

const ECHO_SECRET: &str = "founder-command-echoes";

fn lane_block(touches: &str) -> String {
    format!(
        "\n## Foreman\n```yaml\nlane:\n  base: {VISUAL_BASE}\n  refreshed_at: 2025-10-09T00:00:00Z\n  touches: [{touches}]\n```\n"
    )
}

async fn start_with_founder_backlog(dir: &Path, writer: Arc<MockTrackerClient>) -> ForemandDaemon {
    writer.state().config_yaml = Some(TEST_CONFIG_YAML.into());
    let absent = dir.join("absent.sock");
    let daemon = ForemandBuilder::new(test_daemon_config(dir, Some(ECHO_SECRET)))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_sidecar_endpoints(SidecarEndpoints {
            broker: absent.clone(),
            relay: absent.clone(),
            reviewer: absent.clone(),
            qa_lane: absent.clone(),
            qa_founder: absent.clone(),
            diag: absent,
        })
        .with_clock(TestClock::arc(1_760_000_000))
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    daemon.trigger_watch_tick().await.unwrap();
    let core = daemon.core();
    register_app(core, &writer, VISUAL_BASE).await;
    let ready_body = format!("{VISUAL_ISSUE_BODY}{}", lane_block("src/core/62.rs"));
    let design_body = format!(
        "{VISUAL_ISSUE_BODY}{}",
        "\n## Foreman\n```yaml\ndesign:\n  for: 66\n```\n"
    );
    let labels = |spec: &'static str| ["area: core", "priority: p1", spec];
    for (number, body, spec) in [
        (60, VISUAL_ISSUE_BODY, "spec: draft"),
        (61, VISUAL_ISSUE_BODY, "spec: draft"),
        (62, &ready_body, "spec: ready"),
        (63, VISUAL_ISSUE_BODY, "needs: human"),
        (64, VISUAL_ISSUE_BODY, "needs: human"),
        (65, VISUAL_ISSUE_BODY, "spec: ready"),
        (66, VISUAL_ISSUE_BODY, "needs: decision"),
        (67, &design_body, "spec: ready"),
        (68, &design_body, "spec: draft"),
    ] {
        let title = format!("Issue {number}");
        let kind = if number >= 67 { "Feature" } else { "Task" };
        let kind = (Some(kind), &labels(spec)[..]);
        seed_issue_both(core, &writer, (number, &title), body, kind).await;
    }
    for (blocked, blocker) in [(62, 63), (66, 67), (66, 68)] {
        let relation = IssueRelation {
            parent_or_blocked: blocked,
            child_or_blocker: blocker,
            kind: IssueRelationKind::BlockedBy,
        };
        let stored = core.store.upsert_issue_relation("acme/app", relation);
        stored.await.unwrap();
    }
    daemon
}

#[tokio::test]
async fn an_applied_draft_is_admitted_while_its_sibling_is_still_in_flight() {
    let dir = TempDir::new().unwrap();
    let daemon =
        start_with_founder_backlog(dir.path(), Arc::new(MockTrackerClient::new(500))).await;
    let sock = daemon.socket_path();
    let log = admission_log();
    let _logging = log.install();
    let drafting = json!({"repo": "acme/app", "count": 2, "in_progress": [60, 61]});
    let started = rpc_call(sock, "refine.next", drafting).await;
    assert!(started.is_ok(), "{started:?}");
    let planned = async || {
        let answer = rpc_call(sock, "plan", json!({"repo": "acme/app"})).await;
        let batch = answer.result().unwrap()["plan"]["batch"].clone();
        let admits = batch.as_array().unwrap().contains(&json!(60));
        (admits, list(&log.take()[0], "in_flight_refinements"))
    };
    assert_eq!(planned().await, (false, json!([60, 61])));

    let mut request = visual_apply_request(false, "src/core/engine.rs", &[]);
    request.verified_sha256 = Some(sha256_hex(request.draft_body.as_bytes()));
    request.expect_revision = Some(sha256_hex(VISUAL_ISSUE_BODY.as_bytes()));
    let applied = rpc_call(sock, "refine.apply", json!(request)).await;
    assert_eq!(applied.result().unwrap()["action"], "applied");
    assert_eq!(planned().await, (true, json!([61])));
    daemon.shutdown().await.unwrap();
}

/// The repository's announced issue changes: each event's type and issues.
async fn announced(daemon: &ForemandDaemon) -> Vec<(String, Vec<u64>)> {
    daemon.trigger_watch_tick().await.unwrap();
    let rows = daemon.core().store.query_events_since(None, 0, 100);
    let payloads = rows.await.unwrap().into_iter();
    payloads
        .map(|row| {
            let event: Value = serde_json::from_str(&row.payload_json).unwrap();
            let numbers = match &event["issues"] {
                Value::Null => json!([event["issue"]]),
                issues => issues.clone(),
            };
            let kind = event["type"].as_str().unwrap().to_owned();
            (kind, serde_json::from_value(numbers).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn a_change_is_projected_from_the_version_it_read_on_github() {
    let gated = [
        "area: core",
        "priority: p1",
        "spec: ready",
        "needs: decision",
    ];
    let ungated = &gated[..3];
    let human = [&gated[..], &["needs: human"]].concat();
    let ready_human = [ungated, &["needs: human"]].concat();
    let remove_gate = json!({"remove_label": "needs: decision"});
    let unblock = json!({"remove_blocked_by": {"number": 63}});
    let (ready, waiting) = (Some("became_ready"), None);
    let blocked = Some(("addBlockedBy", "blockingIssueId"));
    let parent = Some(("addSubIssue", "subIssueId"));
    for (case, stored, live, linked, change, reads_fail, announces) in [
        (
            "GitHub also has needs: human",
            Some(&gated[..]),
            &human[..],
            None,
            &remove_gate,
            true,
            waiting,
        ),
        (
            "not stored yet",
            None,
            &gated[..],
            None,
            &remove_gate,
            true,
            ready,
        ),
        (
            "not stored yet, blocked by #63",
            None,
            &gated[..],
            blocked,
            &remove_gate,
            true,
            waiting,
        ),
        (
            "not stored yet, #63 is an open sub-issue",
            None,
            &gated[..],
            parent,
            &remove_gate,
            true,
            waiting,
        ),
        (
            "GitHub no longer has the gate",
            Some(&gated[..]),
            ungated,
            None,
            &unblock,
            false,
            ready,
        ),
        (
            "GitHub has needs: human, unblocked",
            Some(ungated),
            &ready_human[..],
            None,
            &unblock,
            false,
            waiting,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(500));
        let daemon = start_with_founder_backlog(dir.path(), writer.clone()).await;
        let store = &daemon.core().store;
        let body = format!("{VISUAL_ISSUE_BODY}{}", lane_block("src/core/69.rs"));
        let labels = stored.unwrap_or_default();
        let kind = (Some("Task"), labels);
        if stored.is_some() {
            seed_issue_both(daemon.core(), &writer, (69, "Issue 69"), &body, kind).await;
        }
        if change == &unblock {
            let relation = IssueRelation {
                parent_or_blocked: 69,
                child_or_blocker: 63,
                kind: IssueRelationKind::BlockedBy,
            };
            let related = store.upsert_issue_relation("acme/app", relation);
            related.await.unwrap();
        }
        let live = live.iter().map(ToString::to_string).collect();
        let mut issue = MockIssue::new("Issue 69", &body, Some("Task"), Some("v1"), live);
        issue.node["updatedAt"] = json!(format_rfc3339_utc(1_760_000_060));
        writer.seed_issue("acme/app", 69, issue);
        if let Some((link, related)) = linked {
            let query = format!("mutation {{ {link}(input: $input) }}");
            let ids = json!({"issueId": "I_acme/app#69", (related): "I_acme/app#63"});
            let linked = writer.graphql_mutation("acme/app", &query, ids);
            linked.await.unwrap();
        }
        let sock = daemon.socket_path();
        rpc_call(sock, "verify", json!({"repo": "acme/app"})).await;
        assert_eq!(announced(&daemon).await, [], "{case}");

        let changed = AtomicBool::new(false);
        writer.fail_when(move |call| {
            let fails = changed.load(Ordering::SeqCst) && call.reads_issue();
            let writes = matches!(call, RecordedCall::Rest { .. });
            changed.fetch_or(reads_fail && writes, Ordering::SeqCst);
            fails
        });
        let mut op = json!({"mode": "edit", "issue": 69});
        let change = change.as_object().unwrap().clone();
        op.as_object_mut().unwrap().extend(change);
        let request = json!({"repo": "acme/app", "op": op});
        let reply = rpc_call(sock, "tracker.issue_write", request).await;
        writer.clear_faults();
        let action = if reads_fail { "failed" } else { "edited" };
        assert_eq!(
            reply.result().unwrap()["action"],
            action,
            "{case}: {reply:?}"
        );
        let projected = announced(&daemon).await;
        let became_ready = projected.iter().find(|(kind, _)| kind == "became_ready");
        assert_eq!(
            became_ready.map(|(kind, _)| kind.as_str()),
            announces,
            "{case}: {projected:?}"
        );

        let shown = writer.state().issues["I_acme/app#69"].rest();
        let client = WhClient::new(daemon.webhook_addr().unwrap(), Some(ECHO_SECRET));
        let echo = json!({"action": "edited", "issue": shown,
            "repository": {"full_name": "acme/app"}});
        client.ok("issues", "echo", echo).await;
        assert_eq!(announced(&daemon).await, projected, "{case}: webhook");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_edit_is_judged_on_the_newest_version_foremand_or_github_has() {
    let now = 1_760_000_000;
    let cached = "## Goal\nCached.\n";
    let first = "## Goal\nFirst.\n";
    let newest = "## Goal\nNewest.\n";
    let edited = "## Goal\nEdited.\n";
    let (refused, applied) = ((None, 0, newest), (Some("edited"), 1, edited));
    for (case, stored, newest_from_read, expected, outcome) in [
        (
            "GitHub moves on while a tie is settled",
            (cached, now),
            2,
            first,
            refused,
        ),
        (
            "the settled tie is the body the edit expects",
            (cached, now),
            2,
            newest,
            applied,
        ),
        (
            "GitHub only returns an older version",
            (newest, now + 1),
            usize::MAX,
            first,
            refused,
        ),
        (
            "GitHub returns an older version once",
            (newest, now + 1),
            2,
            newest,
            applied,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(500));
        let daemon = start_with_founder_backlog(dir.path(), writer.clone()).await;
        let store = &daemon.core().store;
        let mut issue = store.get_issue("acme/app", 61).await.unwrap().unwrap();
        (issue.body, issue.updated_at) = (stored.0.to_owned(), stored.1);
        store.upsert_issue(issue).await.unwrap();
        let reads = Mutex::new(0);
        writer.override_response(Arc::new(move |github, _, call| {
            if call.reads_issue() {
                let mut reads = reads.lock().unwrap();
                *reads += 1;
                let node = &mut github.issues.get_mut("I_acme/app#61").unwrap().node;
                if *reads == 1 {
                    node["body"] = json!(first);
                    node["blockedBy"]["nodes"] = json!([{"number": 63}]);
                } else if *reads == newest_from_read {
                    node["body"] = json!(newest);
                    node["blockedBy"]["nodes"] = json!([]);
                    node["updatedAt"] = json!(format_rfc3339_utc(now + 1));
                }
            }
            None
        }));
        let op = json!({"mode": "edit", "issue": 61, "body": edited,
            "expect_revision": sha256_hex(expected.as_bytes())});
        let request = json!({"repo": "acme/app", "op": op});
        let reply = rpc_call(daemon.socket_path(), "tracker.issue_write", request).await;
        let action = reply
            .result()
            .map(|result| result["action"].as_str().unwrap());
        let code = reply.error().map(|error| error.code.as_str());
        assert_eq!(code, action.is_none().then_some("conflict"), "{case}");
        let held = store.get_issue("acme/app", 61).await.unwrap().unwrap();
        let shown = (action, writer.write_count(), held.body.as_str());
        assert_eq!(shown, outcome, "{case}: {reply:?}");
        let links = store.list_issue_relations("acme/app", None).await.unwrap();
        let linked = links.iter().any(|link| link.parent_or_blocked == 61);
        assert!(!linked, "{case}: {links:?}");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn only_the_version_that_settles_a_tie_brings_its_blockers() {
    let now = 1_760_000_000;
    let (blocked, unblocked) = (json!([{"number": 63}]), json!([]));
    let gate_cleared = ("gate_cleared".to_owned(), vec![69]);
    let became_ready = ("became_ready".to_owned(), vec![69]);
    for (case, versions, row_changes, expected) in [
        (
            "only the discarded version is blocked",
            vec![
                ("Renamed", now, &blocked),
                ("Issue 69", now + 1, &unblocked),
            ],
            false,
            vec![gate_cleared.clone(), became_ready.clone()],
        ),
        (
            "only the kept version is blocked",
            vec![
                ("Renamed", now, &unblocked),
                ("Renamed twice", now, &blocked),
            ],
            false,
            vec![gate_cleared.clone()],
        ),
        (
            "foremand's copy changes during the read that would settle the tie",
            vec![
                ("Renamed", now, &unblocked),
                ("Renamed twice", now, &blocked),
                ("Issue 69", now + 1, &unblocked),
            ],
            true,
            vec![gate_cleared, became_ready],
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(500));
        let daemon = start_with_founder_backlog(dir.path(), writer.clone()).await;
        let body = format!("{VISUAL_ISSUE_BODY}{}", lane_block("src/core/69.rs"));
        let labels = [
            "area: core",
            "priority: p1",
            "spec: ready",
            "needs: decision",
        ];
        let kind = (Some("Task"), &labels[..]);
        seed_issue_both(daemon.core(), &writer, (69, "Issue 69"), &body, kind).await;
        let sock = daemon.socket_path();
        rpc_call(sock, "verify", json!({"repo": "acme/app"})).await;
        assert_eq!(announced(&daemon).await, [], "{case}");

        let last_is_blocked = versions.last().unwrap().2 == &blocked;
        let versions = versions.into_iter().rev().map(|(title, at, blockers)| {
            json!({"title": title, "updatedAt": format_rfc3339_utc(at),
                "blockedBy": {"nodes": blockers}})
        });
        let versions = Arc::new(Mutex::new(versions.collect::<Vec<_>>()));
        writer.delay_answers({
            let (store, versions) = (daemon.core().store.clone(), versions.clone());
            move |call| {
                let next_is_last = versions.lock().unwrap().len() == 1;
                if !(row_changes && next_is_last && call.reads_issue()) {
                    return None;
                }
                let store = store.clone();
                Some(Box::pin(async move {
                    let mut row = store.get_issue("acme/app", 69).await.unwrap().unwrap();
                    row.title = "Renamed by a webhook".to_owned();
                    store.upsert_issue(row).await.unwrap();
                }))
            }
        });
        writer.override_response(Arc::new(move |github, _, call| {
            if call.reads_issue()
                && let Some(Value::Object(version)) = versions.lock().unwrap().pop()
            {
                let issue = github.issues.get_mut("I_acme/app#69").unwrap();
                issue.node.as_object_mut().unwrap().extend(version);
            }
            None
        }));
        let op = json!({"mode": "edit", "issue": 69, "remove_label": "needs: decision"});
        let request = json!({"repo": "acme/app", "op": op});
        let reply = rpc_call(sock, "tracker.issue_write", request).await;
        let action = &reply.result().unwrap()["action"];
        assert_eq!(action, "edited", "{case}: {reply:?}");
        assert_eq!(announced(&daemon).await, expected, "{case}");
        let links = daemon.core().store.list_issue_relations("acme/app", None);
        let links = links.await.unwrap();
        let linked = links.iter().any(|link| link.parent_or_blocked == 69);
        assert_eq!(linked, last_is_blocked, "{case}: {links:?}");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_refused_body_write_leaves_the_newest_version_of_the_issue_stored() {
    let overtaken = "Edited meanwhile";
    for (case, read_body, read_at, keeps_write) in [
        ("out-of-date read", VISUAL_ISSUE_BODY, 1_000, true),
        ("concurrent edit", overtaken, 4_100_000_000, false),
    ] {
        let (_dir, core, _, writer) = build_core_and_repo(1_760_000_000, VISUAL_BASE).await;
        seed_visual_apply_issue(&core, &writer).await;
        writer.change_issue_after_patch("acme/app", 60, move |node| {
            node["body"] = json!(read_body);
            node["updatedAt"] = json!(format_rfc3339_utc(read_at));
        });
        let request = visual_apply_request(false, "src/core/engine.rs", &[]);
        let refused = apply_verified(&core, request).await.unwrap();
        assert_eq!(refused.action, RefineAction::Failed, "{case}: {refused:?}");
        let stored = core.store.get_issue("acme/app", 60).await.unwrap().unwrap();
        assert_eq!(stored.foreman_block_json.is_some(), keeps_write, "{case}");
        assert_eq!(stored.body == overtaken, !keeps_write, "{case}");
    }
}

#[tokio::test]
async fn each_founder_command_is_announced_once_even_when_it_fails_part_way() {
    type Fault = fn(call: &RecordedCall, last_write: &str) -> bool;
    type Announced = &'static [(&'static str, &'static [u64])];
    let edit = |issue: u64, change: Value| {
        let mut op = json!({"mode": "edit", "issue": issue});
        op.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        json!({"repo": "acme/app", "op": op})
    };
    let whole_body = format!("{VISUAL_ISSUE_BODY}{}", lane_block("src/core/65.rs"));
    let unblock = json!({"remove_blocked_by": {"number": 63}, "parent": 64});
    let adopt = |design: u64| {
        let mode = json!({"mode": "adopt", "adopt_issue": design, "basis": {"kind": "founder"}});
        json!({"repo": "acme/app", "product": 66, "mode": mode})
    };
    let apply = |dry_run: bool| {
        let mut request = visual_apply_request(dry_run, "src/core/engine.rs", &[]);
        request.verified_sha256 = Some(sha256_hex(request.draft_body.as_bytes()));
        request.expect_revision = Some(sha256_hex(VISUAL_ISSUE_BODY.as_bytes()));
        serde_json::to_value(request).unwrap()
    };
    let never: Fault = |_, _| false;
    let cases: [(&str, Value, Fault, &str, Announced); 10] = [
        (
            "refine.apply",
            apply(false),
            never,
            "applied",
            &[("became_ready", &[60]), ("refinable_changed", &[61, 68])],
        ),
        ("refine.apply", apply(true), never, "applied", &[]),
        (
            "tracker.issue_write",
            edit(62, unblock),
            |call, _| matches!(call, RecordedCall::GraphqlMutation { query, .. } if query.contains("addSubIssue")),
            "failed",
            &[("became_ready", &[62])],
        ),
        (
            "tracker.issue_write",
            edit(65, json!({"body": whole_body})),
            |call, written| written == "Patch" && call.reads_issue(),
            "failed",
            &[("became_ready", &[65])],
        ),
        (
            "tracker.design",
            adopt(67),
            |call, _| matches!(call, RecordedCall::Rest { method: WriteMethod::Post, path, .. } if path.ends_with("/labels")),
            "error",
            &[("became_ready", &[67])],
        ),
        (
            "tracker.design",
            adopt(67),
            |_, written| written == "Patch",
            "error",
            &[("became_ready", &[67])],
        ),
        (
            "tracker.design",
            adopt(68),
            |call, written| written == "Post" && call.reads_issue(),
            "error",
            &[("became_ready", &[68]), ("refinable_changed", &[60, 61])],
        ),
        (
            "refine.apply",
            apply(false),
            |call, written| written == "Post" && call.reads_issue(),
            "partial",
            &[("refinable_changed", &[61, 68])],
        ),
        (
            "tracker.issue_write",
            edit(61, json!({"add_label": "needs: decision"})),
            |call, written| written == "Post" && call.reads_issue(),
            "failed",
            &[("refinable_changed", &[60, 68])],
        ),
        (
            "tracker.issue_write",
            edit(66, json!({"remove_label": "needs: decision"})),
            |call, written| written == "Delete" && call.reads_issue(),
            "failed",
            &[("gate_cleared", &[66])],
        ),
    ];
    for (op, params, fault, outcome, expected) in cases {
        let case = format!("{op} {outcome} {expected:?}");
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(500));
        let daemon = start_with_founder_backlog(dir.path(), writer.clone()).await;
        let sock = daemon.socket_path();
        rpc_call(sock, "verify", json!({"repo": "acme/app"})).await;
        assert_eq!(announced(&daemon).await, [], "{case}");

        let last_write = Mutex::new(String::new());
        writer.fail_when(move |call| {
            let mut last_write = last_write.lock().unwrap();
            let fails = fault(call, &last_write);
            if let RecordedCall::Rest { method, .. } = call {
                *last_write = format!("{method:?}");
            }
            fails
        });
        let versions = Arc::new(Mutex::new(Vec::new()));
        writer.delay_answers({
            let (github, versions) = (Arc::downgrade(&writer), versions.clone());
            move |call| {
                if matches!(call, RecordedCall::Rest { .. }) {
                    let github = github.upgrade().unwrap();
                    let issues = &github.state().issues;
                    let shown = issues.values().map(MockIssue::rest);
                    versions.lock().unwrap().extend(shown);
                }
                None
            }
        });
        let reply = rpc_call(sock, op, params).await;
        writer.clear_faults();
        let action = match reply.result() {
            Some(result) => result["action"].as_str().unwrap().to_owned(),
            None => "error".to_owned(),
        };
        assert_eq!(action, outcome, "{case}: {reply:?}");
        let expected: Vec<_> = expected
            .iter()
            .map(|(kind, issues)| ((*kind).to_owned(), issues.to_vec()))
            .collect();
        assert_eq!(announced(&daemon).await, expected, "{case}");

        let client = WhClient::new(daemon.webhook_addr().unwrap(), Some(ECHO_SECRET));
        let mut known = HashMap::new();
        let versions = std::mem::take(&mut *versions.lock().unwrap());
        for (n, issue) in versions.into_iter().enumerate() {
            let number = issue["number"].as_u64().unwrap();
            if known.insert(number, issue.clone()).as_ref() != Some(&issue) {
                let body = json!({"action": "edited", "issue": issue,
                    "repository": {"full_name": "acme/app"}});
                client.ok("issues", &format!("echo-{n}"), body).await;
            }
        }
        assert_eq!(announced(&daemon).await, expected, "{case}: webhooks");
        daemon.shutdown().await.unwrap();
    }
}
