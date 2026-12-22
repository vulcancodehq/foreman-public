//! Durable build slot leases, port leases, host pressure history, and per-repo quotas
//! (`build_slots`, `port_leases`, `host_pressure_samples`, `repo_quotas`).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use foreman_protocol::{LaneState, PressureLevel, RepoQuotaView, SlotKind, SlotLeaseView};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult, sql_to_u16, u64_to_sql};
use crate::sql::{RowExt as _, query_opt, query_vec};
use crate::store::Store;

/// Default maximum retained rows in `host_pressure_samples`.
pub const DEFAULT_MAX_PRESSURE_SAMPLES: usize = 1_000;

const BUILD_SLOT_SELECT: &str = "\
SELECT lease_id, slot_kind, slot_index, holder_id, repo, acquired_at, heartbeat_at, expires_at
FROM build_slots";

const PORT_LEASE_SELECT: &str = "\
SELECT slot, attempt_id, port_base, port_count, leased_at
FROM port_leases";

#[cfg(any(test, feature = "test-support"))]
const PRESSURE_SAMPLE_SELECT: &str = "\
SELECT id, sampled_at, level, total_bytes, available_bytes, swap_used_bytes, raw_level
FROM host_pressure_samples";

const REPO_QUOTA_SELECT: &str = "\
SELECT repo, max_lanes, max_builds, weight, updated_at
FROM repo_quotas";

/// Formats a Unix-epoch timestamp as a fixed-width sortable RFC 3339 UTC timestamp
/// (`YYYY-MM-DDTHH:MM:SSZ`) suitable for lexicographic SQLite `TEXT` comparisons.
pub fn format_rfc3339_utc(ts_unix: i64) -> String {
    const MIN_UNIX: i64 = -62_167_219_200;
    const MAX_UNIX: i64 = 253_402_300_799;
    let clamped = ts_unix.clamp(MIN_UNIX, MAX_UNIX);
    DateTime::<Utc>::from_timestamp(clamped, 0)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Parses an RFC 3339 timestamp string back into Unix-epoch seconds.
pub fn parse_rfc3339_to_unix(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp())
}

fn canonical_repo(repo: &str) -> String {
    repo.trim().to_ascii_lowercase()
}

fn compute_lease_window(now_unix: i64, ttl_secs: u64) -> StoreResult<(String, String)> {
    if ttl_secs == 0 {
        return Err(StoreError::InvalidValue {
            field: "build_slots.ttl_secs",
            detail: "lease TTL must be positive".to_owned(),
        });
    }
    let now_iso = format_rfc3339_utc(now_unix);
    let ttl_i64 = i64::try_from(ttl_secs).unwrap_or(i64::MAX);
    let expires_iso = format_rfc3339_utc(now_unix.saturating_add(ttl_i64));
    if expires_iso <= now_iso {
        return Err(StoreError::InvalidValue {
            field: "build_slots.expires_at",
            detail: "lease expiry must be strictly greater than now".to_owned(),
        });
    }
    Ok((now_iso, expires_iso))
}

/// Persisted row in `build_slots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSlotRecord {
    pub lease_id: String,
    pub slot_kind: SlotKind,
    pub slot_index: u32,
    pub holder_id: String,
    pub repo: Option<String>,
    pub acquired_at: String,
    pub heartbeat_at: String,
    pub expires_at: String,
}

impl BuildSlotRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            lease_id: row.get(0)?,
            slot_kind: row.get_enum(1)?,
            slot_index: row.get_u32(2, "build_slots.slot_index")?,
            holder_id: row.get(3)?,
            repo: row.get(4)?,
            acquired_at: row.get(5)?,
            heartbeat_at: row.get(6)?,
            expires_at: row.get(7)?,
        })
    }

    pub fn to_view(&self) -> SlotLeaseView {
        SlotLeaseView {
            lease_id: self.lease_id.clone(),
            kind: self.slot_kind,
            slot_index: self.slot_index,
            holder_id: self.holder_id.clone(),
            repo: self.repo.clone(),
            acquired_at: self.acquired_at.clone(),
            heartbeat_at: self.heartbeat_at.clone(),
            expires_at: self.expires_at.clone(),
        }
    }
}

/// Limits, ownership, and lease timing for an atomic build slot claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSlotAcquireRequest {
    pub lease_id: String,
    pub kind: SlotKind,
    pub max_slots: u32,
    pub max_per_holder: Option<u32>,
    pub holder_id: String,
    pub repo: Option<String>,
    pub now_unix: i64,
    pub ttl_secs: u64,
}

/// Outcome of an atomic [`Store::acquire_build_slot_atomic`] attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotAcquireOutcome {
    Acquired(BuildSlotRecord),
    Full {
        earliest_expires_at: Option<String>,
    },
    RepoLimitReached {
        repo: String,
        max_builds: u32,
        earliest_expires_at: Option<String>,
    },
    HolderLimitReached {
        holder_id: String,
        max_per_holder: u32,
        earliest_expires_at: Option<String>,
    },
}

/// Outcome of [`Store::heartbeat_build_slot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotHeartbeatOutcome {
    Updated(BuildSlotRecord),
    NotFound,
    HolderMismatch { actual_holder_id: String },
}

/// Outcome of [`Store::release_build_slot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotReleaseOutcome {
    Released(BuildSlotRecord),
    NotFound,
    HolderMismatch { actual_holder_id: String },
}

/// Persisted row in `port_leases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortLeaseRecord {
    pub slot: u16,
    pub attempt_id: String,
    pub port_base: u16,
    pub port_count: u16,
    pub leased_at: String,
}

impl PortLeaseRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            slot: sql_to_u16(row.get(0)?, "port_leases.slot")?,
            attempt_id: row.get(1)?,
            port_base: sql_to_u16(row.get(2)?, "port_leases.port_base")?,
            port_count: sql_to_u16(row.get(3)?, "port_leases.port_count")?,
            leased_at: row.get(4)?,
        })
    }
}

/// Input sample persisted into `host_pressure_samples`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHostPressureSample {
    pub sampled_at: String,
    pub level: PressureLevel,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_used_bytes: u64,
    pub raw_level: i32,
}

/// Persisted row in `host_pressure_samples`.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPressureSampleRecord {
    pub id: i64,
    pub sampled_at: String,
    pub level: PressureLevel,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_used_bytes: u64,
    pub raw_level: i32,
}

#[cfg(any(test, feature = "test-support"))]
impl HostPressureSampleRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            id: row.get(0)?,
            sampled_at: row.get(1)?,
            level: row.get_enum(2)?,
            total_bytes: row.get_u64(3, "host_pressure_samples.total_bytes")?,
            available_bytes: row.get_u64(4, "host_pressure_samples.available_bytes")?,
            swap_used_bytes: row.get_u64(5, "host_pressure_samples.swap_used_bytes")?,
            raw_level: i32::try_from(row.get::<_, i64>(6)?).map_err(|_| {
                StoreError::InvalidValue {
                    field: "host_pressure_samples.raw_level",
                    detail: "value out of i32 range".to_owned(),
                }
            })?,
        })
    }
}

/// Persisted row in `repo_quotas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoQuotaRecord {
    pub repo: String,
    pub max_lanes: Option<u32>,
    pub max_builds: Option<u32>,
    pub weight: u32,
    pub updated_at: String,
}

impl RepoQuotaRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            max_lanes: row.get_opt_u32(1, "repo_quotas.max_lanes")?,
            max_builds: row.get_opt_u32(2, "repo_quotas.max_builds")?,
            weight: row.get_u32(3, "repo_quotas.weight")?,
            updated_at: row.get(4)?,
        })
    }

    pub fn to_view(&self) -> RepoQuotaView {
        RepoQuotaView {
            repo: self.repo.clone(),
            max_lanes: self.max_lanes,
            max_builds: self.max_builds,
            weight: self.weight,
            updated_at: self.updated_at.clone(),
        }
    }
}

fn build_slot_limit(
    tx: &Connection,
    kind_str: &str,
    holder_id: &str,
    max_per_holder: Option<u32>,
    repo: Option<&str>,
) -> StoreResult<Option<SlotAcquireOutcome>> {
    if let Some(limit) = max_per_holder {
        let holder_active: Vec<String> = query_vec(
            tx,
            "SELECT expires_at FROM build_slots
             WHERE slot_kind = ?1 AND holder_id = ?2
             ORDER BY expires_at ASC",
            params![kind_str, &holder_id],
            |row| Ok(row.get(0)?),
        )?;
        if holder_active.len() >= limit as usize {
            return Ok(Some(SlotAcquireOutcome::HolderLimitReached {
                holder_id: holder_id.to_owned(),
                max_per_holder: limit,
                earliest_expires_at: holder_active.into_iter().next(),
            }));
        }
    }

    if let Some(repo_key) = repo {
        let repo_cap: Option<Option<u32>> = query_opt(
            tx,
            "SELECT max_builds FROM repo_quotas WHERE repo = ?1",
            params![repo_key],
            |row| row.get_opt_u32(0, "repo_quotas.max_builds"),
        )?;
        if let Some(Some(max_builds)) = repo_cap {
            let repo_active: Vec<String> = query_vec(
                tx,
                "SELECT expires_at FROM build_slots
                 WHERE slot_kind = ?1 AND repo = ?2
                 ORDER BY expires_at ASC",
                params![kind_str, repo_key],
                |row| Ok(row.get(0)?),
            )?;
            if repo_active.len() >= max_builds as usize {
                return Ok(Some(SlotAcquireOutcome::RepoLimitReached {
                    repo: repo_key.to_owned(),
                    max_builds,
                    earliest_expires_at: repo_active.into_iter().next(),
                }));
            }
        }
    }
    Ok(None)
}

fn next_build_slot(tx: &Connection, kind_str: &str, max_slots: u32) -> StoreResult<Option<u32>> {
    let occupied: HashSet<u32> = query_vec(
        tx,
        "SELECT slot_index FROM build_slots WHERE slot_kind = ?1",
        params![kind_str],
        |row| row.get_u32(0, "build_slots.slot_index"),
    )?
    .into_iter()
    .collect();

    Ok(if occupied.len() >= max_slots as usize {
        None
    } else {
        (0..max_slots).find(|idx| !occupied.contains(idx))
    })
}

impl Store {
    /// Atomically prunes expired slots for `kind`, enforces optional per-holder and per-repo
    /// `max_builds` caps, and claims the lowest free `slot_index` in `0..max_slots`.
    pub async fn acquire_build_slot_atomic(
        &self,
        req: BuildSlotAcquireRequest,
    ) -> StoreResult<SlotAcquireOutcome> {
        let BuildSlotAcquireRequest {
            lease_id,
            kind,
            max_slots,
            max_per_holder,
            holder_id,
            repo,
            now_unix,
            ttl_secs,
        } = req;
        if lease_id.trim().is_empty() {
            return Err(StoreError::InvalidValue {
                field: "build_slots.lease_id",
                detail: "lease_id must not be empty".to_owned(),
            });
        }
        if holder_id.trim().is_empty() {
            return Err(StoreError::InvalidValue {
                field: "build_slots.holder_id",
                detail: "holder_id must not be empty".to_owned(),
            });
        }
        let repo = repo.map(|r| canonical_repo(&r)).filter(|r| !r.is_empty());
        let (now_iso, expires_iso) = compute_lease_window(now_unix, ttl_secs)?;
        let kind_str = kind.as_str();

        self.write_tx(move |tx| {
            tx.execute(
                "DELETE FROM build_slots WHERE slot_kind = ?1 AND expires_at <= ?2",
                params![kind_str, &now_iso],
            )?;

            if let Some(outcome) =
                build_slot_limit(tx, kind_str, &holder_id, max_per_holder, repo.as_deref())?
            {
                return Ok(outcome);
            }
            let slot_index = next_build_slot(tx, kind_str, max_slots)?;
            let Some(slot_index) = slot_index else {
                let earliest: Option<String> = query_opt(
                    tx,
                    "SELECT MIN(expires_at) FROM build_slots WHERE slot_kind = ?1",
                    params![kind_str],
                    |row| Ok(row.get::<_, Option<String>>(0)?),
                )?
                .flatten();
                return Ok(SlotAcquireOutcome::Full {
                    earliest_expires_at: earliest,
                });
            };

            tx.execute(
                "INSERT INTO build_slots (
                     lease_id, slot_kind, slot_index, holder_id, repo,
                     acquired_at, heartbeat_at, expires_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    &lease_id,
                    kind_str,
                    i64::from(slot_index),
                    &holder_id,
                    &repo,
                    &now_iso,
                    &now_iso,
                    &expires_iso,
                ],
            )?;

            Ok(SlotAcquireOutcome::Acquired(BuildSlotRecord {
                lease_id,
                slot_kind: kind,
                slot_index,
                holder_id,
                repo,
                acquired_at: now_iso.clone(),
                heartbeat_at: now_iso,
                expires_at: expires_iso,
            }))
        })
        .await
    }

    /// Extends an active build slot lease. Fails closed if the lease is expired/missing or
    /// if `expected_holder_id` is `Some` and does not match the lease owner.
    pub async fn heartbeat_build_slot(
        &self,
        lease_id: &str,
        expected_holder_id: Option<&str>,
        now_unix: i64,
        ttl_secs: u64,
    ) -> StoreResult<SlotHeartbeatOutcome> {
        let lease_id = lease_id.to_owned();
        let expected_holder_id = expected_holder_id.map(ToOwned::to_owned);
        let (now_iso, expires_iso) = compute_lease_window(now_unix, ttl_secs)?;

        self.write_tx(move |tx| {
            let Some(current) = query_opt(
                tx,
                &format!("{BUILD_SLOT_SELECT} WHERE lease_id = ?1"),
                params![&lease_id],
                BuildSlotRecord::from_row,
            )?
            else {
                return Ok(SlotHeartbeatOutcome::NotFound);
            };

            if current.expires_at <= now_iso {
                tx.execute(
                    "DELETE FROM build_slots WHERE lease_id = ?1",
                    params![&lease_id],
                )?;
                return Ok(SlotHeartbeatOutcome::NotFound);
            }

            if let Some(ref expected) = expected_holder_id
                && current.holder_id != *expected
            {
                return Ok(SlotHeartbeatOutcome::HolderMismatch {
                    actual_holder_id: current.holder_id,
                });
            }

            tx.execute(
                "UPDATE build_slots SET heartbeat_at = ?2, expires_at = ?3 WHERE lease_id = ?1",
                params![&lease_id, &now_iso, &expires_iso],
            )?;

            Ok(SlotHeartbeatOutcome::Updated(BuildSlotRecord {
                heartbeat_at: now_iso,
                expires_at: expires_iso,
                ..current
            }))
        })
        .await
    }

    /// Releases an active build slot lease. Prunes and returns `NotFound` if the lease is
    /// already expired (before checking holder ownership), and fails closed on holder mismatch.
    pub async fn release_build_slot(
        &self,
        lease_id: &str,
        expected_holder_id: Option<&str>,
        now_unix: i64,
    ) -> StoreResult<SlotReleaseOutcome> {
        let lease_id = lease_id.to_owned();
        let expected_holder_id = expected_holder_id.map(ToOwned::to_owned);
        let now_iso = format_rfc3339_utc(now_unix);

        self.write_tx(move |tx| {
            let Some(current) = query_opt(
                tx,
                &format!("{BUILD_SLOT_SELECT} WHERE lease_id = ?1"),
                params![&lease_id],
                BuildSlotRecord::from_row,
            )?
            else {
                return Ok(SlotReleaseOutcome::NotFound);
            };

            if current.expires_at <= now_iso {
                tx.execute(
                    "DELETE FROM build_slots WHERE lease_id = ?1",
                    params![&lease_id],
                )?;
                return Ok(SlotReleaseOutcome::NotFound);
            }

            if let Some(ref expected) = expected_holder_id
                && current.holder_id != *expected
            {
                return Ok(SlotReleaseOutcome::HolderMismatch {
                    actual_holder_id: current.holder_id,
                });
            }

            tx.execute(
                "DELETE FROM build_slots WHERE lease_id = ?1",
                params![&lease_id],
            )?;
            Ok(SlotReleaseOutcome::Released(current))
        })
        .await
    }

    /// Releases all build slot leases owned by `holder_id` (e.g. when a lane exits or stops).
    pub async fn release_build_slots_for_holder(&self, holder_id: &str) -> StoreResult<u64> {
        let holder_id = holder_id.to_owned();
        self.write_tx(move |tx| {
            let deleted = tx.execute(
                "DELETE FROM build_slots WHERE holder_id = ?1",
                params![holder_id],
            )?;
            Ok(deleted as u64)
        })
        .await
    }

    /// Lists non-expired build slot leases (`expires_at > now_unix`), optionally filtered by `kind`.
    pub async fn list_active_build_slots(
        &self,
        kind: Option<SlotKind>,
        now_unix: i64,
    ) -> StoreResult<Vec<BuildSlotRecord>> {
        let now_iso = format_rfc3339_utc(now_unix);
        self.read(move |conn| match kind {
            Some(k) => query_vec(
                conn,
                &format!(
                    "{BUILD_SLOT_SELECT} WHERE slot_kind = ?1 AND expires_at > ?2 \
                     ORDER BY slot_index ASC"
                ),
                params![k.as_str(), now_iso],
                BuildSlotRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{BUILD_SLOT_SELECT} WHERE expires_at > ?1 \
                     ORDER BY slot_kind ASC, slot_index ASC"
                ),
                params![now_iso],
                BuildSlotRecord::from_row,
            ),
        })
        .await
    }

    /// Deletes all expired build slot leases (`expires_at <= now_unix`).
    pub async fn prune_expired_build_slots(&self, now_unix: i64) -> StoreResult<u64> {
        let now_iso = format_rfc3339_utc(now_unix);
        self.write_tx(move |tx| {
            let deleted = tx.execute(
                "DELETE FROM build_slots WHERE expires_at <= ?1",
                params![now_iso],
            )?;
            Ok(deleted as u64)
        })
        .await
    }

    /// Persists or updates a durable port lease for `attempt_id`.
    pub async fn upsert_port_lease(&self, record: PortLeaseRecord) -> StoreResult<()> {
        self.write_tx(move |tx| Self::write_port_lease_on(tx, &record))
            .await
    }

    pub(crate) fn write_port_lease_on(
        conn: &Connection,
        lease: &PortLeaseRecord,
    ) -> StoreResult<()> {
        conn.execute(
            "INSERT OR REPLACE INTO port_leases (slot, attempt_id, port_base, port_count, leased_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                lease.slot,
                lease.attempt_id,
                lease.port_base,
                lease.port_count,
                lease.leased_at
            ],
        )?;
        Ok(())
    }

    /// Deletes the durable port lease held by `attempt_id`. Returns `true` if a row was removed.
    pub async fn delete_port_lease_by_attempt(&self, attempt_id: &str) -> StoreResult<bool> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| Self::delete_port_lease_on(tx, &attempt_id))
            .await
    }

    pub(crate) fn delete_port_lease_on(conn: &Connection, attempt_id: &str) -> StoreResult<bool> {
        Ok(conn.execute(
            "DELETE FROM port_leases WHERE attempt_id = ?1",
            [attempt_id],
        )? > 0)
    }

    /// Discards legacy leases for stopped lanes or superseded process bindings.
    pub async fn prune_stale_port_leases(&self) -> StoreResult<()> {
        self.write_tx(|tx| {
            tx.execute(
                "DELETE FROM port_leases WHERE NOT EXISTS (
                    SELECT 1 FROM departing_lane_processes
                    WHERE attempt_id = port_leases.attempt_id AND port_base = port_leases.port_base
                ) AND EXISTS (
                    SELECT 1 FROM lanes WHERE lanes.attempt_id = port_leases.attempt_id
                    AND (state NOT IN (?1, ?2, ?3)
                        OR (lanes.port_base IS NOT NULL AND lanes.port_base != port_leases.port_base))
                )",
                [
                    LaneState::Starting.as_str(),
                    LaneState::Running.as_str(),
                    LaneState::Resuming.as_str(),
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn port_slot_for_attempt(&self, attempt_id: &str) -> StoreResult<Option<u16>> {
        let attempt_id = attempt_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                "SELECT slot FROM port_leases WHERE attempt_id = ?1",
                [attempt_id],
                |row| sql_to_u16(row.get(0)?, "port_leases.slot"),
            )
        })
        .await
    }

    /// Lists all persisted durable port leases ordered by `slot ASC`.
    pub async fn list_port_leases(&self) -> StoreResult<Vec<PortLeaseRecord>> {
        self.read(|conn| {
            query_vec(
                conn,
                &format!("{PORT_LEASE_SELECT} ORDER BY slot ASC"),
                [],
                PortLeaseRecord::from_row,
            )
        })
        .await
    }

    /// Inserts a host pressure sample and transactionally prunes oldest rows beyond
    /// `max_retained_rows` so the table stays bounded.
    pub async fn record_host_pressure_sample(
        &self,
        sample: NewHostPressureSample,
        max_retained_rows: usize,
    ) -> StoreResult<i64> {
        let total = u64_to_sql(sample.total_bytes, "host_pressure_samples.total_bytes")?;
        let available = u64_to_sql(
            sample.available_bytes,
            "host_pressure_samples.available_bytes",
        )?;
        let swap = u64_to_sql(
            sample.swap_used_bytes,
            "host_pressure_samples.swap_used_bytes",
        )?;
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO host_pressure_samples (
                     sampled_at, level, total_bytes, available_bytes, swap_used_bytes, raw_level
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    sample.sampled_at,
                    sample.level.as_str(),
                    total,
                    available,
                    swap,
                    i64::from(sample.raw_level),
                ],
            )?;
            let row_id = tx.last_insert_rowid();
            if max_retained_rows == 0 {
                tx.execute("DELETE FROM host_pressure_samples", [])?;
            } else {
                let offset = u64_to_sql(
                    max_retained_rows as u64,
                    "host_pressure_samples.max_retained_rows",
                )?;
                tx.execute(
                    "DELETE FROM host_pressure_samples
                     WHERE id <= (
                         SELECT id FROM host_pressure_samples
                         ORDER BY id DESC
                         LIMIT 1 OFFSET ?1
                     )",
                    params![offset],
                )?;
            }
            Ok(row_id)
        })
        .await
    }

    /// Lists up to `limit` most recent host pressure samples ordered newest-first (`id DESC`).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn list_recent_host_pressure_samples(
        &self,
        limit: usize,
    ) -> StoreResult<Vec<HostPressureSampleRecord>> {
        let limit_sql = u64_to_sql(limit as u64, "host_pressure_samples.limit")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!("{PRESSURE_SAMPLE_SELECT} ORDER BY id DESC LIMIT ?1"),
                params![limit_sql],
                HostPressureSampleRecord::from_row,
            )
        })
        .await
    }

    /// Inserts or updates a repository quota row (`weight >= 1`).
    pub async fn upsert_repo_quota(&self, mut record: RepoQuotaRecord) -> StoreResult<()> {
        if record.weight == 0 {
            return Err(StoreError::InvalidValue {
                field: "repo_quotas.weight",
                detail: "weight must be >= 1".to_owned(),
            });
        }
        record.repo = canonical_repo(&record.repo);
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO repo_quotas (repo, max_lanes, max_builds, weight, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(repo) DO UPDATE SET
                     max_lanes = excluded.max_lanes,
                     max_builds = excluded.max_builds,
                     weight = excluded.weight,
                     updated_at = excluded.updated_at",
                params![
                    record.repo,
                    record.max_lanes.map(i64::from),
                    record.max_builds.map(i64::from),
                    i64::from(record.weight),
                    record.updated_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches the persisted quota for `repo`, if configured.
    pub async fn get_repo_quota(&self, repo: &str) -> StoreResult<Option<RepoQuotaRecord>> {
        let repo = canonical_repo(repo);
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{REPO_QUOTA_SELECT} WHERE repo = ?1"),
                params![repo],
                RepoQuotaRecord::from_row,
            )
        })
        .await
    }

    /// Lists all persisted per-repository quotas ordered by `repo ASC`.
    pub async fn list_repo_quotas(&self) -> StoreResult<Vec<RepoQuotaRecord>> {
        self.read(|conn| {
            query_vec(
                conn,
                &format!("{REPO_QUOTA_SELECT} ORDER BY repo ASC"),
                [],
                RepoQuotaRecord::from_row,
            )
        })
        .await
    }
}
