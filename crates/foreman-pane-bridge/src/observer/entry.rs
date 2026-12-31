use foreman_protocol::telemetry::ExportHarness;
use foreman_protocol::{LaneAccount, LaneState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{
    AgentId, AgentRole, AgentState, AgentView, BlockedKind, LaneRow, ObserverEvent, OscApp,
    WarningKind, lane_slug,
};
use crate::text::{clean, code};

pub const DEFAULT_DONE_RETENTION_SECS: i64 = 5 * 60;
pub const DEFAULT_DONE_RETENTION_MS: i64 = DEFAULT_DONE_RETENTION_SECS * 1000;
const OPEN_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// What Foreman last said about a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    Working {
        resumed: Option<String>,
    },
    AskUser,
    FounderStep,
    HandBack {
        cause: Option<String>,
    },
    NotActionable,
    PrOpen,
    PrArmed,
    PrClosed,
    Merged,
    Completed,
    Failed {
        cause: String,
    },
    /// The lane is gone, and no event told how it ended.
    Unknown,
}

impl Phase {
    /// Maps the outcome and cause of `lane_exited`.
    pub fn exited(outcome: Option<&str>, cause: Option<&str>, pr: Option<u64>) -> Self {
        let cause = cause.and_then(code);
        if cause.as_deref().is_some_and(is_login_failure) {
            return Self::Failed {
                cause: "login failed".to_owned(),
            };
        }
        match outcome.unwrap_or("failed") {
            "completed" | "pr_merged" | "merged" if pr.is_some() => Self::Merged,
            "completed" => Self::Completed,
            "exited_with_pr" => Self::PrOpen,
            "ask_user" => Self::AskUser,
            "not_actionable" => Self::NotActionable,
            "hand_back" if cause.as_deref() == Some("founder_step") => Self::FounderStep,
            "hand_back" => Self::HandBack { cause },
            "failed" => Self::Failed {
                cause: cause.map_or("failed".to_owned(), |cause| format!("failed ({cause})")),
            },
            other => Self::Failed {
                cause: code(other).unwrap_or_else(|| "failed".to_owned()),
            },
        }
    }

    /// Reads a stored cause such as `exited(0): hand_back (founder_step), left to the founder`.
    pub fn from_exit_cause(text: &str, pr: Option<u64>) -> Self {
        if is_login_failure(text) {
            return Self::exited(Some("failed"), Some("not_logged_in"), pr);
        }
        let (process, result) = text.split_once(": ").unwrap_or((text, ""));
        let (outcome, rest) = result.split_once(' ').unwrap_or((result, ""));
        let cause = rest
            .strip_prefix('(')
            .and_then(|rest| rest.split_once(')'))
            .map(|(cause, _)| cause);
        let outcome = if outcome.is_empty() { process } else { outcome };
        Self::exited(Some(outcome), cause, pr)
    }

    pub(super) const fn state(&self) -> (AgentState, Option<BlockedKind>) {
        match self {
            Self::Working { .. } => (AgentState::Working, None),
            Self::AskUser | Self::FounderStep | Self::HandBack { .. } | Self::NotActionable => {
                (AgentState::Blocked, Some(BlockedKind::Question))
            }
            Self::PrOpen
            | Self::PrArmed
            | Self::PrClosed
            | Self::Merged
            | Self::Completed
            | Self::Unknown => (AgentState::Done, None),
            Self::Failed { .. } => (AgentState::Error, None),
        }
    }
}

fn is_login_failure(cause: &str) -> bool {
    cause.starts_with("not_logged_in")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    pub kind: WarningKind,
    pub minutes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    pub pr: u64,
    pub head: Option<String>,
}

/// A tracked attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub attempt: Uuid,
    pub repo: String,
    pub issue: u64,
    pub attempt_num: Option<u32>,
    pub route: Option<String>,
    pub account: Option<LaneAccount>,
    pub model: Option<String>,
    #[serde(default)]
    pub harness: Option<ExportHarness>,
    pub designer: bool,
    pub pr: Option<u64>,
    pub head: Option<String>,
    /// Whether an event said that the pull request is armed.
    pub armed: bool,
    pub phase: Phase,
    pub warning: Option<Warning>,
    pub gate: Option<Gate>,
    /// Since when the lane is over, in milliseconds. `None` while it runs.
    pub retained_at: Option<i64>,
    /// Consecutive complete snapshots without this running lane.
    #[serde(skip)]
    pub missing: u8,
}

impl Entry {
    pub fn new(attempt: Uuid, repo: &str, issue: u64) -> Self {
        Self {
            attempt,
            repo: repo.to_owned(),
            issue,
            attempt_num: None,
            route: None,
            account: None,
            model: None,
            harness: None,
            designer: false,
            pr: None,
            head: None,
            armed: false,
            phase: Phase::Working { resumed: None },
            warning: None,
            gate: None,
            retained_at: None,
            missing: 0,
        }
    }

    pub fn id(&self) -> AgentId {
        AgentId::lane(self.attempt)
    }

    pub const fn is_live(&self) -> bool {
        self.retained_at.is_none()
    }

    /// Takes the fields that events do not carry. Another route has another model and harness.
    pub fn enrich(&mut self, row: &LaneRow) {
        self.attempt_num = Some(row.attempt_num);
        self.designer |= row.skill.as_deref() == Some("pair:design");
        let mut routes = self.route.iter().zip(&row.route);
        if routes.any(|(known, current)| known != current) {
            self.model = None;
            self.harness = None;
        }
        self.route = row.route.clone().or(self.route.take());
        self.account = row.account.or(self.account);
        self.pr = row.pr.or(self.pr);
    }

    /// Starts a new generation, whose route, model and harness are not known yet.
    pub fn resume(&mut self, reason: Option<String>) {
        self.route = None;
        self.model = None;
        self.harness = None;
        self.run(reason);
    }

    /// Marks the lane as running, with the reason if it was resumed.
    pub fn run(&mut self, resumed: Option<String>) {
        self.phase = Phase::Working { resumed };
        self.warning = None;
        self.gate = None;
        self.retained_at = None;
        self.missing = 0;
    }

    pub fn end(&mut self, phase: Phase, now_ms: i64) {
        let before = self.state();
        self.phase = phase;
        self.warning = None;
        if self.is_live() || self.state() != before {
            self.retained_at = Some(now_ms);
        }
    }

    /// Ends the lane as its row says, or as unknown if the row does not tell.
    pub fn end_as(&mut self, row: &LaneRow, now_ms: i64) {
        let phase = match (row.state, row.exit_cause.as_deref()) {
            (LaneState::ParkedArmed, _) => Phase::PrArmed,
            (LaneState::Merged, _) => Phase::Merged,
            (_, Some(cause)) => Phase::from_exit_cause(cause, self.pr),
            (_, None) => Phase::Unknown,
        };
        let ended_ms = row.ended_at.map_or(now_ms, |at| at.saturating_mul(1000));
        self.end(phase, ended_ms.min(now_ms));
    }

    /// Matches by pull request. An event that names the issue also reaches the attempt without
    /// that pull request, if `is_sole` says that it is the only running one of its issue.
    pub fn on_pull_request(&mut self, event: &ObserverEvent, is_sole: bool) {
        if let ObserverEvent::PrOpened {
            pr,
            issues,
            head,
            armed,
        } = event
            && self.is_live()
            && (self.pr == Some(*pr) || is_sole && issues.contains(&self.issue))
        {
            self.pr = Some(*pr);
            self.head.clone_from(head);
            self.armed = *armed;
            return;
        }
        if let ObserverEvent::ApprovalArmed { pr, issue } = event
            && is_sole
            && self.pr.is_none()
            && *issue == Some(self.issue)
        {
            self.pr = Some(*pr);
        }
        match event {
            ObserverEvent::ApprovalArmed { pr, .. } if self.pr == Some(*pr) => {
                self.armed = true;
                self.phase = Phase::PrArmed;
            }
            ObserverEvent::GateHeld { pr, head } if self.holds(*pr, head.as_deref()) => {
                self.gate = Some(Gate {
                    pr: *pr,
                    head: head.clone(),
                });
            }
            ObserverEvent::HeadChanged { pr, head } if self.pr == Some(*pr) => {
                self.move_head(head.clone());
            }
            ObserverEvent::PrMerged { pr } if self.pr == Some(*pr) => {
                self.gate = None;
                self.phase = Phase::Merged;
                self.warning = None;
            }
            ObserverEvent::PrClosed { pr } if self.pr == Some(*pr) => {
                self.gate = None;
                self.armed = false;
                if matches!(self.phase, Phase::PrOpen | Phase::PrArmed) {
                    self.phase = Phase::PrClosed;
                }
            }
            _ => {}
        }
    }

    /// Whether a gate on this head concerns the lane. An unknown head cannot contradict.
    fn holds(&self, pr: u64, head: Option<&str>) -> bool {
        let known = self.head.as_deref().zip(head);
        self.pr == Some(pr) && known.is_none_or(|(current, held)| current == held)
    }

    /// An approval and a held gate count only for the head that they were given for.
    fn move_head(&mut self, head: Option<String>) {
        let is_same = |gate: &Gate| gate.head.is_some() && gate.head == head;
        if !self.gate.as_ref().is_some_and(is_same) {
            self.gate = None;
        }
        self.head = head;
        self.armed = false;
        if self.phase == Phase::PrArmed {
            self.phase = if self.is_live() {
                Phase::Working { resumed: None }
            } else {
                Phase::PrOpen
            };
        }
    }

    /// The displayed state. A held gate hides a warning, and a warning hides the phase.
    pub fn state(&self) -> (AgentState, Option<BlockedKind>) {
        if self.gate.is_some() {
            (AgentState::Blocked, Some(BlockedKind::Question))
        } else if self.warning.is_some() {
            (AgentState::Blocked, None)
        } else {
            self.phase.state()
        }
    }

    pub fn expires_at(&self, done_retention_ms: i64) -> Option<i64> {
        expires_at(self.state().0, self.retained_at, done_retention_ms)
    }

    pub fn message(&self) -> String {
        if let Some(gate) = &self.gate {
            return format!("gate held (PR #{})", gate.pr);
        }
        if let Some(warning) = &self.warning {
            let name = match warning.kind {
                WarningKind::Stalled => "stalled",
                WarningKind::Overdue => "overdue",
            };
            return with(name, warning.minutes.map(|m| format!("{m}m")).as_deref());
        }
        let pr = self.pr.map(|pr| format!("PR #{pr}"));
        let the_pr = || pr.clone().unwrap_or_else(|| "PR".to_owned());
        match &self.phase {
            Phase::Working { resumed: None } => with("implementing", self.route.as_deref()),
            Phase::Working { resumed } => with("resumed", resumed.as_deref()),
            Phase::AskUser => "needs founder decision".to_owned(),
            Phase::FounderStep => with("handoff reported", pr.as_deref()),
            Phase::HandBack { cause } => with("hand_back", cause.as_deref()),
            Phase::NotActionable => "not actionable".to_owned(),
            Phase::PrOpen => format!("{} open", the_pr()),
            Phase::PrArmed => format!("{} armed", the_pr()),
            Phase::PrClosed => format!("{} closed", the_pr()),
            Phase::Merged => with("merged", pr.as_deref()),
            Phase::Completed => "completed".to_owned(),
            Phase::Failed { cause } => cause.clone(),
            Phase::Unknown => "ended, outcome unknown".to_owned(),
        }
    }

    pub fn view(&self) -> AgentView {
        let (state, kind) = self.state();
        let name = self.repo.rsplit('/').next().unwrap_or(&self.repo);
        let attempt = self.attempt_num.filter(|&num| num > 1);
        let attempt = attempt.map_or(String::new(), |num| format!(" try {num}"));
        let model = self.model.as_ref().map(|model| format!(" ({model})"));
        AgentView {
            id: self.id(),
            repo: self.repo.clone(),
            slug: lane_slug(&self.repo, self.issue, self.designer),
            role: if self.designer {
                AgentRole::Design
            } else {
                AgentRole::Lane
            },
            app: OscApp::resolve(self.model.as_deref(), self.harness, self.route.as_deref()),
            title: clean(
                &format!(
                    "{name}#{}{attempt}{}",
                    self.issue,
                    model.unwrap_or_default()
                ),
                crate::osc::MAX_TITLE_BYTES,
            ),
            state,
            kind,
            message: clean(&self.message(), crate::osc::MAX_MESSAGE_BYTES),
            progress: None,
            live: self.is_live(),
        }
    }
}

/// When the pane of an agent goes away that ended at `retained_at` in this state.
pub(super) fn expires_at(
    state: AgentState,
    retained_at: Option<i64>,
    done_retention_ms: i64,
) -> Option<i64> {
    let kept = match state {
        AgentState::Blocked | AgentState::Error => OPEN_RETENTION_MS,
        AgentState::Done | AgentState::Working | AgentState::Idle => done_retention_ms,
    };
    retained_at.map(|at| at.saturating_add(kept))
}

pub(super) fn with(name: &str, detail: Option<&str>) -> String {
    detail.map_or_else(|| name.to_owned(), |detail| format!("{name} ({detail})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_outcome_has_an_honest_state_and_message() {
        use AgentState::{Blocked, Done, Error};
        let question = Some(BlockedKind::Question);
        let rows = [
            (
                "ask_user",
                None,
                Blocked,
                question,
                "needs founder decision",
            ),
            (
                "hand_back",
                Some("founder_step"),
                Blocked,
                question,
                "handoff reported (PR #9)",
            ),
            (
                "hand_back",
                Some("usage_limit"),
                Blocked,
                question,
                "hand_back (usage_limit)",
            ),
            ("hand_back", None, Blocked, question, "hand_back"),
            ("not_actionable", None, Blocked, question, "not actionable"),
            ("exited_with_pr", None, Done, None, "PR #9 open"),
            ("completed", None, Done, None, "merged (PR #9)"),
            ("pr_merged", None, Done, None, "merged (PR #9)"),
            ("failed", None, Error, None, "failed"),
            (
                "failed",
                Some("host_limit"),
                Error,
                None,
                "failed (host_limit)",
            ),
            ("failed", Some("not_logged_in"), Error, None, "login failed"),
            ("stopped", Some("stopped"), Error, None, "stopped"),
            ("killed", Some("killed"), Error, None, "killed"),
            ("signaled", None, Error, None, "signaled"),
            ("free text", Some("free text"), Error, None, "failed"),
        ];
        for (outcome, cause, state, kind, message) in rows {
            let mut entry = Entry::new(Uuid::nil(), "acme/app", 7);
            entry.pr = Some(9);
            entry.end(Phase::exited(Some(outcome), cause, entry.pr), 0);
            assert_eq!(entry.state(), (state, kind), "{outcome} {cause:?}");
            assert_eq!(entry.message(), message, "{outcome} {cause:?}");
        }
    }

    #[test]
    fn stored_exit_causes_map_like_events() {
        let failed = |cause: &str| Phase::Failed {
            cause: cause.to_owned(),
        };
        for (text, phase) in [
            (
                "exited(0): hand_back (founder_step), left to the founder",
                Phase::FounderStep,
            ),
            ("exited(0): ask_user", Phase::AskUser),
            ("exited(0): exited_with_pr", Phase::PrOpen),
            ("not_logged_in: run claude login", failed("login failed")),
            ("stopped", failed("stopped")),
            ("exited(1)", failed("failed")),
        ] {
            assert_eq!(Phase::from_exit_cause(text, Some(9)), phase, "{text}");
        }
    }
}
