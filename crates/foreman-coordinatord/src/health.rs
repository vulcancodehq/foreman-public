//! The status that a watchdog outside this process reads.

use std::io::Write as _;
use std::path::Path;

use serde::Serialize;

use crate::error::{CoordError, CoordResult};
use crate::judge::JudgeRole;
use crate::state::Counters;

/// The judge job that is open now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ActiveJudge {
    pub role: JudgeRole,
    pub issue: u64,
}

/// Ages are in seconds. A stale `loop_heartbeat_at` means that the loop hangs or is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthReport {
    pub loop_heartbeat_at: i64,
    pub daemon_sync_age: Option<i64>,
    pub oldest_undelivered_alert_age: Option<i64>,
    pub draining: bool,
    pub emergency_stopped: bool,
    #[serde(flatten)]
    pub counters: Counters,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_judge: Option<ActiveJudge>,
    pub checks: CheckHealth,
}

/// A summary of the scheduled observation checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CheckHealth {
    pub enabled: bool,
    /// Whether nothing is admitted, evaluated or published until the anchor is readable again.
    pub anchor_suspended: bool,
    pub pending: u32,
    pub completed: u32,
    pub cancelled: u32,
    pub last_poll_at: Option<i64>,
    pub last_full_scan_at: Option<i64>,
    pub check_wakes_today: u32,
    /// Checks with a comment or a Bug that may or may not exist.
    pub uncertain_deliveries: u32,
    /// Checks whose Bug the founder has to look for.
    pub filing_uncertain: u32,
}

pub fn write_health(path: &Path, report: &HealthReport) -> CoordResult<()> {
    let bytes =
        serde_json::to_vec_pretty(report).map_err(|error| CoordError::answer("health", error))?;
    write_atomic(path, &bytes)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> CoordResult<()> {
    let dir = path
        .parent()
        .ok_or_else(|| CoordError::Config(format!("{} has no directory", path.display())))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}
