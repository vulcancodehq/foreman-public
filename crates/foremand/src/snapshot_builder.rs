//! Pure conversion from SQLite WAL records into `foreman-contract` [`Snapshot`],
//! deterministic [`Plan`], and [`PrAttention`] evaluations.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use foreman_contract::config::{ForemanConfig, parse_config};
pub use foreman_contract::extract_closing_issues;
use foreman_contract::goal::{GoalInput, resolve_goal_with_config, validate_goal};
use foreman_contract::health::WatchCheck;
use foreman_contract::planner::state::{DerivedState, lane_spec, next_date_gate};
use foreman_contract::planner::{AttemptBudget, Plan, PlanInputs, PlanLoad, plan_with_config};
use foreman_contract::pr_attention::{
    AttentionInput, LaneView, LateConflictDisarm, PrAttention, WatchPull, evaluate_pr_attention,
    next_attention_change,
};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::snapshot::{
    BaseComparison, BlockerRef, ComparisonStatus, GoalIssue, Issue, IssueMilestone, IssueRef,
    IssueState, MainCommit, PullRequest, RepoSettings, Snapshot, SnapshotCheck,
};
use foreman_contract::vocab::SNAPSHOT_FORMAT_VERSION;
use foreman_protocol::{IssueRelationKind, LaneState, MergeableLocal};
pub use foreman_store::normalize_check_state;

/// Normalizes a check run's `(status, conclusion)` into a snapshot check state. Non-completed runs
/// are pending and ignore `conclusion`; completed runs without a conclusion fail closed as pending.
pub(crate) fn normalize_check_run_state(status: Option<&str>, conclusion: Option<&str>) -> String {
    fn non_empty(opt: Option<&str>) -> Option<&str> {
        opt.filter(|s| !s.trim().is_empty())
    }
    let completed = status.is_some_and(|s| s.eq_ignore_ascii_case("completed"));
    if !completed {
        return "PENDING".to_owned();
    }
    let raw = non_empty(conclusion)
        .or_else(|| non_empty(status))
        .unwrap_or("pending");
    normalize_check_state(raw)
}

use foreman_store::{
    IssueRecord, IssueRelation, LaneRecord, LateConflictDisarmPhase, LateConflictDisarmRecord,
    PullRecord, RepoRecord,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{CheckRun, RepoCatalog};
use crate::harness::had_no_login;
use crate::ingress::DeltaCheckRun;
use crate::scheduler::is_coding_lane_state;
use crate::sidecar::PrAttentionTimestamp;

/// Per-repository native GitHub issue relation hydration completeness (defaults to `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelationCompleteness {
    pub sub_issues_complete: bool,
    pub blocked_by_complete: bool,
}

impl RelationCompleteness {
    pub const fn complete() -> Self {
        Self {
            sub_issues_complete: true,
            blocked_by_complete: true,
        }
    }

    pub const fn is_fully_complete(self) -> bool {
        self.sub_issues_complete && self.blocked_by_complete
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewDispositionSummary {
    pub has_active_changes_requested: bool,
    pub latest_changes_requested_at: Option<i64>,
    pub changes_requested_rounds: u64,
}

/// Evaluates active review disposition per reviewer from `pulls.reviews_json`, ignoring
/// `"commented"` and `"pending"` entries and respecting `submitted_at` ordering.
pub fn summarize_reviews(reviews_json: &str) -> ReviewDispositionSummary {
    let entries: Vec<StoredReview> = if reviews_json.trim().is_empty() {
        Vec::new()
    } else {
        match serde_json::from_str(reviews_json) {
            Ok(v) => v,
            Err(err) => {
                warn!(error = %err, "failed to deserialize pulls.reviews_json");
                Vec::new()
            }
        }
    };
    let requests = entries.iter().filter(|entry| requests_changes(entry));
    let active = active_change_request(&entries);
    ReviewDispositionSummary {
        has_active_changes_requested: active.is_some(),
        latest_changes_requested_at: active.and_then(|review| review.submitted_at),
        changes_requested_rounds: requests.count() as u64,
    }
}

fn requests_changes(review: &StoredReview) -> bool {
    let state = review.state.trim();
    state.eq_ignore_ascii_case("changes_requested")
}

/// The latest review that still requests changes, once each reviewer's later reviews replace their
/// earlier ones.
pub(crate) fn active_change_request(entries: &[StoredReview]) -> Option<&StoredReview> {
    let mut latest: HashMap<String, (Option<i64>, usize)> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        let state = entry.state.trim().to_ascii_lowercase();
        if matches!(state.as_str(), "commented" | "pending") {
            continue;
        }
        let key = match (
            entry
                .author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            entry.id,
        ) {
            (Some(a), _) => format!("author:{}", a.to_ascii_lowercase()),
            (None, Some(id)) => format!("id:{id}"),
            (None, None) => format!("anon:{idx}"),
        };
        let position = (entry.submitted_at, idx);
        let newest = latest.entry(key).or_insert(position);
        *newest = position.max(*newest);
    }
    let (_, index) = latest
        .into_values()
        .filter(|&(_, index)| requests_changes(&entries[index]))
        .max()?;
    entries.get(index)
}

/// Returns deduplicated check names in `checks_json` whose normalized state indicates failure.
/// `Pair review` counts only as reported by the reviewer App.
pub fn extract_failed_check_names(checks_json: &str, reviewer_app_id: Option<u64>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let checks = parse_pull_checks(checks_json);
    for (name, state) in trusted_states(&checks, reviewer_app_id) {
        let failed = matches!(
            state,
            "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "ERROR" | "CANCELLED"
        );
        if failed && seen.insert(name) {
            out.push(name.to_owned());
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct ComputedRepoPlan {
    pub plan: Plan,
    pub has_invalid: bool,
    pub pr_attention: Vec<PrAttention>,
    /// When the plan or an alert next changes with no new data.
    pub next_timed_change: Option<DateTime<Utc>>,
    /// An issue's lane base has no comparison, so a stale issue may count as ready.
    pub freshness_unavailable: bool,
    pub relation_completeness: RelationCompleteness,
}

/// Converts persisted SQLite records into a contract-conformant [`Snapshot`].
pub fn build_snapshot(input: SnapshotInput<'_>) -> Snapshot {
    let config = input
        .repo
        .config_yaml
        .as_deref()
        .and_then(|yaml| parse_config(yaml).ok());
    build_snapshot_with_config(input, config.as_ref())
}

pub struct SnapshotInput<'a> {
    pub repo: &'a RepoRecord,
    pub issues: &'a [IssueRecord],
    pub relations: &'a [IssueRelation],
    pub pulls: &'a [PullRecord],
    pub pr_files: &'a HashMap<u64, Vec<String>>,
    pub base_comparisons: Option<&'a HashMap<String, BaseComparison>>,
    pub main_commits: Option<&'a [MainCommit]>,
    pub relation_completeness: RelationCompleteness,
    pub now_utc: DateTime<Utc>,
    pub catalog: Option<&'a RepoCatalog>,
    pub reviewer_app_id: Option<u64>,
}

pub(crate) fn build_snapshot_with_config(
    input: SnapshotInput<'_>,
    _parsed_cfg: Option<&ForemanConfig>,
) -> Snapshot {
    let SnapshotInput {
        repo,
        issues,
        relations,
        pulls,
        pr_files,
        base_comparisons,
        main_commits,
        relation_completeness,
        now_utc,
        catalog,
        reviewer_app_id,
    } = input;
    let catalog = catalog.filter(|catalog| catalog.usable_for(&repo.default_branch));
    let issues = build_snapshot_issues(issues, relations, relation_completeness, catalog);
    let base_comparisons =
        complete_base_comparisons(base_comparisons, repo.default_sha.as_deref(), &issues.open);

    Snapshot {
        format_version: SNAPSHOT_FORMAT_VERSION,
        repo: repo.repo.clone(),
        fetched_at: now_utc.to_rfc3339(),
        default_branch: repo.default_branch.clone(),
        default_branch_sha: repo.default_sha.clone(),
        main_commits: main_commits.map(ToOwned::to_owned),
        base_comparisons,
        visual_evidence: None,
        settings: catalog.map_or(
            RepoSettings {
                auto_merge_allowed: false,
                merge_methods_allowed: Vec::new(),
            },
            |catalog| catalog.settings.clone(),
        ),
        required_checks: catalog
            .map(|catalog| catalog.required_checks.clone())
            .unwrap_or_default(),
        issue_types: catalog
            .map(|catalog| catalog.issue_types.clone())
            .unwrap_or_default(),
        labels: catalog
            .map(|catalog| catalog.labels.clone())
            .unwrap_or_default(),
        milestones: catalog
            .map(|catalog| catalog.milestones.clone())
            .unwrap_or_default(),
        pinned_issues: catalog
            .map(|catalog| catalog.pinned_issues.clone())
            .unwrap_or_default(),
        config: repo.config_yaml.clone(),
        issues: issues.open,
        goal_issues: Some(issues.goal),
        pull_requests: build_open_pull_requests(pulls, pr_files, reviewer_app_id),
    }
}

#[derive(Default)]
struct IssueEdges {
    parent_by_child: HashMap<u64, u64>,
    subs_by_parent: HashMap<u64, Vec<IssueRef>>,
    blockers_by_issue: HashMap<u64, Vec<BlockerRef>>,
}

fn collect_issue_edges(issues: &[IssueRecord], relations: &[IssueRelation]) -> IssueEdges {
    let state_by_num: HashMap<u64, IssueState> = issues
        .iter()
        .map(|i| (i.number, parse_issue_state(&i.state)))
        .collect();

    let mut edges = IssueEdges::default();
    for rel in relations {
        let child_state = state_by_num
            .get(&rel.child_or_blocker)
            .copied()
            .unwrap_or(IssueState::Open);
        match rel.kind {
            IssueRelationKind::SubIssue => {
                edges
                    .parent_by_child
                    .entry(rel.child_or_blocker)
                    .or_insert(rel.parent_or_blocked);
                edges
                    .subs_by_parent
                    .entry(rel.parent_or_blocked)
                    .or_default()
                    .push(IssueRef {
                        number: rel.child_or_blocker,
                        state: child_state,
                    });
            }
            IssueRelationKind::BlockedBy => {
                edges
                    .blockers_by_issue
                    .entry(rel.parent_or_blocked)
                    .or_default()
                    .push(BlockerRef {
                        number: rel.child_or_blocker,
                        state: child_state,
                        repo: None,
                    });
            }
        }
    }
    edges
}

struct SnapshotIssues {
    open: Vec<Issue>,
    goal: Vec<GoalIssue>,
}

fn build_snapshot_issues(
    issues: &[IssueRecord],
    relations: &[IssueRelation],
    relation_completeness: RelationCompleteness,
    catalog: Option<&RepoCatalog>,
) -> SnapshotIssues {
    let mut edges = collect_issue_edges(issues, relations);
    let mut open_issues = Vec::new();
    let mut goal_issues = Vec::new();

    for rec in issues {
        let state = parse_issue_state(&rec.state);
        let milestone = rec.milestone.as_ref().map(|title| IssueMilestone {
            title: title.clone(),
            state: catalog.map_or(IssueState::Open, |catalog| {
                catalog
                    .milestones
                    .iter()
                    .find(|milestone| milestone.title == *title)
                    .map_or(IssueState::Closed, |milestone| milestone.state)
            }),
        });
        let mut sub_issues = edges.subs_by_parent.remove(&rec.number).unwrap_or_default();
        sub_issues.sort_by_key(|r| r.number);
        let mut blocked_by = edges
            .blockers_by_issue
            .remove(&rec.number)
            .unwrap_or_default();
        blocked_by.sort_by_key(|r| r.number);

        let issue = Issue {
            number: rec.number,
            title: rec.title.clone(),
            body: rec.body.clone(),
            issue_type: rec.issue_type.clone(),
            labels: rec.labels.clone(),
            milestone,
            parent: edges.parent_by_child.get(&rec.number).copied(),
            sub_issues,
            blocked_by,
            hierarchy_complete: Some(relation_completeness.sub_issues_complete),
            blockers_complete: Some(relation_completeness.blocked_by_complete),
            selection_complete: Some(relation_completeness.is_fully_complete()),
        };
        if state == IssueState::Open {
            open_issues.push(issue.clone());
        }
        goal_issues.push(GoalIssue {
            issue,
            state,
            closing_pulls: None,
        });
    }

    SnapshotIssues {
        open: open_issues,
        goal: goal_issues,
    }
}

fn build_open_pull_requests(
    pulls: &[PullRecord],
    pr_files: &HashMap<u64, Vec<String>>,
    reviewer_app_id: Option<u64>,
) -> Vec<PullRequest> {
    pulls
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
        .map(|pr| PullRequest {
            number: pr.number,
            title: format!("PR #{}", pr.number),
            head_ref_name: pr.branch.clone(),
            head_sha: Some(pr.head_sha.clone()),
            is_cross_repository: Some(false),
            closing_issues: pr.closing_issues.clone(),
            files: pr_files.get(&pr.number).cloned().unwrap_or_default(),
            auto_merge: pr.auto_merge,
            checks: Some(trusted_snapshot_checks(&pr.checks_json, reviewer_app_id)),
            checks_complete: Some(true),
            merge_state_status: merge_state_status_from_local(pr.mergeable_local),
        })
        .collect()
}

fn complete_base_comparisons(
    base_comparisons: Option<&HashMap<String, BaseComparison>>,
    default_sha: Option<&str>,
    issues: &[Issue],
) -> Option<BTreeMap<String, BaseComparison>> {
    let mut effective_comparisons: BTreeMap<String, BaseComparison> = base_comparisons
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    if let Some(default_sha) = default_sha {
        for issue in issues {
            if let Some(lane) = lane_spec(issue)
                && base_names_commit(&lane.base, default_sha)
            {
                effective_comparisons
                    .entry(lane.base)
                    .or_insert_with(|| BaseComparison {
                        status: ComparisonStatus::Identical,
                        files: Vec::new(),
                        truncated: false,
                        texts: None,
                    });
            }
        }
    }
    (!effective_comparisons.is_empty()).then_some(effective_comparisons)
}

/// True when `base` is an abbreviated (at least seven hex characters) or full form of `commit`.
pub(crate) fn base_names_commit(base: &str, commit: &str) -> bool {
    base.len() >= 7
        && base.bytes().all(|b| b.is_ascii_hexdigit())
        && commit
            .as_bytes()
            .get(..base.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(base.as_bytes()))
}

#[derive(Debug, Clone, Copy)]
pub struct RepoPlanInput<'a> {
    pub repo: &'a RepoRecord,
    pub issues: &'a [IssueRecord],
    pub relations: &'a [IssueRelation],
    pub pulls: &'a [PullRecord],
    pub pr_files: &'a HashMap<u64, Vec<String>>,
    pub pr_timestamps: &'a HashMap<u64, PrAttentionTimestamp>,
    pub base_comparisons: Option<&'a HashMap<String, BaseComparison>>,
    pub main_commits: Option<&'a [MainCommit]>,
    pub lanes: &'a [LaneRecord],
    pub late_conflict_disarms: &'a BTreeMap<u64, LateConflictDisarmRecord>,
    pub goal: Option<&'a GoalInput>,
    pub exclude_issues: Option<&'a HashSet<u64>>,
    pub today_override: Option<&'a str>,
    pub relation_completeness: RelationCompleteness,
    pub now_utc: DateTime<Utc>,
    pub repo_catalog: Option<&'a RepoCatalog>,
    pub reviewer_app_id: Option<u64>,
}

pub fn parse_goal_param(goal: Option<&serde_json::Value>) -> ForemandResult<Option<GoalInput>> {
    goal.map(|value| {
        validate_goal(value)
            .map(|goal| GoalInput { goal })
            .map_err(|e| ForemandError::InvalidParams(e.to_string()))
    })
    .transpose()
}

/// Only exited lanes spend an automatic attempt. A pre-spawn failure is retired, and a lane
/// whose model had no login never started the issue's work.
pub(crate) fn build_attempt_budgets(lanes: &[LaneRecord]) -> HashMap<u64, AttemptBudget> {
    const AUTOMATIC_ATTEMPTS: u64 = 3;
    let mut exited_counts = HashMap::new();
    for lane in lanes {
        if lane.state == LaneState::Exited && !had_no_login(lane.exit_cause.as_deref()) {
            *exited_counts.entry(lane.issue).or_insert(0_u64) += 1;
        }
    }
    exited_counts
        .into_iter()
        .filter(|&(_, attempts)| attempts >= AUTOMATIC_ATTEMPTS)
        .map(|(issue, attempts)| {
            let budget = AttemptBudget {
                attempts,
                limit: AUTOMATIC_ATTEMPTS,
            };
            (issue, budget)
        })
        .collect()
}

/// Computes deterministic [`Plan`] and [`PrAttention`] over persisted SQLite state.
pub fn compute_repo_plan(input: RepoPlanInput<'_>) -> ForemandResult<ComputedRepoPlan> {
    let today = planning_date(input.today_override, input.now_utc)?;

    let config = parse_config(input.repo.config_yaml.as_deref().unwrap_or(""));
    let snapshot = build_snapshot_with_config(
        SnapshotInput {
            repo: input.repo,
            issues: input.issues,
            relations: input.relations,
            pulls: input.pulls,
            pr_files: input.pr_files,
            base_comparisons: input.base_comparisons,
            main_commits: input.main_commits,
            relation_completeness: input.relation_completeness,
            now_utc: input.now_utc,
            catalog: input.repo_catalog,
            reviewer_app_id: input.reviewer_app_id,
        },
        config.as_ref().ok(),
    );
    let running = coding_issues(input.lanes);

    let scope = input
        .goal
        .map(|goal| {
            resolve_goal_with_config(&snapshot, goal, config.as_ref().ok())
                .map_err(|e| ForemandError::Plan(e.to_string()))
        })
        .transpose()?;

    let mut inputs = PlanInputs::new(today);
    inputs.running = running.clone();
    inputs.budgets = build_attempt_budgets(input.lanes);
    inputs.freshness_unavailable = issues_without_base_comparison(&snapshot);
    inputs.load = Some(PlanLoad {
        capacity: None,
        designer_capacity: None,
        running,
        diagnostics: Vec::new(),
    });
    inputs.scope = scope;
    if let Some(excluded) = input.exclude_issues {
        inputs.exclude_issues = excluded.clone();
    }

    let settings = config.map_err(|e| {
        ForemandError::Plan(format!("invalid foreman config: {e}; run foreman lint"))
    })?;
    let (mut plan, states) = plan_with_config(&snapshot, &inputs, &settings);
    hold_unhydrated_pulls(&mut plan, input.pulls, input.pr_files);
    let has_invalid = states.iter().any(|s| s.state == DerivedState::Invalid);
    let now = input.now_utc;
    let attention = attention_input(PrAttentionRows {
        issues: input.issues,
        pulls: input.pulls,
        lanes: input.lanes,
        timestamps: input.pr_timestamps,
        late_conflict_disarms: input.late_conflict_disarms,
        reviewer_app_id: input.reviewer_app_id,
    });
    let next_timed_change = next_attention_change(&attention, &settings, now)
        .into_iter()
        .chain(next_date_gate(&snapshot, &states, now))
        .min();

    Ok(ComputedRepoPlan {
        plan,
        has_invalid,
        pr_attention: evaluate_pr_attention(&attention, &settings, now),
        next_timed_change,
        freshness_unavailable: !inputs.freshness_unavailable.is_empty(),
        relation_completeness: input.relation_completeness,
    })
}

fn issues_without_base_comparison(snapshot: &Snapshot) -> HashSet<u64> {
    let comparisons = snapshot.base_comparisons.as_ref();
    snapshot
        .issues
        .iter()
        .filter(|issue| {
            lane_spec(issue)
                .is_some_and(|lane| comparisons.and_then(|m| m.get(&lane.base)).is_none())
        })
        .map(|issue| issue.number)
        .collect()
}

fn planning_date(today: Option<&str>, now: DateTime<Utc>) -> ForemandResult<String> {
    match today {
        Some(raw) if is_valid_calendar_date(raw) => Ok(raw.to_owned()),
        Some(raw) => Err(ForemandError::InvalidParams(format!(
            "today expects a valid YYYY-MM-DD calendar date, got {raw:?}"
        ))),
        None => Ok(now.format("%Y-%m-%d").to_string()),
    }
}

fn coding_issues<'a>(lanes: impl IntoIterator<Item = &'a LaneRecord>) -> HashSet<u64> {
    lanes
        .into_iter()
        .filter(|lane| is_coding_lane_state(lane.state))
        .map(|lane| lane.issue)
        .collect()
}

fn hold_unhydrated_pulls(
    plan: &mut Plan,
    pulls: &[PullRecord],
    pr_files: &HashMap<u64, Vec<String>>,
) {
    let mut unhydrated_open_prs: Vec<u64> = pulls
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open") && !pr_files.contains_key(&pr.number))
        .map(|pr| pr.number)
        .collect();
    unhydrated_open_prs.sort_unstable();
    unhydrated_open_prs.dedup();
    if !unhydrated_open_prs.is_empty() {
        let hold_reasons: Vec<String> = unhydrated_open_prs
            .iter()
            .map(|pr| format!("PR #{pr} files not hydrated for current head"))
            .collect();
        for item in &mut plan.ready {
            item.admitted = false;
            for reason in &hold_reasons {
                if !item.reasons.contains(reason) {
                    item.reasons.push(reason.clone());
                }
            }
        }
        plan.batch.clear();
    }
}

pub struct PrAttentionRows<'a> {
    pub issues: &'a [IssueRecord],
    pub pulls: &'a [PullRecord],
    pub lanes: &'a [LaneRecord],
    pub timestamps: &'a HashMap<u64, PrAttentionTimestamp>,
    pub late_conflict_disarms: &'a BTreeMap<u64, LateConflictDisarmRecord>,
    pub reviewer_app_id: Option<u64>,
}

/// Evaluates [`PrAttention`] over persisted SQLite state using stable observed timestamps
/// so subsequent `pulls.updated_at` bumps never reset disarmed PR age.
pub fn compute_pr_attention(
    config: &ForemanConfig,
    rows: PrAttentionRows<'_>,
    now_utc: DateTime<Utc>,
) -> Vec<PrAttention> {
    evaluate_pr_attention(&attention_input(rows), config, now_utc)
}

fn attention_input(rows: PrAttentionRows<'_>) -> AttentionInput {
    let latest_lane = latest_started_lanes(rows.lanes);
    let lane_views: Vec<LaneView> = latest_lane
        .values()
        .map(|l| {
            LaneView::from_protocol_state(
                l.issue,
                l.state,
                l.ended_at.and_then(|ts| DateTime::from_timestamp(ts, 0)),
                Some(u64::from(l.attempt_num)),
            )
        })
        .collect();
    let running = coding_issues(latest_lane.values().copied());
    let gates: HashMap<u64, Vec<String>> = rows
        .issues
        .iter()
        .map(|i| (i.number, i.labels.clone()))
        .collect();
    let open_pulls: Vec<WatchPull> = rows
        .pulls
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
        .map(|pr| {
            let timestamp = rows.timestamps.get(&pr.number);
            watch_pull(pr, timestamp, rows.reviewer_app_id)
        })
        .collect();

    let late_conflict_disarms = open_pulls
        .iter()
        .filter(|pr| {
            !pr.head_oid.is_empty()
                && rows
                    .late_conflict_disarms
                    .get(&pr.number)
                    .is_some_and(|disarm| {
                        disarm.phase == LateConflictDisarmPhase::Held
                            && disarm.head_sha.eq_ignore_ascii_case(&pr.head_oid)
                    })
        })
        .map(|pr| LateConflictDisarm {
            pr: pr.number,
            head: pr.head_oid.clone(),
            held: false,
        })
        .collect();

    AttentionInput {
        open_pulls,
        lanes: lane_views,
        running,
        gates,
        late_conflict_disarms,
    }
}

fn latest_started_lanes(lanes: &[LaneRecord]) -> BTreeMap<u64, &LaneRecord> {
    let mut latest_lane: BTreeMap<u64, &LaneRecord> = BTreeMap::new();
    for lane in lanes {
        if lane.retired_without_process() {
            continue;
        }
        let replace = latest_lane.get(&lane.issue).is_none_or(|p| {
            lane.attempt_num > p.attempt_num
                || (lane.attempt_num == p.attempt_num && lane.started_at >= p.started_at)
        });
        if replace {
            latest_lane.insert(lane.issue, lane);
        }
    }
    latest_lane
}

fn watch_pull(
    pr: &PullRecord,
    ts: Option<&PrAttentionTimestamp>,
    reviewer_app_id: Option<u64>,
) -> WatchPull {
    let created_at = DateTime::from_timestamp(ts.map_or(pr.updated_at, |t| t.first_seen_at), 0)
        .unwrap_or(DateTime::UNIX_EPOCH);
    let disabled_at = ts
        .and_then(|t| t.disabled_at)
        .and_then(|secs| DateTime::from_timestamp(secs, 0));
    let rev = summarize_reviews(&pr.reviews_json);
    WatchPull {
        number: pr.number,
        head_ref_name: pr.branch.clone(),
        head_oid: pr.head_sha.clone(),
        created_at,
        merged_at: None,
        closing_issues: pr.closing_issues.clone(),
        auto_merge: pr.auto_merge,
        disabled_at,
        review_rounds: rev.changes_requested_rounds,
        head_checks: parse_watch_checks(&pr.checks_json, reviewer_app_id),
        changes_requested: rev.has_active_changes_requested,
        changes_requested_at: rev
            .latest_changes_requested_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0)),
        merge_state_status: merge_state_status_from_local(pr.mergeable_local),
        mergeable_local: pr.mergeable_local,
    }
}

fn parse_issue_state(raw: &str) -> IssueState {
    if raw.eq_ignore_ascii_case("closed") {
        IssueState::Closed
    } else {
        IssueState::Open
    }
}

fn merge_state_status_from_local(local: MergeableLocal) -> Option<String> {
    match local {
        MergeableLocal::Conflicting => Some("DIRTY".to_owned()),
        MergeableLocal::Clean => Some("CLEAN".to_owned()),
        MergeableLocal::Unknown => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredReview {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub author: Option<String>,
    pub state: String,
    #[serde(default)]
    pub submitted_at: Option<i64>,
    /// This and `body` are only on a review that GitHub just sent. The stored list leaves them out.
    #[serde(skip)]
    pub commit_id: Option<String>,
    #[serde(skip)]
    pub body: Option<String>,
}

pub(crate) fn parse_snapshot_checks(raw: &str) -> Vec<SnapshotCheck> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<SnapshotCheck>>(raw) {
        Ok(list) => list
            .into_iter()
            .map(|mut c| {
                c.state = normalize_check_state(&c.state);
                c
            })
            .collect(),
        Err(err) => {
            warn!(error = %err, "failed to deserialize pulls.checks_json");
            Vec::new()
        }
    }
}

pub(crate) fn decode_pull_checks(raw: &str) -> serde_json::Result<Vec<DeltaCheckRun>> {
    let mut checks: Vec<DeltaCheckRun> = serde_json::from_str(raw)?;
    for check in &mut checks {
        check.state = normalize_check_state(&check.state);
    }
    Ok(checks)
}

pub(crate) fn parse_pull_checks(raw: &str) -> Vec<DeltaCheckRun> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    decode_pull_checks(raw).unwrap_or_else(|err| {
        warn!(error = %err, "failed to deserialize pulls.checks_json");
        Vec::new()
    })
}

pub(crate) fn check_run_issuer<'a>(
    slug: Option<&'a str>,
    name: Option<&'a str>,
) -> Option<&'a str> {
    let named = |label: &&str| !label.trim().is_empty();
    slug.filter(named).or_else(|| name.filter(named))
}

/// `None` for a run without a name.
pub(crate) fn live_check_run(run: &CheckRun) -> Option<DeltaCheckRun> {
    let name = run.name.as_ref().filter(|name| !name.trim().is_empty())?;
    let app = run.app.as_ref();
    let issuer = app.and_then(|app| check_run_issuer(app.slug.as_deref(), app.name.as_deref()));
    Some(DeltaCheckRun {
        name: name.clone(),
        state: normalize_check_run_state(run.status.as_deref(), run.conclusion.as_deref()),
        issuer: issuer.map(str::to_owned),
        id: run.id,
        app_id: app.and_then(|app| app.id),
    })
}

pub(crate) const PAIR_REVIEW_CHECK: &str = "Pair review";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairReviewStatus {
    Pending,
    Approved,
    Rejected,
}

/// The `Pair review` runs of the reviewer App that share its highest run ID. Runs of any other or
/// an unknown App are not evidence, so none remain when the reviewer App is unknown. None remain
/// either while the same issuer has a newer run stored without its App, whose result is unproven.
pub(crate) fn latest_pair_reviews(
    checks: &[DeltaCheckRun],
    reviewer_app_id: Option<u64>,
) -> Vec<&DeltaCheckRun> {
    let Some(app_id) = reviewer_app_id.filter(|&id| id != 0) else {
        return Vec::new();
    };
    let mut runs: Vec<_> = checks
        .iter()
        .filter(|check| check.name == PAIR_REVIEW_CHECK && check.app_id == Some(app_id))
        .collect();
    let latest = runs.iter().map(|run| run.id).max();
    runs.retain(|run| Some(run.id) == latest);
    let superseded = checks.iter().any(|check| {
        check.name == PAIR_REVIEW_CHECK
            && check.app_id.is_none()
            && runs
                .iter()
                .any(|run| check.issuer == run.issuer && check.id > run.id)
    });
    if superseded { Vec::new() } else { runs }
}

/// `Pending` without a run of the reviewer App. Runs that share the highest ID must all pass.
pub(crate) fn pair_review_status(
    checks: &[DeltaCheckRun],
    reviewer_app_id: Option<u64>,
) -> PairReviewStatus {
    let runs = latest_pair_reviews(checks, reviewer_app_id);
    let states: Vec<_> = runs
        .iter()
        .map(|run| normalize_check_state(&run.state))
        .collect();
    if states.is_empty() || states.iter().any(|state| state == "PENDING") {
        PairReviewStatus::Pending
    } else if states.iter().all(|state| state == "SUCCESS") {
        PairReviewStatus::Approved
    } else {
        PairReviewStatus::Rejected
    }
}

pub(crate) fn pair_review_approved(checks: &[DeltaCheckRun], reviewer_app_id: Option<u64>) -> bool {
    pair_review_status(checks, reviewer_app_id) == PairReviewStatus::Approved
}

/// The name and state of each check. The reviewer App's latest result stands for every
/// `Pair review` entry, and nothing does when that App has not reported one.
pub(crate) fn trusted_states(
    checks: &[DeltaCheckRun],
    reviewer_app_id: Option<u64>,
) -> impl Iterator<Item = (&str, &str)> + Clone {
    let reported = !latest_pair_reviews(checks, reviewer_app_id).is_empty();
    let review = reported.then(|| match pair_review_status(checks, reviewer_app_id) {
        PairReviewStatus::Pending => "PENDING",
        PairReviewStatus::Approved => "SUCCESS",
        PairReviewStatus::Rejected => "FAILURE",
    });
    let others = checks
        .iter()
        .filter(|check| check.name != PAIR_REVIEW_CHECK)
        .map(|check| (check.name.as_str(), check.state.as_str()));
    review
        .map(|state| (PAIR_REVIEW_CHECK, state))
        .into_iter()
        .chain(others)
}

fn trusted_snapshot_checks(raw: &str, reviewer_app_id: Option<u64>) -> Vec<SnapshotCheck> {
    trusted_states(&parse_pull_checks(raw), reviewer_app_id)
        .map(|(name, state)| SnapshotCheck {
            name: name.to_owned(),
            state: state.to_owned(),
            ..SnapshotCheck::default()
        })
        .collect()
}

fn parse_watch_checks(raw: &str, reviewer_app_id: Option<u64>) -> Vec<WatchCheck> {
    trusted_states(&parse_pull_checks(raw), reviewer_app_id)
        .map(|(name, state)| WatchCheck {
            app_id: None,
            name: name.to_owned(),
            state: state.to_owned(),
            issuer: None,
            run: None,
            job: None,
            url: None,
        })
        .collect()
}
