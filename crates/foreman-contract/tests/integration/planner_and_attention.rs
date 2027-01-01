//! Deterministic state derivation, goal tree resolution, overlap/resource/slot planning,
//! default-branch health & release classification, incident fingerprinting, and
//! PR attention.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, TimeDelta, Utc};
use foreman_contract::body::{closure_remediation_marker, compute_spec_hash};
use foreman_contract::config::CheckEntry;
use foreman_contract::goal::{
    GoalInput, GoalSelectors, ScopeInclusion, closed_goal_matches, goal_from_selectors, goal_under,
    prerequisite_closure, resolve_goal, resolve_goal_including_closed, validate_goal,
};
use foreman_contract::health::{
    CheckPolicy, CommitHealthStatus, CompletedHealthStatus, HealthPolicy, ReleaseHealthPolicy,
    WatchCheck, WatchCommit, build_incident, classify_commit, classify_release, health_policy,
    main_health, main_incidents,
};
use foreman_contract::lint::lint_snapshot;
use foreman_contract::planner::state::{
    DerivedState, derive_states, next_date_gate, stale_reasons,
};
use foreman_contract::planner::{
    AttemptBudget, GoalOutcome, LaneFootprint, PlanInputs, PlanLoad, ReadyItem,
    RefinementSelection, allocate_sequential_resources, needs_sequential_allocation, plan_snapshot,
    plan_with_states, resource_maximum,
};
use foreman_contract::pr_attention::{
    AttentionInput, LaneView, LaneViewState, LateConflictDisarm, OwnerLaneState, PrAttentionDetail,
    WatchPull, attention_fingerprint, attention_owner, evaluate_pr_attention,
    next_attention_change,
};
use foreman_contract::schema::validate_command_result;
use foreman_contract::snapshot::{
    BaseComparison, BlockerRef, ComparisonStatus, FileTextPair, GoalIssue, Issue, IssueMilestone,
    IssueRef, IssueState, MainCommit, Milestone, PullRequest, Snapshot, SnapshotCheck,
    parse_fixture_snapshot_yaml,
};
use foreman_contract::{ForemanConfig, parse_config};
use foreman_protocol::{HealthFailureKind, LaneState, MergeableLocal, PrAttentionReason};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid RFC3339")
        .with_timezone(&Utc)
}

fn agent_body(touches: &str, extra_block: &str) -> String {
    format!(
        "## Goal\nDeliver the change.\n\n## Done when\n- [ ] Check passes.\n\n## Out of scope\nNothing else.\n\n## Choices made\nKeep it focused.\n\n## Foreman\n```yaml\n{extra_block}lane:\n  base: ac39c32\n  refreshed_at: 2026-09-27T10:12:00Z\n  touches: [{touches}]\n```\n"
    )
}

fn ready_issue(number: u64, title: &str, labels: &[&str], touches: &str) -> Issue {
    Issue {
        number,
        title: title.to_owned(),
        body: agent_body(touches, ""),
        issue_type: Some("Task".to_owned()),
        labels: labels.iter().map(|s| (*s).to_owned()).collect(),
        milestone: Some(IssueMilestone {
            title: "M1".to_owned(),
            state: IssueState::Open,
        }),
        parent: None,
        sub_issues: Vec::new(),
        blocked_by: Vec::new(),
        hierarchy_complete: None,
        blockers_complete: None,
        selection_complete: None,
    }
}

fn base_snapshot(config: &str, issues: Vec<Issue>, pull_requests: Vec<PullRequest>) -> Snapshot {
    let fixture_yaml = format!(
        "description: synthetic\nconfig: |\n{}\nsnapshot:\n  issues:\n    - number: 1\n      title: Control\n",
        config
            .lines()
            .map(|l| format!("  {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut snap = parse_fixture_snapshot_yaml(&fixture_yaml).expect("valid base fixture");
    snap.issues.extend(issues);
    snap.pull_requests = pull_requests;
    snap
}

fn sibling_snapshot(
    config: &str,
    mut siblings: [Issue; 2],
    pull_requests: Vec<PullRequest>,
) -> Snapshot {
    let mut epic = ready_issue(4, "Parent epic", &["area: app", "priority: p1"], "");
    epic.issue_type = Some("Epic".to_owned());
    epic.body = "## Goal\nShip both components.".to_owned();
    for issue in &mut siblings {
        issue.parent = Some(epic.number);
        epic.sub_issues.push(IssueRef {
            number: issue.number,
            state: IssueState::Open,
        });
    }
    let issues = siblings.into_iter().chain([epic]).collect();
    base_snapshot(config, issues, pull_requests)
}

#[test]
fn derives_all_states_matching_all_states_fixture_and_ignores_state_labels() {
    let path = repo_root().join("test/fixtures/state/all-states.yml");
    let text = fs::read_to_string(&path).expect("read all-states.yml");
    let mut snap = parse_fixture_snapshot_yaml(&text).expect("parse all-states.yml");

    if let Some(issue11) = snap.issues.iter_mut().find(|i| i.number == 11) {
        issue11.labels.push("ready".to_owned());
    }

    let running: HashSet<u64> = [2, 10].into_iter().collect();
    let states = derive_states(&snap, None, &running, "2026-09-27", None);

    let expected: Vec<(u64, DerivedState)> = vec![
        (2, DerivedState::Invalid),
        (3, DerivedState::Container),
        (4, DerivedState::Ready),
        (5, DerivedState::Human),
        (6, DerivedState::Held),
        (7, DerivedState::Gated),
        (8, DerivedState::Gated),
        (9, DerivedState::InReview),
        (10, DerivedState::InProgress),
        (11, DerivedState::Blocked),
        (12, DerivedState::Refinable),
        (13, DerivedState::Ready),
    ];
    let actual: Vec<(u64, DerivedState)> = states.iter().map(|s| (s.number, s.state)).collect();
    assert_eq!(actual, expected);
}

#[test]
fn a_date_gate_opens_when_its_utc_date_begins() {
    let dated = |number, date: &str| Issue {
        body: agent_body("src/a.rs", &format!("not_before: {date}\n")),
        ..ready_issue(
            number,
            "Dated",
            &["area: app", "priority: p1", "spec: ready"],
            "",
        )
    };
    let mut undecided = dated(3, "2026-09-28");
    undecided.labels.push("needs: decision".to_owned());
    let mut human = dated(4, "2026-09-28");
    human.labels = ["area: app", "priority: p1", "needs: human"]
        .map(str::to_owned)
        .into();
    let mut invalid = dated(5, "2026-09-28");
    invalid.issue_type = None;
    let issues = vec![
        undecided,
        human,
        invalid,
        dated(6, "2026-10-02"),
        dated(7, "2026-09-30"),
    ];
    let snapshot = base_snapshot(
        "contract: 2\nareas: [app]\ncontrol_issue: 1",
        issues,
        vec![],
    );
    let state = |number, now: DateTime<Utc>| {
        let today = now.format("%Y-%m-%d").to_string();
        let states = derive_states(&snapshot, None, &HashSet::new(), &today, None);
        let found = states.iter().find(|entry| entry.number == number);
        (
            found.unwrap().state,
            next_date_gate(&snapshot, &states, now),
        )
    };

    let first = ts("2026-09-30T00:00:00Z");
    let second = ts("2026-10-02T00:00:00Z");
    let just_before = first - TimeDelta::milliseconds(1);
    assert_eq!(state(7, just_before), (DerivedState::Gated, Some(first)));
    assert_eq!(state(7, first), (DerivedState::Ready, Some(second)));
    assert_eq!(state(6, second), (DerivedState::Ready, None));
}

#[test]
fn specification_staleness_precedes_git_base_staleness() {
    let mut issue = ready_issue(
        2,
        "Widget",
        &["area: app", "priority: p1", "spec: ready"],
        "src/widget.ts",
    );
    let legacy_body = issue.body.clone();
    let hash = compute_spec_hash(&legacy_body);
    let recorded_body =
        legacy_body.replace("  touches:", &format!("  spec_hash: {hash}\n  touches:"));
    let edited_body = recorded_body.replace(
        "Deliver the change.",
        "Deliver the change and support batches.",
    );
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let mut snap = base_snapshot(cfg, vec![issue.clone()], vec![]);
    let running = HashSet::new();

    for (body, expected) in [
        (legacy_body, DerivedState::Ready),
        (recorded_body, DerivedState::Ready),
        (edited_body, DerivedState::Refinable),
    ] {
        issue.body = body;
        snap.issues[1] = issue.clone();
        let derived = derive_states(&snap, None, &running, "2026-09-27", None);
        assert_eq!(derived[0].state, expected, "{derived:?}");
    }

    let body_reasons = stale_reasons(&snap, &issue, None);
    assert_eq!(body_reasons.len(), 1);
    snap.base_comparisons = Some(BTreeMap::from([(
        "ac39c32".to_owned(),
        BaseComparison {
            status: ComparisonStatus::Unknown,
            files: vec![],
            truncated: false,
            texts: None,
        },
    )]));
    let combined = stale_reasons(&snap, &issue, None);
    assert_eq!(combined.len(), 2);
    assert!(combined.starts_with(&body_reasons));
}

#[test]
fn staleness_respects_release_only_changes_and_symbol_isolation() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let issue = ready_issue(
        2,
        "Touch alpha",
        &["area: app", "priority: p1", "spec: ready"],
        "src/lib.ts#alpha, package.json",
    );
    let mut snap = base_snapshot(cfg, vec![issue], vec![]);
    snap.default_branch_sha = Some("deadbeef".to_owned());
    let mut texts = BTreeMap::new();
    texts.insert(
        "src/lib.ts".to_owned(),
        FileTextPair {
            base: Some(
                "export function alpha() { return 1; }\nexport function beta() { return 2; }\n"
                    .to_owned(),
            ),
            main: Some(
                "export function alpha() { return 1; }\nexport function beta() { return 99; }\n"
                    .to_owned(),
            ),
        },
    );
    texts.insert(
        "package.json".to_owned(),
        FileTextPair {
            base: Some(r#"{"name":"x","version":"1.0.0"}"#.to_owned()),
            main: Some(r#"{"name":"x","version":"1.0.1"}"#.to_owned()),
        },
    );
    let mut comparisons = BTreeMap::new();
    comparisons.insert(
        "ac39c32".to_owned(),
        BaseComparison {
            status: ComparisonStatus::Ahead,
            files: vec!["src/lib.ts".to_owned(), "package.json".to_owned()],
            truncated: false,
            texts: Some(texts),
        },
    );
    snap.base_comparisons = Some(comparisons);

    let states = derive_states(&snap, None, &HashSet::new(), "2026-09-27", None);
    assert_eq!(states[0].state, DerivedState::Ready);

    snap.base_comparisons
        .as_mut()
        .unwrap()
        .get_mut("ac39c32")
        .unwrap()
        .texts
        .as_mut()
        .unwrap()
        .get_mut("src/lib.ts")
        .unwrap()
        .main = Some(
        "export function alpha() { return 42; }\nexport function beta() { return 99; }\n"
            .to_owned(),
    );
    let states = derive_states(&snap, None, &HashSet::new(), "2026-09-27", None);
    assert_eq!(states[0].state, DerivedState::Refinable);
    assert!(
        states[0]
            .reasons
            .iter()
            .any(|r| r.contains("src/lib.ts#alpha"))
    );
}

#[test]
fn staleness_ignores_only_configured_soft_doc_entries() {
    let cfg = r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
control_issue: 1
lanes:
  soft_doc_touches: [docs/commands.md, 'docs/guides/**/*.md', docs/setup.md#roles-file]
hotspots: ['docs/gated/**']
serial_resources:
  - name: migrations
    paths: ['docs/migrations/*.md']
"#;
    let config = parse_config(cfg).expect("valid soft doc config");
    let mut snap = base_snapshot(cfg, vec![], vec![]);
    let commands = "docs/commands.md";
    let nested_guide = "docs/guides/nested/additions.md";
    let setup = "docs/setup.md";
    let roles = "docs/setup.md#roles-file";
    let other_section = "docs/setup.md#other-section";
    let cases = [
        (commands, "", commands, false, false),
        ("docs/commands.md#index", "", commands, false, false),
        (nested_guide, "", nested_guide, false, false),
        (roles, "", setup, false, false),
        (roles, "", setup, true, true),
        ("src/a.rs", roles, setup, false, false),
        (setup, "", setup, false, true),
        (other_section, "", setup, false, true),
        (roles, other_section, setup, false, true),
        ("docs/overview.md", "", "docs/overview.md", false, true),
        (
            "docs/gated/setup.md",
            "",
            "docs/gated/setup.md",
            false,
            true,
        ),
        ("docs/commands.md, src/a.rs", "", "src/a.rs", false, true),
        (
            "docs/migrations/a.md",
            "",
            "docs/migrations/b.md",
            false,
            true,
        ),
    ];
    for (touches, reads, changed, truncated, stale) in cases {
        let mut issue = ready_issue(
            2,
            "Update a component",
            &["area: app", "priority: p1", "spec: ready"],
            touches,
        );
        issue.body = issue
            .body
            .replace("  touches:", &format!("  reads: [{reads}]\n  touches:"));
        snap.base_comparisons = Some(BTreeMap::from([(
            "ac39c32".to_owned(),
            BaseComparison {
                status: ComparisonStatus::Ahead,
                files: vec![changed.to_owned()],
                truncated,
                texts: None,
            },
        )]));
        let reasons = stale_reasons(&snap, &issue, Some(&config));
        assert_eq!(
            reasons.is_empty(),
            !stale,
            "touches {touches:?}, reads {reads:?}, changed {changed:?}, truncated {truncated}: {reasons:?}"
        );
    }
}

#[test]
fn planner_admits_siblings_when_only_soft_docs_overlap() {
    let commands = "docs/commands.md";
    let nested_guide = "docs/guides/nested/index.md";
    let setup = "docs/setup.md";
    let roles = "docs/setup.md#roles-file";
    let other_section = "docs/setup.md#other-section";
    let cases = [
        (commands, commands, commands, "", true),
        (commands, commands, "docs/commands.md#index", "", true),
        ("docs/guides/**/*.md", nested_guide, nested_guide, "", true),
        (roles, roles, roles, "", true),
        (roles, roles, "", roles, true),
        (roles, roles, setup, "", false),
        (roles, roles, "", setup, false),
        (roles, other_section, other_section, "", false),
        (
            roles,
            "docs/setup.md#first",
            "docs/setup.md#second",
            "",
            true,
        ),
        (commands, "docs/overview.md", "docs/overview.md", "", false),
        (commands, "src/shared.rs", "src/shared.rs", "", false),
        (commands, "docs/gated/a.md", "docs/gated/b.md", "", false),
        (
            commands,
            "docs/migrations/a.md",
            "docs/migrations/b.md",
            "",
            false,
        ),
    ];
    for (selector, left_touch, right_touch, right_read, parallel) in cases {
        let cfg = format!(
            r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
control_issue: 1
lanes:
  soft_doc_touches: {}
hotspots: ['docs/gated/**']
serial_resources:
  - name: migrations
    paths: ['docs/migrations/*.md']
"#,
            serde_json::json!([selector]),
        );
        let labels = ["area: app", "priority: p1", "spec: ready"];
        let left = ready_issue(
            2,
            "First component",
            &labels,
            &format!("src/a.rs, {left_touch}"),
        );
        let mut right = ready_issue(
            3,
            "Second component",
            &labels,
            &format!("src/b.rs, {right_touch}"),
        );
        right.body = right.body.replace(
            "  touches:",
            &format!("  reads: [{right_read}]\n  touches:"),
        );
        let snap = sibling_snapshot(&cfg, [left, right], vec![]);
        let plan = plan_snapshot(&snap, &PlanInputs::new("2026-09-27")).expect("plan succeeds");
        assert_eq!(plan.ready.len(), 2, "{plan:?}");
        let expected = if parallel { &[2, 3][..] } else { &[2][..] };
        assert_eq!(plan.batch, expected, "{selector:?}: {plan:?}");
    }
}

#[test]
fn planner_respects_soft_doc_coverage_in_open_pull_requests() {
    let cfg = r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
control_issue: 1
lanes:
  soft_doc_touches: [docs/commands.md, docs/setup.md#roles-file]
hotspots: ['docs/gated/**']
"#;
    let commands = "docs/commands.md";
    let roles = "docs/setup.md#roles-file";
    let setup = "docs/setup.md";
    let cases: &[(Option<u64>, &str, &[&str], bool)] = &[
        (Some(2), roles, &[setup, "src/a.rs"], true),
        (None, roles, &[setup], false),
        (None, commands, &[commands], true),
        (None, commands, &[commands, "src/shared.rs"], false),
        (None, commands, &[commands, "docs/gated/a.md"], false),
    ];
    let labels = ["area: app", "priority: p1", "spec: ready"];
    for &(closing_issue, doc, files, admitted) in cases {
        let pr = PullRequest {
            number: 10,
            title: "Update documentation".to_owned(),
            head_ref_name: "feat/docs".to_owned(),
            head_sha: None,
            is_cross_repository: None,
            closing_issues: closing_issue.into_iter().collect(),
            files: files.iter().map(|file| (*file).to_owned()).collect(),
            auto_merge: false,
            checks: None,
            checks_complete: None,
            merge_state_status: None,
        };
        let candidate = ready_issue(
            3,
            "Second component",
            &labels,
            &format!("src/shared.rs, docs/gated/b.md, {doc}"),
        );
        let snap = if let Some(number) = closing_issue {
            let sibling = ready_issue(
                number,
                "First component",
                &labels,
                &format!("src/a.rs, {roles}"),
            );
            sibling_snapshot(cfg, [sibling, candidate], vec![pr])
        } else {
            base_snapshot(cfg, vec![candidate], vec![pr])
        };
        let plan = plan_snapshot(&snap, &PlanInputs::new("2026-09-27")).expect("plan succeeds");
        assert_eq!(plan.running.len(), 1, "{plan:?}");
        assert_eq!(plan.running[0].pr, Some(10));
        assert_eq!(plan.running[0].issue, closing_issue);
        let expected = if admitted { &[3][..] } else { &[][..] };
        assert_eq!(plan.batch, expected, "PR files {files:?}: {plan:?}");
    }
}

#[test]
fn planner_enforces_overlap_hotspots_serial_resources_ordering_and_slot_limits() {
    let cfg = r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
control_issue: 1
lanes:
  max_parallel: 3
  max_running: 2
hotspots:
  - "src/router/**"
serial_resources:
  - name: migrations
    paths: ["migrations/*.sql"]
    allocate: sequential
"#;
    let mut i2 = ready_issue(
        2,
        "M10 migration reader",
        &["area: app", "priority: p1", "spec: ready"],
        "src/a.ts, src/router/index.ts",
    );
    i2.body = i2
        .body
        .replace("  touches:", "  reads: [migrations/000.sql]\n  touches:");
    i2.milestone = Some(IssueMilestone {
        title: "M10".to_owned(),
        state: IssueState::Open,
    });
    let mut i3 = ready_issue(
        3,
        "M2 migration",
        &["area: app", "priority: p1", "spec: ready"],
        "src/b.ts, migrations/001.sql",
    );
    i3.milestone = Some(IssueMilestone {
        title: "M2".to_owned(),
        state: IssueState::Open,
    });
    let mut i4 = ready_issue(
        4,
        "M2 second migration",
        &["area: app", "priority: p1", "spec: ready"],
        "src/c.ts, migrations/002.sql",
    );
    i4.milestone = Some(IssueMilestone {
        title: "M2".to_owned(),
        state: IssueState::Open,
    });
    let mut i5 = ready_issue(
        5,
        "M10 router change",
        &["area: app", "priority: p1", "spec: ready"],
        "src/router/routes.ts",
    );
    i5.milestone = Some(IssueMilestone {
        title: "M10".to_owned(),
        state: IssueState::Open,
    });
    let i6 = ready_issue(
        6,
        "P2 work",
        &["area: app", "priority: p2", "spec: ready"],
        "src/d.ts",
    );

    let mut snap = base_snapshot(cfg, vec![i2, i3, i4, i5, i6], vec![]);
    snap.milestones.push(foreman_contract::snapshot::Milestone {
        number: 2,
        title: "M2".to_owned(),
        state: IssueState::Open,
    });
    snap.milestones.push(foreman_contract::snapshot::Milestone {
        number: 10,
        title: "M10".to_owned(),
        state: IssueState::Open,
    });

    let mut inputs = PlanInputs::new("2026-09-27");
    inputs.load = Some(PlanLoad::default());
    let plan = plan_snapshot(&snap, &inputs).expect("plan succeeds");

    let ready_nums: Vec<u64> = plan.ready.iter().map(|r| r.number).collect();
    assert_eq!(ready_nums, vec![3, 4, 2, 5, 6]);
    assert_eq!(plan.batch, vec![3, 2]);
    assert!(!plan.ready[1].admitted);
    assert!(
        plan.ready[1]
            .reasons
            .iter()
            .any(|r| r.contains("migrations"))
    );
    assert!(!plan.ready[3].admitted);
    assert!(plan.ready[3].reasons.iter().any(|r| r.contains("hotspot")));
    assert!(!plan.ready[4].admitted);
    assert!(
        plan.ready[4]
            .reasons
            .iter()
            .any(|r| r.contains("running limit (2/2)"))
    );

    let plan_val = serde_json::to_value(&plan).expect("serialize plan");
    validate_command_result("plan", &plan_val).expect("plan matches command-results schema");
}

#[test]
fn refinement_selection_defers_drafts_sharing_paths_but_not_rfc_citations() {
    let config = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1";
    for (shared, expected) in [
        ("src/clock.rs", [10, 12]),
        ("docs/rfcs/scheduling.md", [10, 11]),
        ("./docs/rfcs/scheduling.md?plain=1#clock", [10, 11]),
        ("docs/rfcs/scheduling.md:70-80", [10, 11]),
    ] {
        let draft = |number: u64, path: &str| {
            let labels = ["area: app", "priority: p1", "spec: draft"];
            let mut issue = ready_issue(number, "Draft", &labels, "");
            issue.body = format!("## Goal\nFollow `{path}`.\n");
            issue
        };
        let snapshot = base_snapshot(
            config,
            vec![
                draft(10, shared),
                draft(11, shared),
                draft(12, "src/other.rs"),
            ],
            vec![],
        );
        let plan = plan_with_states(&snapshot, &PlanInputs::new("2026-09-27"))
            .unwrap()
            .0;
        let none = HashSet::new();
        let selection = RefinementSelection {
            snapshot: &snapshot,
            config: &parse_config(config).unwrap(),
            plan: &plan,
            running: &none,
            written: &none,
            in_progress: &none,
        };
        assert_eq!(
            selection.select(&[], &[10, 11, 12], &[], 2),
            expected,
            "{shared}"
        );
    }
}

#[test]
fn resource_maximum_uses_leading_ascii_digits_in_matching_basenames() {
    let globs = ["migrations/*.sql".to_owned(), "*.version".to_owned()];
    for (paths, expected) in [
        (&[][..], 0),
        (
            &[
                "migrations/0001_init.sql",
                "migrations/0012_users.sql",
                "migrations/README.md",
            ][..],
            12,
        ),
        (
            &[
                "10.version",
                "other/99.sql",
                "migrations/98.txt",
                "migrations/v97.sql",
            ][..],
            10,
        ),
        (
            &[
                "migrations/0007 good.sql",
                "migrations/١٨_bad.sql",
                "migrations/18446744073709551616_overflow.sql",
            ][..],
            7,
        ),
        (&["migrations/18446744073709551615_max.sql"][..], u64::MAX),
    ] {
        let paths: Vec<_> = paths.iter().map(|&path| path.to_owned()).collect();
        assert_eq!(resource_maximum(&paths, &globs), expected, "{paths:?}");
    }
}

#[test]
fn sequential_allocations_include_other_prs_and_batch_reservations() {
    let yaml = r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
serial_resources:
  - name: migrations
    paths: ["migrations/*.sql"]
    allocate: sequential
  - name: lockfile
    paths: ["pnpm-lock.yaml"]
    allocate: none
  - name: manifest
    paths: ["package.json"]
"#;
    let config = parse_config(yaml).unwrap();
    let snapshot = base_snapshot(yaml, vec![], vec![]);
    let tree = [
        "migrations/0001_init.sql",
        "migrations/0012_users.sql",
        "migrations/README.md",
    ]
    .map(str::to_owned);
    let lane = LaneFootprint {
        touches: vec![],
        reads: vec![],
        resources: vec!["migrations".into(), "lockfile".into(), "manifest".into()],
    };

    assert!(needs_sequential_allocation(&lane, &config));
    for (paths, closing_issue, reserved, expected) in [
        (&tree[..], None, None, 13),
        (&tree[..], Some(3), None, 14),
        (&tree[..], Some(2), None, 13),
        (&tree[..], Some(3), Some(14), 15),
        (&tree[..], None, Some(u64::MAX), u64::MAX),
        (&[][..], None, None, 1),
    ] {
        let mut snapshot = snapshot.clone();
        snapshot.pull_requests = closing_issue
            .into_iter()
            .map(|closed| PullRequest {
                number: 10,
                title: "Add migration".into(),
                head_ref_name: "feat/migration".into(),
                head_sha: None,
                is_cross_repository: None,
                closing_issues: vec![closed],
                files: vec!["migrations/0013_new.sql".into()],
                auto_merge: false,
                checks: None,
                checks_complete: None,
                merge_state_status: None,
            })
            .collect();
        let reserved = reserved
            .into_iter()
            .map(|number| ("migrations".to_owned(), number))
            .collect();
        assert_eq!(
            allocate_sequential_resources(&lane, &config, (&snapshot, 2), paths, &reserved),
            BTreeMap::from([("migrations".to_owned(), expected)]),
        );
    }

    for (touches, reads, expected) in [
        (&["migrations/new.sql"][..], &[][..], Some(13)),
        (&[][..], &["migrations/0012_users.sql"][..], None),
        (&["pnpm-lock.yaml", "package.json"][..], &[][..], None),
    ] {
        let lane = LaneFootprint {
            touches: touches.iter().map(|&path| path.to_owned()).collect(),
            reads: reads.iter().map(|&path| path.to_owned()).collect(),
            resources: vec![],
        };
        let expected = expected
            .into_iter()
            .map(|number| ("migrations".to_owned(), number))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            needs_sequential_allocation(&lane, &config),
            !expected.is_empty()
        );
        assert_eq!(
            allocate_sequential_resources(&lane, &config, (&snapshot, 2), &tree, &BTreeMap::new()),
            expected
        );
    }
}

#[test]
fn attempt_limit_refuses_admission_without_serializing_inputs() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let issue = ready_issue(
        2,
        "Try again",
        &["area: app", "priority: p1", "spec: ready"],
        "src/app.rs",
    );
    let snapshot = base_snapshot(cfg, vec![issue], vec![]);
    let mut inputs = PlanInputs::new("2026-09-27");
    inputs.budgets.insert(
        2,
        AttemptBudget {
            attempts: 3,
            limit: 3,
        },
    );
    let plan = plan_snapshot(&snapshot, &inputs).unwrap();
    assert!(plan.batch.is_empty());
    assert_eq!(plan.ready[0].reasons, ["attempt limit reached (3/3)"]);
    let output = serde_json::to_value(&plan).unwrap();
    validate_command_result("plan", &output).unwrap();
    assert!(output["ready"][0].get("budget").is_none());

    let mut with_ledger = output["ready"][0].clone();
    with_ledger["budget"] = serde_json::json!({
        "host_failures": 1,
        "host_limit": 3,
        "used": 3,
        "automatic_remaining": 0,
        "delegated_remaining": 0,
        "effective_limit": 3,
        "refusal": "attempt limit reached (3/3)",
        "source": "automatic",
        "grant": null,
        "ruling": null
    });
    validate_command_result("ReadyItem", &with_ledger).unwrap();
    let item: ReadyItem = serde_json::from_value(with_ledger.clone()).unwrap();
    assert_eq!(serde_json::to_value(item).unwrap(), with_ledger);
}

#[test]
fn incident_truncation_uses_locale_compare_order_retaining_a_through_j_over_uppercase_z() {
    let names = ["Z", "j", "i", "h", "g", "f", "e", "d", "c", "b", "a"];
    let checks: Vec<WatchCheck> = names
        .iter()
        .map(|name| WatchCheck {
            app_id: None,
            name: (*name).to_owned(),
            state: "FAILURE".to_owned(),
            issuer: Some("github-actions".to_owned()),
            run: None,
            job: None,
            url: None,
        })
        .collect();
    let policy = CheckPolicy {
        checks: names
            .iter()
            .map(|n| CheckEntry::Name((*n).to_owned()))
            .collect(),
        strict: true,
    };
    let commit = WatchCommit {
        oid: "1234567890abcdef1234567890abcdef12345678".to_owned(),
        checks,
        pr: None,
    };
    let cls = classify_commit(&commit, &policy);
    let inc = build_incident("o/r", &commit, &cls);
    assert!(inc.truncated);
    let retained: Vec<&str> = inc.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        retained,
        vec!["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]
    );
}

#[test]
fn markdown_anchor_preserves_unicode_combining_marks_for_freshness() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let issue = ready_issue(
        2,
        "Depend on accented heading",
        &["area: app", "priority: p1", "spec: ready"],
        "README.md#cafe\u{0301}",
    );
    let mut snap = base_snapshot(cfg, vec![issue], vec![]);
    snap.default_branch_sha = Some("deadbeef".to_owned());

    let mut texts = BTreeMap::new();
    texts.insert(
        "README.md".to_owned(),
        FileTextPair {
            base: Some("## Cafe\u{0301}\nOriginal text.\n\n## Other\nUnchanged.\n".to_owned()),
            main: Some(
                "## Cafe\u{0301}\nOriginal text.\n\n## Other\nUpdated unrelated section.\n"
                    .to_owned(),
            ),
        },
    );
    let mut comparisons = BTreeMap::new();
    comparisons.insert(
        "ac39c32".to_owned(),
        BaseComparison {
            status: ComparisonStatus::Ahead,
            files: vec!["README.md".to_owned()],
            truncated: false,
            texts: Some(texts),
        },
    );
    snap.base_comparisons = Some(comparisons);

    let states = derive_states(&snap, None, &HashSet::new(), "2026-09-27", None);
    assert_eq!(states[0].state, DerivedState::Ready);
}

#[test]
fn goal_under_reports_unsynced_relations_at_repository_scope() {
    let cfg = "contract: 2\nareas: [app]\ncontrol_issue: 1\n";
    let mut epic = ready_issue(10, "Ship goal", &[], "src/app.ts");
    epic.issue_type = Some("Epic".into());
    let mut snapshot = base_snapshot(cfg, vec![epic], vec![]);
    let goal = goal_under(&[10]).unwrap();
    for issue in &mut snapshot.issues {
        issue.selection_complete = Some(false);
    }

    let error = resolve_goal(&snapshot, &goal).unwrap_err().to_string();
    assert!(
        error.contains(&snapshot.repo) && !error.contains('#'),
        "{error}"
    );

    snapshot.issues[0].selection_complete = None;
    let error = resolve_goal(&snapshot, &goal).unwrap_err().to_string();
    assert!(error.contains("#10"), "{error}");
}

#[test]
fn control_issue_cannot_be_a_goal_selector() {
    let cfg = "contract: 2\nareas: [app]\ncontrol_issue: 1\nmerge:\n  required_checks: [check]\n";
    let control = ready_issue(1, "Control", &[], "src/control.rs");
    let snapshot = base_snapshot(cfg, vec![control], vec![]);
    for selectors in [
        GoalSelectors {
            issues: vec![1],
            ..Default::default()
        },
        GoalSelectors {
            under: vec![1],
            ..Default::default()
        },
    ] {
        let goal = goal_from_selectors(&selectors).unwrap().unwrap();
        assert_eq!(
            resolve_goal(&snapshot, &goal).unwrap_err().0,
            "control issue #1 is not backlog work",
            "{selectors:?}"
        );
    }
}

const OBSERVATIONS_MARKER: &str = "<!-- foreman: observations issue -->";

fn observations_snapshot(anchor_body: Option<&str>) -> Snapshot {
    let cfg = "contract: 2\nareas: [app]\ncontrol_issue: 1\nobservations_issue: 20\nmerge:\n  required_checks: [check]\n";
    let labels = ["area: app", "priority: p1", "spec: ready"];
    let mut child = ready_issue(21, "Anchor child", &labels, "src/child.rs");
    child.parent = Some(20);
    let mut outage = ready_issue(
        30,
        "Outage",
        &["area: app", "priority: p0", "spec: ready"],
        "src/outage.rs",
    );
    outage.issue_type = Some("Bug".to_owned());
    outage.blocked_by.push(BlockerRef {
        number: 20,
        state: IssueState::Open,
        repo: None,
    });
    let mut issues = vec![
        child,
        outage,
        ready_issue(31, "Ordinary", &labels, "src/ordinary.rs"),
    ];
    if let Some(body) = anchor_body {
        let mut anchor = ready_issue(20, "Observations", &["foreman: paused"], "src/anchor.rs");
        anchor.body = body.to_owned();
        anchor.sub_issues.push(IssueRef {
            number: 21,
            state: IssueState::Open,
        });
        issues.push(anchor);
    }
    base_snapshot(cfg, issues, vec![])
}

#[test]
fn only_a_marked_open_observations_issue_is_exempt_from_backlog_work() {
    for (name, body, exempt) in [
        ("marked", OBSERVATIONS_MARKER.to_owned(), true),
        (
            "marked among CRLF prose",
            format!("Ledger.\r\n{OBSERVATIONS_MARKER}\r\n"),
            true,
        ),
        ("unmarked", "Ledger.".to_owned(), false),
        ("fenced", format!("```\n{OBSERVATIONS_MARKER}\n```"), false),
        (
            "fenced after an indented delimiter",
            format!("```\n    ```\n{OBSERVATIONS_MARKER}\n```"),
            false,
        ),
        (
            "marked after an indented code delimiter",
            format!("Ledger.\n\n    ```\n\n{OBSERVATIONS_MARKER}"),
            true,
        ),
        ("inline", format!("See {OBSERVATIONS_MARKER}"), false),
        (
            "near miss",
            "<!-- foreman: observations-issue -->".to_owned(),
            false,
        ),
    ] {
        let snapshot = observations_snapshot(Some(&body));
        let report = lint_snapshot(&snapshot, None);
        let has_finding = |subject: &str, rule: &str| {
            report
                .findings
                .iter()
                .any(|f| f.subject == subject && f.rule.as_str() == rule)
        };
        assert_eq!(!has_finding("#20", "area-missing"), exempt, "{name}");
        assert_eq!(
            !has_finding("repo", "observations-issue-missing"),
            exempt,
            "{name}"
        );

        let (plan, states) = plan_with_states(&snapshot, &PlanInputs::new("2026-09-27")).unwrap();
        assert_eq!(!states.iter().any(|s| s.number == 20), exempt, "{name}");
        assert!(!plan.paused, "{name}: only the control issue pauses all");
        assert_eq!(plan.goal_pauses.is_empty(), exempt, "{name}");
        for (items, listed) in [
            (&plan.recovery.excluded, exempt),
            (&plan.recovery.eligible, !exempt),
        ] {
            let found = items.iter().any(|item| item.issue == 20);
            assert_eq!(found, listed, "{name}: {:?}", plan.recovery);
        }

        for selectors in [
            GoalSelectors {
                issues: vec![20],
                ..Default::default()
            },
            GoalSelectors {
                under: vec![20],
                ..Default::default()
            },
        ] {
            let goal = goal_from_selectors(&selectors).unwrap().unwrap();
            let refused = resolve_goal(&snapshot, &goal).is_err();
            assert_eq!(refused, exempt, "{name}: {selectors:?}");
        }

        let mut outage_anchor = snapshot.clone();
        outage_anchor.issues.retain(|issue| issue.number != 30);
        for issue in &mut outage_anchor.issues {
            if issue.number == 20 {
                issue.issue_type = Some("Bug".to_owned());
                issue.labels = vec!["priority: p0".to_owned()];
            }
        }
        let plan = plan_snapshot(&outage_anchor, &PlanInputs::new("2026-09-27")).unwrap();
        assert_eq!(!plan.recovery.stopped, exempt, "{name}: p0 Bug anchor");
    }
}

#[test]
fn a_marker_on_an_unconfigured_issue_never_exempts_it() {
    let mut snapshot = observations_snapshot(Some(OBSERVATIONS_MARKER));
    for issue in &mut snapshot.issues {
        if issue.number == 31 {
            issue.body = OBSERVATIONS_MARKER.to_owned();
        }
    }
    let states = derive_states(&snapshot, None, &HashSet::new(), "2026-09-27", None);
    let states: HashMap<u64, DerivedState> = states.iter().map(|s| (s.number, s.state)).collect();
    assert_eq!(states.get(&20), None);
    assert_eq!(states.get(&31), Some(&DerivedState::Invalid));
}

#[test]
fn a_missing_observations_issue_warns_without_stopping_admission() {
    let mut snapshot = observations_snapshot(None);
    snapshot.issues.retain(|issue| issue.number != 30);
    let report = lint_snapshot(&snapshot, None);
    assert!(!report.has_errors(), "{report:?}");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.rule.as_str() == "observations-issue-missing" && f.subject == "repo")
    );

    let goal = goal_from_selectors(&GoalSelectors {
        issues: vec![31],
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    let mut inputs = PlanInputs::new("2026-09-27");
    inputs.scope = Some(resolve_goal(&snapshot, &goal).unwrap());
    assert_eq!(plan_snapshot(&snapshot, &inputs).unwrap().batch, vec![31]);
}

#[test]
fn prerequisite_closure_rejects_empty_seed_paths() {
    let snapshot = base_snapshot("contract: 2", vec![], vec![]);
    let result = prerequisite_closure(
        &snapshot,
        vec![vec![]],
        &HashSet::new(),
        |_| None,
        |_| Ok(()),
    );
    assert!(result.is_err());
}

#[test]
fn goal_under_epic_resolves_descendants_and_external_prerequisites() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let epic = Issue {
        number: 10,
        title: "Ship goal".to_owned(),
        body: "## Goal\nShip it.\n".to_owned(),
        issue_type: Some("Epic".to_owned()),
        labels: vec!["area: app".to_owned()],
        milestone: None,
        parent: None,
        sub_issues: vec![
            IssueRef {
                number: 11,
                state: IssueState::Open,
            },
            IssueRef {
                number: 14,
                state: IssueState::Closed,
            },
        ],
        blocked_by: Vec::new(),
        hierarchy_complete: Some(true),
        blockers_complete: Some(true),
        selection_complete: Some(true),
    };
    let mut child = ready_issue(
        11,
        "Child task",
        &["area: app", "priority: p1", "spec: ready"],
        "src/child.ts",
    );
    child.parent = Some(10);
    child.blocked_by.push(BlockerRef {
        number: 12,
        state: IssueState::Open,
        repo: None,
    });
    let prereq = ready_issue(
        12,
        "External prerequisite",
        &["area: app", "priority: p2", "spec: ready"],
        "src/prereq.ts",
    );
    let unrelated = ready_issue(
        13,
        "Unrelated task",
        &["area: app", "priority: p0", "spec: ready"],
        "src/other.ts",
    );

    let mut snap = base_snapshot(cfg, vec![epic, child, prereq, unrelated], vec![]);
    let mut closed = ready_issue(14, "Shipped child", &[], "src/done.rs");
    closed.parent = Some(10);
    snap.goal_issues = Some(vec![GoalIssue {
        issue: closed,
        state: IssueState::Closed,
        closing_pulls: None,
    }]);
    let goal = goal_under(&[10]).expect("valid goal");
    let scope = resolve_goal(&snap, &goal).expect("resolve goal");
    assert_eq!(scope.targets, vec![11]);
    let including_closed = resolve_goal_including_closed(&snap, &goal).unwrap();
    assert_eq!(including_closed.targets, vec![11, 14]);
    assert_eq!(including_closed.prerequisites, scope.prerequisites);
    assert_eq!(
        scope
            .prerequisites
            .as_ref()
            .unwrap()
            .iter()
            .map(|p| p.issue)
            .collect::<Vec<_>>(),
        vec![12]
    );

    let mut inputs = PlanInputs::new("2026-09-27");
    inputs.scope = Some(scope);
    let (plan, _) = plan_with_states(&snap, &inputs).expect("scoped plan");
    assert_eq!(plan.batch, vec![12]);
    let plan_val = serde_json::to_value(&plan).expect("serialize scoped plan");
    validate_command_result("plan", &plan_val).expect("scoped plan matches command-results schema");
}

#[test]
fn goal_selectors_or_within_a_dimension_and_and_across_dimensions() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n";
    let mut bug = ready_issue(
        11,
        "Bug",
        &["area: app", "priority: p1", "spec: ready", "UI"],
        "src/a.ts",
    );
    bug.issue_type = Some("Bug".to_owned());
    let mut later = ready_issue(
        12,
        "Later",
        &["area: app", "priority: p2", "spec: ready"],
        "src/b.ts",
    );
    later.milestone = Some(IssueMilestone {
        title: "M2".to_owned(),
        state: IssueState::Open,
    });
    let urgent = ready_issue(
        13,
        "Urgent",
        &["area: app", "priority: p0", "spec: ready", "ui"],
        "src/c.ts",
    );
    let mut shipped = ready_issue(14, "Shipped", &["area: app", "UI"], "src/d.ts");
    shipped.milestone = Some(IssueMilestone {
        title: "M3".to_owned(),
        state: IssueState::Closed,
    });
    let mut snap = base_snapshot(cfg, vec![bug, later, urgent], vec![]);
    snap.goal_issues = Some(vec![GoalIssue {
        issue: shipped,
        state: IssueState::Closed,
        closing_pulls: None,
    }]);
    snap.issue_types = vec!["Task".to_owned(), "Bug".to_owned()];
    snap.labels = [
        "area: app",
        "priority: p0",
        "priority: p1",
        "priority: p2",
        "UI",
    ]
    .map(str::to_owned)
    .to_vec();
    snap.milestones = ["M1", "M2"]
        .iter()
        .enumerate()
        .map(|(i, title)| Milestone {
            number: i as u64 + 1,
            title: (*title).to_owned(),
            state: IssueState::Open,
        })
        .collect();

    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    for (selectors, expected) in [
        (
            GoalSelectors {
                issues: vec![12],
                ..Default::default()
            },
            Ok(vec![12]),
        ),
        (
            GoalSelectors {
                issues: vec![11, 13],
                ..Default::default()
            },
            Ok(vec![11, 13]),
        ),
        (
            GoalSelectors {
                priorities: s(&["P0", "p2"]),
                ..Default::default()
            },
            Ok(vec![12, 13]),
        ),
        (
            GoalSelectors {
                labels: s(&["ui"]),
                types: s(&["Task"]),
                ..Default::default()
            },
            Ok(vec![13]),
        ),
        (
            GoalSelectors {
                milestones: s(&["M1"]),
                issues: vec![11, 12],
                ..Default::default()
            },
            Ok(vec![11]),
        ),
        (
            GoalSelectors {
                milestones: s(&["M3"]),
                ..Default::default()
            },
            Ok(vec![]),
        ),
        (
            GoalSelectors {
                priorities: s(&["p9"]),
                ..Default::default()
            },
            Err(()),
        ),
        (
            GoalSelectors {
                issues: vec![0],
                ..Default::default()
            },
            Err(()),
        ),
        (
            GoalSelectors {
                milestones: s(&["M9"]),
                ..Default::default()
            },
            Err(()),
        ),
        (
            GoalSelectors {
                issues: vec![99],
                ..Default::default()
            },
            Err(()),
        ),
    ] {
        let resolved = goal_from_selectors(&selectors).and_then(|goal| {
            resolve_goal(&snap, &goal.expect("selectors given")).map(|scope| scope.targets)
        });
        assert_eq!(resolved.map_err(|_| ()), expected, "{selectors:?}");
    }
    assert_eq!(goal_from_selectors(&GoalSelectors::default()), Ok(None));

    let ui = goal_from_selectors(&GoalSelectors {
        labels: s(&["ui"]),
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    assert_eq!(resolve_goal(&snap, &ui).unwrap().targets, vec![11, 13]);
    assert_eq!(closed_goal_matches(&snap, &ui), Ok(vec![14]));

    let combined = goal_from_selectors(&GoalSelectors {
        labels: s(&["ui"]),
        exclude_labels: s(&["priority: p1"]),
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    assert_eq!(resolve_goal(&snap, &combined).unwrap().targets, vec![13]);

    let exclude_only = goal_from_selectors(&GoalSelectors {
        exclude_labels: s(&["ui", "UI"]),
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    assert!(
        !GoalSelectors {
            exclude_labels: s(&["ui"]),
            ..Default::default()
        }
        .is_empty()
    );
    assert_eq!(
        resolve_goal(&snap, &exclude_only).unwrap().targets,
        vec![12]
    );
}

#[test]
fn open_closure_remediation_and_its_blockers_keep_reviewed_goals_working() {
    let work = |number, label: &str, prefix: String, extra: &str| {
        let labels = ["area: app", "priority: p1", label];
        let mut issue = ready_issue(number, "Work", &labels, "");
        issue.body = format!("{prefix}\n\n{}", agent_body("src/work.rs", extra));
        issue.milestone = None;
        issue
    };
    let blocked = |number, carrier, [design, hold]: [u64; 2], label: &str| {
        let mut issue = work(number, label, closure_remediation_marker(carrier), "");
        let decision = format!(
            "Keep it focused.\n\n### Decision, 2026-09-27 (coordinator; D1): hold until #{hold}\nReason: order"
        );
        issue.body = issue.body.replace("Keep it focused.", &decision);
        issue.blocked_by = Vec::from([design, hold].map(|number| BlockerRef {
            number,
            state: IssueState::Open,
            repo: None,
        }));
        issue
    };
    let ready = |number, extra: &str| work(number, "spec: ready", String::new(), extra);
    let mut epic = ready(10, "");
    epic.issue_type = Some("Epic".to_owned());
    epic.sub_issues = vec![IssueRef {
        number: 11,
        state: IssueState::Closed,
    }];
    let open = vec![
        epic,
        blocked(20, 2, [24, 25], "spec: ready"),
        work(21, "spec: ready", closure_remediation_marker(10), ""),
        blocked(22, 3, [26, 27], "needs: human"),
        work(23, "spec: ready", closure_remediation_marker(99), ""),
        ready(24, "design: {for: 20}\n"),
        ready(25, ""),
        ready(26, "design: {for: 22}\n"),
        ready(27, ""),
    ];
    let closed = |(number, parent)| {
        let mut issue = ready_issue(number, "Shipped", &["area: app"], "src/done.rs");
        issue.parent = parent;
        let state = IssueState::Closed;
        GoalIssue {
            issue,
            state,
            closing_pulls: None,
        }
    };
    let without_human =
        |select: &str| format!(r#"{{"all":[{select},{{"not":{{"label":"needs: human"}}}}]}}"#);
    let milestone = without_human(r#"{"milestone":"M1"}"#);
    let issues = without_human(r#"{"any":[{"issue":2},{"issue":3}]}"#);
    let under = r#"{"under":10}"#.to_owned();
    let goal_work = [
        (20, "closure remediation for #2"),
        (24, "design for #20"),
        (25, "held by #20 until #25"),
    ];
    let epic_work = [(21, "closure remediation for #10")];
    let excluded = [(22, "excluded by goal")];
    for (policy, select, included, excluded) in [
        ("auto", &milestone, &goal_work[..], &excluded[..]),
        ("auto", &issues, &goal_work, &excluded),
        ("auto", &under, &epic_work, &[]),
        ("epic-only", &milestone, &[], &[]),
        ("epic-only", &issues, &[], &[]),
        ("epic-only", &under, &epic_work, &[]),
        ("epic-only", &without_human(&under), &epic_work, &[]),
        ("off", &milestone, &[], &[]),
        ("off", &issues, &[], &[]),
        ("off", &under, &[], &[]),
    ] {
        let config = format!(
            "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nlanes:\n  closure_loopback: {policy}\n"
        );
        let mut snap = base_snapshot(&config, open.clone(), vec![]);
        snap.goal_issues = Some([(2, None), (3, None), (11, Some(10))].map(closed).into());
        let select: serde_json::Value = serde_json::from_str(select).unwrap();
        let goal = validate_goal(&serde_json::json!({ "version": 1, "select": select })).unwrap();
        let goal = GoalInput { goal };
        let resolved = |snap: &Snapshot| {
            let mut inputs = PlanInputs::new("2026-09-27");
            inputs.scope = Some(resolve_goal(snap, &goal).unwrap());
            plan_snapshot(snap, &inputs).unwrap().goal.unwrap()
        };
        let progress = resolved(&snap);
        for (actual, expected) in [
            (&progress.prerequisites, included),
            (&progress.excluded, excluded),
        ] {
            let actual: Vec<_> = actual
                .iter()
                .map(|i| (i.issue, i.reason.as_str()))
                .collect();
            assert_eq!(actual, expected, "{policy} {select}");
        }
        let outcome = if included.is_empty() {
            GoalOutcome::Completed
        } else {
            GoalOutcome::Working
        };
        assert_eq!(progress.outcome, outcome, "{policy} {select}");
        snap.issues.retain(|issue| issue.number < 20);
        assert_eq!(
            resolved(&snap).outcome,
            GoalOutcome::Completed,
            "{policy} {select}"
        );
    }
}

#[test]
fn health_and_release_classification_fingerprints() {
    let policy = HealthPolicy {
        checks: vec![CheckEntry::Qualified {
            name: "check".to_owned(),
            app: "github-actions".to_owned(),
        }],
        strict: true,
        pr_only: vec!["Pair review".to_owned()],
        release: Some(ReleaseHealthPolicy {
            checks: CheckPolicy {
                checks: vec![CheckEntry::Qualified {
                    name: "release".to_owned(),
                    app: "github-actions".to_owned(),
                }],
                strict: true,
            },
            prerequisites: Some(CheckPolicy {
                checks: vec![CheckEntry::Qualified {
                    name: "check".to_owned(),
                    app: "github-actions".to_owned(),
                }],
                strict: true,
            }),
        }),
    };
    let check_policy = CheckPolicy {
        checks: policy.checks.clone(),
        strict: policy.strict,
    };

    let mk = |name: &str, state: &str, issuer: &str| WatchCheck {
        app_id: None,
        name: name.to_owned(),
        state: state.to_owned(),
        issuer: Some(issuer.to_owned()),
        run: Some(1),
        job: Some(2),
        url: Some("https://github.com/o/r/actions/runs/1?token=secret#frag".to_owned()),
    };
    let commit = |oid: &str, checks: Vec<WatchCheck>| WatchCommit {
        oid: oid.to_owned(),
        checks,
        pr: None,
    };

    assert_eq!(
        classify_commit(&commit("a", vec![]), &check_policy).status,
        CommitHealthStatus::None
    );
    assert_eq!(
        classify_commit(
            &commit("a", vec![mk("check", "QUEUED", "github-actions")]),
            &check_policy
        )
        .status,
        CommitHealthStatus::Pending
    );
    let unknown_app = CheckPolicy {
        checks: vec![CheckEntry::Qualified {
            name: "check".to_owned(),
            app: "unknown".to_owned(),
        }],
        strict: true,
    };
    let issuerless = WatchCheck {
        issuer: None,
        ..mk("check", "SUCCESS", "")
    };
    assert_eq!(
        classify_commit(&commit("a", vec![issuerless]), &unknown_app).status,
        CommitHealthStatus::None,
        "a check without an issuer matches no app entry"
    );
    let strict_two = CheckPolicy {
        checks: vec![
            CheckEntry::Name("check".to_owned()),
            CheckEntry::Name("e2e".to_owned()),
        ],
        strict: true,
    };
    assert_eq!(
        classify_commit(
            &commit("a", vec![mk("check", "SUCCESS", "github-actions")]),
            &strict_two
        )
        .status,
        CommitHealthStatus::Missing
    );
    let infra = classify_commit(
        &commit("a", vec![mk("check", "STARTUP_FAILURE", "github-actions")]),
        &check_policy,
    );
    assert_eq!(infra.status, CommitHealthStatus::Failed);
    assert_eq!(infra.kind, HealthFailureKind::Infrastructure);

    let red = commit("aaaaaaa", vec![mk("check", "FAILURE", "github-actions")]);
    let red_cls = classify_commit(&red, &check_policy);
    assert_eq!(red_cls.status, CommitHealthStatus::Failed);
    assert_eq!(red_cls.kind, HealthFailureKind::Source);

    let inc1 = build_incident("o/r", &red, &red_cls);
    let inc2 = build_incident("O/R", &red, &red_cls);
    assert!(inc1.fingerprint.starts_with("sha256:"));
    assert_eq!(inc1.fingerprint.len(), 7 + 64);
    assert_eq!(inc1.fingerprint, inc2.fingerprint);
    assert_eq!(
        inc1.checks[0].url.as_deref(),
        Some("https://github.com/o/r/actions/runs/1")
    );

    let rel_fail = commit(
        "bbbbbbb",
        vec![
            mk("check", "SUCCESS", "github-actions"),
            mk("release", "FAILURE", "github-actions"),
        ],
    );
    let rel_cls = classify_release(&rel_fail, &policy);
    assert_eq!(rel_cls.status, CommitHealthStatus::Failed);
    assert_eq!(rel_cls.kind, HealthFailureKind::Release);

    let health = main_health("o/r", std::slice::from_ref(&rel_fail), &policy);
    assert_eq!(
        health.last_completed.as_ref().unwrap().status,
        CompletedHealthStatus::Passed
    );
    let active = main_incidents(&health);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].kind, HealthFailureKind::Release);

    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nrelease:\n  checks: [release]\n";
    let parsed_cfg = parse_config(cfg).expect("valid config");
    let derived_policy = health_policy(&parsed_cfg, None);
    assert!(derived_policy.release.is_some());
}

#[test]
fn only_open_p0_bugs_stop_admission_while_default_branch_failures_stay_advisory() {
    let cfg = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nrelease:\n  checks: [release]\n";
    let mk = |name: &str, state: &str| WatchCheck {
        app_id: None,
        name: name.to_owned(),
        state: state.to_owned(),
        issuer: None,
        run: None,
        job: None,
        url: None,
    };
    let policy = health_policy(&parse_config(cfg).unwrap(), None);

    for (check, release) in [
        ("SUCCESS", "SUCCESS"),
        ("FAILURE", "SKIPPED"),
        ("CANCELLED", "SKIPPED"),
        ("STARTUP_FAILURE", "SKIPPED"),
        ("SUCCESS", "FAILURE"),
    ] {
        let commit = WatchCommit {
            oid: "b".repeat(40),
            checks: vec![mk("check", check), mk("release", release)],
            pr: None,
        };
        let health = main_health("o/r", std::slice::from_ref(&commit), &policy);
        let incidents = main_incidents(&health);
        let failing = [check, release]
            .iter()
            .any(|s| !matches!(*s, "SUCCESS" | "SKIPPED"));
        assert_eq!(incidents.len(), usize::from(failing), "{check}/{release}");
        let marker = incidents.first().map_or_else(String::new, |incident| {
            format!(
                "<!-- foreman-incident: key=sha256:{} fingerprint={} -->",
                "a".repeat(64),
                incident.fingerprint
            )
        });

        for (bug_labels, stopped) in [
            (vec!["area: app", "priority: p0", "spec: ready"], true),
            (
                vec!["area: app", "priority: p0", "spec: ready", "foreman: hold"],
                false,
            ),
        ] {
            let case = format!("{check}/{release}, stopped {stopped}");
            let labels = ["area: app", "priority: p1", "spec: ready"];
            let ordinary = ready_issue(10, "Ordinary", &labels, "src/ordinary.rs");
            let mut draft = ready_issue(11, "Draft", &labels, "src/draft.rs");
            draft.labels[2] = "spec: draft".to_owned();
            let mut bug = ready_issue(20, "Defect", &bug_labels, "src/defect.rs");
            bug.issue_type = Some("Bug".to_owned());
            bug.body.push_str(&format!("\n{marker}\n"));
            bug.blocked_by.push(BlockerRef {
                number: 21,
                state: IssueState::Open,
                repo: None,
            });
            bug.blockers_complete = Some(true);
            let blocker = ready_issue(21, "Blocker", &labels, "src/blocker.rs");
            let mut snap = base_snapshot(cfg, vec![ordinary, draft, bug, blocker], vec![]);
            snap.repo = "o/r".to_owned();
            snap.main_commits = Some(vec![MainCommit {
                oid: commit.oid.clone(),
                checks: commit
                    .checks
                    .iter()
                    .map(|c| SnapshotCheck {
                        name: c.name.clone(),
                        state: c.state.clone(),
                        ..SnapshotCheck::default()
                    })
                    .collect(),
            }]);

            let goal = goal_from_selectors(&GoalSelectors {
                issues: vec![10, 11],
                ..Default::default()
            })
            .unwrap()
            .unwrap();
            let scope = resolve_goal(&snap, &goal).unwrap();
            assert_eq!(scope.recovery, None, "{case}");
            let mut scoped = PlanInputs::new("2026-09-27");
            scoped.scope = Some(scope);

            for inputs in [PlanInputs::new("2026-09-27"), scoped] {
                let in_goal = inputs.scope.is_some();
                let plan = plan_with_states(&snap, &inputs).unwrap().0;
                assert_eq!(plan.recovery.stopped, stopped, "{case}");
                let stops: Vec<u64> = plan.recovery.stops.iter().map(|i| i.number).collect();
                let expected_stops: &[u64] = if stopped { &[20] } else { &[] };
                assert_eq!(stops, expected_stops, "{case}");
                assert!(plan.recovery.incidents.is_empty(), "{case}");
                assert!(plan.recovery.associated, "{case}");
                assert_eq!(plan.refinement.candidates, [11], "{case}");
                let expected: &[u64] = match (stopped, in_goal) {
                    (true, true) => &[],
                    (true, false) => &[21],
                    (false, true) => &[10],
                    (false, false) => &[21, 10],
                };
                assert_eq!(plan.batch, expected, "{case}");
                let held = plan.ready.iter().find(|item| item.number == 10).unwrap();
                assert_eq!(held.admitted, !stopped, "{case}");
                assert_eq!(held.reasons.is_empty(), !stopped, "{case}");
                let numbers = |items: &[ScopeInclusion]| -> Vec<u64> {
                    items.iter().map(|item| item.issue).collect()
                };
                let recovery: &[u64] = if stopped { &[20, 21] } else { &[] };
                assert_eq!(numbers(&plan.recovery.eligible), recovery, "{case}");
                assert_eq!(
                    plan.recovery.outside_goal.as_deref().map(numbers),
                    in_goal.then(|| recovery.to_vec()),
                    "{case}"
                );
                validate_command_result("plan", &serde_json::to_value(&plan).unwrap()).unwrap();
            }
        }
    }
}

fn attention_config() -> ForemanConfig {
    parse_config(
        r#"contract: 2
areas: [app]
merge:
  required_checks: [check, Pair review]
lanes:
  review_round_alert: 2
  disarmed_alert_minutes: 5
  review_stalled_minutes: 30
control_issue: 1
"#,
    )
    .expect("valid attention config")
}

fn base_pull(number: u64) -> WatchPull {
    WatchPull {
        number,
        head_ref_name: "feat/4-work".to_owned(),
        head_oid: "h9".to_owned(),
        created_at: ts("2026-09-28T11:00:00Z"),
        merged_at: None,
        closing_issues: vec![4],
        auto_merge: true,
        disabled_at: None,
        review_rounds: 0,
        head_checks: vec![
            WatchCheck {
                app_id: None,
                name: "check".to_owned(),
                state: "SUCCESS".to_owned(),
                issuer: Some("github-actions".to_owned()),
                run: None,
                job: None,
                url: None,
            },
            WatchCheck {
                app_id: None,
                name: "Pair review".to_owned(),
                state: "SUCCESS".to_owned(),
                issuer: Some("pair-bot".to_owned()),
                run: None,
                job: None,
                url: None,
            },
        ],
        changes_requested: false,
        changes_requested_at: None,
        merge_state_status: Some("CLEAN".to_owned()),
        mergeable_local: MergeableLocal::Clean,
    }
}

#[test]
fn pr_attention_evaluates_all_reasons() {
    let cfg = attention_config();
    let now = ts("2026-09-28T12:00:00Z");

    let mut p_disarmed = base_pull(9);
    p_disarmed.auto_merge = false;
    p_disarmed.disabled_at = Some(ts("2026-09-28T11:45:00Z"));
    let input = AttentionInput {
        open_pulls: vec![p_disarmed.clone()],
        lanes: vec![LaneView {
            issue: 4,
            state: LaneViewState::Running,
        }],
        ..Default::default()
    };
    let recs = evaluate_pr_attention(&input, &cfg, now);
    let reasons: Vec<PrAttentionReason> = recs.iter().map(|r| r.reason()).collect();
    assert_eq!(
        reasons,
        vec![
            PrAttentionReason::Disarmed,
            PrAttentionReason::CleanDisarmed
        ]
    );
    assert_eq!(
        attention_fingerprint(&recs[0], &input),
        "9:disarmed:2026-09-28T11:45:00Z:true"
    );
    assert_eq!(
        attention_fingerprint(&recs[1], &input),
        "9:clean-disarmed:h9#4.0"
    );

    let suppressed_input = AttentionInput {
        late_conflict_disarms: vec![LateConflictDisarm {
            pr: 9,
            head: "h9".to_owned(),
            held: false,
        }],
        ..input.clone()
    };
    assert!(evaluate_pr_attention(&suppressed_input, &cfg, now).is_empty());

    let mut p_rounds = base_pull(10);
    p_rounds.review_rounds = 3;
    let recs = evaluate_pr_attention(
        &AttentionInput {
            open_pulls: vec![p_rounds],
            ..Default::default()
        },
        &cfg,
        now,
    );
    assert_eq!(recs.len(), 1);
    assert_eq!(
        recs[0].detail,
        PrAttentionDetail::ReviewRoundsExceeded {
            rounds: 3,
            limit: 2
        }
    );

    let mut p_stalled = base_pull(11);
    p_stalled.changes_requested = true;
    p_stalled.changes_requested_at = Some(ts("2026-09-28T11:30:00Z"));
    let stalled_in = AttentionInput {
        open_pulls: vec![p_stalled],
        lanes: vec![LaneView {
            issue: 4,
            state: LaneViewState::Running,
        }],
        ..Default::default()
    };
    let recs = evaluate_pr_attention(&stalled_in, &cfg, now);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].reason(), PrAttentionReason::ReviewStalled);
    assert_eq!(
        attention_fingerprint(&recs[0], &stalled_in),
        "11:review-stalled:h9@2026-09-28T11:30:00Z"
    );

    let mut p_blocked = base_pull(12);
    p_blocked.head_checks = vec![WatchCheck {
        app_id: None,
        name: "check".to_owned(),
        state: "FAILURE".to_owned(),
        issuer: Some("github-actions".to_owned()),
        run: None,
        job: None,
        url: None,
    }];
    let blocked_in = AttentionInput {
        open_pulls: vec![p_blocked],
        lanes: vec![LaneView {
            issue: 4,
            state: LaneViewState::Exited {
                exited_at: Some(ts("2026-09-28T11:50:00Z")),
                attempts: Some(1),
            },
        }],
        ..Default::default()
    };
    let recs = evaluate_pr_attention(&blocked_in, &cfg, now);
    let reasons: Vec<PrAttentionReason> = recs.iter().map(|r| r.reason()).collect();
    assert_eq!(
        reasons,
        vec![
            PrAttentionReason::ReviewBlocked,
            PrAttentionReason::RequiredCheckMissing
        ]
    );
    assert_eq!(
        recs[1].detail,
        PrAttentionDetail::RequiredCheckMissing {
            missing: vec!["Pair review".to_owned()],
            exited_issues: vec![4],
        }
    );

    let terminated = AttentionInput {
        lanes: vec![LaneView {
            issue: 4,
            state: LaneViewState::Terminated { attempts: Some(1) },
        }],
        ..blocked_in
    };
    assert_eq!(
        attention_owner(&terminated.open_pulls[0], &terminated.lanes).lane,
        OwnerLaneState::Exited
    );
    assert!(evaluate_pr_attention(&terminated, &cfg, now).is_empty());

    let mut p_parked_conflict = base_pull(13);
    p_parked_conflict.auto_merge = true;
    p_parked_conflict.merge_state_status = Some("CLEAN".to_owned());
    p_parked_conflict.mergeable_local = MergeableLocal::Conflicting;
    let parked_in = AttentionInput {
        open_pulls: vec![p_parked_conflict],
        lanes: vec![LaneView::from_protocol_state(
            4,
            LaneState::ParkedArmed,
            Some(ts("2026-09-28T11:50:00Z")),
            Some(1),
        )],
        ..Default::default()
    };
    let recs = evaluate_pr_attention(&parked_in, &cfg, now);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].reason(), PrAttentionReason::Conflicting);
    assert_eq!(recs[0].owner.lane, OwnerLaneState::ParkedArmed);
    assert_eq!(
        recs[0].detail,
        PrAttentionDetail::Conflicting {
            mergeable_local: MergeableLocal::Conflicting,
            merge_state_status: Some("CLEAN".to_owned()),
        }
    );
    assert_eq!(
        attention_fingerprint(&recs[0], &parked_in),
        "13:conflicting:h9"
    );

    for gh_status in ["DIRTY", "CONFLICTING"] {
        let mut p_active_conflict = base_pull(14);
        p_active_conflict.mergeable_local = MergeableLocal::Unknown;
        p_active_conflict.merge_state_status = Some(gh_status.to_owned());
        let active_in = AttentionInput {
            open_pulls: vec![p_active_conflict],
            lanes: vec![LaneView::from_protocol_state(
                4,
                LaneState::Running,
                None,
                None,
            )],
            ..Default::default()
        };
        let recs = evaluate_pr_attention(&active_in, &cfg, now);
        assert_eq!(recs.len(), 1, "gh_status={gh_status}");
        assert_eq!(recs[0].reason(), PrAttentionReason::Conflicting);
        assert_eq!(recs[0].owner.lane, OwnerLaneState::Running);
    }

    let mut gates = HashMap::new();
    gates.insert(4, vec!["needs: approval".to_owned()]);
    let gated_in = AttentionInput { gates, ..input };
    let gated_recs = evaluate_pr_attention(&gated_in, &cfg, now);
    assert_eq!(
        gated_recs.iter().map(|r| r.reason()).collect::<Vec<_>>(),
        vec![PrAttentionReason::Disarmed]
    );
}

#[test]
fn next_attention_change_is_the_threshold_of_each_time_based_reason() {
    let cfg = attention_config();
    let since = ts("2026-09-28T11:00:00Z");
    let lane = |state| {
        vec![LaneView::from_protocol_state(
            4,
            state,
            Some(since),
            Some(1),
        )]
    };
    let input = |pull: WatchPull, lanes: Vec<LaneView>| AttentionInput {
        open_pulls: vec![pull],
        lanes,
        ..Default::default()
    };
    let disarmed = WatchPull {
        auto_merge: false,
        merge_state_status: None,
        ..base_pull(1)
    };
    let clean = WatchPull {
        auto_merge: false,
        created_at: since - TimeDelta::hours(1),
        disabled_at: Some(since),
        ..base_pull(2)
    };
    let stalled = WatchPull {
        changes_requested: true,
        changes_requested_at: Some(since),
        ..base_pull(3)
    };
    let unchecked = WatchPull {
        head_checks: Vec::new(),
        ..base_pull(4)
    };
    let clean = input(clean, lane(LaneState::Exited));
    let mut patient = cfg.clone();
    patient.lanes.disarmed_alert_minutes = 600;
    let mut never = cfg.clone();
    never.lanes.disarmed_alert_minutes = u64::MAX;

    for (reason, input, config, minutes) in [
        (
            PrAttentionReason::Disarmed,
            input(disarmed.clone(), Vec::new()),
            &cfg,
            5,
        ),
        (PrAttentionReason::CleanDisarmed, clean.clone(), &patient, 5),
        (
            PrAttentionReason::ReviewStalled,
            input(stalled.clone(), lane(LaneState::Running)),
            &cfg,
            30,
        ),
        (
            PrAttentionReason::RequiredCheckMissing,
            input(unchecked, lane(LaneState::ParkedArmed)),
            &cfg,
            5,
        ),
    ] {
        let reported = |now| {
            let records = evaluate_pr_attention(&input, config, now);
            records.iter().any(|record| record.reason() == reason)
        };
        let due = since + TimeDelta::minutes(minutes);
        let just_before = due - TimeDelta::seconds(1);
        for now in [since, just_before] {
            assert_eq!(
                next_attention_change(&input, config, now),
                Some(due),
                "{reason:?}"
            );
        }
        assert!(!reported(just_before) && reported(due), "{reason:?}");
        assert_ne!(
            next_attention_change(&input, config, due),
            Some(due),
            "{reason:?}"
        );
    }

    let gated = AttentionInput {
        gates: HashMap::from([(4, vec!["needs: approval".to_owned()])]),
        ..clean
    };
    let alert_only = since + TimeDelta::minutes(600);
    assert_eq!(
        next_attention_change(&gated, &patient, since),
        Some(alert_only)
    );
    for (case, input, config) in [
        ("armed", input(base_pull(5), lane(LaneState::Running)), &cfg),
        ("no running lane", input(stalled, Vec::new()), &cfg),
        ("unreachable limit", input(disarmed, Vec::new()), &never),
    ] {
        assert_eq!(next_attention_change(&input, config, since), None, "{case}");
    }
}
