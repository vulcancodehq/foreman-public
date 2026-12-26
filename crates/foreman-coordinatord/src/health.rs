//! The status that a watchdog outside this process reads.

use std::io::Write as _;
use std::path::Path;

use serde::Serialize;

use crate::error::{CoordError, CoordResult};
use crate::state::Counters;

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
