use foreman_protocol::DisplayKind;

use super::entry::with;
use crate::model::{
    AgentId, AgentRole, AgentState, AgentView, CoordinatorHealth, OscApp, coordinator_slug,
};
use crate::text::code;

/// The heartbeat stands still while a judge runs, for up to the documented `wake_timeout_secs`.
const HEARTBEAT_STALE_SECS: i64 = 1800 + 120;
const SYNC_STALE_SECS: i64 = 900;

/// The most urgent thing in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Condition {
    EmergencyStop,
    HeartbeatStale(i64),
    AlertsUndelivered,
    SyncStale(i64),
    Judging(String),
    Draining,
    Watching,
}

fn condition(health: &CoordinatorHealth, now: i64) -> Condition {
    let silent = now.saturating_sub(health.loop_heartbeat_at).max(0);
    let stale_sync = health.daemon_sync_age.filter(|&age| age > SYNC_STALE_SECS);
    if health.emergency_stopped {
        Condition::EmergencyStop
    } else if silent > HEARTBEAT_STALE_SECS {
        Condition::HeartbeatStale(silent)
    } else if health.undelivered_alerts > 0 {
        Condition::AlertsUndelivered
    } else if let Some(age) = stale_sync {
        Condition::SyncStale(age)
    } else if let Some(judge) = judge(health) {
        Condition::Judging(judge)
    } else if health.draining {
        Condition::Draining
    } else {
        Condition::Watching
    }
}

/// A report as the pane of the coordinator prints it.
pub(super) struct Status {
    pub(super) kind: DisplayKind,
    label: String,
    sync: String,
    counts: String,
}

impl Status {
    pub(super) fn line(&self) -> String {
        format!("{} · sync {} · {}", self.label, self.sync, self.counts)
    }

    /// Whether only the age of the last sync can differ.
    pub(super) fn is_same(&self, other: &Self) -> bool {
        (&self.label, &self.counts) == (&other.label, &other.counts)
    }
}

pub(super) fn status(health: &CoordinatorHealth, now: i64) -> Status {
    let condition = condition(health, now);
    let judge = judge(health).map(|judge| format!(" · judge {judge}"));
    let judge = judge.filter(|_| !matches!(condition, Condition::Judging(_)));
    let is_draining = health.draining && condition != Condition::Draining;
    let uncertain = health.uncertain_alerts;
    let uncertain = (uncertain > 0).then(|| format!("{uncertain} uncertain"));
    let alerts = with(&health.undelivered_alerts.to_string(), uncertain.as_deref());
    let (kind, label) = match condition {
        Condition::EmergencyStop => (DisplayKind::Error, "■ EMERGENCY STOP".to_owned()),
        Condition::HeartbeatStale(_) => (DisplayKind::Error, "✗ HEARTBEAT STALE".to_owned()),
        Condition::AlertsUndelivered => (DisplayKind::Warning, "▲ ALERTS UNDELIVERED".to_owned()),
        Condition::SyncStale(_) => (DisplayKind::Warning, "▲ SYNC STALE".to_owned()),
        Condition::Judging(judge) => (DisplayKind::Heading, format!("⚡ JUDGE {judge}")),
        Condition::Draining => (DisplayKind::Warning, "◌ DRAINING".to_owned()),
        Condition::Watching => (DisplayKind::Success, "● WATCHING".to_owned()),
    };
    Status {
        kind,
        label,
        sync: sync(health),
        counts: format!(
            "wakes {} · lanes {} · judges {} · alerts {alerts}{}{}",
            health.wakes_today,
            health.open_lanes,
            health.open_judges,
            judge.unwrap_or_default(),
            if is_draining { " · draining" } else { "" },
        ),
    }
}

/// Describes the last reported status. `now` is in Unix seconds.
pub fn view(id: AgentId, repo: &str, health: &CoordinatorHealth, now: i64) -> AgentView {
    let activity = format!("sync {}, wakes {}", sync(health), health.wakes_today);
    let (state, message) = match condition(health, now) {
        Condition::EmergencyStop => (AgentState::Error, "emergency stop".to_owned()),
        Condition::HeartbeatStale(secs) => {
            (AgentState::Error, format!("heartbeat stale ({secs}s)"))
        }
        Condition::AlertsUndelivered => {
            let count = health.undelivered_alerts;
            (AgentState::Blocked, format!("undelivered alerts ({count})"))
        }
        Condition::SyncStale(secs) => (AgentState::Blocked, format!("daemon sync stale ({secs}s)")),
        Condition::Judging(judge) => (AgentState::Working, format!("judge {judge} ({activity})")),
        Condition::Draining => (AgentState::Idle, "draining".to_owned()),
        Condition::Watching => (AgentState::Idle, format!("watching ({activity})")),
    };
    let name = repo.rsplit('/').next().unwrap_or(repo);
    AgentView {
        id,
        repo: repo.to_owned(),
        slug: coordinator_slug(name),
        role: AgentRole::Coordinator,
        app: OscApp::Foreman,
        title: format!("{name} coordinator (last reported)"),
        state,
        kind: None,
        message,
        progress: None,
        live: true,
    }
}

fn sync(health: &CoordinatorHealth) -> String {
    let age = health.daemon_sync_age;
    age.map_or("unknown".to_owned(), |age| format!("{age}s"))
}

fn judge(health: &CoordinatorHealth) -> Option<String> {
    let judge = health.active_judge.as_ref()?;
    Some(format!("{} #{}", code(&judge.role)?, judge.issue))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_last_report_is_never_shown_as_fresher_than_it_is() {
        use AgentState::{Blocked, Error, Idle, Working};
        let base = json!({
            "loop_heartbeat_at": 10_000, "daemon_sync_age": 5, "oldest_undelivered_alert_age": null,
            "draining": false, "emergency_stopped": false, "wakes_today": 3, "open_judges": 0,
            "open_lanes": 1, "undelivered_alerts": 0, "uncertain_alerts": 0,
            "oldest_undelivered_at": null,
        });
        let judge = json!({"role": "wake", "issue": 12});
        let judging =
            |field: &str, value: serde_json::Value| json!({"active_judge": judge, field: value});
        for (change, now, state, message) in [
            (json!({}), 10_002, Idle, "watching (sync 5s, wakes 3)"),
            (
                json!({"active_judge": judge}),
                10_000,
                Working,
                "judge wake #12 (sync 5s, wakes 3)",
            ),
            (
                judging("draining", json!(true)),
                10_000,
                Working,
                "judge wake #12 (sync 5s, wakes 3)",
            ),
            (
                judging("undelivered_alerts", json!(1)),
                10_000,
                Blocked,
                "undelivered alerts (1)",
            ),
            (
                judging("daemon_sync_age", json!(901)),
                10_000,
                Blocked,
                "daemon sync stale (901s)",
            ),
            (
                judging("emergency_stopped", json!(true)),
                10_000,
                Error,
                "emergency stop",
            ),
            (
                json!({"active_judge": {"role": "free text", "issue": 12}}),
                10_000,
                Idle,
                "watching (sync 5s, wakes 3)",
            ),
            (
                json!({"daemon_sync_age": null}),
                10_000,
                Idle,
                "watching (sync unknown, wakes 3)",
            ),
            (json!({"draining": true}), 10_000, Idle, "draining"),
            (
                json!({"daemon_sync_age": 901, "draining": true}),
                10_000,
                Blocked,
                "daemon sync stale (901s)",
            ),
            (
                json!({"undelivered_alerts": 2}),
                10_000,
                Blocked,
                "undelivered alerts (2)",
            ),
            (json!({}), 11_921, Error, "heartbeat stale (1921s)"),
            (
                json!({"emergency_stopped": true, "undelivered_alerts": 2}),
                99_999,
                Error,
                "emergency stop",
            ),
        ] {
            let mut health = base.clone();
            let fields = change.as_object().unwrap().clone();
            health.as_object_mut().unwrap().extend(fields);
            let health = serde_json::from_value(health).unwrap();
            let id = AgentId::coordinator("acme/app").unwrap();
            let view = view(id, "acme/app", &health, now);
            assert_eq!((view.state, view.message.as_str()), (state, message));
        }
    }
}
