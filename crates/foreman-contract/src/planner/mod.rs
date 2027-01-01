//! Plans admission from issue state, resource conflicts and available slots.

mod allocation;
pub mod overlap;
mod refinement;
pub mod state;
pub mod stop;
pub mod symbols;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Number;
use thiserror::Error;

use crate::body::{FenceIndent, FenceScanner, ForemanLane, normalize_lines, valid_foreman_block};
use crate::config::{ForemanConfig, parse_config};
use crate::glob::matches_glob;
use crate::goal::{Goal, Scope, ScopeInclusion, effective_goal};
use crate::health::is_failure_state;
use crate::lint::{Finding, Severity, lint_snapshot_with_config};
use crate::planner::overlap::conflicts;
use crate::planner::state::{
    DerivedIssueState, DerivedState, DesignTarget, UsageLimitContinuations,
    derive_states_from_lint, design_for, stale_reasons,
};
use crate::planner::stop::{RecoveryEligibility, recovery_eligibility, recovery_stop_reason};
use crate::snapshot::{
    Issue, IssueState, PullRequest, Snapshot, is_local_blocker, open_blocker_names,
};

pub use crate::closure::GoalClosureReview;
pub use allocation::{
    allocate_sequential_resources, needs_sequential_allocation, resource_maximum,
};
pub use refinement::RefinementSelection;

/// Error returned when planning fails (e.g., invalid config).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct PlanError(pub String);

/// Normalized lane footprint used for overlap and resource conflict checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneFootprint {
    pub touches: Vec<String>,
    pub reads: Vec<String>,
    pub resources: Vec<String>,
}

impl From<ForemanLane> for LaneFootprint {
    fn from(lane: ForemanLane) -> Self {
        Self {
            touches: lane.touches,
            reads: lane.reads.unwrap_or_default(),
            resources: lane.resources.unwrap_or_default(),
        }
    }
}

impl LaneFootprint {
    fn from_files(touches: Vec<String>) -> Self {
        Self {
            touches,
            reads: Vec::new(),
            resources: Vec::new(),
        }
    }

    fn merge_files(mut self, files: &[String]) -> Self {
        let declared: HashSet<String> = self
            .touches
            .iter()
            .map(|t| path_part(t).to_owned())
            .collect();
        self.touches
            .extend(files.iter().filter(|f| !declared.contains(*f)).cloned());
        self
    }
}

/// Summary of an issue in a plan list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub number: u64,
    pub title: String,
}

/// Refine-ahead candidate blocked only by auto-merge-armed local PRs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefineAheadItem {
    pub number: u64,
    pub title: String,
    pub blockers: Vec<u64>,
}

/// Refinable item currently under a paused ancestor goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedRefinableItem {
    pub number: u64,
    pub title: String,
    pub reasons: Vec<String>,
}

/// Local exit count and limit used for admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptBudget {
    pub attempts: u64,
    pub limit: u64,
}

impl AttemptBudget {
    fn refusal(&self) -> Option<String> {
        (self.attempts >= self.limit)
            .then(|| format!("attempt limit reached ({}/{})", self.attempts, self.limit))
    }
}

/// The complete budget document accepted in `command-results.schema.json#/$defs/ReadyItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyAttemptBudget {
    pub host_failures: Number,
    pub host_limit: Number,
    pub used: Number,
    pub automatic_remaining: Number,
    pub delegated_remaining: Number,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts_exhausted: Option<bool>,
    pub effective_limit: Number,
    pub refusal: Option<String>,
    pub source: Option<AttemptBudgetSource>,
    pub grant: Option<AttemptBudgetGrant>,
    pub ruling: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptBudgetSource {
    Automatic,
    Founder,
    Delegated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptBudgetGrant {
    pub id: String,
    pub revision: Number,
}

/// Ready issue admission decision in [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<DesignTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<ReadyAttemptBudget>,
    pub number: u64,
    pub title: String,
    pub admitted: bool,
    pub reasons: Vec<String>,
}

/// Currently occupied running issue or open PR in [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<DesignTarget>,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
}

/// Refinement budget and ordered candidate issue numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefinementPlan {
    pub count: usize,
    pub candidates: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalOutcome {
    Completed,
    Unresolved,
    Waiting,
    Working,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalRole {
    Target,
    Prerequisite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWork {
    pub issue: u64,
    pub role: GoalRole,
    pub closed: Option<bool>,
    pub verified: Option<bool>,
    pub state: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalProgress {
    pub goal: Goal,
    pub targets: Vec<u64>,
    pub prerequisites: Vec<ScopeInclusion>,
    pub excluded: Vec<ScopeInclusion>,
    pub remaining: Vec<GoalWork>,
    pub completed: Vec<GoalWork>,
    pub outcome: GoalOutcome,
    pub reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closure_review: Option<GoalClosureReview>,
}

/// Complete deterministic plan output matching `command-results.schema.json#/$defs/Plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub recovery: RecoveryEligibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalProgress>,
    pub repo: String,
    pub today: String,
    pub paused: bool,
    pub goal_pauses: Vec<PlanItem>,
    pub max_parallel: usize,
    pub refine_ahead: usize,
    pub running: Vec<RunningItem>,
    pub ready: Vec<ReadyItem>,
    pub batch: Vec<u64>,
    pub refinable: Vec<PlanItem>,
    pub refine_ahead_candidates: Vec<RefineAheadItem>,
    pub refinement: RefinementPlan,
    pub paused_refinable: Vec<PausedRefinableItem>,
    pub human: Vec<PlanItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_labels: Vec<String>,
    /// Every eligible refine-ahead issue in rank order, before the budget cuts the public list.
    #[serde(skip)]
    ahead_pool: AheadPool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AheadPool {
    ranked: Vec<u64>,
    lookahead: usize,
}

impl Plan {
    pub fn apply_goal_verification(
        &mut self,
        snapshot: &Snapshot,
        mut verified: impl FnMut(u64) -> Option<bool>,
    ) {
        let Some(mut goal) = self.goal.take() else {
            return;
        };
        for work in goal.completed.iter_mut().chain(&mut goal.remaining) {
            work.verified = verified(work.issue);
        }
        goal.remaining.extend(
            goal.completed
                .extract_if(.., |work| work.verified == Some(false))
                .map(|mut work| {
                    work.state = "verification".into();
                    work.reasons
                        .push("GitHub closed; Foreman verification pending".into());
                    work
                }),
        );
        goal.outcome = goal.outcome(self, snapshot);
        self.goal = Some(goal);
    }
}

impl GoalProgress {
    fn new(
        plan: &Plan,
        snapshot: &Snapshot,
        states: &[DerivedIssueState],
        findings: &[Finding],
    ) -> Option<Self> {
        let scope = plan.scope.as_ref()?;
        let states: HashMap<_, _> = states.iter().map(|state| (state.number, state)).collect();
        let closed: HashSet<_> = snapshot
            .goal_issues
            .iter()
            .flatten()
            .filter(|node| node.state == IssueState::Closed)
            .map(|node| node.issue.number)
            .collect();
        let selected = scope
            .targets
            .iter()
            .map(|&issue| (issue, GoalRole::Target))
            .chain(
                scope
                    .prerequisites
                    .iter()
                    .flatten()
                    .map(|item| (item.issue, GoalRole::Prerequisite)),
            );
        let (completed, remaining) = selected
            .map(|(issue, role)| {
                let state = states.get(&issue).copied();
                let closed = state.is_none() && closed.contains(&issue);
                let (name, reasons) = match state {
                    _ if closed => ("closed", Vec::new()),
                    Some(state) => {
                        let reasons = plan
                            .ready
                            .iter()
                            .find(|item| item.number == issue && !item.admitted)
                            .map_or(&state.reasons, |item| &item.reasons);
                        (state.state.as_str(), reasons.clone())
                    }
                    None => (
                        "unknown",
                        vec!["issue missing from fresh GitHub evidence".into()],
                    ),
                };
                GoalWork {
                    issue,
                    role,
                    closed: Some(closed),
                    verified: None,
                    state: name.into(),
                    reasons,
                }
            })
            .partition(|work| work.closed == Some(true));
        let mut goal = Self {
            goal: scope.goal.clone(),
            targets: scope.targets.clone(),
            prerequisites: scope.prerequisites.clone().unwrap_or_default(),
            excluded: scope.excluded.clone().unwrap_or_default(),
            remaining,
            completed,
            outcome: GoalOutcome::Unresolved,
            reasons: findings
                .iter()
                .filter(|finding| repo_plan_error(finding))
                .map(|f| format!("{} {}: {}", f.subject, f.rule, f.message))
                .collect(),
            closure_review: None,
        };
        goal.outcome = goal.outcome(plan, snapshot);
        Some(goal)
    }

    fn outcome(&self, plan: &Plan, snapshot: &Snapshot) -> GoalOutcome {
        if self.remaining.is_empty() {
            GoalOutcome::Completed
        } else if plan.paused {
            GoalOutcome::Paused
        } else if !self.reasons.is_empty() {
            GoalOutcome::Unresolved
        } else if !plan.batch.is_empty() || !plan.refinable.is_empty() {
            GoalOutcome::Working
        } else if self
            .remaining
            .iter()
            .any(|work| work.waiting(plan, snapshot))
        {
            GoalOutcome::Waiting
        } else {
            GoalOutcome::Unresolved
        }
    }
}

impl GoalWork {
    fn waiting(&self, plan: &Plan, snapshot: &Snapshot) -> bool {
        self.state == "verification"
            || plan
                .running
                .iter()
                .any(|item| item.issue == Some(self.issue) && item.pr.is_none())
            || (self.state == DerivedState::InReview.as_str()
                && snapshot.pull_requests.iter().any(|pull| {
                    pull.closing_issues.contains(&self.issue) && progressing_pull(pull)
                }))
    }
}

fn progressing_pull(pull: &PullRequest) -> bool {
    let checks = pull.checks.iter().flatten();
    checks.clone().any(|check| {
        matches!(
            check.state.as_str(),
            "PENDING" | "IN_PROGRESS" | "QUEUED" | "WAITING" | "REQUESTED"
        )
    }) || (pull.auto_merge
        && !checks.clone().any(|check| is_failure_state(&check.state))
        && !matches!(
            pull.merge_state_status.as_deref(),
            Some("DIRTY" | "CONFLICTING" | "BLOCKED")
        ))
}

fn repo_plan_error(finding: &Finding) -> bool {
    finding.severity == Severity::Error
        && !finding
            .subject
            .strip_prefix('#')
            .is_some_and(|number| number.parse::<u64>().is_ok())
}

/// Capacity availability gate for host/account load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityAvailability {
    pub available: bool,
    pub reason: String,
}

/// Active diagnostic run holding an exclusive lock on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDiagnostic {
    pub repo: String,
}

/// Machine-wide load input for `lanes.max_running`, exclusive bounded runs, and capacity checks.
#[derive(Debug, Clone, Default)]
pub struct PlanLoad {
    pub capacity: Option<CapacityAvailability>,
    pub designer_capacity: Option<CapacityAvailability>,
    pub running: HashSet<u64>,
    pub diagnostics: Vec<ActiveDiagnostic>,
}

/// Pure inputs to [`plan_snapshot`] / [`plan_with_states`].
#[derive(Debug, Clone)]
pub struct PlanInputs<'a> {
    pub override_config: Option<&'a str>,
    pub running: HashSet<u64>,
    pub today: String,
    pub failed: HashSet<u64>,
    pub freshness_unavailable: HashSet<u64>,
    pub scope: Option<Scope>,
    pub exclude_issues: HashSet<u64>,
    pub budgets: HashMap<u64, AttemptBudget>,
    pub load: Option<PlanLoad>,
    pub continues: Option<UsageLimitContinuations>,
}

impl<'a> PlanInputs<'a> {
    /// Creates minimal inputs for offline planning on `today` (`YYYY-MM-DD`).
    pub fn new(today: impl Into<String>) -> Self {
        Self {
            override_config: None,
            running: HashSet::new(),
            today: today.into(),
            failed: HashSet::new(),
            freshness_unavailable: HashSet::new(),
            scope: None,
            exclude_issues: HashSet::new(),
            budgets: HashMap::new(),
            load: None,
            continues: None,
        }
    }
}

/// Returns the set of open issues that have at least one open blocker (and thus yield
/// their PR slot if an open PR is blocked).
pub fn yielded_issues(snapshot: &Snapshot) -> HashSet<u64> {
    snapshot
        .issues
        .iter()
        .filter(|issue| !open_blocker_names(&issue.blocked_by, &snapshot.repo).is_empty())
        .map(|issue| issue.number)
        .collect()
}

/// Returns issue numbers currently occupying `max_parallel` slots (running lanes plus
/// open PRs closing open, non-yielded issues).
pub fn occupied_issues(snapshot: &Snapshot, running: &HashSet<u64>) -> HashSet<u64> {
    let open: HashSet<u64> = snapshot.issues.iter().map(|i| i.number).collect();
    let yielded = yielded_issues(snapshot);
    let mut occupied = running.clone();
    for pr in &snapshot.pull_requests {
        for &number in &pr.closing_issues {
            if running.contains(&number) || (open.contains(&number) && !yielded.contains(&number)) {
                occupied.insert(number);
            }
        }
    }
    occupied
}

/// Returns parent issues carrying `foreman: paused`, without the `exempt` issues from
/// [`ForemanConfig::exempt_issues`].
pub fn goal_pauses<'a>(snapshot: &'a Snapshot, exempt: &HashSet<u64>) -> Vec<&'a Issue> {
    let mut out: Vec<&Issue> = snapshot
        .issues
        .iter()
        .filter(|issue| {
            !exempt.contains(&issue.number)
                && !issue.sub_issues.is_empty()
                && issue.has_label("foreman: paused")
        })
        .collect();
    out.sort_by_key(|i| i.number);
    out
}

/// Maps each issue to its nearest paused ancestor issue number, ignoring the `exempt` issues.
pub fn paused_by(snapshot: &Snapshot, exempt: &HashSet<u64>) -> HashMap<u64, u64> {
    let issues: HashMap<u64, &Issue> = snapshot.issues.iter().map(|i| (i.number, i)).collect();
    let pauses: HashSet<u64> = goal_pauses(snapshot, exempt)
        .into_iter()
        .map(|i| i.number)
        .collect();
    let mut result = HashMap::new();
    for issue in &snapshot.issues {
        let mut visited = HashSet::new();
        visited.insert(issue.number);
        let mut parent = issue.parent;
        while let Some(p) = parent {
            if !visited.insert(p) {
                break;
            }
            let Some(&ancestor) = issues.get(&p) else {
                break;
            };
            if pauses.contains(&p) {
                result.insert(issue.number, p);
                break;
            }
            parent = ancestor.parent;
        }
    }
    result
}

/// Returns whether an issue body declares an exclusive `Evidence plan (bug): ... bounded run:`.
pub fn declares_bounded_run(body: &str) -> bool {
    let item_re = static_regex!(r"^(\s*)(?:[-*+]|\d+[.)])\s+(.*)$");
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    let mut bullet: Option<(usize, String)> = None;
    let matches_bounded =
        |b: &Option<(usize, String)>| b.as_ref().is_some_and(|(_, t)| t.contains("bounded run:"));

    for line in normalize_lines(body) {
        if fenced.is_fenced(&line) {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some((b_indent, _)) = bullet
            && !line.trim().is_empty()
            && indent <= b_indent
        {
            if matches_bounded(&bullet) {
                return true;
            }
            bullet = None;
        }
        if let Some(caps) = item_re.captures(&line)
            && caps[2].starts_with("Evidence plan (bug):")
        {
            if matches_bounded(&bullet) {
                return true;
            }
            bullet = Some((caps[1].len(), caps[2].to_owned()));
        } else if let Some((_, ref mut text)) = bullet
            && !line.trim().is_empty()
        {
            text.push(' ');
            text.push_str(line.trim());
        }
    }
    matches_bounded(&bullet)
}

fn path_part(entry: &str) -> &str {
    entry.split('#').next().unwrap_or(entry)
}

fn entries_match_glob(entries: &[String], glob: &str) -> bool {
    entries
        .iter()
        .any(|entry| matches_glob(path_part(entry), glob))
}

/// Computes the union of explicitly declared and path-implied serial resources for `lane`.
pub fn needed_resources(lane: &LaneFootprint, config: &ForemanConfig) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in &lane.resources {
        if seen.insert(r.clone()) {
            out.push(r.clone());
        }
    }
    for resource in &config.serial_resources {
        if resource
            .paths
            .iter()
            .any(|glob| entries_match_glob(&lane.touches, glob))
            && seen.insert(resource.name.clone())
        {
            out.push(resource.name.clone());
        }
    }
    out
}

fn issue_foreman_info(issue: &Issue) -> (Option<String>, Option<LaneFootprint>) {
    let Some(block) = valid_foreman_block(&issue.body) else {
        return (None, None);
    };
    let lane = block.lane.map(LaneFootprint::from);
    (block.deadline, lane)
}

fn unblock_counts(issues: &[Issue], repo: &str) -> HashMap<u64, usize> {
    let open: HashSet<u64> = issues.iter().map(|i| i.number).collect();
    let mut reverse: HashMap<u64, Vec<u64>> = HashMap::new();
    for issue in issues {
        for blocker in &issue.blocked_by {
            if blocker.state != IssueState::Open
                || !is_local_blocker(blocker, repo)
                || !open.contains(&blocker.number)
            {
                continue;
            }
            reverse
                .entry(blocker.number)
                .or_default()
                .push(issue.number);
        }
    }
    let mut counts = HashMap::with_capacity(issues.len());
    for issue in issues {
        let mut seen = HashSet::new();
        seen.insert(issue.number);
        let mut stack: Vec<u64> = reverse.get(&issue.number).cloned().unwrap_or_default();
        while let Some(num) = stack.pop() {
            if seen.insert(num)
                && let Some(children) = reverse.get(&num)
            {
                stack.extend(children.iter().copied());
            }
        }
        counts.insert(issue.number, seen.len() - 1);
    }
    counts
}

struct Occupant {
    issue: Option<u64>,
    pr: Option<u64>,
    lane: Option<LaneFootprint>,
    resources: Vec<String>,
}

impl Occupant {
    fn declared(issue: u64, lane: LaneFootprint, config: &ForemanConfig) -> Self {
        Self {
            issue: Some(issue),
            pr: None,
            resources: needed_resources(&lane, config),
            lane: Some(lane),
        }
    }
}

fn lane_conflicts(
    candidate: &LaneFootprint,
    occupants: &[&Occupant],
    config: &ForemanConfig,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |r: String| {
        if seen.insert(r.clone()) {
            reasons.push(r);
        }
    };

    let resources = needed_resources(candidate, config);
    for occupant in occupants {
        let owner = match occupant.issue {
            Some(n) => format!("#{n}"),
            None => format!("PR #{}", occupant.pr.unwrap_or(0)),
        };
        match &occupant.lane {
            None => push(format!("{owner} running without a lane spec")),
            Some(occ_lane) => {
                for touch in &candidate.touches {
                    for entry in occ_lane.touches.iter().chain(occ_lane.reads.iter()) {
                        if conflicts(touch, entry, config) {
                            push(format!("conflicts with {owner} on {touch}"));
                        }
                    }
                }
                for read in &candidate.reads {
                    for touch in &occ_lane.touches {
                        if conflicts(read, touch, config) {
                            push(format!("conflicts with {owner} on {read}"));
                        }
                    }
                }
                for glob in &config.hotspots {
                    if entries_match_glob(&candidate.touches, glob)
                        && entries_match_glob(&occ_lane.touches, glob)
                    {
                        push(format!("hotspot {glob} with {owner}"));
                    }
                }
            }
        }
        for resource in &resources {
            if occupant.resources.contains(resource) {
                let holder = match occupant.pr {
                    Some(pr) => format!("PR #{pr}"),
                    None => owner.clone(),
                };
                push(format!("resource {resource} held by {holder}"));
            }
        }
    }
    reasons
}

pub struct FootprintConflictRequest<'a> {
    pub snapshot: &'a Snapshot,
    pub config: &'a ForemanConfig,
    pub issue: u64,
    pub pr: Option<u64>,
    pub extra_occupied_issues: &'a HashSet<u64>,
    pub other_running: &'a HashSet<u64>,
}

/// Checks whether an issue (and optional PR) conflicts on file overlaps, hotspots, or serial
/// resources with running issues, extra occupied issues, or open PRs in the snapshot.
pub fn check_footprint_conflicts(
    FootprintConflictRequest {
        snapshot,
        config,
        issue,
        pr,
        extra_occupied_issues,
        other_running,
    }: FootprintConflictRequest<'_>,
) -> Vec<String> {
    let open_by_num: HashMap<u64, &Issue> = snapshot.issues.iter().map(|i| (i.number, i)).collect();
    let mut own_files = Vec::new();
    let mut seen_own_prs = HashSet::new();
    for pull in &snapshot.pull_requests {
        if (pr == Some(pull.number) || pull.closing_issues.contains(&issue))
            && seen_own_prs.insert(pull.number)
        {
            own_files.extend(pull.files.iter().cloned());
        }
    }
    let candidate = match open_by_num
        .get(&issue)
        .and_then(|i| issue_foreman_info(i).1)
    {
        Some(fp) => fp.merge_files(&own_files),
        None if !own_files.is_empty() => LaneFootprint::from_files(own_files),
        None => return Vec::new(),
    };

    let yielded = yielded_issues(snapshot);
    let mut occ_issues = occupied_issues(snapshot, other_running);
    occ_issues.extend(extra_occupied_issues.iter().copied());
    occ_issues.remove(&issue);
    let mut sorted_occ: Vec<u64> = occ_issues.into_iter().collect();
    sorted_occ.sort_unstable();

    let mut checked_prs = HashSet::new();
    let mut occupants = Vec::new();
    for num in sorted_occ {
        let mut files = Vec::new();
        let mut first_pr = None;
        for pull in &snapshot.pull_requests {
            if pull.closing_issues.contains(&num) {
                checked_prs.insert(pull.number);
                first_pr.get_or_insert(pull.number);
                files.extend(pull.files.iter().cloned());
            }
        }
        let open_issue = open_by_num.get(&num).copied();
        let lane = match open_issue.and_then(|i| issue_foreman_info(i).1) {
            Some(fp) => Some(fp.merge_files(&files)),
            None if open_issue.is_some() && other_running.contains(&num) => None,
            None => Some(LaneFootprint::from_files(files.clone())),
        };
        let resources = match &lane {
            Some(fp) => needed_resources(fp, config),
            None => needed_resources(&LaneFootprint::from_files(files), config),
        };
        occupants.push(Occupant {
            issue: Some(num),
            pr: first_pr,
            lane,
            resources,
        });
    }

    for pull in &snapshot.pull_requests {
        if checked_prs.contains(&pull.number)
            || pr == Some(pull.number)
            || pull.closing_issues.contains(&issue)
        {
            continue;
        }
        let open_closing: Vec<u64> = pull
            .closing_issues
            .iter()
            .copied()
            .filter(|num| open_by_num.contains_key(num))
            .collect();
        if !open_closing.is_empty() && open_closing.iter().all(|num| yielded.contains(num)) {
            continue;
        }
        let lane = LaneFootprint::from_files(pull.files.clone());
        let resources = needed_resources(&lane, config);
        occupants.push(Occupant {
            issue: None,
            pr: Some(pull.number),
            lane: Some(lane),
            resources,
        });
    }

    let occ_refs: Vec<&Occupant> = occupants.iter().collect();
    lane_conflicts(&candidate, &occ_refs, config)
}

/// Compares digit runs numerically for milestone titles such as `M2` and `M10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek()
                    && c.is_ascii_digit()
                {
                    na.push(c);
                    ia.next();
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek()
                    && c.is_ascii_digit()
                {
                    nb.push(c);
                    ib.next();
                }
                let va = na.trim_start_matches('0');
                let vb = nb.trim_start_matches('0');
                let ord = va
                    .len()
                    .cmp(&vb.len())
                    .then_with(|| va.cmp(vb))
                    .then_with(|| na.len().cmp(&nb.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                let ord = ca
                    .to_ascii_lowercase()
                    .cmp(&cb.to_ascii_lowercase())
                    .then_with(|| ca.cmp(&cb));
                if ord != Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

fn issue_priority(issue: &Issue) -> u8 {
    for label in &issue.labels {
        let lower = label.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("priority: p")
            && rest.len() == 1
            && let Some(d) = rest.chars().next().and_then(|c| c.to_digit(10))
            && d <= 3
        {
            return d as u8;
        }
    }
    4
}

fn refine_ahead_candidates(
    snapshot: &Snapshot,
    issues: &[&Issue],
    settings: &ForemanConfig,
    pr_by_issue: &HashMap<u64, Vec<&PullRequest>>,
) -> Vec<RefineAheadItem> {
    let mut out = Vec::new();
    for &issue in issues {
        if !issue.has_label("spec: draft")
            && stale_reasons(snapshot, issue, Some(settings)).is_empty()
        {
            continue;
        }
        if issue.blockers_complete == Some(false) {
            continue;
        }
        let open: Vec<_> = issue
            .blocked_by
            .iter()
            .filter(|b| b.state == IssueState::Open)
            .collect();
        if open.is_empty() || open.iter().any(|b| !is_local_blocker(b, &snapshot.repo)) {
            continue;
        }
        let blocked_by_own_design = open.iter().any(|b| {
            snapshot
                .issues
                .iter()
                .find(|item| item.number == b.number)
                .is_some_and(|src| design_for(&src.body) == Some(issue.number))
        });
        if blocked_by_own_design {
            continue;
        }
        let mut blockers: Vec<u64> = open
            .iter()
            .map(|b| b.number)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        blockers.sort_unstable();
        let all_armed = blockers.iter().all(|num| {
            pr_by_issue
                .get(num)
                .is_some_and(|prs| prs.iter().any(|pr| pr.auto_merge))
        });
        if !all_armed {
            continue;
        }
        out.push(RefineAheadItem {
            number: issue.number,
            title: issue.title.clone(),
            blockers,
        });
    }
    out
}

/// Computes the deterministic [`Plan`] for `snapshot` and `inputs`.
pub fn plan_snapshot(snapshot: &Snapshot, inputs: &PlanInputs<'_>) -> Result<Plan, PlanError> {
    plan_with_states(snapshot, inputs).map(|(plan, _)| plan)
}

/// Computes both the [`Plan`] and the underlying derived [`DerivedIssueState`] list.
pub fn plan_with_states(
    snapshot: &Snapshot,
    inputs: &PlanInputs<'_>,
) -> Result<(Plan, Vec<DerivedIssueState>), PlanError> {
    let raw_cfg = inputs
        .override_config
        .or(snapshot.config.as_deref())
        .unwrap_or("");
    let settings = parse_config(raw_cfg)
        .map_err(|e| PlanError(format!("invalid foreman config: {e}; run foreman lint")))?;
    Ok(plan_with_config(snapshot, inputs, &settings))
}

/// Plans with the validated configuration corresponding to the snapshot or input override.
pub fn plan_with_config(
    snapshot: &Snapshot,
    inputs: &PlanInputs<'_>,
    settings: &ForemanConfig,
) -> (Plan, Vec<DerivedIssueState>) {
    let report = lint_snapshot_with_config(
        snapshot,
        inputs.override_config.is_some(),
        Ok(Some(settings.clone())),
    );
    let states = derive_states_from_lint(
        snapshot,
        &report,
        &inputs.running,
        &inputs.today,
        inputs.continues.as_ref(),
    );
    let trust_errors = inputs.scope.is_some() && report.findings.iter().any(repo_plan_error);

    let issues: HashMap<u64, &Issue> = snapshot.issues.iter().map(|i| (i.number, i)).collect();
    let running = running_work(snapshot, settings, &inputs.running, &issues);
    let counts = unblock_counts(&snapshot.issues, &snapshot.repo);
    let effective = inputs.scope.as_ref().map(effective_goal);
    let filter = IssueFilter {
        effective: effective.as_ref(),
        excluded: &inputs.exclude_issues,
    };
    let group = |state| ranked_issues(state, &states, &issues, filter, &counts);

    let exempt = settings.exempt_issues(&snapshot.issues);
    let paused = settings.control_issue.is_some_and(|ctrl| {
        snapshot
            .issues
            .iter()
            .find(|i| i.number == ctrl)
            .is_some_and(|i| i.has_label("foreman: paused"))
    });
    let recovery = plan_recovery(
        recovery_eligibility(snapshot, settings, &exempt),
        effective.as_ref(),
        &inputs.exclude_issues,
    );

    let context = PlanContext {
        inputs,
        settings,
        paused,
        paused_ancestors: paused_by(snapshot, &exempt),
        trust_errors,
        eligible: recovery.eligible.iter().map(|i| i.issue).collect(),
        stop_reason: recovery.stopped.then(|| recovery_stop_reason(&recovery)),
    };
    let admission = admit_ready(&context, &running, &issues, group(DerivedState::Ready));
    let human = group(DerivedState::Human)
        .into_iter()
        .map(plan_item)
        .collect();
    let refinement = plan_refinement(snapshot, &context, &running, &admission, group);

    let mut planned = Plan {
        recovery,
        scope: inputs.scope.clone(),
        goal: None,
        repo: snapshot.repo.clone(),
        today: inputs.today.clone(),
        paused,
        goal_pauses: goal_pauses(snapshot, &exempt)
            .into_iter()
            .map(plan_item)
            .collect(),
        max_parallel: settings.lanes.max_parallel,
        refine_ahead: settings.lanes.refine_ahead,
        running: running.items,
        ready: admission.ready,
        batch: admission.batch,
        refinable: refinement.refinable,
        refine_ahead_candidates: refinement.ahead,
        refinement: refinement.plan,
        paused_refinable: refinement.paused,
        human,
        excluded_labels: Vec::new(),
        ahead_pool: refinement.ahead_pool,
    };
    planned.goal = GoalProgress::new(&planned, snapshot, &states, &report.findings);

    (planned, states)
}

fn plan_recovery(
    mut recovery: RecoveryEligibility,
    effective: Option<&HashSet<u64>>,
    exclude_issues: &HashSet<u64>,
) -> RecoveryEligibility {
    if !exclude_issues.is_empty() {
        recovery
            .eligible
            .retain(|item| !exclude_issues.contains(&item.issue));
    }
    recovery.outside_goal = effective.map(|scope| {
        recovery
            .eligible
            .iter()
            .filter(|item| !scope.contains(&item.issue))
            .cloned()
            .collect()
    });
    recovery
}

struct RunningWork<'a> {
    numbers: HashSet<u64>,
    items: Vec<RunningItem>,
    occupants: Vec<Occupant>,
    pr_by_issue: HashMap<u64, Vec<&'a PullRequest>>,
}

fn running_work<'a>(
    snapshot: &'a Snapshot,
    settings: &ForemanConfig,
    running: &HashSet<u64>,
    issues: &HashMap<u64, &Issue>,
) -> RunningWork<'a> {
    let yielded = yielded_issues(snapshot);
    let running_numbers = occupied_issues(snapshot, running);
    let pr_by_issue = pulls_by_issue(&snapshot.pull_requests, &running_numbers);

    let mut sorted_running: Vec<u64> = running_numbers.iter().copied().collect();
    sorted_running.sort_unstable();

    let mut running_items: Vec<RunningItem> = Vec::new();
    let mut occupants: Vec<Occupant> = Vec::new();

    for number in sorted_running {
        let prs = pr_by_issue.get(&number).map(Vec::as_slice).unwrap_or(&[]);
        let issue = issues.get(&number).copied();
        let lane = issue.and_then(|i| issue_foreman_info(i).1);
        let files: Vec<String> = prs.iter().flat_map(|pr| pr.files.iter().cloned()).collect();

        let footprint = match (issue, lane) {
            (None, _) => Some(LaneFootprint::from_files(files.clone())),
            (Some(_), Some(l)) => Some(l.merge_files(&files)),
            (Some(_), None) if !prs.is_empty() && !running.contains(&number) => {
                Some(LaneFootprint::from_files(files.clone()))
            }
            (Some(_), None) => None,
        };

        let design = issue
            .and_then(|i| design_for(&i.body))
            .map(|product| DesignTarget { product });
        let pr_num = prs.first().map(|pr| pr.number);
        running_items.push(RunningItem {
            design,
            issue: Some(number),
            pr: pr_num,
        });

        let resources = match &footprint {
            Some(fp) => needed_resources(fp, settings),
            None => needed_resources(&LaneFootprint::from_files(files), settings),
        };
        occupants.push(Occupant {
            issue: Some(number),
            pr: pr_num,
            lane: footprint,
            resources,
        });
    }

    for pr in &snapshot.pull_requests {
        if pr
            .closing_issues
            .iter()
            .any(|num| running_numbers.contains(num))
        {
            continue;
        }
        let open_closing: Vec<u64> = pr
            .closing_issues
            .iter()
            .copied()
            .filter(|num| issues.contains_key(num))
            .collect();
        if !open_closing.is_empty() && open_closing.iter().all(|num| yielded.contains(num)) {
            continue;
        }
        running_items.push(RunningItem {
            design: None,
            issue: None,
            pr: Some(pr.number),
        });
        let lane = LaneFootprint::from_files(pr.files.clone());
        let resources = needed_resources(&lane, settings);
        occupants.push(Occupant {
            issue: None,
            pr: Some(pr.number),
            lane: Some(lane),
            resources,
        });
    }

    RunningWork {
        numbers: running_numbers,
        items: running_items,
        occupants,
        pr_by_issue,
    }
}

fn pulls_by_issue<'a>(
    pulls: &'a [PullRequest],
    issues: &HashSet<u64>,
) -> HashMap<u64, Vec<&'a PullRequest>> {
    let mut by_issue: HashMap<u64, Vec<&PullRequest>> = HashMap::new();
    for pr in pulls {
        for &num in &pr.closing_issues {
            if issues.contains(&num) {
                by_issue.entry(num).or_default().push(pr);
            }
        }
    }
    by_issue
}

#[derive(Clone, Copy)]
struct IssueFilter<'a> {
    effective: Option<&'a HashSet<u64>>,
    excluded: &'a HashSet<u64>,
}

fn ranked_issues<'a>(
    target: DerivedState,
    states: &[DerivedIssueState],
    issues: &HashMap<u64, &'a Issue>,
    filter: IssueFilter<'_>,
    counts: &HashMap<u64, usize>,
) -> Vec<&'a Issue> {
    let mut items: Vec<&Issue> = states
        .iter()
        .filter(|entry| {
            entry.state == target
                && !filter.excluded.contains(&entry.number)
                && filter
                    .effective
                    .is_none_or(|eff| eff.contains(&entry.number))
        })
        .filter_map(|entry| issues.get(&entry.number).copied())
        .collect();
    items.sort_by(|a, b| {
        issue_priority(a)
            .cmp(&issue_priority(b))
            .then_with(
                || match (open_milestone_title(a), open_milestone_title(b)) {
                    (None, None) => Ordering::Equal,
                    (None, Some(_)) => Ordering::Greater,
                    (Some(_), None) => Ordering::Less,
                    (Some(ta), Some(tb)) => natural_cmp(ta, tb),
                },
            )
            .then_with(|| {
                let ca = counts.get(&a.number).copied().unwrap_or(0);
                let cb = counts.get(&b.number).copied().unwrap_or(0);
                cb.cmp(&ca)
            })
            .then_with(|| {
                let da = issue_foreman_info(a).0;
                let db = issue_foreman_info(b).0;
                match (da.as_deref(), db.as_deref()) {
                    (None, None) => Ordering::Equal,
                    (None, Some(_)) => Ordering::Greater,
                    (Some(_), None) => Ordering::Less,
                    (Some(sa), Some(sb)) => sa.cmp(sb),
                }
            })
            .then_with(|| a.number.cmp(&b.number))
    });
    items
}

fn open_milestone_title(issue: &Issue) -> Option<&str> {
    issue
        .milestone
        .as_ref()
        .filter(|m| m.state == IssueState::Open)
        .map(|m| m.title.as_str())
}

struct PlanContext<'a> {
    inputs: &'a PlanInputs<'a>,
    settings: &'a ForemanConfig,
    paused: bool,
    paused_ancestors: HashMap<u64, u64>,
    trust_errors: bool,
    eligible: HashSet<u64>,
    stop_reason: Option<String>,
}

impl PlanContext<'_> {
    fn issue_hold(&self, issue: u64) -> Option<String> {
        let budget = self.inputs.budgets.get(&issue);
        if self.trust_errors {
            Some("repository lint errors".to_owned())
        } else if let Some(refusal) = budget.and_then(AttemptBudget::refusal) {
            Some(refusal)
        } else if self.inputs.freshness_unavailable.contains(&issue) {
            Some("lane base freshness comparison unavailable".to_owned())
        } else if self.inputs.failed.contains(&issue) && budget.is_none() {
            Some("lane failed at the attempt limit".to_owned())
        } else if self.paused {
            Some("paused".to_owned())
        } else if let Some(ancestor) = self.paused_ancestors.get(&issue) {
            Some(format!("paused by #{ancestor}"))
        } else if !self.eligible.contains(&issue) {
            self.stop_reason.clone()
        } else {
            None
        }
    }

    fn may_refine(&self, issue: u64) -> bool {
        self.inputs.scope.is_none() || !self.inputs.failed.contains(&issue)
    }
}

struct Admission {
    ready: Vec<ReadyItem>,
    batch: Vec<u64>,
    occupants: Vec<Occupant>,
}

fn admit_ready(
    context: &PlanContext<'_>,
    running: &RunningWork<'_>,
    issues: &HashMap<u64, &Issue>,
    candidates: Vec<&Issue>,
) -> Admission {
    let mut ready: Vec<ReadyItem> = Vec::new();
    let mut batch: Vec<u64> = Vec::new();
    let mut batch_occupants = Vec::new();
    let mut exclusive = context.inputs.load.as_ref().and_then(|load| {
        load.running
            .iter()
            .copied()
            .filter(|n| issues.get(n).is_some_and(|i| declares_bounded_run(&i.body)))
            .min()
    });

    for issue in candidates {
        let product = design_for(&issue.body);
        let lane = issue_foreman_info(issue).1;
        let continuing = context
            .inputs
            .continues
            .as_ref()
            .is_some_and(|c| c.pr_by_issue.contains_key(&issue.number));
        let new_in_batch = batch
            .iter()
            .filter(|n| !running.numbers.contains(n))
            .count();
        let occupied_slots = running.numbers.len() + new_in_batch;

        let mut reasons = if let Some(hold) = context.issue_hold(issue.number) {
            vec![hold]
        } else if let Some(ref l) = lane {
            let active_occ: Vec<&Occupant> = running
                .occupants
                .iter()
                .chain(&batch_occupants)
                .filter(|occ| !continuing || occ.issue != Some(issue.number))
                .collect();
            lane_conflicts(l, &active_occ, context.settings)
        } else {
            vec!["missing lane spec".to_owned()]
        };

        let effective_occupied = occupied_slots.saturating_sub(usize::from(continuing));
        if reasons.is_empty() {
            if effective_occupied >= context.settings.lanes.max_parallel {
                reasons.push(format!(
                    "slot limit ({occupied_slots}/{})",
                    context.settings.lanes.max_parallel
                ));
            } else {
                reasons.extend(load_hold(context, issue, product, batch.len(), exclusive));
            }
        }

        let admitted = reasons.is_empty();
        ready.push(ReadyItem {
            design: product.map(|p| DesignTarget { product: p }),
            budget: None,
            number: issue.number,
            title: issue.title.clone(),
            admitted,
            reasons,
        });
        if admitted {
            batch.push(issue.number);
            if context.inputs.load.is_some() && declares_bounded_run(&issue.body) {
                exclusive = Some(issue.number);
            }
            if !continuing && let Some(l) = lane {
                batch_occupants.push(Occupant::declared(issue.number, l, context.settings));
            }
        }
    }

    Admission {
        ready,
        batch,
        occupants: batch_occupants,
    }
}

fn load_hold(
    context: &PlanContext<'_>,
    issue: &Issue,
    design_for: Option<u64>,
    batch_size: usize,
    exclusive: Option<u64>,
) -> Option<String> {
    let load = context.inputs.load.as_ref()?;
    let capacity = if design_for.is_none() {
        load.capacity.as_ref()
    } else {
        load.designer_capacity.as_ref()
    };
    if let Some(c) = capacity
        && !c.available
    {
        Some(c.reason.clone())
    } else if let Some(ex) = exclusive {
        Some(format!("exclusive run by #{ex}"))
    } else if let Some(diag) = load.diagnostics.first() {
        Some(format!("exclusive run by run-diagnostic on {}", diag.repo))
    } else if declares_bounded_run(&issue.body) && (!load.running.is_empty() || batch_size > 0) {
        Some("bounded run needs an idle machine".to_owned())
    } else if let Some(max_running) = context.settings.lanes.max_running
        && load.running.len() + batch_size >= max_running
    {
        Some(format!(
            "running limit ({}/{max_running})",
            load.running.len() + batch_size
        ))
    } else {
        None
    }
}

struct Refinement {
    refinable: Vec<PlanItem>,
    ahead: Vec<RefineAheadItem>,
    ahead_pool: AheadPool,
    plan: RefinementPlan,
    paused: Vec<PausedRefinableItem>,
}

fn plan_refinement<'a>(
    snapshot: &Snapshot,
    context: &PlanContext<'_>,
    running: &RunningWork<'_>,
    admission: &Admission,
    group: impl Fn(DerivedState) -> Vec<&'a Issue>,
) -> Refinement {
    let refinable: Vec<&Issue> = if context.trust_errors {
        Vec::new()
    } else {
        group(DerivedState::Refinable)
            .into_iter()
            .filter(|issue| context.may_refine(issue.number))
            .collect()
    };
    let active_refinable = refinable
        .iter()
        .copied()
        .filter(|issue| !context.paused_ancestors.contains_key(&issue.number));
    let active: Vec<&Occupant> = running
        .occupants
        .iter()
        .chain(&admission.occupants)
        .collect();
    let is_disjoint = |issue: &Issue| {
        issue_foreman_info(issue)
            .1
            .is_none_or(|lane| lane_conflicts(&lane, &active, context.settings).is_empty())
    };
    let (launchable, delayed): (Vec<_>, Vec<_>) =
        active_refinable.partition(|issue| is_disjoint(issue));

    let (total, lookahead) = refinement_capacity(context.settings, running, admission);

    let blocked_for_ahead: Vec<&Issue> = if context.trust_errors {
        Vec::new()
    } else {
        group(DerivedState::Blocked)
            .into_iter()
            .filter(|issue| {
                !context.paused_ancestors.contains_key(&issue.number)
                    && context.may_refine(issue.number)
                    && is_disjoint(issue)
            })
            .collect()
    };
    let mut ahead = refine_ahead_candidates(
        snapshot,
        &blocked_for_ahead,
        context.settings,
        &running.pr_by_issue,
    );
    let ahead_pool = if context.paused || lookahead == 0 {
        AheadPool::default()
    } else {
        AheadPool {
            ranked: ahead.iter().map(|item| item.number).collect(),
            lookahead,
        }
    };
    ahead.truncate(lookahead.min(total.saturating_sub(launchable.len())));

    let plan = if context.paused {
        RefinementPlan {
            count: 0,
            candidates: Vec::new(),
        }
    } else {
        let candidates = launchable
            .iter()
            .map(|i| i.number)
            .chain(ahead.iter().map(|a| a.number))
            .collect();
        RefinementPlan {
            count: total,
            candidates,
        }
    };

    Refinement {
        refinable: launchable
            .into_iter()
            .chain(delayed)
            .map(plan_item)
            .collect(),
        ahead,
        ahead_pool,
        plan,
        paused: paused_refinable_items(&refinable, &context.paused_ancestors),
    }
}

/// Returns the total refinement capacity and the part that refine-ahead may use.
fn refinement_capacity(
    settings: &ForemanConfig,
    running: &RunningWork<'_>,
    admission: &Admission,
) -> (usize, usize) {
    let batch_new_count = admission
        .batch
        .iter()
        .filter(|n| !running.numbers.contains(n))
        .count();
    let free = settings.lanes.max_parallel as isize
        - running.numbers.len() as isize
        - batch_new_count as isize;
    let unadmitted_ready = admission.ready.iter().filter(|r| !r.admitted).count();
    let lookahead = settings.lanes.refine_ahead.saturating_sub(unadmitted_ready);
    ((free + lookahead as isize).max(0) as usize, lookahead)
}

fn paused_refinable_items(
    refinable: &[&Issue],
    ancestors: &HashMap<u64, u64>,
) -> Vec<PausedRefinableItem> {
    refinable
        .iter()
        .filter_map(|issue| {
            let ancestor = ancestors.get(&issue.number)?;
            Some(PausedRefinableItem {
                number: issue.number,
                title: issue.title.clone(),
                reasons: vec![format!("paused by #{ancestor}")],
            })
        })
        .collect()
}

fn plan_item(issue: &Issue) -> PlanItem {
    PlanItem {
        number: issue.number,
        title: issue.title.clone(),
    }
}
