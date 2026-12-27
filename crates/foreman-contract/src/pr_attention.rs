//! Evaluates pull-request attention from current evidence and an injected clock.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use foreman_protocol::gates::{GateState, GateStatus, VerificationGate, all_gates_passed};
use foreman_protocol::{LaneState, MergeableLocal, PrAttentionReason};
use serde::{Deserialize, Serialize};

use crate::config::ForemanConfig;
use crate::health::{WatchCheck, is_failure_state, is_pass_state};

/// Grace period in minutes after lane exit before `required-check-missing` fires.
pub const MISSING_CHECK_GRACE_MINUTES: i64 = 5;

/// Grace period in minutes after disarming before `clean-disarmed` fires.
pub const CLEAN_DISARMED_GRACE_MINUTES: i64 = 5;

/// Gate labels that suppress `clean-disarmed` attention.
pub const GATE_LABELS: [&str; 4] = [
    "needs: decision",
    "needs: human",
    "needs: approval",
    "foreman: hold",
];

/// Returns true when `label` is a gate label (case-insensitive).
pub fn is_gate_label(label: &str) -> bool {
    GATE_LABELS.iter().any(|g| label.eq_ignore_ascii_case(g))
}

/// Extracts the issue number from a canonical branch name `<type>/<issue>-<slug>`.
pub fn branch_issue(head_ref_name: &str) -> Option<u64> {
    let caps = static_regex!(r"^[a-z]+/([1-9]\d*)-[^/]+$").captures(head_ref_name)?;
    caps[1].parse::<u64>().ok()
}

/// Decodes a GraphQL `closingIssuesReferences` connection for `repo`.
///
/// Returns `(same_repo_issues, complete)`. `complete` is `true` only when `pageInfo.hasNextPage`
/// is explicitly `false` and every node is a valid non-null issue reference with `number > 0` and
/// a non-empty `repository.nameWithOwner`.
pub fn decode_closing_issues_connection(
    raw: Option<&serde_json::Value>,
    repo: &str,
) -> (Vec<u64>, bool) {
    let Some(obj) = raw.and_then(serde_json::Value::as_object) else {
        return (Vec::new(), false);
    };
    let has_next_page = obj
        .get("pageInfo")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(serde_json::Value::as_bool);
    let Some(nodes) = obj.get("nodes").and_then(serde_json::Value::as_array) else {
        return (Vec::new(), false);
    };
    let mut complete = has_next_page == Some(false);
    let mut issues = Vec::new();
    for item in nodes {
        let Some(node) = item.as_object() else {
            complete = false;
            continue;
        };
        let Some(number) = node
            .get("number")
            .and_then(serde_json::Value::as_u64)
            .filter(|&n| n > 0)
        else {
            complete = false;
            continue;
        };
        match node
            .get("repository")
            .and_then(|r| r.get("nameWithOwner"))
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
        {
            Some(owner_repo) => {
                if owner_repo.eq_ignore_ascii_case(repo) {
                    issues.push(number);
                }
            }
            None => {
                complete = false;
                issues.push(number);
            }
        }
    }
    issues.sort_unstable();
    issues.dedup();
    (issues, complete)
}

/// Previously observed open armed pull request metadata.
#[derive(Debug, Clone, Copy)]
pub struct ArmedPullObserved<'a> {
    pub head_sha: &'a str,
    pub branch: &'a str,
    pub updated_at: i64,
    pub closing_issues: &'a [u64],
}

/// Live GitHub pull request metadata used to verify protective scope fail-closed.
#[derive(Debug, Clone, Copy)]
pub struct ArmedPullLive<'a> {
    pub open: bool,
    pub head_sha: &'a str,
    pub branch: &'a str,
    pub updated_at: i64,
    pub closing_issues: &'a [u64],
    pub complete: bool,
}

/// Fail-closed protective scope check shared by `foremand` and `foreman-coordinatord`.
///
/// Returns `None` when the armed PR must be protected immediately (stale, incomplete, missing
/// links, mismatched head/branch, or plausibly matching an unbound local lane). Returns
/// `Some(linked)` with the complete union of closing and branch issues when the caller only needs
/// to check those issues' live labels against its protective scope.
pub fn armed_pull_linked_issues(
    observed: &ArmedPullObserved<'_>,
    live: &ArmedPullLive<'_>,
    unbound_lane_issues: &BTreeSet<u64>,
) -> Option<BTreeSet<u64>> {
    if !live.open
        || !live.complete
        || live.head_sha.is_empty()
        || observed.head_sha.is_empty()
        || !live.head_sha.eq_ignore_ascii_case(observed.head_sha)
        || observed.updated_at <= 0
        || live.updated_at < observed.updated_at
        || live.branch.is_empty()
        || observed.branch.is_empty()
        || live.branch != observed.branch
        || live.closing_issues.is_empty()
    {
        return None;
    }
    let mut linked: BTreeSet<u64> = live.closing_issues.iter().copied().collect();
    linked.extend(observed.closing_issues.iter().copied());
    if let Some(num) = branch_issue(live.branch) {
        linked.insert(num);
    }
    if linked.iter().any(|num| unbound_lane_issues.contains(num)) {
        return None;
    }
    Some(linked)
}

/// Discriminated lifecycle view of a lane for PR attention evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneViewState {
    Running,
    ParkedArmed {
        parked_at: Option<DateTime<Utc>>,
        attempts: Option<u64>,
    },
    Exited {
        exited_at: Option<DateTime<Utc>>,
        attempts: Option<u64>,
    },
    /// Terminal lane after a handback or failure.
    Terminated {
        attempts: Option<u64>,
    },
    None,
}

/// Per-issue lane view passed to [`evaluate_pr_attention`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneView {
    pub issue: u64,
    pub state: LaneViewState,
}

impl LaneView {
    /// Builds a [`LaneView`] from a frozen protocol [`LaneState`].
    pub fn from_protocol_state(
        issue: u64,
        lane_state: LaneState,
        ended_at: Option<DateTime<Utc>>,
        attempts: Option<u64>,
    ) -> Self {
        let state = match lane_state {
            LaneState::Starting | LaneState::Running | LaneState::Resuming => {
                LaneViewState::Running
            }
            LaneState::ParkedArmed => LaneViewState::ParkedArmed {
                parked_at: ended_at,
                attempts,
            },
            LaneState::Exited => LaneViewState::Exited {
                exited_at: ended_at,
                attempts,
            },
            LaneState::Merged | LaneState::Retired => LaneViewState::None,
        };
        Self { issue, state }
    }

    /// Returns whether this lane counts as an exited/parked non-running lane for
    /// `review-blocked` and `required-check-missing`.
    pub fn is_inactive_waiting(&self) -> bool {
        matches!(
            self.state,
            LaneViewState::ParkedArmed { .. } | LaneViewState::Exited { .. }
        )
    }

    /// Returns the exit/park timestamp used for `required-check-missing` grace calculation.
    pub fn inactive_since(&self) -> Option<DateTime<Utc>> {
        match self.state {
            LaneViewState::ParkedArmed { parked_at, .. } => parked_at,
            LaneViewState::Exited { exited_at, .. } => exited_at,
            _ => None,
        }
    }

    /// Returns the recorded attempt count for fingerprinting.
    pub fn attempts(&self) -> Option<u64> {
        match self.state {
            LaneViewState::ParkedArmed { attempts, .. }
            | LaneViewState::Exited { attempts, .. }
            | LaneViewState::Terminated { attempts } => attempts,
            LaneViewState::Running | LaneViewState::None => None,
        }
    }
}

/// Summarized owner lane status on an attention record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerLaneState {
    Running,
    ParkedArmed,
    Exited,
    None,
}

/// Issue and lane ownership resolved for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionOwner {
    pub issues: Vec<u64>,
    pub lane: OwnerLaneState,
}

/// Late-conflict disarm suppression marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateConflictDisarm {
    pub pr: u64,
    pub head: String,
    pub held: bool,
}

/// Pull request snapshot observed during a watch/poll cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPull {
    pub number: u64,
    pub head_ref_name: String,
    pub head_oid: String,
    pub created_at: DateTime<Utc>,
    pub merged_at: Option<DateTime<Utc>>,
    pub closing_issues: Vec<u64>,
    pub auto_merge: bool,
    pub disabled_at: Option<DateTime<Utc>>,
    pub review_rounds: u64,
    pub head_checks: Vec<WatchCheck>,
    pub changes_requested: bool,
    pub changes_requested_at: Option<DateTime<Utc>>,
    /// GitHub GraphQL `mergeStateStatus` (e.g. `CLEAN`, `DIRTY`, `CONFLICTING`, `BLOCKED`).
    pub merge_state_status: Option<String>,
    /// Local `git merge-tree` verdict computed without relying on GitHub's async mergeable field.
    pub mergeable_local: MergeableLocal,
}

/// Pure input bundle for [`evaluate_pr_attention`].
#[derive(Debug, Clone, Default)]
pub struct AttentionInput {
    pub open_pulls: Vec<WatchPull>,
    pub lanes: Vec<LaneView>,
    pub running: HashSet<u64>,
    pub gates: HashMap<u64, Vec<String>>,
    pub late_conflict_disarms: Vec<LateConflictDisarm>,
}

/// Discriminated union carrying reason-specific fields for a PR attention finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum PrAttentionDetail {
    Disarmed {
        minutes: i64,
        alert: bool,
        limit: u64,
    },
    CleanDisarmed,
    ReviewRoundsExceeded {
        rounds: u64,
        limit: u64,
    },
    ReviewBlocked {
        exited_issues: Vec<u64>,
    },
    ReviewStalled {
        minutes: i64,
        limit: u64,
        since: String,
    },
    RequiredCheckMissing {
        missing: Vec<String>,
        exited_issues: Vec<u64>,
    },
    Conflicting {
        mergeable_local: MergeableLocal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_state_status: Option<String>,
    },
}

impl PrAttentionDetail {
    /// Returns the frozen protocol [`PrAttentionReason`] discriminant.
    pub const fn reason(&self) -> PrAttentionReason {
        match self {
            Self::Disarmed { .. } => PrAttentionReason::Disarmed,
            Self::CleanDisarmed => PrAttentionReason::CleanDisarmed,
            Self::ReviewRoundsExceeded { .. } => PrAttentionReason::ReviewRoundsExceeded,
            Self::ReviewBlocked { .. } => PrAttentionReason::ReviewBlocked,
            Self::ReviewStalled { .. } => PrAttentionReason::ReviewStalled,
            Self::RequiredCheckMissing { .. } => PrAttentionReason::RequiredCheckMissing,
            Self::Conflicting { .. } => PrAttentionReason::Conflicting,
        }
    }
}

/// Single pull-request attention record produced by [`evaluate_pr_attention`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrAttention {
    pub pr: u64,
    pub head: String,
    pub owner: AttentionOwner,
    #[serde(flatten)]
    pub detail: PrAttentionDetail,
}

impl PrAttention {
    pub const fn reason(&self) -> PrAttentionReason {
        self.detail.reason()
    }
}

const fn reason_rank(reason: PrAttentionReason) -> u8 {
    match reason {
        PrAttentionReason::Disarmed => 0,
        PrAttentionReason::CleanDisarmed => 1,
        PrAttentionReason::ReviewRoundsExceeded => 2,
        PrAttentionReason::ReviewBlocked => 3,
        PrAttentionReason::ReviewStalled => 4,
        PrAttentionReason::RequiredCheckMissing => 5,
        PrAttentionReason::Conflicting => 6,
    }
}

/// Resolves the owning issues and summarized lane state for `pr`.
pub fn attention_owner(pr: &WatchPull, lanes: &[LaneView]) -> AttentionOwner {
    let fallback = branch_issue(&pr.head_ref_name);
    let mut issues: Vec<u64> = if !pr.closing_issues.is_empty() {
        pr.closing_issues
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    } else if let Some(fb) = fallback
        && lanes.iter().any(|l| l.issue == fb)
    {
        vec![fb]
    } else {
        Vec::new()
    };
    issues.sort_unstable();

    let mut has_running = false;
    let mut has_parked = false;
    let mut has_exited = false;
    for issue in &issues {
        if let Some(lane) = lanes.iter().find(|l| l.issue == *issue) {
            match lane.state {
                LaneViewState::Running => has_running = true,
                LaneViewState::ParkedArmed { .. } => has_parked = true,
                LaneViewState::Exited { .. } | LaneViewState::Terminated { .. } => {
                    has_exited = true;
                }
                LaneViewState::None => {}
            }
        }
    }

    let lane = if has_running {
        OwnerLaneState::Running
    } else if has_parked {
        OwnerLaneState::ParkedArmed
    } else if has_exited {
        OwnerLaneState::Exited
    } else {
        OwnerLaneState::None
    };

    AttentionOwner { issues, lane }
}

fn has_late_conflict_marker(pr: &WatchPull, markers: &[LateConflictDisarm]) -> bool {
    markers
        .iter()
        .any(|m| m.pr == pr.number && (m.held || m.head == pr.head_oid))
}

/// Interprets an already normalized check-run state.
pub fn check_gate_state(state: &str) -> GateState {
    match state {
        "SUCCESS" => GateState::Passed,
        state if is_failure_state(state) => GateState::Failed,
        state if is_pass_state(state) => GateState::Waived,
        _ => GateState::Pending,
    }
}

/// Projects checks in required order. A missing check is pending without head evidence.
pub fn required_verification_gates<'a>(
    required: &[String],
    head: &str,
    checks: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> Vec<GateStatus> {
    required
        .iter()
        .map(|name| {
            let observed = checks
                .clone()
                .filter(|(check, _)| *check == name.as_str())
                .map(|(_, state)| check_gate_state(state))
                .reduce(|left, right| match (left, right) {
                    (GateState::Failed, _) | (_, GateState::Failed) => GateState::Failed,
                    (GateState::Pending, _) | (_, GateState::Pending) => GateState::Pending,
                    (GateState::Passed, _) | (_, GateState::Passed) => GateState::Passed,
                    _ => GateState::Waived,
                });
            GateStatus {
                gate: VerificationGate::from_check_name(name),
                head_sha: observed.map(|_| head.to_owned()),
                state: observed.unwrap_or(GateState::Pending),
                lacks: Vec::new(),
                artifacts_url: None,
            }
        })
        .collect()
}

/// Returns whether a pull request has a merge conflict based on either local
/// `git merge-tree` (`MergeableLocal::Conflicting`) or GitHub's `DIRTY`/`CONFLICTING` status.
pub fn is_pr_conflicting(pr: &WatchPull) -> bool {
    if pr.mergeable_local == MergeableLocal::Conflicting {
        return true;
    }
    pr.merge_state_status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("DIRTY") || s.eq_ignore_ascii_case("CONFLICTING"))
}

fn pr_closing_or_branch(pr: &WatchPull) -> Vec<u64> {
    if !pr.closing_issues.is_empty() {
        pr.closing_issues.clone()
    } else {
        branch_issue(&pr.head_ref_name).into_iter().collect()
    }
}

/// Evaluates pull requests at `now`, ordered by attention reason and PR number.
pub fn evaluate_pr_attention(
    input: &AttentionInput,
    config: &ForemanConfig,
    now: DateTime<Utc>,
) -> Vec<PrAttention> {
    let evaluation = PullEvaluation::new(input, config, now);
    let mut records: Vec<PrAttention> = Vec::new();
    for pr in &input.open_pulls {
        evaluation.record(pr, &mut records);
    }

    records.sort_by(|a, b| {
        reason_rank(a.reason())
            .cmp(&reason_rank(b.reason()))
            .then_with(|| a.pr.cmp(&b.pr))
    });
    records
}

/// Returns the next instant after `now` at which [`evaluate_pr_attention`] reports another
/// reason for the same `input`. It covers the rules in `PullEvaluation::timed`, so a new
/// time-based rule belongs there.
pub fn next_attention_change(
    input: &AttentionInput,
    config: &ForemanConfig,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let evaluation = PullEvaluation::new(input, config, now);
    input
        .open_pulls
        .iter()
        .flat_map(|pr| evaluation.timed(pr, &evaluation.facts(pr)))
        .map(|finding| finding.due)
        .filter(|due| *due > now)
        .min()
}

struct LaneActivity {
    inactive_waiting: HashSet<u64>,
    inactive_since: HashMap<u64, DateTime<Utc>>,
    live: HashSet<u64>,
}

impl LaneActivity {
    fn new(input: &AttentionInput) -> Self {
        let inactive_waiting: HashSet<u64> = input
            .lanes
            .iter()
            .filter(|l| l.is_inactive_waiting())
            .map(|l| l.issue)
            .collect();
        let inactive_since: HashMap<u64, DateTime<Utc>> = input
            .lanes
            .iter()
            .filter_map(|l| l.inactive_since().map(|ts| (l.issue, ts)))
            .collect();
        let mut live_issues: HashSet<u64> = input.running.clone();
        for lane in &input.lanes {
            if matches!(lane.state, LaneViewState::Running) {
                live_issues.insert(lane.issue);
            }
        }
        Self {
            inactive_waiting,
            inactive_since,
            live: live_issues,
        }
    }
}

struct PullEvaluation<'a> {
    input: &'a AttentionInput,
    config: &'a ForemanConfig,
    now: DateTime<Utc>,
    lanes: LaneActivity,
}

struct PullFacts {
    owner: AttentionOwner,
    late_conflict: bool,
    required_gates: Vec<GateStatus>,
}

struct TimedFinding {
    due: DateTime<Utc>,
    detail: PrAttentionDetail,
}

fn threshold(since: DateTime<Utc>, minutes: impl TryInto<i64>) -> Option<DateTime<Utc>> {
    since.checked_add_signed(TimeDelta::try_minutes(minutes.try_into().ok()?)?)
}

impl<'a> PullEvaluation<'a> {
    fn new(input: &'a AttentionInput, config: &'a ForemanConfig, now: DateTime<Utc>) -> Self {
        Self {
            input,
            config,
            now,
            lanes: LaneActivity::new(input),
        }
    }

    fn facts(&self, pr: &WatchPull) -> PullFacts {
        PullFacts {
            owner: attention_owner(pr, &self.input.lanes),
            late_conflict: has_late_conflict_marker(pr, &self.input.late_conflict_disarms),
            required_gates: required_verification_gates(
                &self.config.merge.required_checks,
                &pr.head_oid,
                pr.head_checks
                    .iter()
                    .map(|check| (check.name.as_str(), check.state.as_str())),
            ),
        }
    }

    fn timed(
        &self,
        pr: &WatchPull,
        facts: &PullFacts,
    ) -> impl Iterator<Item = TimedFinding> + use<> {
        [
            self.disarmed_alert(pr, facts),
            self.clean_disarmed(pr, facts),
            self.review_stalled(pr, facts),
            self.missing_required_checks(pr, facts),
        ]
        .into_iter()
        .flatten()
    }

    fn record(&self, pr: &WatchPull, records: &mut Vec<PrAttention>) {
        let facts = self.facts(pr);
        let make = |detail: PrAttentionDetail| PrAttention {
            pr: pr.number,
            head: pr.head_oid.clone(),
            owner: facts.owner.clone(),
            detail,
        };
        records.extend(
            self.timed(pr, &facts)
                .filter(|finding| finding.due <= self.now)
                .map(|finding| make(finding.detail)),
        );

        let round_limit = self.config.lanes.review_round_alert;
        if pr.review_rounds > round_limit {
            records.push(make(PrAttentionDetail::ReviewRoundsExceeded {
                rounds: pr.review_rounds,
                limit: round_limit,
            }));
        }

        records.extend(review_blocked(pr, &self.lanes, &facts.required_gates).map(&make));

        if is_pr_conflicting(pr) {
            records.push(make(PrAttentionDetail::Conflicting {
                mergeable_local: pr.mergeable_local,
                merge_state_status: pr.merge_state_status.clone(),
            }));
        }
    }

    fn minutes_since(&self, since: DateTime<Utc>) -> i64 {
        (self.now - since).num_seconds().div_euclid(60)
    }

    fn disarmed_alert(&self, pr: &WatchPull, facts: &PullFacts) -> Option<TimedFinding> {
        if pr.auto_merge || facts.late_conflict {
            return None;
        }
        let since = pr.disabled_at.unwrap_or(pr.created_at);
        let limit = self.config.lanes.disarmed_alert_minutes;
        Some(TimedFinding {
            due: threshold(since, limit)?,
            detail: PrAttentionDetail::Disarmed {
                minutes: self.minutes_since(since),
                alert: true,
                limit,
            },
        })
    }

    fn clean_disarmed(&self, pr: &WatchPull, facts: &PullFacts) -> Option<TimedFinding> {
        if pr.auto_merge
            || pr.merge_state_status.as_deref() != Some("CLEAN")
            || pr.changes_requested
            || facts.late_conflict
        {
            return None;
        }
        let closing = pr_closing_or_branch(pr);
        let gated = closing.iter().any(|issue| {
            self.input
                .gates
                .get(issue)
                .is_some_and(|labels| labels.iter().any(|l| is_gate_label(l)))
        });
        let has_known_lane = closing.iter().any(|issue| {
            self.input
                .lanes
                .iter()
                .find(|l| l.issue == *issue)
                .is_some_and(|l| !matches!(l.state, LaneViewState::None))
        });
        let clean = !gated
            && has_known_lane
            && !facts.required_gates.is_empty()
            && all_gates_passed(&facts.required_gates);
        clean.then_some(TimedFinding {
            due: threshold(pr.disabled_at?, CLEAN_DISARMED_GRACE_MINUTES)?,
            detail: PrAttentionDetail::CleanDisarmed,
        })
    }

    fn review_stalled(&self, pr: &WatchPull, facts: &PullFacts) -> Option<TimedFinding> {
        if !pr.auto_merge || !pr.changes_requested || facts.owner.lane != OwnerLaneState::Running {
            return None;
        }
        let since = pr.changes_requested_at?;
        let limit = self.config.lanes.review_stalled_minutes;
        Some(TimedFinding {
            due: threshold(since, limit)?,
            detail: PrAttentionDetail::ReviewStalled {
                minutes: self.minutes_since(since),
                limit,
                since: since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        })
    }

    fn missing_required_checks(&self, pr: &WatchPull, facts: &PullFacts) -> Option<TimedFinding> {
        let closing = pr_closing_or_branch(pr);
        if !pr.auto_merge || closing.iter().any(|issue| self.lanes.live.contains(issue)) {
            return None;
        }
        let exits: BTreeMap<u64, DateTime<Utc>> = closing
            .into_iter()
            .filter_map(|issue| Some((issue, *self.lanes.inactive_since.get(&issue)?)))
            .collect();
        let latest_exit = exits.values().max()?;
        let local_pr_check = self.config.pr_check.as_ref().map(|pc| pc.name.as_str());
        let missing: Vec<String> = facts
            .required_gates
            .iter()
            .filter(|status| {
                status.head_sha.is_none() && Some(status.gate.check_name.as_str()) != local_pr_check
            })
            .map(|status| status.gate.check_name.clone())
            .collect();
        if missing.is_empty() {
            return None;
        }
        Some(TimedFinding {
            due: threshold(*latest_exit, MISSING_CHECK_GRACE_MINUTES)?,
            detail: PrAttentionDetail::RequiredCheckMissing {
                missing,
                exited_issues: exits.into_keys().collect(),
            },
        })
    }
}

fn review_blocked(
    pr: &WatchPull,
    lanes: &LaneActivity,
    required_gates: &[GateStatus],
) -> Option<PrAttentionDetail> {
    if pr.auto_merge {
        let mut exited_issues: Vec<u64> = pr_closing_or_branch(pr)
            .into_iter()
            .filter(|issue| lanes.inactive_waiting.contains(issue))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        exited_issues.sort_unstable();
        if !exited_issues.is_empty() {
            let failed_required = required_gates
                .iter()
                .any(|gate| gate.state == GateState::Failed);
            if failed_required || pr.changes_requested {
                return Some(PrAttentionDetail::ReviewBlocked { exited_issues });
            }
        }
    }
    None
}

/// Computes a stable deduplication fingerprint for a [`PrAttention`] record.
pub fn attention_fingerprint(record: &PrAttention, input: &AttentionInput) -> String {
    let pr = input.open_pulls.iter().find(|p| p.number == record.pr);
    let discriminator = match &record.detail {
        PrAttentionDetail::Disarmed { alert, .. } => {
            let ts = pr
                .map(|p| {
                    p.disabled_at
                        .unwrap_or(p.created_at)
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                })
                .unwrap_or_default();
            format!("{ts}:{alert}")
        }
        PrAttentionDetail::ReviewStalled { since, .. } => format!("{}@{since}", record.head),
        PrAttentionDetail::ReviewRoundsExceeded { .. } => String::new(),
        PrAttentionDetail::Conflicting { .. } => record.head.clone(),
        PrAttentionDetail::CleanDisarmed
        | PrAttentionDetail::ReviewBlocked { .. }
        | PrAttentionDetail::RequiredCheckMissing { .. } => {
            let is_clean = matches!(record.detail, PrAttentionDetail::CleanDisarmed);
            let lane_parts: Vec<String> = record
                .owner
                .issues
                .iter()
                .filter_map(|issue| {
                    let lane = input.lanes.iter().find(|l| l.issue == *issue)?;
                    let counted = if is_clean {
                        !matches!(lane.state, LaneViewState::None)
                    } else {
                        lane.is_inactive_waiting()
                    };
                    counted.then(|| format!("{}.{}", lane.issue, lane.attempts().unwrap_or(0)))
                })
                .collect();
            format!("{}#{}", record.head, lane_parts.join(","))
        }
    };
    format!("{}:{}:{discriminator}", record.pr, record.reason().as_str())
}

#[cfg(test)]
mod armed_scope_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decode_closing_issues_connection_handles_completeness_and_filtering() {
        let same = |n: u64| json!({ "number": n, "repository": { "nameWithOwner": "acme/app" } });
        let other = json!({ "number": 9, "repository": { "nameWithOwner": "other/repo" } });
        for (label, raw, expected_issues, expected_complete) in [
            ("missing", None, vec![], false),
            (
                "complete_dedup",
                Some(
                    json!({ "pageInfo": { "hasNextPage": false }, "nodes": [same(20), same(10), same(10), other] }),
                ),
                vec![10, 20],
                true,
            ),
            (
                "truncated",
                Some(json!({ "pageInfo": { "hasNextPage": true }, "nodes": [same(10)] })),
                vec![10],
                false,
            ),
            (
                "null_node",
                Some(json!({ "pageInfo": { "hasNextPage": false }, "nodes": [same(10), null] })),
                vec![10],
                false,
            ),
            (
                "missing_repo",
                Some(json!({ "pageInfo": { "hasNextPage": false }, "nodes": [{ "number": 10 }] })),
                vec![10],
                false,
            ),
            (
                "zero_number",
                Some(json!({ "pageInfo": { "hasNextPage": false }, "nodes": [same(0)] })),
                vec![],
                false,
            ),
        ] {
            assert_eq!(
                decode_closing_issues_connection(raw.as_ref(), "acme/app"),
                (expected_issues, expected_complete),
                "{label}"
            );
        }
    }

    #[test]
    fn armed_pull_linked_issues_fails_closed_on_stale_incomplete_or_unbound_lane() {
        let base_obs = ArmedPullObserved {
            head_sha: "aaaa",
            branch: "fix/10-bug",
            updated_at: 100,
            closing_issues: &[10],
        };
        let base_live = ArmedPullLive {
            open: true,
            head_sha: "AAAA",
            branch: "fix/10-bug",
            updated_at: 100,
            closing_issues: &[10],
            complete: true,
        };
        assert_eq!(
            armed_pull_linked_issues(&base_obs, &base_live, &BTreeSet::new()),
            Some(BTreeSet::from([10]))
        );
        assert_eq!(
            armed_pull_linked_issues(&base_obs, &base_live, &BTreeSet::from([10])),
            None
        );
        for (label, obs, live) in [
            (
                "closed",
                base_obs,
                ArmedPullLive {
                    open: false,
                    ..base_live
                },
            ),
            (
                "incomplete",
                base_obs,
                ArmedPullLive {
                    complete: false,
                    ..base_live
                },
            ),
            (
                "head_mismatch",
                base_obs,
                ArmedPullLive {
                    head_sha: "bbbb",
                    ..base_live
                },
            ),
            (
                "empty_head_sha",
                ArmedPullObserved {
                    head_sha: "",
                    ..base_obs
                },
                ArmedPullLive {
                    head_sha: "",
                    ..base_live
                },
            ),
            (
                "non_positive_observed_updated_at",
                ArmedPullObserved {
                    updated_at: 0,
                    ..base_obs
                },
                base_live,
            ),
            (
                "stale",
                base_obs,
                ArmedPullLive {
                    updated_at: 99,
                    ..base_live
                },
            ),
            (
                "branch_mismatch",
                base_obs,
                ArmedPullLive {
                    branch: "fix/11-other",
                    ..base_live
                },
            ),
            (
                "empty_closing",
                base_obs,
                ArmedPullLive {
                    closing_issues: &[],
                    ..base_live
                },
            ),
        ] {
            assert_eq!(
                armed_pull_linked_issues(&obs, &live, &BTreeSet::new()),
                None,
                "{label}"
            );
        }
    }
}
