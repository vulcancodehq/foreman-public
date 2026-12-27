//! What the pane of the coordinator prints.

use chrono::DateTime;
use foreman_protocol::DisplayKind;
use uuid::Uuid;

use super::entry::{Phase, with};
use super::{Effect, Entry, Observer, SidecarEntry, health};
use crate::model::{
    AgentId, AgentRole, AgentState, AgentView, LogLine, ObserverEvent, WarningKind,
};
use crate::text::code;

impl Observer {
    /// The current status for a pane of `id` that just connected. Empty unless `id` is the
    /// coordinator and its health is known.
    pub fn greeting(&self, id: &AgentId, now: i64) -> Vec<LogLine> {
        let Some(health) = &self.health else {
            return Vec::new();
        };
        let Some(repo) = self.coordinator_repo().filter(|_| self.is_coordinator(id)) else {
            return Vec::new();
        };
        let status = health::status(health, now / 1000);
        let heading = format!("━━ Foreman Coordinator · {repo} ━━");
        let views = self.views(now);
        let fleet = views.values().filter(|view| {
            view.role != AgentRole::Coordinator && view.repo.eq_ignore_ascii_case(repo)
        });
        [
            LogLine::styled(DisplayKind::Heading, heading),
            LogLine::styled(status.kind, status.line()),
        ]
        .into_iter()
        .chain(fleet.map(member))
        .collect()
    }

    /// Prints the first status, and later ones that differ in more than ages.
    pub(super) fn report_health(&mut self, now: i64) {
        let Some((id, _)) = &self.config.coordinator else {
            return;
        };
        let id = id.clone();
        let Some(health) = &self.health else { return };
        let status = health::status(health, now / 1000);
        let lines = match &self.reported {
            None => self.greeting(&id, now),
            Some(reported) if reported.is_same(&status) => return,
            Some(_) => {
                let at = DateTime::from_timestamp_millis(now).unwrap_or_default();
                let line = format!("{} {}", at.format("%H:%M:%SZ"), status.line());
                vec![LogLine::styled(status.kind, line)]
            }
        };
        self.reported = Some(status);
        let shown = lines.into_iter().map(|line| Effect::Show(id.clone(), line));
        self.effects.extend(shown);
    }

    pub(super) fn report_event(&mut self, repo: &str, event: &ObserverEvent) {
        let line = event_line(event, |attempt| {
            self.ledger.entries.get(&AgentId::lane(attempt))
        });
        if let Some(line) = line {
            self.report_activity(repo, line);
        }
    }

    pub(super) fn report_activity(&mut self, repo: &str, line: LogLine) {
        let is_own = self
            .coordinator_repo()
            .is_some_and(|own| own.eq_ignore_ascii_case(repo));
        if let Some((id, _)) = self.config.coordinator.as_ref().filter(|_| is_own) {
            self.effects.push(Effect::Show(id.clone(), line));
        }
    }

    fn is_coordinator(&self, id: &AgentId) -> bool {
        let coordinator = self.config.coordinator.as_ref();
        coordinator.is_some_and(|(coordinator, _)| coordinator == id)
    }

    pub(super) fn coordinator_repo(&self) -> Option<&str> {
        let (id, _) = self.config.coordinator.as_ref()?;
        Some(id.as_str().trim_start_matches("coord:"))
    }
}

const fn mark(state: AgentState) -> (char, DisplayKind) {
    match state {
        AgentState::Working => ('●', DisplayKind::Plain),
        AgentState::Blocked => ('▲', DisplayKind::Warning),
        AgentState::Done => ('✓', DisplayKind::Success),
        AgentState::Error => ('✗', DisplayKind::Error),
        AgentState::Idle => ('●', DisplayKind::Meta),
    }
}

fn member(view: &AgentView) -> LogLine {
    let (mark, kind) = mark(view.state);
    let state = view.state.as_str();
    let text = format!(
        "  {mark} {} · {} · {state} · {}",
        view.title, view.slug, view.message
    );
    LogLine::styled(kind, text)
}

fn event_line<'a>(
    event: &ObserverEvent,
    entry: impl Fn(Uuid) -> Option<&'a Entry>,
) -> Option<LogLine> {
    let short = |attempt: &Uuid| attempt.simple().to_string()[..6].to_owned();
    let lane = |attempt: &Uuid| match entry(*attempt) {
        Some(entry) => format!("lane #{}", entry.issue),
        None => format!("lane {}", short(attempt)),
    };
    let (kind, text) = match event {
        ObserverEvent::LaneStarted { attempt, issue } => {
            let text = format!("▶ lane #{issue} started ({})", short(attempt));
            (DisplayKind::Plain, text)
        }
        ObserverEvent::LaneResumed { issue, reason, .. } => {
            let resumed = format!("▶ lane #{issue} resumed");
            (DisplayKind::Plain, with(&resumed, reason.as_deref()))
        }
        ObserverEvent::LaneExited {
            attempt,
            outcome,
            cause,
            pr,
        } => {
            let pr = pr.or_else(|| entry(*attempt)?.pr);
            let (state, _) = Phase::exited(outcome.as_deref(), cause.as_deref(), pr).state();
            let (_, kind) = mark(state);
            let mark = if state == AgentState::Error {
                '✗'
            } else {
                '✓'
            };
            let outcome = outcome.as_deref().and_then(code);
            let outcome = outcome.unwrap_or_else(|| "failed".to_owned());
            let outcome = with(&outcome, cause.as_deref().and_then(code).as_deref());
            let pr = pr.map_or(String::new(), |pr| format!(" PR #{pr}"));
            let lane = lane(attempt);
            (kind, format!("{mark} {lane} exited: {outcome}{pr}"))
        }
        ObserverEvent::LaneParked { attempt, pr } => {
            let pr = pr.map_or(String::new(), |pr| format!(", PR #{pr} armed"));
            let lane = lane(attempt);
            (DisplayKind::Success, format!("✓ {lane} parked{pr}"))
        }
        ObserverEvent::LaneWarning {
            issue,
            kind,
            minutes,
            ..
        } => {
            let name = match kind {
                WarningKind::Stalled => "stalled",
                WarningKind::Overdue => "overdue",
            };
            let minutes = minutes.map(|minutes| format!("{minutes}m"));
            let warning = with(name, minutes.as_deref());
            (DisplayKind::Warning, format!("▲ lane #{issue} {warning}"))
        }
        event => pull_request_line(event)?,
    };
    Some(LogLine::styled(kind, text))
}

fn pull_request_line(event: &ObserverEvent) -> Option<(DisplayKind, String)> {
    Some(match event {
        ObserverEvent::PrOpened {
            pr, issues, armed, ..
        } => {
            let issues = issues.iter().map(|issue| format!(" #{issue}"));
            let armed = if *armed { ", armed" } else { "" };
            let text = format!("● PR #{pr} opened{armed}{}", issues.collect::<String>());
            (DisplayKind::Plain, text)
        }
        ObserverEvent::ApprovalArmed { pr, .. } => {
            (DisplayKind::Success, format!("✓ PR #{pr} armed"))
        }
        ObserverEvent::GateHeld { pr, .. } => {
            (DisplayKind::Warning, format!("▲ PR #{pr} gate held"))
        }
        ObserverEvent::PrMerged { pr } => (DisplayKind::Success, format!("✓ PR #{pr} merged")),
        ObserverEvent::PrClosed { pr } => (DisplayKind::Meta, format!("■ PR #{pr} closed")),
        _ => return None,
    })
}

pub(super) fn sidecar_line(entry: &SidecarEntry) -> LogLine {
    let (mark, kind) = mark(entry.state());
    LogLine::styled(kind, format!("{mark} {}", entry.headline()))
}
