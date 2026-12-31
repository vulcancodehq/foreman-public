use serde::Serialize;
use serde_json::Value;

use super::foreman::{SUMMARY_SECS, guest};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::TargetConfig;
use crate::session::Session;
use crate::text::{Fields, word};

const HEALTH_PATH: &str = "/home/foreman-founder/.local/state/foreman-coordinatord/health.json";

/// The last status that `foreman-coordinatord` reported. Ages are in seconds.
#[derive(Serialize)]
pub(super) struct Coordinator {
    loop_heartbeat_at: i64,
    daemon_sync_age: Option<i64>,
    oldest_undelivered_alert_age: Option<i64>,
    draining: bool,
    emergency_stopped: bool,
    wakes_today: u64,
    open_judges: u64,
    open_lanes: u64,
    undelivered_alerts: u64,
    uncertain_alerts: u64,
    oldest_undelivered_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_judge: Option<Judge>,
}

#[derive(Serialize)]
struct Judge {
    role: String,
    issue: u64,
}

pub(super) fn coordinator(
    config: &RuntimeConfig,
    target: &TargetConfig,
    session: &mut Session<'_>,
) -> Result<Coordinator, ObserveError> {
    // The guest reads the file, so a symbolic link in the guest cannot name a file of the host.
    let args = ["-c", "65536", "--", HEALTH_PATH];
    let source = guest(config, target, SUMMARY_SECS, "/usr/bin/head", &args)?;
    let output = session.collect(source)?;
    let value: Value = serde_json::from_slice(&output).map_err(|_| ObserveError::SourceInvalid)?;
    project(Fields(&value)).ok_or(ObserveError::SourceInvalid)
}

fn project(health: Fields<'_>) -> Option<Coordinator> {
    let judge = health.object("active_judge");
    Some(Coordinator {
        loop_heartbeat_at: health.signed("loop_heartbeat_at")?,
        daemon_sync_age: health.signed("daemon_sync_age"),
        oldest_undelivered_alert_age: health.signed("oldest_undelivered_alert_age"),
        draining: health.flag("draining")?,
        emergency_stopped: health.flag("emergency_stopped")?,
        wakes_today: health.unsigned("wakes_today")?,
        open_judges: health.unsigned("open_judges")?,
        open_lanes: health.unsigned("open_lanes")?,
        undelivered_alerts: health.unsigned("undelivered_alerts")?,
        uncertain_alerts: health.unsigned("uncertain_alerts")?,
        oldest_undelivered_at: health.signed("oldest_undelivered_at"),
        active_judge: judge
            .text("role")
            .and_then(word)
            .zip(judge.unsigned("issue"))
            .map(|(role, issue)| Judge { role, issue }),
    })
}
