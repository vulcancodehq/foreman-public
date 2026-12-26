use crate::model::{
    AgentId, AgentRole, AgentState, AgentView, CoordinatorHealth, coordinator_slug,
};
use crate::text::code;

/// The heartbeat stands still while a judge runs, for up to the documented `wake_timeout_secs`.
const HEARTBEAT_STALE_SECS: i64 = 1800 + 120;
const SYNC_STALE_SECS: i64 = 900;

/// Describes the last reported status. `now` is in Unix seconds.
pub fn view(id: AgentId, repo: &str, health: &CoordinatorHealth, now: i64) -> AgentView {
    let silent = now.saturating_sub(health.loop_heartbeat_at).max(0);
    let sync = health.daemon_sync_age;
    let (state, message) = if health.emergency_stopped {
        (AgentState::Error, "emergency stop".to_owned())
    } else if silent > HEARTBEAT_STALE_SECS {
        (AgentState::Error, format!("heartbeat stale ({silent}s)"))
    } else if health.undelivered_alerts > 0 {
        let count = health.undelivered_alerts;
        (AgentState::Blocked, format!("undelivered alerts ({count})"))
    } else if let Some(age) = sync.filter(|&age| age > SYNC_STALE_SECS) {
        (AgentState::Blocked, format!("daemon sync stale ({age}s)"))
    } else if health.draining {
        (AgentState::Idle, "draining".to_owned())
    } else {
        (AgentState::Idle, watching(health, sync))
    };
    let name = repo.rsplit('/').next().unwrap_or(repo);
    AgentView {
        id,
        slug: coordinator_slug(name),
        role: AgentRole::Coordinator,
        title: format!("{name} coordinator (last reported)"),
        state,
        kind: None,
        message,
        progress: None,
        live: true,
    }
}

fn watching(health: &CoordinatorHealth, sync: Option<i64>) -> String {
    let sync = sync.map_or("unknown".to_owned(), |age| format!("{age}s"));
    let judge = health.active_judge.as_ref().and_then(|judge| {
        let role = code(&judge.role)?;
        Some(format!(", judge {role} #{}", judge.issue))
    });
    format!(
        "watching (sync {sync}, wakes {}{})",
        health.wakes_today,
        judge.unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_last_report_is_never_shown_as_fresher_than_it_is() {
        use AgentState::{Blocked, Error, Idle};
        let base = json!({
            "loop_heartbeat_at": 10_000, "daemon_sync_age": 5, "oldest_undelivered_alert_age": null,
            "draining": false, "emergency_stopped": false, "wakes_today": 3, "open_judges": 0,
            "open_lanes": 1, "undelivered_alerts": 0, "uncertain_alerts": 0,
            "oldest_undelivered_at": null,
        });
        let judge = json!({"active_judge": {"role": "review", "issue": 12}});
        for (change, now, state, message) in [
            (json!({}), 10_002, Idle, "watching (sync 5s, wakes 3)"),
            (
                judge,
                10_000,
                Idle,
                "watching (sync 5s, wakes 3, judge review #12)",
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
