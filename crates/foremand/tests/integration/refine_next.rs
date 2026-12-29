use std::sync::Arc;

use foreman_protocol::{IssueRelationKind, RefineNextResult};
use foreman_store::test_support::{make_issue, make_pull, make_repo};
use foreman_store::{
    IssueRecord, IssueRelation, PullRecord, RepoRecord, SchemaProfile, Store, StoreConfig,
};
use foreman_test_support::AtomicClock;
use foremand::refine::handle_refine_next;
use foremand::test_support::{MockTrackerClient, seed_repo_catalog, test_daemon_config};
use foremand::{DaemonCore, InMemoryBrokerClient, RelationCompleteness, SidecarEndpoints};
use serde_json::{Value, json};
use tempfile::TempDir;

const REPO: &str = "acme/app";
const NOW: i64 = 1_797_166_800;

fn record(number: u64, rank: usize, kind: &str, path: &str) -> IssueRecord {
    let head = "a".repeat(40);
    let lane = format!(
        "\n## Foreman\n```yaml\nlane:\n  base: {head}\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [{path}]\n```\n"
    );
    let (goal, foreman) = match kind.split_once(':') {
        Some(("design", product)) => (
            "Design it.".into(),
            format!("\n## Foreman\n```yaml\ndesign:\n  for: {product}\n```\n"),
        ),
        _ if kind == "mentions" => (format!("Change `{path}`."), String::new()),
        _ => ("Ship it.".into(), lane),
    };
    let ready = matches!(kind, "running" | "ready");
    let spec = if ready { "spec: ready" } else { "spec: draft" };
    IssueRecord {
        body: format!(
            "## Goal\n{goal}\n\n## Done when\n- [ ] It works.\n\n## Out of scope\nNone.\n\n## Choices made\n- Direct.\n{foreman}"
        ),
        issue_type: Some("Feature".into()),
        labels: vec![
            "area: core".into(),
            format!("priority: p{rank}"),
            spec.into(),
        ],
        milestone: Some("v1".into()),
        updated_at: NOW,
        ..make_issue(REPO, number, "open")
    }
}

/// Seeds `work`, in priority order, as `<issue> <running|ready|draft|mentions|ahead:N> <path>` or
/// `<issue> design:<product>`. `lanes` is `max_parallel` and `refine_ahead`.
async fn seeded_core(
    dir: &TempDir,
    (max_parallel, refine_ahead): (usize, usize),
    work: &str,
) -> Arc<DaemonCore> {
    let config = format!(
        "contract: 2\ncontrol_issue: 1\nareas: [core]\nmerge:\n  required_checks: [check]\ndesign:\n  skill: visual-design\nlanes:\n  max_parallel: {max_parallel}\n  refine_ahead: {refine_ahead}\nhotspots: ['hot/**']\n"
    );
    let daemon = test_daemon_config(dir.path(), None);
    let store = Store::open_with_config(
        &daemon.db_path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
    )
    .unwrap();
    let core = DaemonCore::new(
        daemon,
        store,
        Arc::new(InMemoryBrokerClient::new()),
        Arc::new(AtomicClock::new(NOW)),
        SidecarEndpoints::default(),
    )
    .unwrap()
    .with_tracker_write(Arc::new(MockTrackerClient::new(500)));
    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some("a".repeat(40)),
            config_yaml: Some(config.clone()),
            ..make_repo(REPO)
        })
        .await
        .unwrap();
    seed_repo_catalog(&core, REPO, "main", Some(&config));
    core.set_relation_completeness(REPO, RelationCompleteness::complete());
    core.store
        .upsert_issue(make_issue(REPO, 1, "open"))
        .await
        .unwrap();
    for (rank, item) in work.split(", ").enumerate() {
        let mut words = item.split(' ');
        let number: u64 = words.next().unwrap().parse().unwrap();
        let kind = words.next().unwrap();
        let issue = record(number, rank.min(3), kind, words.next().unwrap_or_default());
        core.store.upsert_issue(issue).await.unwrap();
        if kind == "running" {
            let pull = PullRecord {
                closing_issues: vec![number],
                auto_merge: true,
                ..make_pull(REPO, number + 100, "b", "a")
            };
            core.store.upsert_pull(pull).await.unwrap();
        } else if let Some(blocker) = kind.strip_prefix("ahead:") {
            let relation = IssueRelation {
                parent_or_blocked: number,
                child_or_blocker: blocker.parse().unwrap(),
                kind: IssueRelationKind::BlockedBy,
            };
            core.store
                .upsert_issue_relation(REPO, relation)
                .await
                .unwrap();
        }
    }
    Arc::new(core)
}

async fn refine_next(core: &Arc<DaemonCore>, wake: &Value) -> RefineNextResult {
    let mut params = wake.clone();
    params["repo"] = json!(REPO);
    handle_refine_next(core, serde_json::from_value(params).unwrap())
        .await
        .unwrap()
}

/// Name, lanes, work, wake state, and the selected issues or the reason for selecting none.
type Case = (
    &'static str,
    (usize, usize),
    &'static str,
    Value,
    Result<&'static [u64], &'static str>,
);

#[tokio::test]
async fn next_respects_live_capacity_and_active_footprints() {
    const NO_CAPACITY: &str = "no refinement capacity";
    let cases: &[Case] = &[
        (
            "full capacity still returns an adoption repair, and only that",
            (1, 0),
            "10 running src/a.rs, 20 draft src/b.rs, 30 design:20",
            json!({}),
            Ok(&[30]),
        ),
        (
            "full capacity returns no ordinary draft",
            (1, 0),
            "10 running src/a.rs, 20 draft src/b.rs",
            json!({}),
            Err(NO_CAPACITY),
        ),
        (
            "a slot taken after the wake started lowers its budget",
            (2, 0),
            "10 running src/a.rs, 20 draft src/b.rs, 21 draft src/c.rs",
            json!({"count": 2}),
            Ok(&[20]),
        ),
        (
            "the wake budget holds when more slots open",
            (3, 0),
            "20 draft src/b.rs, 21 draft src/c.rs",
            json!({"count": 1}),
            Ok(&[20]),
        ),
        (
            "written and in-progress issues reserve capacity",
            (3, 0),
            "20 draft src/a.rs, 21 draft src/b.rs, 22 draft src/c.rs, 23 draft src/d.rs",
            json!({"count": 3, "tried": [20], "written": [20], "in_progress": [21]}),
            Ok(&[22]),
        ),
        (
            "a written issue in the batch is reserved once",
            (3, 0),
            "20 ready src/a.rs, 21 draft src/b.rs, 22 draft src/c.rs",
            json!({"count": 3, "tried": [20], "written": [20], "in_progress": [21]}),
            Ok(&[22]),
        ),
        (
            "delayed issues do not shrink the refine-ahead budget",
            (2, 1),
            "10 running src/a.rs, 20 draft src/a.rs, 21 draft src/a.rs, 30 ahead:10 src/b.rs",
            json!({}),
            Ok(&[30]),
        ),
        (
            "a refine-ahead issue that conflicts with running work waits",
            (2, 1),
            "10 running src/a.rs, 30 ahead:10 src/a.rs, 31 ahead:10 src/b.rs",
            json!({}),
            Ok(&[31]),
        ),
        (
            "a refine-ahead issue needs an armed blocker",
            (3, 1),
            "10 ready src/a.rs, 30 ahead:10 src/b.rs",
            json!({}),
            Err("no untried candidate"),
        ),
        (
            "the admitted batch and picked candidates exclude their conflicts",
            (5, 0),
            "10 ready src/a.rs, 20 draft src/a.rs, 21 draft hot/one.rs, 22 draft hot/two.rs, 23 draft src/b.rs",
            json!({}),
            Ok(&[21, 23]),
        ),
        (
            "written and in-progress lanes exclude their conflicts",
            (5, 0),
            "20 draft src/a.rs, 21 draft src/b.rs, 22 draft src/a.rs, 23 draft src/b.rs, 24 draft src/c.rs",
            json!({"count": 5, "tried": [20], "written": [20], "in_progress": [21]}),
            Ok(&[24]),
        ),
        (
            "mentioned paths only order the candidates",
            (5, 0),
            "20 draft src/a.rs, 21 mentions src/a.rs, 22 mentions src/b.rs",
            json!({"count": 5, "in_progress": [20]}),
            Ok(&[22, 21]),
        ),
        (
            "a lone candidate with a mentioned overlap stays eligible",
            (5, 0),
            "20 draft src/a.rs, 21 mentions src/a.rs",
            json!({"count": 5, "in_progress": [20]}),
            Ok(&[21]),
        ),
        (
            "an in-progress conflict frees the refine-ahead slot for the next in rank",
            (2, 1),
            "10 running src/a.rs, 20 draft src/b.rs, 30 ahead:10 src/b.rs, 31 ahead:10 src/c.rs",
            json!({"count": 2, "in_progress": [20]}),
            Ok(&[31]),
        ),
        (
            "a written conflict frees the refine-ahead slot for the next in rank",
            (3, 1),
            "10 running src/a.rs, 20 draft src/b.rs, 21 draft src/d.rs, 30 ahead:10 src/b.rs, 31 ahead:10 src/c.rs",
            json!({"count": 3, "tried": [20], "written": [20], "in_progress": [21]}),
            Ok(&[31]),
        ),
        (
            "a tried refine-ahead issue frees its slot",
            (2, 1),
            "10 running src/a.rs, 30 ahead:10 src/b.rs, 31 ahead:10 src/c.rs",
            json!({"count": 2, "tried": [30]}),
            Ok(&[31]),
        ),
        (
            "an in-progress refine-ahead issue uses the budget",
            (4, 1),
            "10 running src/a.rs, 30 ahead:10 src/b.rs, 31 ahead:10 src/c.rs",
            json!({"count": 4, "in_progress": [30]}),
            Err("drafts in progress"),
        ),
        (
            "refine-ahead picks stay within their budget and after ordinary drafts",
            (4, 1),
            "10 running src/a.rs, 30 ahead:10 src/b.rs, 31 ahead:10 src/c.rs, 20 mentions src/a.rs",
            json!({}),
            Ok(&[20, 30]),
        ),
        (
            "an in-progress issue in the batch is reserved once",
            (3, 0),
            "20 ready src/a.rs, 21 draft src/b.rs, 22 draft src/c.rs",
            json!({"count": 3, "in_progress": [20]}),
            Ok(&[21, 22]),
        ),
        (
            "a stale count returns one adoption repair at zero capacity",
            (1, 0),
            "10 running src/a.rs, 20 draft src/b.rs, 30 design:20, 21 draft src/c.rs, 31 design:21",
            json!({"count": 3}),
            Ok(&[30]),
        ),
        (
            "a caller limit of zero also holds back the repair",
            (1, 0),
            "10 running src/a.rs, 20 draft src/b.rs, 30 design:20, 21 draft src/c.rs, 31 design:21",
            json!({"count": 3, "limit": 0}),
            Err(NO_CAPACITY),
        ),
        (
            "busy, no live capacity",
            (1, 0),
            "20 draft src/a.rs, 21 draft src/b.rs, 30 design:21",
            json!({"count": 2, "in_progress": [20]}),
            Err("drafts in progress"),
        ),
        (
            "busy, no wake budget",
            (5, 0),
            "20 draft src/a.rs, 21 draft src/b.rs, 22 draft src/c.rs, 30 design:22",
            json!({"count": 2, "tried": [20], "written": [20], "in_progress": [21]}),
            Err("drafts in progress"),
        ),
    ];
    for (name, lanes, work, wake, expected) in cases {
        let dir = TempDir::new().unwrap();
        let core = seeded_core(&dir, *lanes, work).await;
        let result = refine_next(&core, wake).await;
        let next: Vec<u64> = result.next.iter().map(|entry| entry.issue).collect();
        let actual = result.reason.as_deref().map_or(Ok(next.as_slice()), Err);
        assert_eq!(actual, *expected, "{name}: {result:?}");
        assert!(next.iter().all(|n| result.candidates.contains(n)), "{name}");
    }
}

#[tokio::test]
async fn pausing_the_repository_stops_a_wake_between_selections() {
    let dir = TempDir::new().unwrap();
    let core = seeded_core(&dir, (3, 0), "20 draft src/a.rs, 21 draft src/b.rs").await;
    let wake = json!({"count": 3, "in_progress": [20]});
    assert_eq!(refine_next(&core, &wake).await.next[0].issue, 21);

    let mut control = make_issue(REPO, 1, "open");
    control.labels = vec!["foreman: paused".into()];
    core.store.upsert_issue(control).await.unwrap();
    let paused = refine_next(&core, &wake).await;
    assert!(paused.next.is_empty(), "{paused:?}");
    assert_eq!(paused.reason.as_deref(), Some("paused"));
}
