//! Durable telemetry of activated lane generations (`lane_generations` table).

use std::collections::HashMap;

use foreman_protocol::observability::{
    CaptureStatus, GenerationExitCode, GenerationOutcome, GenerationRole, GenerationRoute,
    GenerationSummary, LaneAttemptSummary, LaneFinding, LaneNotice, ParkDisposition,
    StartFailureStage, StreamMetrics, lane_log_file_name,
};
use foreman_protocol::{HarnessKind, LaneAccount, LaneState};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult, sql_to_u32, u64_to_sql};
use crate::sql::{RowExt as _, opt_u64_to_sql, query_opt, query_vec};
use crate::store::Store;

const SUMMARY_SELECT: &str = "\
SELECT g.attempt_id, g.generation, l.repo, l.issue, l.pr_number, l.attempt_num, l.skill, l.state,
       g.role, g.route, g.account, g.harness, g.model, g.effort,
       g.started_at_ms, g.ended_at_ms, g.duration_ms, g.provision_ms, g.spawn_ms,
       g.first_observed_pr_ms, g.outcome, g.exit_code, g.exit_cause, g.rounds_reported,
       g.followups_count, g.capture_status, g.bytes_captured, g.bytes_dropped,
       g.auto_compact_tokens, g.peak_input_tokens, g.context_window_tokens, g.compaction_count,
       g.uncached_input_tokens, g.cached_input_tokens, g.cache_creation_input_tokens,
       g.output_tokens, g.provider
FROM lane_generations g JOIN lanes l ON l.attempt_id = g.attempt_id";

/// What a process executes, recorded when it becomes a generation of its lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLaneGeneration {
    pub role: Option<GenerationRole>,
    pub route: GenerationRoute,
    pub account: LaneAccount,
    pub harness: Option<HarnessKind>,
    /// Provider slug of a routed native launch.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at_ms: i64,
    pub provision_ms: Option<u64>,
    pub spawn_ms: Option<u64>,
    /// Configured context limits.
    pub context_window_tokens: Option<u64>,
    pub auto_compact_tokens: Option<u64>,
}

/// How a generation ended. Unmeasured and unresolved facts stay `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationExit {
    pub generation: u32,
    pub exit_code: GenerationExitCode,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub first_observed_pr_ms: Option<u64>,
    pub outcome: Option<GenerationOutcome>,
    pub exit_cause: Option<String>,
    pub rounds_reported: Option<u64>,
    pub followups_count: Option<u64>,
    /// A context window reported here is stored only if none was configured.
    pub metrics: StreamMetrics,
}

/// Telemetry committed together with a lane transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneTelemetry {
    GenerationsEnded(Vec<GenerationExit>),
    /// Marks the newest generation if it is the lane's recorded process and unsettled. Refused on
    /// any transition that does not park the lane.
    Parked(ParkDisposition),
    StartFailed(StartFailureStage),
}

/// Final state of a generation's persisted output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureResult {
    pub status: CaptureStatus,
    pub bytes_captured: u64,
    pub bytes_dropped: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerationFilter {
    pub repo: Option<String>,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub attempt_id: Option<String>,
    pub role: Option<GenerationRole>,
    pub since_ms: Option<i64>,
}

/// Position of a generation in the newest-first listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationPosition {
    pub started_at_ms: i64,
    pub attempt_id: String,
    pub generation: u32,
}

/// Where a page of lane details continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneDetailPosition {
    GenerationsBelow(u32),
    FindingsAfter(i64),
    NoticesAfter(i64, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneDetailItem {
    Generation(Box<GenerationSummary>),
    Finding(LaneFinding),
    Notice(LaneNotice),
}

impl LaneDetailItem {
    pub fn position(&self) -> LaneDetailPosition {
        match self {
            Self::Generation(row) => LaneDetailPosition::GenerationsBelow(row.generation),
            Self::Finding(row) => LaneDetailPosition::FindingsAfter(row.id),
            Self::Notice(row) => {
                LaneDetailPosition::NoticesAfter(row.created_at, row.notice_id.clone())
            }
        }
    }
}

/// Whether an attempt's log file may be removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneLogUse {
    /// A process of the attempt may still produce output.
    InUse,
    /// Nothing writes the log. A later run of the attempt raises `next_generation`.
    Completed { at_ms: i64, next_generation: u32 },
}

/// Splits a stored `exit_cause` into the park that it is prefixed with and the cause itself.
fn split_park(stored: &str) -> (Option<ParkDisposition>, &str) {
    stored
        .split_once(';')
        .and_then(|(park, cause)| Some((Some(park.parse().ok()?), cause)))
        .unwrap_or((None, stored))
}

fn unmarked_cause(mut cause: &str) -> &str {
    while let (Some(_), rest) = split_park(cause) {
        cause = rest;
    }
    cause
}

fn summary_from_row(row: &Row<'_>) -> StoreResult<GenerationSummary> {
    let attempt_id: String = row.get(0)?;
    let capture_status = row.get_enum(25)?;
    let has_file = !matches!(
        capture_status,
        CaptureStatus::Pruned | CaptureStatus::Unavailable
    );
    let log_file = attempt_id
        .parse()
        .ok()
        .filter(|_| has_file)
        .map(lane_log_file_name);
    let stored_cause: Option<String> = row.get(22)?;
    let (park_disposition, exit_cause) = stored_cause.as_deref().map_or((None, ""), split_park);
    Ok(GenerationSummary {
        attempt_id,
        generation: row.get_u32(1, "lane_generations.generation")?,
        repo: row.get(2)?,
        issue: row.get_u64(3, "lanes.issue")?,
        pr: row.get_opt_u64(4, "lanes.pr_number")?,
        attempt_num: row.get_u32(5, "lanes.attempt_num")?,
        skill: row.get(6)?,
        current_lane_state: row.get_enum::<LaneState>(7)?,
        role: row.get_opt_enum(8)?,
        route: row.get_enum(9)?,
        account: row.get_enum(10)?,
        harness: row.get_opt_enum(11)?,
        provider: row.get(36)?,
        model: row.get(12)?,
        effort: row.get(13)?,
        started_at_ms: row.get(14)?,
        ended_at_ms: row.get(15)?,
        duration_ms: row.get_opt_u64(16, "lane_generations.duration_ms")?,
        provision_ms: row.get_opt_u64(17, "lane_generations.provision_ms")?,
        spawn_ms: row.get_opt_u64(18, "lane_generations.spawn_ms")?,
        first_observed_pr_ms: row.get_opt_u64(19, "lane_generations.first_observed_pr_ms")?,
        outcome: row.get_opt_enum(20)?,
        exit_code: row.get_opt_enum(21)?,
        exit_cause: (!exit_cause.is_empty()).then(|| exit_cause.to_owned()),
        park_disposition,
        rounds_reported: row.get_opt_u64(23, "lane_generations.rounds_reported")?,
        followups_count: row.get_opt_u64(24, "lane_generations.followups_count")?,
        auto_compact_tokens: row.get_opt_u64(28, "lane_generations.auto_compact_tokens")?,
        metrics: StreamMetrics {
            peak_input_tokens: row.get_opt_u64(29, "lane_generations.peak_input_tokens")?,
            context_window_tokens: row.get_opt_u64(30, "lane_generations.context_window_tokens")?,
            compaction_count: row.get_opt_u64(31, "lane_generations.compaction_count")?,
            uncached_input_tokens: row.get_opt_u64(32, "lane_generations.uncached_input_tokens")?,
            cached_input_tokens: row.get_opt_u64(33, "lane_generations.cached_input_tokens")?,
            cache_creation_input_tokens: row
                .get_opt_u64(34, "lane_generations.cache_creation_input_tokens")?,
            output_tokens: row.get_opt_u64(35, "lane_generations.output_tokens")?,
        },
        capture_status,
        bytes_captured: row.get_opt_u64(26, "lane_generations.bytes_captured")?,
        bytes_dropped: row.get_opt_u64(27, "lane_generations.bytes_dropped")?,
        log_file,
    })
}

/// Takes the attempt's next ordinal and records the generation under it.
pub(crate) fn insert_generation_on(
    tx: &Transaction<'_>,
    attempt_id: &str,
    (pid, start_time_ns): (u32, Option<i64>),
    new: &NewLaneGeneration,
) -> StoreResult<u32> {
    let next: i64 = tx.query_row(
        "UPDATE lanes SET next_generation = next_generation + 1, last_start_failure_stage = NULL
         WHERE attempt_id = ?1 RETURNING next_generation",
        params![attempt_id],
        |row| row.get(0),
    )?;
    let generation = sql_to_u32(next - 1, "lanes.next_generation")?;
    tx.execute(
        "INSERT INTO lane_generations (
             attempt_id, generation, role, route, account, harness, model, effort,
             pid, start_time_ns, started_at_ms, provision_ms, spawn_ms, capture_status,
             context_window_tokens, auto_compact_tokens, provider
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            attempt_id,
            generation,
            new.role.map(GenerationRole::as_str),
            new.route.as_str(),
            new.account.as_str(),
            new.harness.map(HarnessKind::as_str),
            new.model,
            new.effort,
            pid,
            start_time_ns,
            new.started_at_ms,
            opt_u64_to_sql(new.provision_ms, "lane_generations.provision_ms")?,
            opt_u64_to_sql(new.spawn_ms, "lane_generations.spawn_ms")?,
            CaptureStatus::Active.as_str(),
            opt_u64_to_sql(
                new.context_window_tokens,
                "lane_generations.context_window_tokens"
            )?,
            opt_u64_to_sql(
                new.auto_compact_tokens,
                "lane_generations.auto_compact_tokens"
            )?,
            new.provider,
        ],
    )?;
    Ok(generation)
}

/// Returns the newest generation whose output was removed. Rows that retention deleted from the
/// start of the history count as removed.
pub(crate) fn last_pruned_generation_on(
    conn: &Connection,
    attempt_id: &str,
) -> StoreResult<Option<u32>> {
    let last: i64 = conn.query_row(
        "SELECT MAX(COALESCE(MAX(CASE WHEN capture_status = ?2 THEN generation END), 0),
                    COALESCE(MIN(generation), 1) - 1)
         FROM lane_generations WHERE attempt_id = ?1",
        params![attempt_id, CaptureStatus::Pruned.as_str()],
        |row| row.get(0),
    )?;
    Ok(Some(sql_to_u32(last, "lane_generations.generation")?).filter(|&last| last > 0))
}

pub(crate) fn record_telemetry_on(
    tx: &Transaction<'_>,
    attempt_id: &str,
    telemetry: &LaneTelemetry,
    target: LaneState,
) -> StoreResult<()> {
    match telemetry {
        LaneTelemetry::GenerationsEnded(exits) => settle_generations_on(tx, attempt_id, exits),
        LaneTelemetry::Parked(disposition) if target != LaneState::ParkedArmed => {
            Err(StoreError::InvalidValue {
                field: "lane_generations.park_disposition",
                detail: format!("{disposition} on a transition to {target}"),
            })
        }
        LaneTelemetry::Parked(disposition) => {
            tx.execute(
                "UPDATE lane_generations SET exit_cause = ?2 || ';'
                 WHERE attempt_id = ?1 AND exit_code IS NULL AND exit_cause IS NULL
                   AND generation = (
                       SELECT MAX(generation) FROM lane_generations WHERE attempt_id = ?1)
                   AND (pid, start_time_ns) IS (
                       SELECT pid, start_time_ns FROM lanes WHERE attempt_id = ?1)",
                params![attempt_id, disposition.as_str()],
            )?;
            Ok(())
        }
        LaneTelemetry::StartFailed(stage) => {
            tx.execute(
                "UPDATE lanes SET last_start_failure_stage = ?2 WHERE attempt_id = ?1",
                params![attempt_id, stage.as_str()],
            )?;
            Ok(())
        }
    }
}

/// Settles each generation once. A generation that already ended keeps its first result, and a
/// parked one keeps its disposition in front of its cause.
pub(crate) fn settle_generations_on<'a>(
    tx: &Transaction<'_>,
    attempt_id: &str,
    exits: impl IntoIterator<Item = &'a GenerationExit>,
) -> StoreResult<()> {
    for exit in exits {
        let metrics = &exit.metrics;
        tx.execute(
            "UPDATE lane_generations
             SET exit_code = ?3, ended_at_ms = ?4, duration_ms = ?5, first_observed_pr_ms = ?6,
                 outcome = ?7, exit_cause = COALESCE(exit_cause || ?8, ?8, exit_cause), rounds_reported = ?9, followups_count = ?10,
                 peak_input_tokens = ?11,
                 context_window_tokens = COALESCE(context_window_tokens, ?12),
                 compaction_count = ?13, uncached_input_tokens = ?14,
                 cached_input_tokens = ?15, cache_creation_input_tokens = ?16,
                 output_tokens = ?17
             WHERE attempt_id = ?1 AND generation = ?2 AND exit_code IS NULL",
            params![
                attempt_id,
                exit.generation,
                exit.exit_code.as_str(),
                exit.ended_at_ms,
                opt_u64_to_sql(exit.duration_ms, "lane_generations.duration_ms")?,
                opt_u64_to_sql(
                    exit.first_observed_pr_ms,
                    "lane_generations.first_observed_pr_ms"
                )?,
                exit.outcome.map(GenerationOutcome::as_str),
                exit.exit_cause.as_deref().map(unmarked_cause),
                opt_u64_to_sql(exit.rounds_reported, "lane_generations.rounds_reported")?,
                opt_u64_to_sql(exit.followups_count, "lane_generations.followups_count")?,
                opt_u64_to_sql(
                    metrics.peak_input_tokens,
                    "lane_generations.peak_input_tokens"
                )?,
                opt_u64_to_sql(
                    metrics.context_window_tokens,
                    "lane_generations.context_window_tokens"
                )?,
                opt_u64_to_sql(
                    metrics.compaction_count,
                    "lane_generations.compaction_count"
                )?,
                opt_u64_to_sql(
                    metrics.uncached_input_tokens,
                    "lane_generations.uncached_input_tokens"
                )?,
                opt_u64_to_sql(
                    metrics.cached_input_tokens,
                    "lane_generations.cached_input_tokens"
                )?,
                opt_u64_to_sql(
                    metrics.cache_creation_input_tokens,
                    "lane_generations.cache_creation_input_tokens"
                )?,
                opt_u64_to_sql(metrics.output_tokens, "lane_generations.output_tokens")?,
            ],
        )?;
    }
    Ok(())
}

impl Store {
    /// Returns the unsettled generation that a recorded process belongs to. Processes from before
    /// generations were recorded, and processes that never became a generation, have none.
    pub async fn generation_of_process(
        &self,
        attempt_id: &str,
        pid: u32,
        start_time_ns: Option<i64>,
    ) -> StoreResult<Option<u32>> {
        let attempt_id = attempt_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                "SELECT generation FROM lane_generations
                 WHERE attempt_id = ?1 AND pid = ?2 AND start_time_ns IS ?3 AND exit_code IS NULL
                 ORDER BY generation DESC LIMIT 1",
                params![attempt_id, pid, start_time_ns],
                |row| row.get_u32(0, "lane_generations.generation"),
            )
        })
        .await
    }

    /// Settles departed generations and releases only the durable leases for their port blocks.
    pub async fn release_departed_generations(
        &self,
        attempt_id: &str,
        port_bases: Vec<u16>,
        exits: Vec<GenerationExit>,
    ) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            settle_generations_on(tx, &attempt_id, &exits)?;
            for port_base in port_bases {
                Self::delete_matching_port_lease_on(tx, &attempt_id, port_base)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn finish_generation_capture(
        &self,
        attempt_id: &str,
        generation: u32,
        result: CaptureResult,
    ) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE lane_generations
                 SET capture_status = ?3, bytes_captured = ?4, bytes_dropped = ?5
                 WHERE attempt_id = ?1 AND generation = ?2 AND capture_status = ?6",
                params![
                    attempt_id,
                    generation,
                    result.status.as_str(),
                    u64_to_sql(result.bytes_captured, "lane_generations.bytes_captured")?,
                    u64_to_sql(result.bytes_dropped, "lane_generations.bytes_dropped")?,
                    CaptureStatus::Active.as_str(),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Marks captures that a previous daemon left open. Call this before any capture starts.
    pub async fn interrupt_open_captures(&self) -> StoreResult<usize> {
        self.write_tx(|tx| {
            Ok(tx.execute(
                "UPDATE lane_generations SET capture_status = ?1 WHERE capture_status = ?2",
                params![
                    CaptureStatus::Interrupted.as_str(),
                    CaptureStatus::Active.as_str()
                ],
            )?)
        })
        .await
    }

    /// Lists generations newest first, up to `cutoff_ms` and strictly after `after`.
    pub async fn list_lane_generations(
        &self,
        filter: GenerationFilter,
        cutoff_ms: i64,
        after: Option<GenerationPosition>,
        limit: usize,
    ) -> StoreResult<Vec<GenerationSummary>> {
        let limit = u64_to_sql(limit as u64, "lane_generations.limit")?;
        let issue = opt_u64_to_sql(filter.issue, "lanes.issue")?;
        let pr = opt_u64_to_sql(filter.pr, "lanes.pr_number")?;
        let after = after.unwrap_or(GenerationPosition {
            started_at_ms: i64::MAX,
            attempt_id: String::new(),
            generation: 0,
        });
        self.read_tx(move |tx| {
            query_vec(
                tx,
                &format!(
                    "{SUMMARY_SELECT}
                     WHERE (g.started_at_ms, g.attempt_id, g.generation) < (?1, ?2, ?3)
                       AND g.started_at_ms <= ?4
                       AND g.started_at_ms >= COALESCE(?5, g.started_at_ms)
                       AND l.repo = COALESCE(?6, l.repo)
                       AND l.issue = COALESCE(?7, l.issue)
                       AND (?8 IS NULL OR l.pr_number = ?8)
                       AND g.attempt_id = COALESCE(?9, g.attempt_id)
                       AND (?10 IS NULL OR COALESCE(g.role, l.role) = ?10)
                     ORDER BY g.started_at_ms DESC, g.attempt_id DESC, g.generation DESC
                     LIMIT ?11"
                ),
                params![
                    after.started_at_ms,
                    after.attempt_id,
                    after.generation,
                    cutoff_ms,
                    filter.since_ms,
                    filter.repo,
                    issue,
                    pr,
                    filter.attempt_id,
                    filter.role.map(GenerationRole::as_str),
                    limit,
                ],
                summary_from_row,
            )
        })
        .await
    }

    /// Reads the generation that the attempt ran last, or `None` if it never ran or that row is
    /// gone. An older surviving row is never returned in its place.
    pub async fn last_lane_generation(
        &self,
        attempt_id: &str,
    ) -> StoreResult<Option<GenerationSummary>> {
        let attempt_id = attempt_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!(
                    "{SUMMARY_SELECT}
                     WHERE g.attempt_id = ?1 AND g.generation = l.next_generation - 1"
                ),
                params![attempt_id],
                summary_from_row,
            )
        })
        .await
    }

    /// Reads an attempt with up to `limit` of its generations, findings and notices, in that
    /// order, from one snapshot. `after` continues behind a previous item.
    pub async fn lane_detail(
        &self,
        attempt_id: &str,
        after: Option<LaneDetailPosition>,
        limit: usize,
    ) -> StoreResult<Option<(LaneAttemptSummary, Vec<LaneDetailItem>)>> {
        let attempt_id = attempt_id.to_owned();
        self.read_tx(move |tx| {
            let Some(lane) = attempt_summary_on(tx, &attempt_id)? else {
                return Ok(None);
            };
            let items = detail_items_on(tx, &lane, after, limit)?;
            Ok(Some((lane, items)))
        })
        .await
    }

    /// Reports for each known attempt whether its log is in use. Unknown attempts are left out.
    pub async fn lane_log_use(
        &self,
        attempt_ids: Vec<String>,
    ) -> StoreResult<HashMap<String, LaneLogUse>> {
        let ids = serde_json::to_string(&attempt_ids)?;
        self.read(move |conn| {
            let rows = query_vec(
                conn,
                "SELECT l.attempt_id, l.state,
                        EXISTS (SELECT 1 FROM departing_lane_processes d
                                WHERE d.attempt_id = l.attempt_id),
                        COALESCE(MAX(g.attempt_id IS NOT NULL
                                     AND (g.exit_code IS NULL OR g.capture_status = ?2)), 0),
                        COALESCE(MAX(COALESCE(g.ended_at_ms, l.ended_at * 1000, g.started_at_ms)),
                                 COALESCE(l.ended_at, l.started_at) * 1000),
                        l.next_generation
                 FROM lanes l LEFT JOIN lane_generations g ON g.attempt_id = l.attempt_id
                 WHERE l.attempt_id IN (SELECT value FROM json_each(?1))
                 GROUP BY l.attempt_id",
                params![ids, CaptureStatus::Active.as_str()],
                |row| {
                    let state: LaneState = row.get_enum(1)?;
                    let in_use = state.is_live() || row.get(2)? || row.get(3)?;
                    let usage = if in_use {
                        LaneLogUse::InUse
                    } else {
                        LaneLogUse::Completed {
                            at_ms: row.get(4)?,
                            next_generation: row.get_u32(5, "lanes.next_generation")?,
                        }
                    };
                    Ok((row.get(0)?, usage))
                },
            )?;
            Ok(rows.into_iter().collect())
        })
        .await
    }

    /// Records that the attempt's log file is being removed.
    pub async fn mark_lane_log_pruned(&self, attempt_id: &str) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE lane_generations SET capture_status = ?2
                 WHERE attempt_id = ?1 AND capture_status NOT IN (?2, ?3, ?4)",
                params![
                    attempt_id,
                    CaptureStatus::Pruned.as_str(),
                    CaptureStatus::Active.as_str(),
                    CaptureStatus::Unavailable.as_str(),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Deletes up to `limit` settled generations that ended before `cutoff_ms`. Lanes and their
    /// next ordinal are kept.
    pub async fn prune_lane_generations(&self, cutoff_ms: i64, limit: u32) -> StoreResult<usize> {
        self.write_tx(move |tx| {
            Ok(tx.execute(
                "DELETE FROM lane_generations WHERE rowid IN (
                     SELECT rowid FROM lane_generations
                     WHERE started_at_ms < ?1 AND COALESCE(ended_at_ms, started_at_ms) < ?1
                       AND exit_code IS NOT NULL AND capture_status <> ?2
                     ORDER BY started_at_ms LIMIT ?3)",
                params![cutoff_ms, CaptureStatus::Active.as_str(), limit],
            )?)
        })
        .await
    }
}

fn attempt_summary_on(
    conn: &Connection,
    attempt_id: &str,
) -> StoreResult<Option<LaneAttemptSummary>> {
    query_opt(
        conn,
        "SELECT attempt_id, repo, issue, pr_number, attempt_num, state, role, skill, account,
                exit_cause, last_start_failure_stage, started_at, ended_at
         FROM lanes WHERE attempt_id = ?1",
        params![attempt_id],
        |row| {
            Ok(LaneAttemptSummary {
                attempt_id: row.get(0)?,
                repo: row.get(1)?,
                issue: row.get_u64(2, "lanes.issue")?,
                pr: row.get_opt_u64(3, "lanes.pr_number")?,
                attempt_num: row.get_u32(4, "lanes.attempt_num")?,
                state: row.get_enum(5)?,
                role: row.get_opt_enum(6)?,
                skill: row.get(7)?,
                account: row.get_enum(8)?,
                exit_cause: row.get(9)?,
                last_start_failure_stage: row.get_opt_enum(10)?,
                started_at: row.get(11)?,
                ended_at: row.get(12)?,
            })
        },
    )
}

fn detail_items_on(
    conn: &Connection,
    lane: &LaneAttemptSummary,
    after: Option<LaneDetailPosition>,
    limit: usize,
) -> StoreResult<Vec<LaneDetailItem>> {
    let mut items = Vec::new();
    let remaining = |items: &Vec<LaneDetailItem>| u64_to_sql((limit - items.len()) as u64, "limit");
    let issue = u64_to_sql(lane.issue, "lanes.issue")?;
    let (below, after_finding, (after_time, after_notice)) = match after {
        None => (Some(u32::MAX), 0, (i64::MIN, String::new())),
        Some(LaneDetailPosition::GenerationsBelow(generation)) => {
            (Some(generation), 0, (i64::MIN, String::new()))
        }
        Some(LaneDetailPosition::FindingsAfter(id)) => (None, id, (i64::MIN, String::new())),
        Some(LaneDetailPosition::NoticesAfter(at, id)) => (None, i64::MAX, (at, id)),
    };
    if let Some(below) = below {
        items.extend(query_vec(
            conn,
            &format!(
                "{SUMMARY_SELECT} WHERE g.attempt_id = ?1 AND g.generation < ?2
                 ORDER BY g.generation DESC LIMIT ?3"
            ),
            params![lane.attempt_id, below, remaining(&items)?],
            |row| Ok(LaneDetailItem::Generation(Box::new(summary_from_row(row)?))),
        )?);
    }
    items.extend(query_vec(
        conn,
        "SELECT id, category, message, created_at FROM findings
         WHERE repo = ?1 AND issue = ?2 AND id > ?3 ORDER BY id LIMIT ?4",
        params![lane.repo, issue, after_finding, remaining(&items)?],
        |row| {
            Ok(LaneDetailItem::Finding(LaneFinding {
                id: row.get(0)?,
                category: row.get(1)?,
                message: row.get(2)?,
                created_at: row.get(3)?,
            }))
        },
    )?);
    items.extend(query_vec(
        conn,
        "SELECT notice_id, kind, message, acknowledged, created_at FROM notices
         WHERE repo = ?1 AND issue = ?2 AND (created_at, notice_id) > (?3, ?4)
         ORDER BY created_at, notice_id LIMIT ?5",
        params![
            lane.repo,
            issue,
            after_time,
            after_notice,
            remaining(&items)?
        ],
        |row| {
            Ok(LaneDetailItem::Notice(LaneNotice {
                notice_id: row.get(0)?,
                kind: row.get(1)?,
                message: row.get(2)?,
                acknowledged: row.get_bool(3, "notices.acknowledged")?,
                created_at: row.get(4)?,
            }))
        },
    )?);
    Ok(items)
}
