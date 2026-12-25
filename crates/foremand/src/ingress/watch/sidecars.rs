use std::collections::{BTreeMap, BTreeSet, VecDeque};

use foreman_contract::snapshot::MainCommit;
use foreman_protocol::WatchEvent;
use foreman_protocol::events::VisualDefaultScenario;
use foreman_store::PullRecord;
use foreman_store::sidecar::normalize_check_state;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::daemon::sidecar_events::{
    AssessmentTarget, ObservedSidecar, SidecarChange, SidecarObservation, SidecarObservations,
};
use crate::ingress::diagnostic::{FaultKind, Sidecar, hold_reason};
use crate::ingress::visual_qa::GATE_CHECK;
use crate::snapshot_builder::parse_snapshot_checks;

use super::{Signals, pulls::PullState};

const DEFAULT_BRANCH_QA_CONTEXT: &str = "Visual QA (default branch)";
const RECENT_DEFAULT_FEED_RESULTS: usize = 128;
const MAX_DEFAULT_FINDINGS: usize = 8;
const PAIR_REVIEW_CHECK: &str = "Pair review";
const PAIR_REVIEW_IN_PROGRESS: &str = "pair_review_in_progress";
const PAIR_REVIEW_NOT_APPROVED: &str = "pair_review_not_approved";
/// `foremand` classifies the head again after it withdraws a pass for this reason.
const CLASSIFICATION_CHANGED: &str = "visual_classification_changed";

#[derive(Clone, Copy)]
pub(in crate::ingress) enum HeldCheck {
    VisualQa,
    PrCheck,
}

pub(in crate::ingress) struct PullHold {
    pub(in crate::ingress) check: HeldCheck,
    pub(in crate::ingress) pr: u64,
    pub(in crate::ingress) head: String,
    pub(in crate::ingress) reason: String,
}

impl PullHold {
    fn observed(check: HeldCheck, entry: &SidecarObservation, reason: &str) -> Self {
        Self {
            check,
            pr: entry.pr,
            head: entry.head_sha.clone(),
            reason: reason.to_owned(),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct AnnouncedHolds {
    head: String,
    reasons: BTreeSet<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct WaitingGate {
    head: String,
    conclusion: String,
    reasons: Vec<String>,
    ts_unix: i64,
    /// Read while the stored check still showed a pass, which this newer gate replaces.
    #[serde(default)]
    after_pass: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PairReview {
    Pending,
    Approved,
    Rejected,
}

impl PairReview {
    fn of(pull: &PullRecord) -> Self {
        let checks = parse_snapshot_checks(&pull.checks_json);
        let mut states = checks
            .iter()
            .filter(|check| check.name == PAIR_REVIEW_CHECK)
            .map(|check| check.state.as_str())
            .peekable();
        if states.peek().is_none() {
            return Self::Pending;
        }
        states.fold(Self::Rejected, |review, state| match (review, state) {
            (Self::Pending, _) | (_, "PENDING") => Self::Pending,
            (Self::Approved, _) | (_, "SUCCESS") => Self::Approved,
            _ => Self::Rejected,
        })
    }
}

/// What GitHub shows for the `Visual QA` check. `foreman-qad` puts only a blocking gate in its feed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ingress) enum StoredGate {
    Passed,
    Pending,
    Open,
}

impl StoredGate {
    pub(in crate::ingress) fn of(pull: &PullRecord) -> Self {
        let checks = parse_snapshot_checks(&pull.checks_json);
        let mut states = checks
            .iter()
            .filter(|check| check.name == GATE_CHECK)
            .map(|check| check.state.as_str())
            .peekable();
        if states.peek().is_none() {
            return Self::Open;
        }
        states.fold(Self::Passed, |gate, state| match (gate, state) {
            (Self::Pending, _) | (_, "PENDING") => Self::Pending,
            (Self::Passed, "SUCCESS") => Self::Passed,
            _ => Self::Open,
        })
    }
}

struct OpenHead {
    sha: String,
    review: PairReview,
    gate: StoredGate,
}

/// The current head of each open pull request, and what its gate can still wait for.
#[derive(Default)]
pub(in crate::ingress) struct OpenPulls {
    heads: BTreeMap<u64, OpenHead>,
    owed_assessments: BTreeSet<u64>,
}

impl OpenPulls {
    pub(in crate::ingress) fn new(pulls: &[PullRecord], owed_assessments: BTreeSet<u64>) -> Self {
        let open = pulls
            .iter()
            .filter(|pull| pull.state.eq_ignore_ascii_case("open"));
        let head = |pull: &PullRecord| OpenHead {
            sha: pull.head_sha.clone(),
            review: PairReview::of(pull),
            gate: StoredGate::of(pull),
        };
        Self {
            heads: open.map(|pull| (pull.number, head(pull))).collect(),
            owed_assessments,
        }
    }

    /// The open pull request, unless it is closed or has another head.
    fn at_head(&self, pr: u64, sha: &str) -> Option<&OpenHead> {
        let head = self.heads.get(&pr)?;
        head.sha.eq_ignore_ascii_case(sha).then_some(head)
    }

    fn is_current(&self, pr: u64, sha: &str) -> bool {
        self.at_head(pr, sha).is_some()
    }

    fn has_passed(&self, pr: u64) -> bool {
        let head = self.heads.get(&pr);
        head.is_some_and(|head| head.gate == StoredGate::Passed)
    }

    fn decide(&self, pr: u64, mut gate: WaitingGate) -> GateDecision {
        let Some(head) = self.at_head(pr, &gate.head) else {
            return GateDecision::Drop;
        };
        if gate.reasons.iter().any(|r| r == CLASSIFICATION_CHANGED) {
            return GateDecision::Drop;
        }
        match head.gate {
            StoredGate::Passed if !gate.after_pass => return GateDecision::Drop,
            StoredGate::Passed => return GateDecision::Wait(gate),
            StoredGate::Pending | StoredGate::Open => gate.after_pass = false,
        }
        if head.gate == StoredGate::Pending || self.owed_assessments.contains(&pr) {
            return GateDecision::Wait(gate);
        }
        match head.review {
            PairReview::Pending => return GateDecision::Wait(gate),
            PairReview::Approved => gate.reasons.retain(|reason| {
                !matches!(
                    reason.as_str(),
                    PAIR_REVIEW_IN_PROGRESS | PAIR_REVIEW_NOT_APPROVED
                )
            }),
            PairReview::Rejected => {
                for reason in &mut gate.reasons {
                    if reason == PAIR_REVIEW_IN_PROGRESS {
                        PAIR_REVIEW_NOT_APPROVED.clone_into(reason);
                    }
                }
            }
        }
        if gate.reasons.is_empty() {
            GateDecision::Drop
        } else {
            GateDecision::Announce(gate)
        }
    }
}

enum GateDecision {
    Wait(WaitingGate),
    Announce(WaitingGate),
    Drop,
}

impl WaitingGate {
    fn same_outcome(&self, other: &Self) -> bool {
        self.head.eq_ignore_ascii_case(&other.head)
            && self.conclusion == other.conclusion
            && self.reasons == other.reasons
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct SidecarWatchState {
    diagnostic: Option<BTreeSet<Uuid>>,
    qa: Option<BTreeSet<Uuid>>,
    default_qa: Option<BTreeMap<String, String>>,
    default_main_seeded: bool,
    default_feed_commits: VecDeque<String>,
    visual_qa_holds: BTreeMap<u64, AnnouncedHolds>,
    pr_check_holds: BTreeMap<u64, AnnouncedHolds>,
    waiting_gates: BTreeMap<u64, WaitingGate>,
    announced_gates: BTreeMap<u64, WaitingGate>,
    /// Commits announced from the GitHub check alone, which still lack the detailed result.
    check_only_results: BTreeSet<String>,
}

impl SidecarWatchState {
    /// Announces the hold once per reason, unless its head is no longer the open one.
    pub(super) fn hold(
        &mut self,
        hold: PullHold,
        ts_unix: i64,
        open: &OpenPulls,
        signal: &mut Signals<'_>,
    ) {
        let PullHold {
            check,
            pr: pr_number,
            head: head_sha,
            reason,
        } = hold;
        if !open.is_current(pr_number, &head_sha) {
            return;
        }
        let holds = match check {
            HeldCheck::VisualQa => &mut self.visual_qa_holds,
            HeldCheck::PrCheck => &mut self.pr_check_holds,
        };
        let announced = holds.entry(pr_number).or_default();
        if !announced.head.eq_ignore_ascii_case(&head_sha) {
            *announced = AnnouncedHolds {
                head: head_sha.clone(),
                reasons: BTreeSet::new(),
            };
        }
        if !announced.reasons.insert(reason.clone()) {
            return;
        }
        let repo = signal.repo.to_owned();
        signal.events.push(match check {
            HeldCheck::VisualQa => WatchEvent::VisualQaHeld {
                repo,
                pr_number,
                head_sha,
                reason,
                ts_unix,
            },
            HeldCheck::PrCheck => WatchEvent::PrCheckHeld {
                repo,
                pr_number,
                head_sha,
                reason,
                ts_unix,
            },
        });
    }

    pub(super) fn release_gates(&mut self, open: &OpenPulls, signal: &mut Signals<'_>) {
        self.announced_gates.retain(|pr, _| !open.has_passed(*pr));
        for (pr, gate) in std::mem::take(&mut self.waiting_gates) {
            match open.decide(pr, gate) {
                GateDecision::Wait(gate) => {
                    self.waiting_gates.insert(pr, gate);
                }
                GateDecision::Announce(gate) => self.announce_gate(pr, gate, signal),
                GateDecision::Drop => {}
            }
        }
    }

    /// `foreman-qad` evaluates the gate again after a review, often with the outcome that was
    /// already announced without its Pair reasons.
    fn announce_gate(&mut self, pr_number: u64, gate: WaitingGate, signal: &mut Signals<'_>) {
        let announced = self.announced_gates.get(&pr_number);
        if announced.is_some_and(|known| known.same_outcome(&gate)) {
            return;
        }
        self.announced_gates.insert(pr_number, gate.clone());
        signal.events.push(WatchEvent::AcceptanceGateHeld {
            repo: signal.repo.to_owned(),
            pr_number,
            head_sha: gate.head,
            conclusion: gate.conclusion,
            reasons: gate.reasons,
            ts_unix: gate.ts_unix,
        });
    }

    /// Forgets pull requests that are no longer open.
    fn prune(&mut self, open: &OpenPulls) {
        let is_open = |pr: &u64| open.heads.contains_key(pr);
        self.visual_qa_holds.retain(|pr, _| is_open(pr));
        self.pr_check_holds.retain(|pr, _| is_open(pr));
        self.announced_gates.retain(|pr, _| is_open(pr));
    }

    pub(super) fn reconcile(
        mut self,
        feeds: SidecarObservations,
        main: Option<Vec<MainCommit>>,
        (pulls, open): (&PullState, &OpenPulls),
        signal: &mut Signals<'_>,
    ) -> Self {
        self.prune(open);
        if let Some(entries) = feeds.diagnostic {
            let (seen, new) = new_entries(&entries, self.diagnostic.as_ref(), &BTreeSet::new());
            self.diagnostic = Some(seen);
            for entry in new {
                self.diagnostic_events(&entry.observation, open, signal);
            }
        }
        if main.is_some() || feeds.qa.is_some() {
            let mut default = self.default_qa.take().unwrap_or_default();
            if let Some(main) = main {
                let announced = default_qa(
                    &main,
                    pulls,
                    &mut default,
                    &self.default_feed_commits,
                    self.default_main_seeded.then_some(&mut *signal),
                );
                self.check_only_results.extend(announced);
                self.default_main_seeded = true;
            }
            if let Some(entries) = feeds.qa {
                let details = latest_details(&entries, &self.check_only_results);
                let (seen, new) = new_entries(&entries, self.qa.as_ref(), &details);
                self.qa = Some(seen);
                for entry in new {
                    match entry.target {
                        AssessmentTarget::Pull => self.qa_events(&entry.observation, open, signal),
                        AssessmentTarget::DefaultBranch => {
                            self.default_assessment(entry, &mut default, signal);
                        }
                    }
                }
            }
            self.check_only_results
                .retain(|commit| default.contains_key(commit));
            self.default_qa = Some(default);
        }
        self.release_gates(open, signal);
        self
    }

    fn diagnostic_events(
        &mut self,
        entry: &SidecarObservation,
        open: &OpenPulls,
        signal: &mut Signals<'_>,
    ) {
        match &entry.change {
            SidecarChange::Started { pid } if *pid > 0 => {
                signal.events.push(WatchEvent::PrCheckStarted {
                    repo: signal.repo.to_owned(),
                    pr_number: entry.pr,
                    head_sha: entry.head_sha.clone(),
                    pid: *pid,
                    ts_unix: entry.ts_unix,
                });
            }
            SidecarChange::Started { .. } => {}
            SidecarChange::Held { reason, .. } => {
                self.hold(
                    PullHold::observed(HeldCheck::PrCheck, entry, reason),
                    entry.ts_unix,
                    open,
                    signal,
                );
            }
            SidecarChange::Result { .. } | SidecarChange::Gate { .. } => {
                let reason = hold_reason(Sidecar::Diagnostic, FaultKind::UnknownAnswer);
                self.hold(
                    PullHold::observed(HeldCheck::PrCheck, entry, reason),
                    entry.ts_unix,
                    open,
                    signal,
                );
            }
        }
    }

    fn qa_events(
        &mut self,
        entry: &SidecarObservation,
        open: &OpenPulls,
        signal: &mut Signals<'_>,
    ) {
        let current = open.is_current(entry.pr, &entry.head_sha);
        let unknown = hold_reason(Sidecar::Qa, FaultKind::UnknownAnswer);
        match &entry.change {
            SidecarChange::Held { .. } | SidecarChange::Gate { .. } if !current => {}
            SidecarChange::Held {
                status: Some(status),
                ..
            }
            | SidecarChange::Result { status, .. }
                if !known_status(status) =>
            {
                self.hold(
                    PullHold::observed(HeldCheck::VisualQa, entry, unknown),
                    entry.ts_unix,
                    open,
                    signal,
                );
            }
            SidecarChange::Started { pid } if *pid > 0 => {
                signal.events.push(WatchEvent::VisualQaStarted {
                    repo: signal.repo.to_owned(),
                    pr_number: entry.pr,
                    head_sha: entry.head_sha.clone(),
                    pid: *pid,
                    ts_unix: entry.ts_unix,
                });
            }
            SidecarChange::Started { .. } => {}
            SidecarChange::Held { reason, status } => {
                self.hold(
                    PullHold::observed(HeldCheck::VisualQa, entry, reason),
                    entry.ts_unix,
                    open,
                    signal,
                );
                if let Some(status) = status {
                    qa_result(entry, status, Some(reason.clone()), signal);
                }
            }
            SidecarChange::Result { status, reason } => {
                qa_result(entry, status, reason.clone(), signal);
            }
            SidecarChange::Gate {
                conclusion,
                reasons,
            } => match conclusion.as_str() {
                "failure" | "action_required" => {
                    let gate = WaitingGate {
                        head: entry.head_sha.clone(),
                        conclusion: conclusion.clone(),
                        reasons: reasons.clone(),
                        ts_unix: entry.ts_unix,
                        after_pass: open.has_passed(entry.pr),
                    };
                    self.waiting_gates.insert(entry.pr, gate);
                }
                "success" | "in_progress" => {
                    self.waiting_gates.remove(&entry.pr);
                    self.announced_gates.remove(&entry.pr);
                }
                _ => {
                    self.hold(
                        PullHold::observed(HeldCheck::VisualQa, entry, unknown),
                        entry.ts_unix,
                        open,
                        signal,
                    );
                }
            },
        }
    }

    fn default_assessment(
        &mut self,
        entry: &ObservedSidecar,
        default: &mut BTreeMap<String, String>,
        signal: &mut Signals<'_>,
    ) {
        let obs = &entry.observation;
        let Some(state) = default_assessment_state(&obs.change) else {
            return;
        };
        let recent = &mut self.default_feed_commits;
        let known = recent.iter().position(|sha| *sha == obs.head_sha);
        if let Some(index) = known {
            recent.remove(index);
        } else {
            default.remove(&obs.head_sha);
        }
        if recent.len() == RECENT_DEFAULT_FEED_RESULTS {
            recent.pop_front();
        }
        recent.push_back(obs.head_sha.clone());
        self.check_only_results.remove(&obs.head_sha);
        let detail = DefaultDetail {
            scenarios: capped_scenarios(&entry.scenarios),
            run_id: entry
                .run_id
                .clone()
                .unwrap_or_else(|| check_run_id(&obs.head_sha)),
            reason: blocking_reason(entry),
        };
        default_result(
            default,
            (&obs.head_sha, obs.pr),
            state,
            Some((signal, obs.ts_unix)),
            Some(detail),
        );
    }
}

struct DefaultDetail {
    scenarios: Vec<VisualDefaultScenario>,
    run_id: String,
    reason: Option<String>,
}

fn check_run_id(commit: &str) -> String {
    format!("{commit}:{DEFAULT_BRANCH_QA_CONTEXT}")
}

/// Keeps the first findings in scenario order and counts the others on their scenario.
fn capped_scenarios(scenarios: &[VisualDefaultScenario]) -> Vec<VisualDefaultScenario> {
    let mut room = MAX_DEFAULT_FINDINGS;
    let mut scenarios = scenarios.to_vec();
    for scenario in &mut scenarios {
        let omitted = scenario.findings.len().saturating_sub(room);
        scenario.findings.truncate(room);
        scenario.findings_omitted = scenario.findings_omitted.saturating_add(omitted as u64);
        room -= scenario.findings.len();
    }
    scenarios
}

fn blocking_reason(entry: &ObservedSidecar) -> Option<String> {
    let SidecarChange::Held { reason, .. } = &entry.observation.change else {
        return None;
    };
    let parts = [Some(reason), entry.scenario.as_ref(), entry.detail.as_ref()];
    let parts: Vec<_> = parts.into_iter().flatten().map(String::as_str).collect();
    Some(parts.join(": "))
}

fn default_assessment_state(change: &SidecarChange) -> Option<&'static str> {
    match change {
        SidecarChange::Result {
            status,
            reason: None,
        } => match status.as_str() {
            "passed" => Some("SUCCESS"),
            "failed" => Some("FAILURE"),
            "inconclusive" => Some("NEUTRAL"),
            _ => None,
        },
        SidecarChange::Held {
            status: Some(status),
            reason,
        } if status == "blocked" && reason == "qa_verdict_blocked" => Some("ACTION_REQUIRED"),
        _ => None,
    }
}

/// The latest readable result of each commit that was announced from its check alone.
fn latest_details(entries: &[ObservedSidecar], check_only: &BTreeSet<String>) -> BTreeSet<Uuid> {
    let latest: BTreeMap<_, _> = entries
        .iter()
        .filter(|entry| entry.target == AssessmentTarget::DefaultBranch)
        .map(|entry| &entry.observation)
        .filter(|obs| check_only.contains(&obs.head_sha))
        .filter(|obs| default_assessment_state(&obs.change).is_some())
        .map(|obs| (&obs.head_sha, obs.id))
        .collect();
    latest.into_values().collect()
}

/// The first read of a feed keeps only what this daemon launched and what is still `owed`.
fn new_entries<'a>(
    entries: &'a [ObservedSidecar],
    previous: Option<&BTreeSet<Uuid>>,
    owed: &BTreeSet<Uuid>,
) -> (BTreeSet<Uuid>, Vec<&'a ObservedSidecar>) {
    let mut seen = BTreeSet::new();
    let new = entries
        .iter()
        .filter(|entry| {
            let id = entry.observation.id;
            seen.insert(id)
                && previous.map_or(entry.launched_here || owed.contains(&id), |known| {
                    !known.contains(&id)
                })
        })
        .collect();
    (seen, new)
}

fn known_status(status: &str) -> bool {
    matches!(
        status,
        "passed"
            | "failed"
            | "inconclusive"
            | "blocked"
            | "interrupted"
            | "refused"
            | "resource_waiting"
    )
}

fn qa_result(
    entry: &SidecarObservation,
    status: &str,
    reason: Option<String>,
    signal: &mut Signals<'_>,
) {
    if status != "resource_waiting" {
        signal.events.push(WatchEvent::VisualQaResult {
            repo: signal.repo.to_owned(),
            pr_number: entry.pr,
            head_sha: entry.head_sha.clone(),
            status: status.to_owned(),
            reason,
            ts_unix: entry.ts_unix,
        });
    }
}

/// Returns the commits whose check it announced.
fn default_qa(
    main: &[MainCommit],
    pulls: &PullState,
    previous: &mut BTreeMap<String, String>,
    recent: &VecDeque<String>,
    mut signal: Option<&mut Signals<'_>>,
) -> Vec<String> {
    let mut announced = Vec::new();
    let associations = pulls.merge_lookup();
    for commit in main.iter().rev() {
        let Some(&pr) = associations.get(commit.oid.as_str()).filter(|&&pr| pr > 0) else {
            continue;
        };
        let Some(check) = commit
            .checks
            .iter()
            .find(|check| check.name == DEFAULT_BRANCH_QA_CONTEXT)
        else {
            continue;
        };
        let event = signal.as_deref_mut().map(|signal| {
            let now = signal.now;
            (signal, now)
        });
        let state = normalize_check_state(&check.state);
        if default_result(previous, (&commit.oid, pr), &state, event, None)
            && !recent.contains(&commit.oid)
        {
            announced.push(commit.oid.clone());
        }
    }
    previous.retain(|sha, _| {
        recent.contains(sha)
            || associations.contains_key(sha.as_str())
            || main.iter().any(|commit| &commit.oid == sha)
    });
    announced
}

/// Returns whether it announced a result.
fn default_result(
    previous: &mut BTreeMap<String, String>,
    (commit, pr): (&str, u64),
    state: &str,
    event: Option<(&mut Signals<'_>, i64)>,
    detail: Option<DefaultDetail>,
) -> bool {
    let status = match state {
        "SUCCESS" => "passed",
        "FAILURE" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE" | "ERROR" => "failed",
        "ACTION_REQUIRED" => "held",
        "NEUTRAL" | "SKIPPED" => "inconclusive",
        _ => return false,
    };
    if previous.get(commit).is_some_and(|old| old == status) {
        return false;
    }
    previous.insert(commit.to_owned(), status.to_owned());
    let Some((signal, ts_unix)) = event else {
        return false;
    };
    let detail = detail.unwrap_or_else(|| DefaultDetail {
        scenarios: Vec::new(),
        run_id: check_run_id(commit),
        reason: (status != "passed").then(|| state.to_owned()),
    });
    signal.events.push(WatchEvent::VisualDefaultResult {
        repo: signal.repo.to_owned(),
        commit: commit.to_owned(),
        pr,
        status: status.to_owned(),
        scenarios: detail.scenarios,
        run_id: detail.run_id,
        reason: detail.reason,
        ts_unix,
    });
    true
}

#[cfg(test)]
mod tests {
    use foreman_contract::snapshot::SnapshotCheck;
    use foreman_store::test_support::make_pull;
    use serde_json::json;

    use super::*;

    fn main_check(head: &str) -> Vec<MainCommit> {
        vec![MainCommit {
            oid: head.to_owned(),
            checks: vec![SnapshotCheck {
                name: DEFAULT_BRANCH_QA_CONTEXT.to_owned(),
                state: "SUCCESS".to_owned(),
                ..SnapshotCheck::default()
            }],
        }]
    }

    fn merged(head: &str) -> PullState {
        serde_json::from_value(json!({"open": {}, "closed": {}, "merged": {"7": {"sha": head}}}))
            .unwrap()
    }

    #[test]
    fn first_main_snapshot_seeds_silently_after_qa_feed() {
        let head = "b".repeat(40);
        let mut events = Vec::new();
        let signal = &mut Signals {
            repo: "acme/app",
            now: 10,
            events: &mut events,
        };
        let seeded_feed = SidecarWatchState::default().reconcile(
            SidecarObservations {
                qa: Some(Vec::new()),
                ..Default::default()
            },
            None,
            (&PullState::default(), &OpenPulls::default()),
            signal,
        );
        let _ = seeded_feed.reconcile(
            SidecarObservations::default(),
            Some(main_check(&head)),
            (&merged(&head), &OpenPulls::default()),
            signal,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn default_feed_result_is_retained_until_the_merge_appears_in_main() {
        let head = "b".repeat(40);
        let old_head = "a".repeat(40);
        let mut events = Vec::new();
        let signal = &mut Signals {
            repo: "acme/app",
            now: 10,
            events: &mut events,
        };
        let before_merge = || Some(main_check(&old_head));
        let state = SidecarWatchState::default().reconcile(
            SidecarObservations::default(),
            before_merge(),
            (&merged(&old_head), &OpenPulls::default()),
            signal,
        );
        let mut feed: ObservedSidecar = serde_json::from_value(json!({
            "repo": "acme/app", "pr": 7, "head_sha": head, "ts_unix": 11,
            "id": Uuid::from_u128(1), "target": "default_branch", "state": "result", "status": "passed",
        })).unwrap();
        feed.launched_here = true;
        let feed_won = state.reconcile(
            SidecarObservations {
                qa: Some(vec![feed]),
                ..Default::default()
            },
            before_merge(),
            (&merged(&old_head), &OpenPulls::default()),
            signal,
        );
        let pr_not_ingested = feed_won.reconcile(
            SidecarObservations::default(),
            before_merge(),
            (&merged(&old_head), &OpenPulls::default()),
            signal,
        );
        let _ = pr_not_ingested.reconcile(
            SidecarObservations::default(),
            Some(main_check(&head)),
            (&merged(&head), &OpenPulls::default()),
            signal,
        );
        assert!(
            matches!(events.as_slice(), [WatchEvent::VisualDefaultResult { commit, pr: 7, ts_unix: 11, .. }]
            if commit == &head),
            "{events:?}"
        );
    }

    fn observed(id: u128, change: &serde_json::Value) -> Vec<ObservedSidecar> {
        let mut row = json!({
            "id": Uuid::from_u128(id), "repo": "acme/app", "pr": 7, "head_sha": "a".repeat(40), "ts_unix": 11,
        });
        let fields = change.as_object().unwrap().clone();
        row.as_object_mut().unwrap().extend(fields);
        vec![serde_json::from_value(row).unwrap()]
    }

    fn step(
        state: SidecarWatchState,
        qa: Option<Vec<ObservedSidecar>>,
        main: Option<Vec<MainCommit>>,
        (pulls, waits): (&PullState, &OpenPulls),
    ) -> (SidecarWatchState, Vec<WatchEvent>) {
        let mut events = Vec::new();
        let signal = &mut Signals {
            repo: "acme/app",
            now: 10,
            events: &mut events,
        };
        let feeds = SidecarObservations {
            qa,
            ..Default::default()
        };
        let state = state.reconcile(feeds, main, (pulls, waits), signal);
        let saved = serde_json::to_string(&state).unwrap();
        (serde_json::from_str(&saved).unwrap(), events)
    }

    fn watching(saved: serde_json::Value) -> SidecarWatchState {
        serde_json::from_value(saved).unwrap()
    }

    #[test]
    fn a_gate_is_announced_once_nothing_that_waiting_clears_holds_it_back() {
        const PENDING: &str = r#"[{"name": "Pair review", "state": "in_progress"}]"#;
        const REJECTED: &str = r#"[{"name": "Pair review", "state": "failure"}]"#;
        const APPROVED: &str = r#"[{"name": "Pair review", "state": "success"}]"#;
        let head = "a".repeat(40);
        let pulls: PullState = serde_json::from_value(
            json!({"open": {"7": {"head_sha": head}}, "closed": {}, "merged": {}}),
        )
        .unwrap();
        let waits = |checks: &str, owed: bool| {
            let mut pull = make_pull("acme/app", 7, &head, "base");
            pull.checks_json = checks.to_owned();
            OpenPulls::new(&[pull], owed.then_some(7).into_iter().collect())
        };
        let failed = "qa_verdict_failed";
        let running = [PAIR_REVIEW_IN_PROGRESS, failed];
        let refused = [PAIR_REVIEW_NOT_APPROVED, failed];
        type Case<'a> = (
            &'a [&'a str],
            (&'a str, bool),
            (&'a str, bool),
            [Option<&'a [&'a str]>; 2],
        );
        let cases: [Case<'_>; 11] = [
            (&[failed], (PENDING, false), (PENDING, false), [None, None]),
            (
                &["visual_classification_unknown"],
                (PENDING, false),
                (APPROVED, false),
                [None, Some(&["visual_classification_unknown"])],
            ),
            (
                &["visual_classification_unknown"],
                (PENDING, false),
                (REJECTED, false),
                [None, Some(&["visual_classification_unknown"])],
            ),
            (
                &running,
                (PENDING, false),
                (REJECTED, false),
                [None, Some(&refused)],
            ),
            (
                &running,
                (PENDING, false),
                (APPROVED, false),
                [None, Some(&[failed])],
            ),
            (
                &refused,
                ("[]", false),
                (REJECTED, false),
                [None, Some(&refused)],
            ),
            (
                &refused,
                (REJECTED, false),
                (REJECTED, false),
                [Some(&refused), None],
            ),
            (
                &[failed],
                (APPROVED, true),
                (APPROVED, false),
                [None, Some(&[failed])],
            ),
            (
                &refused,
                (REJECTED, true),
                (REJECTED, false),
                [None, Some(&refused)],
            ),
            (
                &[PAIR_REVIEW_NOT_APPROVED],
                (PENDING, true),
                (APPROVED, false),
                [None, None],
            ),
            (
                &[CLASSIFICATION_CHANGED],
                (APPROVED, false),
                (APPROVED, false),
                [None, None],
            ),
        ];
        for (index, (reasons, first, later, expected)) in cases.into_iter().enumerate() {
            let mut state = watching(json!({"qa": []}));
            let gate = json!({"state": "gate", "conclusion": "failure", "reasons": reasons});
            let mut feed = Some(observed(1, &gate));
            for ((checks, owed), expected) in [first, later].into_iter().zip(expected) {
                let events;
                (state, events) = step(state, feed.take(), None, (&pulls, &waits(checks, owed)));
                let announced: Vec<_> = events
                    .iter()
                    .map(|event| match event {
                        WatchEvent::AcceptanceGateHeld { reasons, .. } => reasons.clone(),
                        other => panic!("case {index}: {other:?}"),
                    })
                    .collect();
                let expected: Vec<Vec<String>> = expected
                    .into_iter()
                    .map(|reasons| reasons.iter().map(ToString::to_string).collect())
                    .collect();
                assert_eq!(announced, expected, "case {index}");
            }
        }
    }

    const APPROVED_REVIEW: &str = r#"[{"name": "Pair review", "state": "success"}]"#;

    fn open_at(head: &str, checks: &str, owed: bool) -> OpenPulls {
        let mut pull = make_pull("acme/app", 7, head, "base");
        pull.checks_json = checks.to_owned();
        OpenPulls::new(&[pull], owed.then_some(7).into_iter().collect())
    }

    fn gate(id: u128, head: &str, reason: &str) -> Vec<ObservedSidecar> {
        let change = json!({
            "head_sha": head, "state": "gate", "conclusion": "failure", "reasons": [reason],
        });
        observed(id, &change)
    }

    /// The head and reason of each gate and hold event.
    fn announced(events: &[WatchEvent]) -> Vec<(&str, &str)> {
        events
            .iter()
            .map(|event| match event {
                WatchEvent::AcceptanceGateHeld {
                    head_sha, reasons, ..
                } => (head_sha.as_str(), reasons[0].as_str()),
                WatchEvent::VisualQaHeld {
                    head_sha, reason, ..
                }
                | WatchEvent::PrCheckHeld {
                    head_sha, reason, ..
                } => (head_sha.as_str(), reason.as_str()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_gate_evaluated_again_after_approval_is_not_announced_twice() {
        let head = "a".repeat(40);
        let pulls = PullState::default();
        let approved = open_at(&head, APPROVED_REVIEW, false);
        let on = (&pulls, &approved);
        let state = watching(json!({"qa": []}));
        let both = json!({
            "state": "gate", "conclusion": "failure",
            "reasons": [PAIR_REVIEW_IN_PROGRESS, "qa_verdict_failed"],
        });
        let (state, events) = step(state, Some(observed(1, &both)), None, on);
        assert_eq!(announced(&events), [(&*head, "qa_verdict_failed")]);
        let again = gate(2, &head, "qa_verdict_failed");
        let (state, events) = step(state, Some(again), None, on);
        assert!(events.is_empty(), "{events:?}");
        let passed = json!({"state": "gate", "conclusion": "success", "reasons": []});
        let (state, _) = step(state, Some(observed(3, &passed)), None, on);
        let failed = gate(4, &head, "qa_verdict_failed");
        let (_, events) = step(state, Some(failed), None, on);
        assert_eq!(announced(&events), [(&*head, "qa_verdict_failed")]);
    }

    #[test]
    fn the_stored_visual_qa_check_decides_whether_a_waiting_gate_still_blocks() {
        const RUNNING: &str = r#"[{"name": "Pair review", "state": "in_progress"}]"#;
        let approved_with = |gate: &str| {
            json!([{"name": "Pair review", "state": "success"}, {"name": "Visual QA", "state": gate}])
                .to_string()
        };
        let head = "a".repeat(40);
        let pulls = PullState::default();
        let at = |checks: &str| open_at(&head, checks, false);
        let (passed, pending) = (at(&approved_with("success")), at(&approved_with("queued")));
        let failed = at(&approved_with("failure"));
        let timeout = [(&*head, "evidence_readback_unverified")];
        let buffered = || {
            let entry = json!({
                "state": "gate", "conclusion": "failure",
                "reasons": [PAIR_REVIEW_IN_PROGRESS, "evidence_readback_unverified"],
            });
            let state = watching(json!({"qa": []}));
            let (state, events) = step(
                state,
                Some(observed(1, &entry)),
                None,
                (&pulls, &at(RUNNING)),
            );
            assert!(events.is_empty() && state.waiting_gates.len() == 1);
            state
        };
        let release = |mut state: SidecarWatchState, open: &OpenPulls| {
            let mut events = Vec::new();
            let signal = &mut Signals {
                repo: "acme/app",
                now: 10,
                events: &mut events,
            };
            state.release_gates(open, signal);
            (state, events)
        };
        let reconcile = |state, open: &OpenPulls| step(state, None, None, (&pulls, open));
        for settle in [&release as &dyn Fn(_, &_) -> _, &reconcile] {
            let (state, events) = settle(buffered(), &passed);
            assert!(events.is_empty() && state.waiting_gates.is_empty());
            let (_, events) = settle(state, &failed);
            assert!(events.is_empty(), "{events:?}");

            let (state, events) = settle(buffered(), &pending);
            assert!(events.is_empty(), "{events:?}");
            let (state, events) = settle(state, &failed);
            assert_eq!(announced(&events), timeout);
            let (state, events) = settle(state, &failed);
            assert!(events.is_empty(), "{events:?}");

            let (state, _) = settle(state, &passed);
            let again = gate(2, &head, "evidence_readback_unverified");
            let (state, events) = step(state, Some(again), None, (&pulls, &passed));
            assert!(events.is_empty(), "{events:?}");
            let (state, events) = settle(state, &passed);
            assert!(events.is_empty(), "{events:?}");
            let (state, events) = settle(state, &pending);
            assert!(events.is_empty(), "{events:?}");
            let (cleared, _) = settle(serde_json::from_value(json!(state)).unwrap(), &passed);
            assert!(cleared.waiting_gates.is_empty());
            let (_, events) = settle(state, &failed);
            assert_eq!(announced(&events), timeout);
        }
    }

    #[test]
    fn a_waiting_gate_saved_by_an_older_release_is_still_read() {
        let head = "a".repeat(40);
        let gate =
            json!({"head": head, "conclusion": "failure", "reasons": ["slot"], "ts_unix": 1});
        let state = watching(json!({"qa": [], "waiting_gates": {"7": gate}}));
        let open = open_at(&head, APPROVED_REVIEW, false);
        let (_, events) = step(state, None, None, (&PullState::default(), &open));
        assert_eq!(announced(&events), [(&*head, "slot")]);
    }

    #[test]
    fn a_diagnostic_entry_that_foreman_diagd_never_sends_holds_the_head_once() {
        let head = "a".repeat(40);
        let open = open_at(&head, "[]", false);
        let mut state = watching(json!({"diagnostic": []}));
        let mut events = Vec::new();
        for (id, change) in [
            (1, json!({"state": "result", "status": "passed"})),
            (
                2,
                json!({"state": "gate", "conclusion": "failure", "reasons": ["slot"]}),
            ),
        ] {
            let feeds = SidecarObservations {
                diagnostic: Some(observed(id, &change)),
                ..Default::default()
            };
            let signal = &mut Signals {
                repo: "acme/app",
                now: 10,
                events: &mut events,
            };
            state = state.reconcile(feeds, None, (&PullState::default(), &open), signal);
        }
        let unknown = hold_reason(Sidecar::Diagnostic, FaultKind::UnknownAnswer);
        assert_eq!(announced(&events), [(&*head, unknown)]);
        assert!(matches!(
            events.as_slice(),
            [WatchEvent::PrCheckHeld { .. }]
        ));
    }

    #[test]
    fn a_gate_is_announced_only_for_the_open_head() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let pulls = PullState::default();
        let release = |mut state: SidecarWatchState, open: &OpenPulls| {
            let mut events = Vec::new();
            let signal = &mut Signals {
                repo: "acme/app",
                now: 10,
                events: &mut events,
            };
            state.release_gates(open, signal);
            events
        };
        let buffered = || {
            let retrying = open_at(&old, APPROVED_REVIEW, true);
            let state = watching(json!({"qa": []}));
            let feed = gate(1, &old, "old_blocker");
            let (state, events) = step(state, Some(feed), None, (&pulls, &retrying));
            assert!(events.is_empty() && state.waiting_gates.len() == 1);
            state
        };
        let advanced = open_at(&new, APPROVED_REVIEW, false);
        for open in [&advanced, &OpenPulls::default()] {
            assert!(release(buffered(), open).is_empty());
            let (_, events) = step(buffered(), None, None, (&pulls, open));
            assert!(events.is_empty(), "{events:?}");
        }

        let retrying = open_at(&new, APPROVED_REVIEW, true);
        let current = gate(2, &new, "new_blocker");
        let (state, _) = step(buffered(), Some(current), None, (&pulls, &retrying));
        let late = gate(3, &old, "late_blocker");
        let (state, _) = step(state, Some(late), None, (&pulls, &retrying));
        let passed =
            json!({"head_sha": old, "state": "gate", "conclusion": "success", "reasons": []});
        let feed = Some(observed(4, &passed));
        let (state, events) = step(state, feed, None, (&pulls, &advanced));
        assert_eq!(announced(&events), [(&*new, "new_blocker")]);
        let (_, events) = step(state, None, None, (&pulls, &advanced));
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_late_hold_for_another_head_is_ignored_and_keeps_the_current_one_announced() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let pulls = PullState::default();
        let open = open_at(&new, "[]", false);
        let on = (&pulls, &open);
        let held = |id, pr: u64, head: &str, status: Option<&str>| {
            let change = json!({
                "pr": pr, "head_sha": head, "state": "held", "reason": "slot", "status": status,
            });
            observed(id, &change)
        };
        let state = watching(json!({"qa": []}));
        let (mut state, events) = step(state, Some(held(1, 7, &new, None)), None, on);
        assert_eq!(announced(&events), [(&*new, "slot")]);
        for (id, pr, head, status) in [
            (2, 7, &old, None),
            (3, 7, &old, Some("blocked")),
            (4, 7, &old, Some("hibernating")),
            (5, 8, &old, None),
            (6, 7, &new, None),
        ] {
            let events;
            (state, events) = step(state, Some(held(id, pr, head, status)), None, on);
            assert!(events.is_empty(), "{id}: {events:?}");
        }
    }

    #[test]
    fn an_unknown_status_holds_the_head_once_and_known_ones_are_reported() {
        let head = "a".repeat(40);
        let pulls = PullState::default();
        let open = open_at(&head, "[]", false);
        let on = (&pulls, &open);
        let mut state = watching(json!({"qa": []}));
        for (id, change, held) in [
            (1, json!({"state": "result", "status": "dreaming"}), true),
            (
                2,
                json!({"state": "held", "reason": "slot", "status": "dreaming"}),
                false,
            ),
            (
                3,
                json!({"state": "gate", "conclusion": "dreaming", "reasons": []}),
                false,
            ),
        ] {
            let events;
            (state, events) = step(state, Some(observed(id, &change)), None, on);
            let unknown = hold_reason(Sidecar::Qa, FaultKind::UnknownAnswer);
            let expected = held.then_some((&*head, unknown));
            assert_eq!(announced(&events), Vec::from_iter(expected), "{change}");
        }
        for (id, known) in (10..).zip(["passed", "failed", "inconclusive", "interrupted"]) {
            let change = json!({"state": "result", "status": known});
            let events;
            (state, events) = step(state, Some(observed(id, &change)), None, on);
            assert!(
                matches!(events.as_slice(), [WatchEvent::VisualQaResult { status, .. }] if status == known),
                "{events:?}"
            );
        }
        for (id, known, count) in [
            (20, "blocked", 2),
            (21, "refused", 2),
            (22, "resource_waiting", 1),
        ] {
            let change = json!({"state": "held", "reason": known, "status": known});
            let events;
            (state, events) = step(state, Some(observed(id, &change)), None, on);
            assert!(
                matches!(&events[0], WatchEvent::VisualQaHeld { reason, .. } if reason == known),
                "{events:?}"
            );
            assert_eq!(events.len(), count, "{events:?}");
        }
    }

    #[test]
    fn the_first_feed_read_adds_detail_only_to_a_commit_announced_from_its_check() {
        let (head, old) = ("a".repeat(40), "c".repeat(40));
        let pulls = merged(&head);
        let on = (&pulls, &OpenPulls::default());
        let result = |id, commit: &str, run: &str| {
            let change = json!({
                "head_sha": commit, "target": "default_branch", "run_id": run,
                "state": "result", "status": "passed",
                "scenarios": [{"scenario": "header", "review_id": "r", "run": "head", "verdict": "passed"}],
            });
            observed(id, &change)
        };
        let feed = || {
            let rows = [
                result(1, &old, "unrelated"),
                result(2, &head, "superseded"),
                result(3, &head, "latest"),
            ];
            Some(rows.into_iter().flatten().collect::<Vec<_>>())
        };
        let seeded = watching(json!({"default_main_seeded": true}));
        let (state, events) = step(seeded, None, Some(main_check(&head)), on);
        assert_eq!(events.len(), 1);
        let (state, events) = step(state, feed(), None, on);
        assert!(
            matches!(events.as_slice(), [WatchEvent::VisualDefaultResult { commit, run_id, scenarios, .. }]
            if *commit == head && run_id == "latest" && scenarios.len() == 1),
            "{events:?}"
        );
        let (_, events) = step(state, feed(), Some(main_check(&head)), on);
        assert!(events.is_empty(), "{events:?}");

        let unseeded = SidecarWatchState::default();
        let (state, _) = step(unseeded, None, Some(main_check(&head)), on);
        let (_, events) = step(state, feed(), None, on);
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_default_result_with_detail_is_announced_once_whichever_source_comes_first() {
        #[derive(Clone, Copy, PartialEq)]
        enum Source {
            Feed,
            Check,
        }
        use Source::{Check, Feed};
        let head = "a".repeat(40);
        let pulls = merged(&head);
        let waits = OpenPulls::default();
        let result = json!({
            "target": "default_branch", "run_id": "run-7", "state": "result", "status": "passed",
            "scenarios": [{"scenario": "header", "review_id": "r", "run": "head", "verdict": "passed"},
                {"scenario": "later", "review_id": "r", "run": "head", "verdict": "a newer verdict"}],
        });
        for (order, expected) in [
            (&[Feed][..], &[1][..]),
            (&[Check], &[0]),
            (&[Check, Feed], &[0, 1]),
            (&[Feed, Check], &[1]),
            (&[Check, Feed, Check, Feed], &[0, 1]),
        ] {
            let mut state = watching(json!({"qa": [], "default_main_seeded": true}));
            let mut announced = Vec::new();
            for (id, source) in (1..).zip(order) {
                let feed = (*source == Feed).then(|| observed(id, &result));
                let main = (*source == Check).then(|| main_check(&head));
                let events;
                (state, events) = step(state, feed, main, (&pulls, &waits));
                announced.extend(events);
            }
            let scenarios: Vec<_> = announced
                .iter()
                .map(|event| match event {
                    WatchEvent::VisualDefaultResult {
                        scenarios, run_id, ..
                    } => {
                        assert_eq!(run_id == "run-7", !scenarios.is_empty());
                        scenarios.len()
                    }
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(scenarios, expected);
        }
    }

    #[test]
    fn a_default_result_says_what_blocked_it_and_lists_at_most_eight_findings() {
        let finding = |n: usize| json!({"severity": "high", "body": format!("finding {n}")});
        let scenario = |name: &str, findings: std::ops::Range<usize>| {
            json!({"scenario": name, "review_id": "r", "run": "head", "verdict": "failed",
                "findings": findings.map(finding).collect::<Vec<_>>()})
        };
        let failed = json!({
            "target": "default_branch", "run_id": "run-7", "state": "result", "status": "failed",
            "scenarios": [scenario("a", 0..5), scenario("b", 5..10), scenario("c", 10..12)],
        });
        let blocked = json!({
            "target": "default_branch", "run_id": "run-8", "state": "held", "status": "blocked",
            "reason": "qa_verdict_blocked", "scenarios": [], "scenario": "header", "detail": "capture timed out",
        });
        let pulls = PullState::default();
        let on = (&pulls, &OpenPulls::default());
        let state = watching(json!({"qa": []}));
        let (state, events) = step(state, Some(observed(1, &failed)), None, on);
        let [
            WatchEvent::VisualDefaultResult {
                scenarios,
                run_id,
                reason: None,
                ..
            },
        ] = events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert_eq!(run_id, "run-7");
        let bodies = |scenario: &VisualDefaultScenario| -> Vec<_> {
            let findings = scenario.findings.iter();
            findings.map(|finding| finding.body.clone()).collect()
        };
        let kept: Vec<_> = scenarios.iter().flat_map(bodies).collect();
        assert_eq!(
            kept,
            (0..8).map(|n| format!("finding {n}")).collect::<Vec<_>>()
        );
        let counts = scenarios
            .iter()
            .map(|s| (s.findings.len(), s.findings_omitted));
        assert_eq!(counts.collect::<Vec<_>>(), [(5, 0), (3, 2), (0, 2)]);

        let (_, events) = step(state, Some(observed(2, &blocked)), None, on);
        assert!(
            matches!(events.as_slice(), [WatchEvent::VisualDefaultResult { status, run_id, reason: Some(reason), .. }]
            if status == "held" && run_id == "run-8" && reason == "qa_verdict_blocked: header: capture timed out"),
            "{events:?}"
        );
    }
}
