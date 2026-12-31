//! Append-only transactional SQLite schema migration runner.

use std::borrow::Cow;
use std::collections::BTreeMap;

use foreman_protocol::sha256_hex;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::error::{StoreError, StoreResult};

/// Selects which subset of [`BUILTIN_MIGRATIONS`] a daemon opens on its SQLite database.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SchemaProfile {
    /// All built-in migrations plus `extra_migrations` (default).
    #[default]
    Full,
    /// Core tables used by `foremand` plus `extra_migrations`.
    Foremand,
    /// QA baselines, runs, obligations, and checks plus `extra_migrations`.
    Qad,
    /// Only caller-supplied `extra_migrations` (e.g. `reviewerd` `v100`).
    Reviewerd,
}

const M0001: Migration = Migration::from_static(
    1,
    "0001_core_tracker_state",
    include_str!("../migrations/0001_core_tracker_state.sql"),
);
const M0002: Migration = Migration::from_static(
    2,
    "0002_lanes_events_and_notices",
    include_str!("../migrations/0002_lanes_events_and_notices.sql"),
);
const M0003: Migration = Migration::from_static(
    3,
    "0003_governance_budget_and_authority",
    include_str!("../migrations/0003_governance_budget_and_authority.sql"),
);
const M0004: Migration = Migration::from_static(
    4,
    "0004_qa_baselines_and_runs",
    include_str!("../migrations/0004_qa_baselines_and_runs.sql"),
);
const M0005: Migration = Migration::from_static(
    5,
    "0005_daemon_sidecar_state",
    include_str!("../migrations/0005_daemon_sidecar_state.sql"),
);
const M0006: Migration = Migration::from_static(
    6,
    "0006_scheduler_and_slots",
    include_str!("../migrations/0006_scheduler_and_slots.sql"),
);
const M0007: Migration = Migration::from_static(
    7,
    "0007_admin_and_governance",
    include_str!("../migrations/0007_admin_and_governance.sql"),
);
const M0008: Migration = Migration::from_static(
    8,
    "0008_measure_decisions",
    include_str!("../migrations/0008_measure_decisions.sql"),
);
const M0009: Migration = Migration::from_static(
    9,
    "0009_lane_retirement",
    include_str!("../migrations/0009_lane_retirement.sql"),
);
const M0010: Migration = Migration::from_static(
    10,
    "0010_lane_spawn_attempted",
    include_str!("../migrations/0010_lane_spawn_attempted.sql"),
);
const M0011: Migration = Migration::from_static(
    11,
    "0011_repo_watch_state",
    include_str!("../migrations/0011_repo_watch_state.sql"),
);
const M0012: Migration = Migration::from_static(
    12,
    "0012_lane_skill",
    include_str!("../migrations/0012_lane_skill.sql"),
);
const M0013: Migration = Migration::from_static(
    13,
    "0013_lanes_watch_indexes",
    include_str!("../migrations/0013_lanes_watch_indexes.sql"),
);
const M0014: Migration = Migration::from_static(
    14,
    "0014_revoked_capabilities",
    include_str!("../migrations/0014_revoked_capabilities.sql"),
);
const M0015: Migration = Migration::from_static(
    15,
    "0015_departing_lane_processes",
    include_str!("../migrations/0015_departing_lane_processes.sql"),
);
const M0016: Migration = Migration::from_static(
    16,
    "0016_qa_default_runs",
    include_str!("../migrations/0016_qa_default_runs.sql"),
);
const M0017: Migration = Migration::from_static(
    17,
    "0017_lane_role_selection",
    include_str!("../migrations/0017_lane_role_selection.sql"),
);
const M0018: Migration = Migration::from_static(
    18,
    "0018_lane_capability_token_hash",
    include_str!("../migrations/0018_lane_capability_token_hash.sql"),
);
const M0019: Migration = Migration::from_static(
    19,
    "0019_lane_generations",
    include_str!("../migrations/0019_lane_generations.sql"),
);
const M0020: Migration = Migration::from_static(
    20,
    "0020_qa_assessments",
    include_str!("../migrations/0020_qa_assessments.sql"),
);
const M0021: Migration = Migration::from_static(
    21,
    "0021_generation_occupancy",
    include_str!("../migrations/0021_generation_occupancy.sql"),
);
const M0022: Migration = Migration::from_static(
    22,
    "0022_lane_generation_provider",
    include_str!("../migrations/0022_lane_generation_provider.sql"),
);
const M0023: Migration = Migration::from_static(
    23,
    "0023_refine_attempts",
    include_str!("../migrations/0023_refine_attempts.sql"),
);
const M0024: Migration = Migration::from_static(
    24,
    "0024_closure_observability",
    include_str!("../migrations/0024_closure_observability.sql"),
);
const M0025: Migration = Migration::from_static(
    25,
    "0025_lane_workflow_grants",
    include_str!("../migrations/0025_lane_workflow_grants.sql"),
);

const FOREMAND_MIGRATIONS: &[Migration] = &[
    M0001, M0002, M0003, M0005, M0006, M0007, M0008, M0009, M0010, M0011, M0012, M0013, M0014,
    M0015, M0017, M0018, M0019, M0021, M0022, M0023, M0024, M0025,
];
const QAD_MIGRATIONS: &[Migration] = &[M0004, M0016, M0020];

const _: () = assert!(BUILTIN_MIGRATIONS.len() == 25);

impl SchemaProfile {
    /// Returns the built-in migration slice selected by this profile.
    pub const fn builtin_migrations(self) -> &'static [Migration] {
        match self {
            Self::Full => BUILTIN_MIGRATIONS,
            Self::Foremand => FOREMAND_MIGRATIONS,
            Self::Qad => QAD_MIGRATIONS,
            Self::Reviewerd => &[],
        }
    }
}

/// One append-only SQL schema migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub version: i64,
    pub name: Cow<'static, str>,
    pub sql: Cow<'static, str>,
}

impl Migration {
    /// Creates a migration backed by static strings (typically via `include_str!`).
    pub const fn from_static(version: i64, name: &'static str, sql: &'static str) -> Self {
        Self {
            version,
            name: Cow::Borrowed(name),
            sql: Cow::Borrowed(sql),
        }
    }

    /// Creates a migration from owned runtime strings (useful for dynamic tests or extensions).
    pub fn owned(version: i64, name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            version,
            name: Cow::Owned(name.into()),
            sql: Cow::Owned(sql.into()),
        }
    }

    /// Computes the canonical SHA-256 hex digest of the migration SQL text.
    pub fn checksum(&self) -> String {
        sha256_hex(self.sql.as_bytes())
    }
}

/// Record stored in `_schema_migrations` for an applied migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    pub version: i64,
    pub name: String,
    pub checksum: String,
    pub applied_at: i64,
}

/// Built-in migrations in ascending application order for [`SchemaProfile::Full`].
pub const BUILTIN_MIGRATIONS: &[Migration] = &[
    M0001, M0002, M0003, M0004, M0005, M0006, M0007, M0008, M0009, M0010, M0011, M0012, M0013,
    M0014, M0015, M0016, M0017, M0018, M0019, M0020, M0021, M0022, M0023, M0024, M0025,
];

const CREATE_SCHEMA_MIGRATIONS_SQL: &str = "\
CREATE TABLE IF NOT EXISTS _schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    checksum TEXT NOT NULL,
    applied_at INTEGER NOT NULL
);";

/// Validates and applies pending migrations transactionally (`BEGIN IMMEDIATE`).
///
/// Fails closed if any already-applied migration's checksum or name does not match
/// the supplied migration list, or if the database records a migration version
/// unknown to the caller.
///
/// Returns the migrations newly applied during this call.
pub fn run_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
    now_unix: i64,
) -> StoreResult<Vec<AppliedMigration>> {
    run_migrations_internal(conn, migrations, &[], false, now_unix)
}

pub(crate) fn run_migrations_with_legacy(
    conn: &mut Connection,
    migrations: &[Migration],
    legacy_allowed: &[Migration],
    now_unix: i64,
) -> StoreResult<Vec<AppliedMigration>> {
    run_migrations_internal(conn, migrations, legacy_allowed, true, now_unix)
}

fn run_migrations_internal(
    conn: &mut Connection,
    migrations: &[Migration],
    legacy_allowed: &[Migration],
    profile_aware_tracks: bool,
    now_unix: i64,
) -> StoreResult<Vec<AppliedMigration>> {
    validate_migration_order(migrations)?;

    crate::store::retry_on_sqlite_busy(
        || {
            run_migrations_once(
                conn,
                migrations,
                legacy_allowed,
                profile_aware_tracks,
                now_unix,
            )
        },
        |err| {
            matches!(
                err,
                StoreError::Sqlite(sql_err) if crate::store::is_sqlite_busy_or_locked(sql_err)
            )
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MigrationTrack {
    Core,
    Qad,
}

fn migration_track(version: i64, name: &str, profile_aware_tracks: bool) -> MigrationTrack {
    if profile_aware_tracks
        && QAD_MIGRATIONS
            .iter()
            .any(|m| m.version == version && m.name.as_ref() == name)
    {
        MigrationTrack::Qad
    } else {
        MigrationTrack::Core
    }
}

fn run_migrations_once(
    conn: &mut Connection,
    migrations: &[Migration],
    legacy_allowed: &[Migration],
    profile_aware_tracks: bool,
    now_unix: i64,
) -> StoreResult<Vec<AppliedMigration>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(CREATE_SCHEMA_MIGRATIONS_SQL)?;

    let existing = list_applied_migrations(&tx)?;
    let by_version: BTreeMap<i64, &Migration> = migrations.iter().map(|m| (m.version, m)).collect();
    let legacy_by_version: BTreeMap<i64, &Migration> =
        legacy_allowed.iter().map(|m| (m.version, m)).collect();

    check_applied_migrations(&existing, &by_version, &legacy_by_version)?;

    let applied_versions: BTreeMap<i64, ()> = existing.iter().map(|m| (m.version, ())).collect();
    let mut max_applied_by_track: BTreeMap<MigrationTrack, i64> = BTreeMap::new();
    for m in existing
        .iter()
        .filter(|m| by_version.contains_key(&m.version))
    {
        let track = migration_track(m.version, &m.name, profile_aware_tracks);
        max_applied_by_track
            .entry(track)
            .and_modify(|cur| *cur = (*cur).max(m.version))
            .or_insert(m.version);
    }
    let mut newly_applied = Vec::new();

    for migration in migrations {
        if applied_versions.contains_key(&migration.version) {
            continue;
        }
        let track = migration_track(
            migration.version,
            migration.name.as_ref(),
            profile_aware_tracks,
        );
        let max_applied = max_applied_by_track.get(&track).copied().unwrap_or(0);
        if migration.version <= max_applied {
            return Err(StoreError::MigrationOrderInvalid {
                version: migration.version,
                detail: format!(
                    "unapplied migration {} precedes already-applied version {max_applied}",
                    migration.version
                ),
            });
        }

        let checksum = migration.checksum();
        if let Err(source) = tx.execute_batch(migration.sql.as_ref()) {
            return Err(StoreError::MigrationFailed {
                version: migration.version,
                name: migration.name.to_string(),
                source,
            });
        }

        tx.execute(
            "INSERT INTO _schema_migrations (version, name, checksum, applied_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                migration.version,
                migration.name.as_ref(),
                &checksum,
                now_unix
            ],
        )
        .map_err(|source| StoreError::MigrationFailed {
            version: migration.version,
            name: migration.name.to_string(),
            source,
        })?;

        newly_applied.push(AppliedMigration {
            version: migration.version,
            name: migration.name.to_string(),
            checksum,
            applied_at: now_unix,
        });
    }

    tx.commit()?;

    Ok(newly_applied)
}

fn check_applied_migrations(
    existing: &[AppliedMigration],
    by_version: &BTreeMap<i64, &Migration>,
    legacy_by_version: &BTreeMap<i64, &Migration>,
) -> StoreResult<()> {
    for applied in existing {
        let Some(expected) = by_version
            .get(&applied.version)
            .or_else(|| legacy_by_version.get(&applied.version))
        else {
            return Err(StoreError::MigrationOrderInvalid {
                version: applied.version,
                detail: format!(
                    "database has applied migration {} ({}) not present in migration set",
                    applied.version, applied.name
                ),
            });
        };

        if applied.name != expected.name.as_ref() {
            return Err(StoreError::MigrationNameMismatch {
                version: applied.version,
                name: expected.name.to_string(),
                expected: expected.name.to_string(),
                actual: applied.name.clone(),
            });
        }

        let expected_checksum = expected.checksum();
        if applied.checksum != expected_checksum {
            return Err(StoreError::MigrationChecksumMismatch {
                version: applied.version,
                name: expected.name.to_string(),
                expected: expected_checksum,
                actual: applied.checksum.clone(),
            });
        }
    }

    Ok(())
}

/// Lists all rows recorded in `_schema_migrations` ordered by version ascending.
pub fn list_applied_migrations(conn: &Connection) -> StoreResult<Vec<AppliedMigration>> {
    let mut stmt = conn.prepare(
        "SELECT version, name, checksum, applied_at
         FROM _schema_migrations
         ORDER BY version ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(AppliedMigration {
            version: row.get(0)?,
            name: row.get(1)?,
            checksum: row.get(2)?,
            applied_at: row.get(3)?,
        })
    })?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn validate_migration_order(migrations: &[Migration]) -> StoreResult<()> {
    let mut prev: Option<i64> = None;
    for migration in migrations {
        if migration.version <= 0 {
            return Err(StoreError::MigrationOrderInvalid {
                version: migration.version,
                detail: "migration version must be strictly positive".to_owned(),
            });
        }
        if migration.name.trim().is_empty() {
            return Err(StoreError::MigrationOrderInvalid {
                version: migration.version,
                detail: "migration name must not be empty".to_owned(),
            });
        }
        if let Some(prev_version) = prev
            && migration.version <= prev_version
        {
            return Err(StoreError::MigrationOrderInvalid {
                version: migration.version,
                detail: format!(
                    "migration versions must be strictly increasing (got {} after {prev_version})",
                    migration.version
                ),
            });
        }
        prev = Some(migration.version);
    }
    Ok(())
}
