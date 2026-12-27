//! Implementer lane lifecycle persistence and state-transition enforcement (`lanes` table).

use foreman_protocol::observability::GenerationRole;
use foreman_protocol::{
    HarnessKind, LaneAccount, LaneState, MAX_CAPABILITY_TTL_SECS, ParseEnumError, sha256_hex,
};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult, sql_to_u16, sql_to_u32, u64_to_sql};
use crate::events::{EventPruneStats, NewEvent};
use crate::lane_generations::{
    GenerationExit, LaneTelemetry, NewLaneGeneration, insert_generation_on,
    last_pruned_generation_on, record_telemetry_on, settle_generations_on,
};
use crate::scheduler::parse_rfc3339_to_unix;
use crate::sidecar::{OwedFollowUp, settle_arm_on, settle_lanes_on};
use crate::sql::{RowExt as _, opt_u64_to_sql, query_opt, query_vec};
use crate::store::Store;

const LANE_SELECT: &str = "\
SELECT attempt_id, repo, issue, attempt_num, state, route, account,
       pid, start_time_ns, thread_id, workspace_path, port_base,
       capability_id, pr_number, exit_cause, started_at, ended_at, retirement,
       spawn_attempted, skill, role_harness, role_model, role_effort,
       token_sha256, token_exp_unix
FROM lanes";

/// How a `retired` lane ended (`lanes.retirement`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::IntoStaticStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum LaneRetirement {
    /// Retired by `retire`, `verify` or merge cleanup.
    Closed,
    /// Retired before its lane process was created, so it never ran.
    WithoutProcess,
}

impl LaneRetirement {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// The role settings for the selected primary route or the default primary of a routed fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRoleSelection {
    pub harness: HarnessKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// A minted capability in the form that the store keeps: a digest in place of the bearer token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCapability {
    id: String,
    token_sha256: String,
    exp_unix: i64,
}

impl LaneCapability {
    pub fn of_token(id: impl Into<String>, token: &str, exp_unix: i64) -> Self {
        Self {
            id: id.into(),
            token_sha256: sha256_hex(token.as_bytes()),
            exp_unix,
        }
    }
}

/// Persisted implementer lane attempt record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRecord {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub attempt_num: u32,
    pub state: LaneState,
    pub route: String,
    pub account: LaneAccount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(skip)]
    pub role_selection: Option<LaneRoleSelection>,
    pub pid: Option<u32>,
    pub start_time_ns: Option<i64>,
    pub thread_id: Option<String>,
    pub workspace_path: Option<String>,
    pub port_base: Option<u16>,
    pub capability_id: Option<String>,
    /// Digest of the token of an unrevoked `capability_id`, kept only while the lane is live.
    #[serde(skip)]
    pub token_sha256: Option<String>,
    #[serde(skip)]
    pub token_exp_unix: Option<i64>,
    pub pr_number: Option<u64>,
    pub exit_cause: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// Set only on `retired` lanes.
    pub retirement: Option<LaneRetirement>,
    /// `false` only while `foremand` has provably not begun creating the lane's process.
    pub spawn_attempted: bool,
}

impl LaneRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        let role_selection = match row.get_opt_enum::<HarnessKind>(20)? {
            Some(harness) => Some(LaneRoleSelection {
                harness,
                model: row.get(21)?,
                effort: row.get(22)?,
            }),
            None => None,
        };
        Ok(Self {
            attempt_id: row.get(0)?,
            repo: row.get(1)?,
            issue: row.get_u64(2, "lanes.issue")?,
            attempt_num: row.get_u32(3, "lanes.attempt_num")?,
            state: row.get_enum(4)?,
            route: row.get(5)?,
            account: row.get_enum(6)?,
            skill: row.get(19)?,
            role_selection,
            pid: row.get_opt_u32(7, "lanes.pid")?,
            start_time_ns: row.get(8)?,
            thread_id: row.get(9)?,
            workspace_path: row.get(10)?,
            port_base: row.get_opt_u16(11, "lanes.port_base")?,
            capability_id: row.get(12)?,
            token_sha256: row.get(23)?,
            token_exp_unix: row.get(24)?,
            pr_number: row.get_opt_u64(13, "lanes.pr_number")?,
            exit_cause: row.get(14)?,
            started_at: row.get(15)?,
            ended_at: row.get(16)?,
            retirement: row.get_opt_enum(17)?,
            spawn_attempted: row.get_bool(18, "lanes.spawn_attempted")?,
        })
    }

    /// `true` for a lane retired before its process was created.
    pub fn retired_without_process(&self) -> bool {
        self.retirement == Some(LaneRetirement::WithoutProcess)
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct RecentLaunchFailures {
    pub count: u64,
    pub latest_issue: Option<String>,
    pub latest_at: Option<i64>,
    pub latest_cause: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepartingProcess {
    pub pid: u32,
    pub start_time_ns: u64,
    pub port_base: u16,
    /// `None` for a process recorded before generations were.
    pub generation: Option<u32>,
}

/// Typed state transition applied to an existing lane record.
///
/// Discriminated variants guarantee that non-running states (`ParkedArmed`, `Exited`,
/// `Merged`, `Retired`) always clear `pid` and `start_time_ns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneTransition {
    Running {
        pid: Option<u32>,
        start_time_ns: Option<i64>,
        thread_id: Option<String>,
    },
    ParkedArmed {
        pr_number: Option<u64>,
    },
    /// Keeps the lease of a parked process that is still exiting.
    ParkedArmedWithDepartingProcess {
        pr_number: Option<u64>,
        parked_at: i64,
        released_ports: Vec<u16>,
        departing: Option<DepartingProcess>,
    },
    /// Keeps the lane's existing `exit_cause` until [`Store::mark_lane_spawn_attempted`].
    Resuming {
        pid: Option<u32>,
        start_time_ns: Option<i64>,
        thread_id: Option<String>,
    },
    Exited {
        exit_cause: Option<String>,
        ended_at: i64,
        pr_number: Option<u64>,
    },
    /// Exits a lane while conditionally binding `pr_number` only if that PR is still open at
    /// `expected_head_sha` when the transaction commits. Falls back to `rejected_exit_cause` when
    /// the conditional binding is rejected.
    ExitedBindingOpenPr {
        exit_cause: Option<String>,
        rejected_exit_cause: Option<String>,
        ended_at: i64,
        pr_number: u64,
        expected_head_sha: String,
    },
    Merged {
        pr_number: Option<u64>,
        ended_at: i64,
    },
    /// Keeps the lane's existing `exit_cause`.
    Retired {
        ended_at: i64,
    },
    /// Retires a `starting` lane whose process was never created, recording why.
    RetiredWithoutProcess {
        ended_at: i64,
        exit_cause: String,
    },
    /// Applies `then` and records `telemetry` in the same commit.
    WithTelemetry {
        telemetry: LaneTelemetry,
        then: Box<LaneTransition>,
    },
}

impl LaneTransition {
    /// Settles the lane's ended generations in the commit of this transition.
    pub fn ending(self, exits: Vec<GenerationExit>) -> Self {
        if exits.is_empty() {
            return self;
        }
        self.with_telemetry(LaneTelemetry::GenerationsEnded(exits))
    }

    pub fn with_telemetry(self, telemetry: LaneTelemetry) -> Self {
        Self::WithTelemetry {
            telemetry,
            then: Box::new(self),
        }
    }

    /// Returns the target [`LaneState`] for this transition.
    pub fn target_state(&self) -> LaneState {
        match self {
            Self::WithTelemetry { then, .. } => then.target_state(),
            Self::Running { .. } => LaneState::Running,
            Self::ParkedArmed { .. } | Self::ParkedArmedWithDepartingProcess { .. } => {
                LaneState::ParkedArmed
            }
            Self::Resuming { .. } => LaneState::Resuming,
            Self::Exited { .. } | Self::ExitedBindingOpenPr { .. } => LaneState::Exited,
            Self::Merged { .. } => LaneState::Merged,
            Self::Retired { .. } | Self::RetiredWithoutProcess { .. } => LaneState::Retired,
        }
    }
}

/// Returns `true` if `from -> to` is an allowed lane lifecycle transition.
pub const fn can_transition_lane_state(from: LaneState, to: LaneState) -> bool {
    match from {
        LaneState::Starting => matches!(
            to,
            LaneState::Running | LaneState::Exited | LaneState::Retired
        ),
        LaneState::Running => matches!(
            to,
            LaneState::ParkedArmed | LaneState::Exited | LaneState::Merged | LaneState::Retired
        ),
        LaneState::ParkedArmed => matches!(
            to,
            LaneState::Resuming | LaneState::Exited | LaneState::Merged | LaneState::Retired
        ),
        LaneState::Resuming => matches!(
            to,
            LaneState::Running
                | LaneState::ParkedArmed
                | LaneState::Exited
                | LaneState::Merged
                | LaneState::Retired
        ),
        LaneState::Exited => matches!(
            to,
            LaneState::Resuming | LaneState::Merged | LaneState::Retired
        ),
        LaneState::Merged => matches!(to, LaneState::Retired),
        LaneState::Retired => false,
    }
}

/// Returns `true` if the lane state represents an active (non-terminal) lane.
pub const fn is_active_lane_state(state: LaneState) -> bool {
    matches!(
        state,
        LaneState::Starting | LaneState::Running | LaneState::ParkedArmed | LaneState::Resuming
    )
}

pub(crate) fn select_lane_tx(
    conn: &Connection,
    attempt_id: &str,
) -> StoreResult<Option<LaneRecord>> {
    query_opt(
        conn,
        &format!("{LANE_SELECT} WHERE attempt_id = ?1"),
        params![attempt_id],
        LaneRecord::from_row,
    )
}

fn require_lane_tx(conn: &Connection, attempt_id: &str) -> StoreResult<LaneRecord> {
    select_lane_tx(conn, attempt_id)?.ok_or_else(|| StoreError::NotFound {
        entity: "lane",
        key: attempt_id.to_owned(),
    })
}

fn require_pre_running_lane_tx(conn: &Connection, attempt_id: &str) -> StoreResult<LaneRecord> {
    let current = require_lane_tx(conn, attempt_id)?;
    if matches!(current.state, LaneState::Starting | LaneState::Resuming) {
        return Ok(current);
    }
    Err(StoreError::InvalidLaneTransition {
        attempt_id: attempt_id.to_owned(),
        from: current.state,
        to: LaneState::Running,
    })
}

/// Route and conversation change to apply on failover.
pub struct RoutePersistUpdate {
    pub route: String,
    pub thread_id: FieldUpdate<String>,
}

impl RoutePersistUpdate {
    fn resolve(self, previous: Option<String>) -> StoreResult<(String, Option<String>)> {
        let route = self.route.trim();
        if route.is_empty() {
            return Err(StoreError::InvalidValue {
                field: "lanes.route",
                detail: "route must not be empty".to_owned(),
            });
        }
        if let FieldUpdate::Set(ref tid) = self.thread_id
            && !foreman_protocol::is_valid_session_id(tid)
        {
            return Err(StoreError::InvalidValue {
                field: "lanes.thread_id",
                detail: format!("invalid harness thread_id {tid:?}"),
            });
        }
        let thread_id = match self.thread_id {
            FieldUpdate::Keep => previous,
            FieldUpdate::Set(v) => Some(v),
            FieldUpdate::Clear => None,
        };
        Ok((route.to_owned(), thread_id))
    }
}

/// One generation, identified by the attempt in its lease.
pub struct SpawnedLaneActivation {
    pub generation: NewLaneGeneration,
    pub lease: crate::PortLeaseRecord,
    pub pid: u32,
    pub start_time_ns: Option<i64>,
    pub capability: LaneCapability,
    pub route_update: Option<RoutePersistUpdate>,
}

/// A lane whose process became its newest generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivatedLane {
    pub lane: LaneRecord,
    pub generation: u32,
    /// Newest earlier generation whose output retention removed.
    pub pruned_through: Option<u32>,
}

/// Builds a notice and its watch event from a live pull row inside the exit transaction.
pub type ExitHandoffNotice = (crate::NoticeRecord, NewEvent, foreman_protocol::WatchEvent);

/// Callback verifying readiness of a pull row inside the exit transaction and building its notice.
pub type ExitHandoffBuilder =
    Box<dyn FnOnce(&crate::PullRecord) -> StoreResult<Option<ExitHandoffNotice>> + Send>;

/// Optional PR-only founder handoff notice committed atomically inside the lane exit transaction
/// when `pr` is bound and `build_notice` confirms the live pull row still awaits the founder.
pub struct ExitHandoffCommit {
    pub pr: u64,
    pub rejected_exit_cause: Option<String>,
    pub fallback_notice: Option<Box<ExitHandoffNotice>>,
    pub build_notice: ExitHandoffBuilder,
}

impl Store {
    /// Inserts a new lane attempt row.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn insert_lane(&self, lane: LaneRecord) -> StoreResult<()> {
        if lane.state == LaneState::ParkedArmed && lane.pid.is_some() {
            return Err(StoreError::InvalidValue {
                field: "lanes.pid",
                detail: "parked_armed lane must not carry an active pid".to_owned(),
            });
        }
        self.write_tx(move |tx| {
            let issue = u64_to_sql(lane.issue, "lanes.issue")?;
            let pr_number = opt_u64_to_sql(lane.pr_number, "lanes.pr_number")?;
            let role = lane.role_selection.as_ref();
            tx.execute(
                "INSERT INTO lanes (
                     attempt_id, repo, issue, attempt_num, state, route, account,
                     pid, start_time_ns, thread_id, workspace_path, port_base,
                     capability_id, pr_number, exit_cause, started_at, ended_at, retirement,
                     spawn_attempted, skill, role_harness, role_model, role_effort,
                     token_sha256, token_exp_unix
                 ) VALUES (
                     ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                     ?8, ?9, ?10, ?11, ?12,
                     ?13, ?14, ?15, ?16, ?17, ?18,
                     ?19, ?20, ?21, ?22, ?23, ?24, ?25
                 )",
                params![
                    lane.attempt_id,
                    lane.repo,
                    issue,
                    i64::from(lane.attempt_num),
                    lane.state.as_str(),
                    lane.route,
                    lane.account.as_str(),
                    lane.pid.map(i64::from),
                    lane.start_time_ns,
                    lane.thread_id,
                    lane.workspace_path,
                    lane.port_base.map(i64::from),
                    lane.capability_id,
                    pr_number,
                    lane.exit_cause,
                    lane.started_at,
                    lane.ended_at,
                    lane.retirement.map(LaneRetirement::as_str),
                    lane.spawn_attempted,
                    lane.skill,
                    role.map(|role| role.harness.as_str()),
                    role.and_then(|role| role.model.as_deref()),
                    role.and_then(|role| role.effort.as_deref()),
                    lane.token_sha256,
                    lane.token_exp_unix,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches a single lane attempt by `attempt_id`.
    pub async fn get_lane(&self, attempt_id: &str) -> StoreResult<Option<LaneRecord>> {
        let attempt_id = attempt_id.to_owned();
        self.read(move |conn| select_lane_tx(conn, &attempt_id))
            .await
    }

    /// Summarizes failed pre-spawn attempts in an inclusive time window, excluding cancellations.
    pub async fn recent_launch_failures(
        &self,
        repo: Option<&str>,
        since: i64,
        now: i64,
    ) -> StoreResult<RecentLaunchFailures> {
        let repo = repo.map(str::to_owned);
        self.read(move |conn| {
            let retirement = LaneRetirement::WithoutProcess.as_str();
            let repo_args = params![retirement, since, now, repo];
            let global_args = params![retirement, since, now];
            let (scope, args) = if repo.is_some() {
                ("AND repo = ?4", repo_args)
            } else {
                ("", global_args)
            };
            query_opt(
                conn,
                &format!(
                    "SELECT COUNT(*) OVER (), repo, issue, ended_at, exit_cause
                 FROM lanes
                 WHERE state = 'retired' AND retirement = ?1 AND ended_at BETWEEN ?2 AND ?3
                   {scope}
                   AND COALESCE(exit_cause, '') NOT IN (
                       'stop', 'stopped', 'kill', 'killed', 'retire', 'retired',
                       'daemon_shutdown', 'daemon_restart_before_spawn'
                   )
                 ORDER BY ended_at DESC, attempt_id DESC
                 LIMIT 1"
                ),
                args,
                |row| {
                    let repo: String = row.get(1)?;
                    let issue = row.get_u64(2, "lanes.issue")?;
                    Ok(RecentLaunchFailures {
                        count: row.get_u64(0, "recent_launch_failures.count")?,
                        latest_issue: Some(format!("{repo}#{issue}")),
                        latest_at: row.get(3)?,
                        latest_cause: row.get(4)?,
                    })
                },
            )
            .map(Option::unwrap_or_default)
        })
        .await
    }

    /// Lists all active lanes (`starting`, `running`, `parked_armed`, `resuming`),
    /// optionally scoped to a single repository, ordered by `started_at ASC, attempt_id ASC`.
    pub async fn list_active_lanes(&self, repo: Option<&str>) -> StoreResult<Vec<LaneRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        self.read(move |conn| Self::list_active_lanes_on(conn, repo.as_deref()))
            .await
    }

    /// Lists processes that can still own port blocks after their lane rows moved on.
    pub async fn list_departing_lane_processes(
        &self,
    ) -> StoreResult<Vec<(String, DepartingProcess)>> {
        self.read(|conn| {
            query_vec(
                conn,
                "SELECT attempt_id, pid, start_time_ns, port_base, generation
                 FROM departing_lane_processes ORDER BY attempt_id, port_base",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        DepartingProcess {
                            pid: row.get_u32(1, "departing_lane_processes.pid")?,
                            start_time_ns: row
                                .get_u64(2, "departing_lane_processes.start_time_ns")?,
                            port_base: sql_to_u16(
                                row.get(3)?,
                                "departing_lane_processes.port_base",
                            )?,
                            generation: row
                                .get_opt_u32(4, "departing_lane_processes.generation")?,
                        },
                    ))
                },
            )
        })
        .await
    }

    pub(crate) fn list_active_lanes_on(
        conn: &Connection,
        repo: Option<&str>,
    ) -> StoreResult<Vec<LaneRecord>> {
        let (s0, s1, s2, s3) = (
            LaneState::Starting.as_str(),
            LaneState::Running.as_str(),
            LaneState::ParkedArmed.as_str(),
            LaneState::Resuming.as_str(),
        );
        match repo {
            Some(repo_filter) => query_vec(
                conn,
                &format!(
                    "{LANE_SELECT} WHERE repo = ?1 AND state IN (?2, ?3, ?4, ?5) \
                     ORDER BY started_at ASC, attempt_id ASC"
                ),
                params![repo_filter, s0, s1, s2, s3],
                LaneRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{LANE_SELECT} WHERE state IN (?1, ?2, ?3, ?4) \
                     ORDER BY started_at ASC, attempt_id ASC"
                ),
                params![s0, s1, s2, s3],
                LaneRecord::from_row,
            ),
        }
    }

    /// Lists all lane attempts for `(repo, issue)` ordered by `attempt_num ASC`.
    pub async fn list_lanes_for_issue(
        &self,
        repo: &str,
        issue: u64,
    ) -> StoreResult<Vec<LaneRecord>> {
        let repo = repo.to_owned();
        let issue_sql = u64_to_sql(issue, "lanes.issue")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{LANE_SELECT} WHERE repo = ?1 AND issue = ?2 \
                     ORDER BY attempt_num ASC, started_at ASC"
                ),
                params![repo, issue_sql],
                LaneRecord::from_row,
            )
        })
        .await
    }

    /// Records a PR only while the attempt is exited, has no recorded PR, and the PR is still
    /// open at `expected_head_sha`.
    pub async fn bind_lane_pr(
        &self,
        attempt_id: &str,
        pr_number: u64,
        expected_head_sha: &str,
    ) -> StoreResult<bool> {
        let attempt_id = attempt_id.to_owned();
        let pr_number = u64_to_sql(pr_number, "lanes.pr_number")?;
        let expected_head_sha = expected_head_sha.to_owned();
        self.write_tx(move |tx| {
            Ok(tx.execute(
                "UPDATE lanes SET pr_number = ?2
                 WHERE attempt_id = ?1 AND state = ?3 AND pr_number IS NULL
                   AND EXISTS (
                       SELECT 1 FROM pulls
                       WHERE repo = lanes.repo
                         AND number = ?2
                         AND lower(state) = 'open'
                         AND lower(head_sha) = lower(?4)
                   )",
                params![
                    attempt_id,
                    pr_number,
                    LaneState::Exited.as_str(),
                    expected_head_sha
                ],
            )? > 0)
        })
        .await
    }

    /// Records the PR that was armed or merged for an attempt that has no recorded PR.
    pub async fn bind_armed_lane_pr(&self, attempt_id: &str, pr_number: u64) -> StoreResult<bool> {
        let attempt_id = attempt_id.to_owned();
        let pr_number = u64_to_sql(pr_number, "lanes.pr_number")?;
        self.write_tx(move |tx| {
            Ok(tx.execute(
                "UPDATE lanes SET pr_number = ?2
                 WHERE attempt_id = ?1 AND pr_number IS NULL
                   AND state IN ('running', 'resuming', 'parked_armed', 'exited')",
                params![attempt_id, pr_number],
            )? > 0)
        })
        .await
    }

    /// Atomically validates and applies a [`LaneTransition`] to `attempt_id`, returning
    /// the updated [`LaneRecord`].
    ///
    /// Rejects invalid state transitions with [`StoreError::InvalidLaneTransition`] and
    /// guarantees `pid = NULL` (and `start_time_ns = NULL`) upon `parked_armed` and
    /// non-running states. Entering `parked_armed` also queues the lane's capability for
    /// revocation in the same commit.
    pub async fn transition_lane(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
    ) -> StoreResult<LaneRecord> {
        self.transition_lane_inner(attempt_id, transition, None)
            .await
    }

    /// Begin a resume and revoke the previous binding in the same commit, retaining its ID for rollback.
    pub async fn begin_lane_resume(
        &self,
        attempt_id: &str,
        revocation: Option<(&str, i64)>,
    ) -> StoreResult<LaneRecord> {
        self.begin_lane_resume_if(
            attempt_id,
            revocation,
            None::<(&str, u64, fn(&crate::PullRecord, &LaneRecord) -> bool)>,
        )
        .await?
        .ok_or_else(|| StoreError::NotFound {
            entity: "lane",
            key: attempt_id.to_owned(),
        })
    }

    /// Like [`Self::begin_lane_resume`], but checks `pr_check` against the current pull and lane
    /// inside the same write transaction before committing or revoking.
    pub async fn begin_lane_resume_if<P>(
        &self,
        attempt_id: &str,
        revocation: Option<(&str, i64)>,
        pr_check: Option<(&str, u64, P)>,
    ) -> StoreResult<Option<LaneRecord>>
    where
        P: FnOnce(&crate::PullRecord, &LaneRecord) -> bool + Send + 'static,
    {
        let attempt_id_owned = attempt_id.to_owned();
        let revocation = revocation.map(|(cap_id, exp)| (cap_id.to_owned(), exp));
        let pr_check = pr_check.map(|(repo, pr, pred)| (repo.to_owned(), pr, pred));
        let transition = Self::apply_transition(
            attempt_id.to_owned(),
            LaneTransition::Resuming {
                pid: None,
                start_time_ns: None,
                thread_id: None,
            },
            None,
        );
        self.write_tx(move |tx| {
            if let Some((repo, pr, pred)) = pr_check {
                let Some(lane) = select_lane_tx(tx, &attempt_id_owned)? else {
                    return Ok(None);
                };
                let Some(pull) = Self::get_pull_on(tx, &repo, pr)? else {
                    return Ok(None);
                };
                if !pred(&pull, &lane) {
                    return Ok(None);
                }
            }
            if let Some((cap_id, exp)) = revocation {
                Self::record_capability_revocation_on(tx, &cap_id, exp)?;
            }
            transition(tx).map(Some)
        })
        .await
    }

    /// Like [`Self::transition_lane`], with the time that a parked lane records for PR attention.
    pub async fn transition_lane_at(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        at: i64,
    ) -> StoreResult<LaneRecord> {
        self.transition_lane_inner(attempt_id, transition, Some(at))
            .await
    }

    async fn transition_lane_inner(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        parked_at: Option<i64>,
    ) -> StoreResult<LaneRecord> {
        self.write_tx(Self::apply_transition(
            attempt_id.to_owned(),
            transition,
            parked_at,
        ))
        .await
    }

    /// Commits a lane exit transition, optional PR-only handoff notice, derived exit watch event,
    /// and reconciled generation telemetry atomically in one transaction so `lanes.pr_number`,
    /// `lanes.exit_cause`, notices, events, and telemetry always agree on guarded bindings and
    /// handoff readiness.
    pub async fn transition_lane_exit_with_events<F>(
        &self,
        attempt_id: &str,
        (transition, handoff): (LaneTransition, Option<ExitHandoffCommit>),
        (parked_at, now): (i64, i64),
        build_event: F,
    ) -> StoreResult<(
        (LaneRecord, bool),
        Vec<(i64, foreman_protocol::WatchEvent)>,
        EventPruneStats,
    )>
    where
        F: FnOnce(&LaneRecord, bool) -> StoreResult<(NewEvent, foreman_protocol::WatchEvent)>
            + Send
            + 'static,
    {
        let attempt_id = attempt_id.to_owned();
        let (telemetry, inner) = match transition {
            LaneTransition::WithTelemetry { telemetry, then } => (Some(telemetry), *then),
            other => (None, other),
        };
        let apply = Self::apply_transition(attempt_id, inner, Some(parked_at));
        self.write_tx_with_derived_events(now, move |tx| {
            let mut lane = apply(tx)?;
            let mut events = Vec::with_capacity(2);
            let mut handoff_recorded = false;
            if let Some(handoff) = handoff {
                let ready = if lane.pr_number == Some(handoff.pr) {
                    match Self::get_pull_on(tx, &lane.repo, handoff.pr)? {
                        Some(pull) => (handoff.build_notice)(&pull)?,
                        None => None,
                    }
                } else {
                    None
                };
                if let Some((notice, notice_row, notice_event)) = ready {
                    if !Self::notice_exists_on(tx, &notice.notice_id)? {
                        Self::upsert_notice_in_tx(tx, notice)?;
                        events.push((notice_row, notice_event));
                    }
                    handoff_recorded = true;
                } else {
                    if let Some(fallback) = handoff.rejected_exit_cause {
                        tx.execute(
                            "UPDATE lanes SET exit_cause = ?2 WHERE attempt_id = ?1",
                            params![lane.attempt_id, fallback],
                        )?;
                        lane.exit_cause = Some(fallback);
                    }
                    if let Some(fallback_notice) = handoff.fallback_notice {
                        let (notice, notice_row, notice_event) = *fallback_notice;
                        Self::upsert_notice_in_tx(tx, notice)?;
                        events.push((notice_row, notice_event));
                    }
                }
            }
            let (exit_row, exit_event) = build_event(&lane, handoff_recorded)?;
            if let Some(mut telemetry) = telemetry {
                if let LaneTelemetry::GenerationsEnded(ref mut exits) = telemetry {
                    reconcile_exit_telemetry(exits, &lane, &exit_event);
                }
                record_telemetry_on(tx, &lane.attempt_id, &telemetry)?;
            }
            events.push((exit_row, exit_event));
            Ok(((lane, handoff_recorded), events))
        })
        .await
    }

    /// Commits the transition and its watch event, releasing the lease when leaving the process.
    pub async fn transition_lane_with_event(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<(LaneRecord, i64, EventPruneStats)> {
        let parked_at = event.created_at;
        self.write_tx_with_event(
            event,
            now,
            Self::apply_transition(attempt_id.to_owned(), transition, Some(parked_at)),
        )
        .await
    }

    /// Like [`Self::transition_lane_with_event`], for parking a lane once its pull request is armed.
    /// Settles the arm owed for the pull request that `event` names, so repeating it cannot park a
    /// lane that was resumed since.
    pub async fn park_lane_settling_arm(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<(LaneRecord, i64, EventPruneStats)> {
        let armed = event.pr.map(|pr| (event.repo.clone(), pr));
        let park =
            Self::apply_transition(attempt_id.to_owned(), transition, Some(event.created_at));
        self.write_tx_with_event(event, now, move |tx| {
            if let Some((repo, pr)) = armed {
                settle_arm_on(tx, &repo, pr, now)?;
            }
            park(tx)
        })
        .await
    }

    pub(crate) fn apply_transition(
        attempt_id: String,
        transition: LaneTransition,
        parked_at: Option<i64>,
    ) -> impl FnOnce(&Transaction<'_>) -> StoreResult<LaneRecord> {
        move |tx| apply_transition_on(tx, attempt_id, transition, parked_at)
    }

    fn persist_lane_transition(
        tx: &Transaction<'_>,
        current: &LaneRecord,
        transition: LaneTransition,
        parked_at: Option<i64>,
    ) -> StoreResult<()> {
        let attempt_id = &current.attempt_id;
        let target = transition.target_state();
        let completion = match transition {
            LaneTransition::Running {
                pid,
                start_time_ns,
                thread_id,
            }
            | LaneTransition::Resuming {
                pid,
                start_time_ns,
                thread_id,
            } => {
                return write_lane_process(tx, attempt_id, target, (pid, start_time_ns), thread_id);
            }
            LaneTransition::WithTelemetry { telemetry, then } => {
                record_telemetry_on(tx, attempt_id, &telemetry)?;
                return Self::persist_lane_transition(tx, current, *then, parked_at);
            }
            LaneTransition::ParkedArmed { pr_number } => {
                return write_parked_lane(tx, current, pr_number, parked_at);
            }
            LaneTransition::ParkedArmedWithDepartingProcess {
                pr_number,
                parked_at,
                released_ports,
                departing,
            } => {
                return Self::write_parked_departing(
                    tx,
                    current,
                    (pr_number, parked_at),
                    (released_ports, departing),
                );
            }
            LaneTransition::Exited { .. } | LaneTransition::ExitedBindingOpenPr { .. } => {
                return write_exited_transition(tx, current, transition);
            }
            LaneTransition::Merged {
                pr_number,
                ended_at,
            } => LaneEnd {
                pr_number,
                ended_at,
                exit_cause: None,
                retirement: None,
            },
            LaneTransition::Retired { ended_at } => LaneEnd {
                pr_number: None,
                ended_at,
                exit_cause: None,
                retirement: Some(LaneRetirement::Closed),
            },
            LaneTransition::RetiredWithoutProcess {
                ended_at,
                exit_cause,
            } => LaneEnd {
                pr_number: None,
                ended_at,
                exit_cause: Some(exit_cause),
                retirement: Some(LaneRetirement::WithoutProcess),
            },
        };
        write_lane_end(tx, current, target, completion)
    }

    fn write_parked_departing(
        tx: &Transaction<'_>,
        current: &LaneRecord,
        (pr_number, parked_at): (Option<u64>, i64),
        (released_ports, departing): (Vec<u16>, Option<DepartingProcess>),
    ) -> StoreResult<()> {
        for port_base in released_ports {
            Self::delete_matching_port_lease_on(tx, &current.attempt_id, port_base)?;
        }
        if let Some(process) = departing {
            write_departing_process(tx, &current.attempt_id, process)?;
        }
        write_parked_lane(tx, current, pr_number, Some(parked_at))
    }

    /// Records, before the runtime is asked to create the process of a `starting` or `resuming`
    /// lane, that the process may exist from now on, and clears the cause of the lane's previous
    /// exit. Refuses a lane that still records a process, so a second one is never started beside
    /// it.
    pub async fn mark_lane_spawn_attempted(&self, attempt_id: &str) -> StoreResult<()> {
        self.mark_lane_spawn_with_capability(attempt_id, None).await
    }

    pub async fn mark_lane_spawn_with_capability(
        &self,
        attempt_id: &str,
        capability: Option<LaneCapability>,
    ) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        let (cap_id, token_sha256, token_exp_unix) = capability_columns(capability);
        self.write_tx(move |tx| {
            let current = require_pre_running_lane_tx(tx, &attempt_id)?;
            if let Some(pid) = current.pid {
                return Err(StoreError::LaneProcessRecorded { attempt_id, pid });
            }
            tx.execute(
                "UPDATE lanes
                 SET spawn_attempted = 1, exit_cause = NULL,
                     capability_id = COALESCE(?2, capability_id),
                     token_sha256 = COALESCE(?3, token_sha256),
                     token_exp_unix = COALESCE(?4, token_exp_unix)
                 WHERE attempt_id = ?1",
                params![&attempt_id, cap_id, token_sha256, token_exp_unix],
            )?;
            Ok(())
        })
        .await
    }

    /// Publish the process, its bindings and its lease together for launch and resume.
    pub async fn activate_spawned_lane(
        &self,
        activation: SpawnedLaneActivation,
    ) -> StoreResult<ActivatedLane> {
        self.write_tx(Self::apply_activation(activation)).await
    }

    /// Publishes a running generation, its port lease and its watch event in one commit.
    pub async fn activate_spawned_lane_with_event(
        &self,
        activation: SpawnedLaneActivation,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<(ActivatedLane, i64, EventPruneStats)> {
        self.write_tx_with_event(event, now, Self::apply_activation(activation))
            .await
    }

    /// Like [`Self::activate_spawned_lane_with_event`], and commits the lanes that `settled` lists
    /// with it, so repeating an interrupted wake cannot resume the lane again.
    pub async fn activate_spawned_lane_settling_lanes(
        &self,
        activation: SpawnedLaneActivation,
        settled: OwedFollowUp,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<(ActivatedLane, i64, EventPruneStats)> {
        self.write_tx_with_event(event, now, move |tx| {
            let activated = Self::apply_activation(activation)(tx)?;
            settle_lanes_on(tx, &activated.lane.repo, settled, now)?;
            Ok(activated)
        })
        .await
    }

    fn apply_activation(
        activation: SpawnedLaneActivation,
    ) -> impl FnOnce(&Transaction<'_>) -> StoreResult<ActivatedLane> {
        move |tx| {
            let lease = activation.lease;
            let id = &lease.attempt_id;
            let capability = activation.capability;
            let current = require_pre_running_lane_tx(tx, id)?;
            let (route, thread_id) = match activation.route_update {
                Some(update) => update.resolve(current.thread_id)?,
                None => (current.route, current.thread_id),
            };
            tx.execute(
                "UPDATE lanes SET state = ?2, pid = ?3, start_time_ns = ?4, port_base = ?5,
                     capability_id = ?6, route = ?7, thread_id = ?8, exit_cause = NULL, ended_at = NULL,
                     token_sha256 = ?9, token_exp_unix = ?10
                 WHERE attempt_id = ?1",
                params![id, LaneState::Running.as_str(), activation.pid, activation.start_time_ns,
                    lease.port_base, capability.id, route, thread_id, capability.token_sha256,
                    capability.exp_unix],
            )?;
            let process = (activation.pid, activation.start_time_ns);
            let generation = insert_generation_on(tx, id, process, &activation.generation)?;
            Self::delete_departing_process_on(tx, id, lease.port_base)?;
            Self::write_port_lease_on(tx, &lease)?;
            let now = parse_rfc3339_to_unix(&lease.leased_at).unwrap_or(current.started_at);
            Self::acknowledge_non_founder_notices_for_issue_on(
                tx,
                &current.repo,
                current.issue,
                now,
            )?;
            let lane = require_lane_tx(tx, id)?;
            Ok(ActivatedLane {
                lane,
                generation,
                pruned_through: last_pruned_generation_on(tx, id)?,
            })
        }
    }

    pub(crate) fn delete_matching_port_lease_on(
        tx: &Transaction<'_>,
        id: &str,
        port_base: u16,
    ) -> StoreResult<()> {
        tx.execute(
            "DELETE FROM port_leases WHERE attempt_id = ?1 AND port_base = ?2",
            params![id, port_base],
        )?;
        Self::delete_departing_process_on(tx, id, port_base)
    }

    fn delete_departing_process_on(
        tx: &Transaction<'_>,
        id: &str,
        port_base: u16,
    ) -> StoreResult<()> {
        tx.execute(
            "DELETE FROM departing_lane_processes WHERE attempt_id = ?1 AND port_base = ?2",
            params![id, port_base],
        )?;
        Ok(())
    }

    /// Settles an exit whose lane state needs no update.
    pub async fn release_port_lease_with_event(
        &self,
        attempt_id: &str,
        exits: Vec<GenerationExit>,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<((), i64, EventPruneStats)> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx_with_event(event, now, move |tx| {
            settle_generations_on(tx, &attempt_id, &exits)?;
            Self::delete_port_lease_on(tx, &attempt_id)?;
            Ok(())
        })
        .await
    }

    /// Records the identity and port block of a created process on a `starting` or `resuming`
    /// lane, before the lane reaches `running`, so restart recovery can stop a process it never
    /// attached and keep its ports reserved while it cannot.
    pub async fn record_lane_process(
        &self,
        attempt_id: &str,
        pid: u32,
        start_time_ns: Option<i64>,
        port_base: u16,
    ) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            require_pre_running_lane_tx(tx, &attempt_id)?;
            tx.execute(
                "UPDATE lanes SET pid = ?2, start_time_ns = ?3, port_base = ?4 WHERE attempt_id = ?1",
                params![&attempt_id, i64::from(pid), start_time_ns, port_base],
            )?;
            Ok(())
        })
        .await
    }

    /// Forgets the process identity of a `starting` or `resuming` lane once that process is gone.
    pub async fn clear_lane_process(&self, attempt_id: &str) -> StoreResult<()> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            let current = require_pre_running_lane_tx(tx, &attempt_id)?;
            tx.execute(
                "UPDATE lanes SET pid = NULL, start_time_ns = NULL WHERE attempt_id = ?1",
                params![&attempt_id],
            )?;
            if let Some(port_base) = current.port_base {
                Self::delete_matching_port_lease_on(tx, &attempt_id, port_base)?;
            }
            Ok(())
        })
        .await
    }

    /// Lists all lane rows (active and terminal) for `repo` in a single consistent snapshot query.
    pub async fn list_lanes_for_repo(&self, repo: &str) -> StoreResult<Vec<LaneRecord>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::list_lanes_for_repo_on(conn, &repo))
            .await
    }

    pub(crate) fn list_lanes_for_repo_on(
        conn: &Connection,
        repo: &str,
    ) -> StoreResult<Vec<LaneRecord>> {
        query_vec(
            conn,
            &format!("{LANE_SELECT} WHERE repo = ?1 ORDER BY issue ASC, attempt_num ASC"),
            params![repo],
            LaneRecord::from_row,
        )
    }

    /// Lists bounded lane attempts active or started/ended at/after `since_unix`, optionally
    /// filtered by `repo`, ordered newest-first (`started_at DESC, attempt_id DESC`).
    pub async fn list_lanes_since(
        &self,
        repo: Option<&str>,
        since_unix: i64,
        limit: usize,
    ) -> StoreResult<Vec<LaneRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let limit_sql = u64_to_sql(limit as u64, "lanes.limit")?;
        let (s0, s1, s2, s3) = (
            LaneState::Starting.as_str(),
            LaneState::Running.as_str(),
            LaneState::ParkedArmed.as_str(),
            LaneState::Resuming.as_str(),
        );
        self.read(move |conn| match repo {
            Some(repo_filter) => query_vec(
                conn,
                &format!(
                    "{LANE_SELECT} WHERE repo = ?1 AND (\
                        state IN (?2, ?3, ?4, ?5) \
                        OR started_at >= ?6 \
                        OR (ended_at IS NOT NULL AND ended_at >= ?6)\
                    ) ORDER BY started_at DESC, attempt_id DESC LIMIT ?7"
                ),
                params![repo_filter, s0, s1, s2, s3, since_unix, limit_sql],
                LaneRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{LANE_SELECT} WHERE (\
                        state IN (?1, ?2, ?3, ?4) \
                        OR started_at >= ?5 \
                        OR (ended_at IS NOT NULL AND ended_at >= ?5)\
                    ) ORDER BY started_at DESC, attempt_id DESC LIMIT ?6"
                ),
                params![s0, s1, s2, s3, since_unix, limit_sql],
                LaneRecord::from_row,
            ),
        })
        .await
    }

    /// Explicitly updates the persisted capability and `port_base` bindings of an existing lane.
    ///
    /// Refuses to mutate a [`LaneState::Retired`] lane.
    pub async fn update_lane_capability(
        &self,
        attempt_id: &str,
        update: LaneBindingUpdate,
    ) -> StoreResult<LaneRecord> {
        let attempt_id = attempt_id.to_owned();
        self.write_tx(move |tx| {
            let current = require_lane_tx(tx, &attempt_id)?;
            if current.state == LaneState::Retired {
                return Err(StoreError::InvalidLaneTransition {
                    attempt_id,
                    from: LaneState::Retired,
                    to: LaneState::Retired,
                });
            }

            let (cap_id, token_sha256, token_exp_unix) = match update.capability {
                FieldUpdate::Keep => (
                    current.capability_id,
                    current.token_sha256,
                    current.token_exp_unix,
                ),
                FieldUpdate::Set(capability) => capability_columns(Some(capability)),
                FieldUpdate::Clear => (None, None, None),
            };
            let next_port = match update.port_base {
                FieldUpdate::Keep => current.port_base.map(i64::from),
                FieldUpdate::Set(v) => Some(i64::from(v)),
                FieldUpdate::Clear => None,
            };

            tx.execute(
                "UPDATE lanes SET capability_id = ?2, port_base = ?3, token_sha256 = ?4,
                     token_exp_unix = ?5
                 WHERE attempt_id = ?1",
                params![&attempt_id, cap_id, next_port, token_sha256, token_exp_unix],
            )?;
            require_lane_tx(tx, &attempt_id)
        })
        .await
    }

    /// Atomically persists `lanes.thread_id` only if the lane row still belongs to the expected
    /// generation (`state` is not `Retired`/`Resuming`, `route` matches case-insensitively,
    /// `capability_id` matches `expected_capability_id`, and `pid` is either `None` or equals
    /// `expected_pid`).
    ///
    /// Returns `Ok(true)` when updated, `Ok(false)` when a newer generation superseded this writer.
    pub async fn update_lane_thread_id_if_matches(
        &self,
        request: LaneThreadIdUpdate<'_>,
    ) -> StoreResult<bool> {
        let LaneThreadIdUpdate {
            attempt_id,
            thread_id,
            expected_route,
            expected_pid,
            expected_capability_id,
        } = request;
        if !foreman_protocol::is_valid_session_id(thread_id) {
            return Err(StoreError::InvalidValue {
                field: "lanes.thread_id",
                detail: format!("invalid harness thread_id {thread_id:?}"),
            });
        }
        let attempt_id = attempt_id.to_owned();
        let thread_id = thread_id.to_owned();
        let expected_route = expected_route.trim().to_owned();
        let expected_cap = expected_capability_id.to_owned();
        self.write_tx(move |tx| {
            let Some(current) = select_lane_tx(tx, &attempt_id)? else {
                return Ok(false);
            };
            if matches!(current.state, LaneState::Retired | LaneState::Resuming) {
                return Ok(false);
            }
            if !current.route.eq_ignore_ascii_case(&expected_route) {
                return Ok(false);
            }
            if current.capability_id.as_deref() != Some(expected_cap.as_str()) {
                return Ok(false);
            }
            if current.pid.is_some_and(|p| p != expected_pid) {
                return Ok(false);
            }
            tx.execute(
                "UPDATE lanes SET thread_id = ?2 WHERE attempt_id = ?1",
                params![&attempt_id, &thread_id],
            )?;
            Ok(true)
        })
        .await
    }

    /// Atomically checks active lane occupancy, computes next `attempt_num` per issue,
    /// and inserts all `Starting` lane rows in a single `BEGIN IMMEDIATE` transaction.
    pub async fn reserve_lanes_atomic(
        &self,
        repo: &str,
        reservations: Vec<LaneReservation>,
    ) -> StoreResult<Result<Vec<LaneRecord>, LaneReservationConflict>> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let mut seen_issues = std::collections::HashSet::with_capacity(reservations.len());
            for item in &reservations {
                if !seen_issues.insert(item.issue) {
                    return Err(StoreError::InvalidValue {
                        field: "lanes.issue",
                        detail: format!("duplicate issue #{} in atomic reservation", item.issue),
                    });
                }
                let issue_sql = u64_to_sql(item.issue, "lanes.issue")?;
                let active = query_opt(
                    tx,
                    "SELECT attempt_id, state
                     FROM lanes
                     WHERE repo = ?1
                       AND issue = ?2
                       AND state IN (?3, ?4, ?5, ?6)
                     LIMIT 1",
                    params![
                        &repo,
                        issue_sql,
                        LaneState::Starting.as_str(),
                        LaneState::Running.as_str(),
                        LaneState::ParkedArmed.as_str(),
                        LaneState::Resuming.as_str(),
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get_enum::<LaneState>(1)?)),
                )?;
                if let Some((existing_attempt_id, existing_state)) = active {
                    return Ok(Err(LaneReservationConflict {
                        issue: item.issue,
                        existing_attempt_id,
                        existing_state,
                    }));
                }
            }

            let inserted = reservations
                .into_iter()
                .map(|item| insert_reserved_lane(tx, &repo, item))
                .collect::<StoreResult<Vec<_>>>()?;
            Ok(Ok(inserted))
        })
        .await
    }
}

fn apply_transition_on(
    tx: &Transaction<'_>,
    attempt_id: String,
    transition: LaneTransition,
    parked_at: Option<i64>,
) -> StoreResult<LaneRecord> {
    if let LaneTransition::WithTelemetry { telemetry, then } = transition {
        record_telemetry_on(tx, &attempt_id, &telemetry)?;
        return apply_transition_on(tx, attempt_id, *then, parked_at);
    }
    let current = require_lane_tx(tx, &attempt_id)?;
    let target = transition.target_state();
    let keeps_lease = matches!(
        transition,
        LaneTransition::ParkedArmedWithDepartingProcess { .. }
    );
    let allowed = match transition {
        LaneTransition::RetiredWithoutProcess { .. } => {
            current.state == LaneState::Starting && current.pid.is_none()
        }
        _ => can_transition_lane_state(current.state, target),
    };
    if !allowed {
        return Err(StoreError::InvalidLaneTransition {
            attempt_id,
            from: current.state,
            to: target,
        });
    }

    Store::persist_lane_transition(tx, &current, transition, parked_at)?;

    if !target.is_live() && !keeps_lease {
        Store::delete_port_lease_on(tx, &attempt_id)?;
    }
    require_lane_tx(tx, &attempt_id)
}

fn insert_reserved_lane(
    tx: &Transaction<'_>,
    repo: &str,
    item: LaneReservation,
) -> StoreResult<LaneRecord> {
    let issue_sql = u64_to_sql(item.issue, "lanes.issue")?;
    let max_attempt: i64 = tx.query_row(
        "SELECT COALESCE(MAX(attempt_num), 0)
         FROM lanes
         WHERE repo = ?1 AND issue = ?2",
        params![&repo, issue_sql],
        |row| row.get(0),
    )?;
    let attempt_num = sql_to_u32(max_attempt.saturating_add(1), "lanes.attempt_num")?;
    let selection = item.role_selection.as_ref();
    tx.execute(
        "INSERT INTO lanes (
             attempt_id, repo, issue, attempt_num, state, route, account,
             pid, start_time_ns, thread_id, workspace_path, port_base,
             capability_id, pr_number, exit_cause, started_at, ended_at,
             spawn_attempted, skill, role_harness, role_model, role_effort, role
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7,
             NULL, NULL, NULL, ?8, NULL,
             ?9, NULL, NULL, ?10, NULL,
             0, ?11, ?12, ?13, ?14, ?15
         )",
        params![
            &item.attempt_id,
            &repo,
            issue_sql,
            i64::from(attempt_num),
            LaneState::Starting.as_str(),
            &item.route,
            item.account.as_str(),
            &item.workspace_path,
            &item.capability_id,
            item.started_at,
            &item.skill,
            selection.map(|choice| choice.harness.as_str()),
            selection.and_then(|choice| choice.model.as_deref()),
            selection.and_then(|choice| choice.effort.as_deref()),
            item.role.map(GenerationRole::as_str),
        ],
    )?;
    Ok(LaneRecord {
        attempt_id: item.attempt_id,
        repo: repo.to_owned(),
        issue: item.issue,
        attempt_num,
        state: LaneState::Starting,
        route: item.route,
        account: item.account,
        skill: item.skill,
        role_selection: item.role_selection,
        pid: None,
        start_time_ns: None,
        thread_id: None,
        workspace_path: item.workspace_path,
        port_base: None,
        capability_id: item.capability_id,
        token_sha256: None,
        token_exp_unix: None,
        pr_number: None,
        exit_cause: None,
        started_at: item.started_at,
        ended_at: None,
        retirement: None,
        spawn_attempted: false,
    })
}

fn capability_columns(
    capability: Option<LaneCapability>,
) -> (Option<String>, Option<String>, Option<i64>) {
    capability.map_or((None, None, None), |capability| {
        (
            Some(capability.id),
            Some(capability.token_sha256),
            Some(capability.exp_unix),
        )
    })
}

fn write_lane_process(
    tx: &Transaction<'_>,
    attempt_id: &str,
    target: LaneState,
    (pid, start_time_ns): (Option<u32>, Option<i64>),
    thread_id: Option<String>,
) -> StoreResult<()> {
    tx.execute(
        "UPDATE lanes
         SET state = ?2,
             pid = COALESCE(?3, pid),
             start_time_ns = COALESCE(?4, start_time_ns),
             thread_id = COALESCE(?5, thread_id),
             exit_cause = CASE WHEN ?2 = ?6 THEN exit_cause END,
             ended_at = NULL
         WHERE attempt_id = ?1",
        params![
            attempt_id,
            target.as_str(),
            pid.map(i64::from),
            start_time_ns,
            thread_id,
            LaneState::Resuming.as_str(),
        ],
    )?;
    Ok(())
}

fn write_departing_process(
    tx: &Transaction<'_>,
    attempt_id: &str,
    process: DepartingProcess,
) -> StoreResult<()> {
    let start_time_ns = u64_to_sql(
        process.start_time_ns,
        "departing_lane_processes.start_time_ns",
    )?;
    tx.execute(
        "INSERT INTO departing_lane_processes (attempt_id, port_base, pid, start_time_ns, generation)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            attempt_id,
            process.port_base,
            process.pid,
            start_time_ns,
            process.generation
        ],
    )?;
    Ok(())
}

fn write_parked_lane(
    tx: &Transaction<'_>,
    current: &LaneRecord,
    pr_number: Option<u64>,
    parked_at: Option<i64>,
) -> StoreResult<()> {
    let pr_sql = opt_u64_to_sql(pr_number, "lanes.pr_number")?;
    tx.execute(
        "UPDATE lanes
         SET state = ?2,
             pid = NULL,
             start_time_ns = NULL,
             pr_number = COALESCE(?3, pr_number),
             ended_at = COALESCE(?4, ended_at),
             token_sha256 = NULL,
             token_exp_unix = NULL
         WHERE attempt_id = ?1",
        params![
            current.attempt_id,
            LaneState::ParkedArmed.as_str(),
            pr_sql,
            parked_at
        ],
    )?;
    if let Some(cap_id) = &current.capability_id {
        let exp_unix = parked_at.map_or(i64::MAX, |at| at.saturating_add(MAX_CAPABILITY_TTL_SECS));
        queue_capability_revocation(tx, cap_id, exp_unix)?;
    }
    Ok(())
}

fn reconcile_exit_telemetry(
    exits: &mut [GenerationExit],
    lane: &LaneRecord,
    exit_event: &foreman_protocol::WatchEvent,
) {
    let Some(live) = exits.first_mut() else {
        return;
    };
    if live.outcome.is_none() {
        return;
    }
    if lane.pr_number.is_none() {
        live.first_observed_pr_ms = None;
    }
    if let Some(cause) = &lane.exit_cause {
        live.exit_cause = Some(cause.clone());
    }
    if let foreman_protocol::WatchEvent::LaneExited {
        outcome: Some(outcome),
        ..
    } = exit_event
    {
        live.outcome = outcome.parse().ok();
    }
}

fn write_exited_transition(
    tx: &Transaction<'_>,
    current: &LaneRecord,
    transition: LaneTransition,
) -> StoreResult<()> {
    let (exit_cause, rejected_exit_cause, ended_at, pr_number, expected_open_head_sha) =
        match transition {
            LaneTransition::Exited {
                exit_cause,
                ended_at,
                pr_number,
            } => (exit_cause, None, ended_at, pr_number, None),
            LaneTransition::ExitedBindingOpenPr {
                exit_cause,
                rejected_exit_cause,
                ended_at,
                pr_number,
                expected_head_sha,
            } => (
                exit_cause,
                rejected_exit_cause,
                ended_at,
                Some(pr_number),
                Some(expected_head_sha),
            ),
            _ => unreachable!("only Exited transitions call write_exited_transition"),
        };
    let (bound_pr, final_cause) = match (current.pr_number, pr_number, expected_open_head_sha) {
        (Some(existing), _, _) => (Some(existing), exit_cause),
        (None, Some(pr), Some(head)) => {
            let matches = Store::get_pull_on(tx, &current.repo, pr)?.is_some_and(|pull| {
                pull.state.eq_ignore_ascii_case("open") && pull.head_sha.eq_ignore_ascii_case(&head)
            });
            if matches {
                (Some(pr), exit_cause)
            } else {
                (None, rejected_exit_cause.or(exit_cause))
            }
        }
        (None, pr, None) => (pr, exit_cause),
        (None, None, Some(_)) => (None, rejected_exit_cause.or(exit_cause)),
    };
    let pr_sql = opt_u64_to_sql(bound_pr, "lanes.pr_number")?;
    tx.execute(
        "UPDATE lanes
         SET state = ?2,
             pid = NULL,
             start_time_ns = NULL,
             exit_cause = ?3,
             ended_at = ?4,
             pr_number = COALESCE(pr_number, ?5),
             token_sha256 = NULL,
             token_exp_unix = NULL
         WHERE attempt_id = ?1",
        params![
            current.attempt_id,
            LaneState::Exited.as_str(),
            final_cause,
            ended_at,
            pr_sql,
        ],
    )?;
    Ok(())
}

fn queue_capability_revocation(
    tx: &Transaction<'_>,
    cap_id: &str,
    exp_unix: i64,
) -> StoreResult<()> {
    Store::record_capability_revocation_on(tx, cap_id, exp_unix)?;
    tx.execute(
        "INSERT INTO pending_revocations (cap_id, exp_unix) VALUES (?1, ?2)
         ON CONFLICT(cap_id) DO UPDATE SET exp_unix = MAX(exp_unix, excluded.exp_unix)",
        params![cap_id, exp_unix],
    )?;
    Ok(())
}

struct LaneEnd {
    pr_number: Option<u64>,
    ended_at: i64,
    exit_cause: Option<String>,
    retirement: Option<LaneRetirement>,
}

fn write_lane_end(
    tx: &Transaction<'_>,
    current: &LaneRecord,
    target: LaneState,
    LaneEnd {
        pr_number,
        ended_at,
        exit_cause,
        retirement,
    }: LaneEnd,
) -> StoreResult<()> {
    let pr_sql = opt_u64_to_sql(pr_number, "lanes.pr_number")?;
    let next_ended_at = if is_active_lane_state(current.state) {
        ended_at
    } else {
        current.ended_at.unwrap_or(ended_at)
    };
    tx.execute(
        "UPDATE lanes
         SET state = ?2,
             pid = NULL,
             start_time_ns = NULL,
             pr_number = COALESCE(?3, pr_number),
             ended_at = ?4,
             exit_cause = COALESCE(?5, exit_cause),
             retirement = ?6,
             token_sha256 = NULL,
             token_exp_unix = NULL
         WHERE attempt_id = ?1",
        params![
            &current.attempt_id,
            target.as_str(),
            pr_sql,
            next_ended_at,
            exit_cause,
            retirement.map(LaneRetirement::as_str),
        ],
    )?;
    if target == LaneState::Merged {
        Store::acknowledge_notices_for_issue_on(tx, &current.repo, current.issue, ended_at)?;
    } else if retirement == Some(LaneRetirement::Closed) {
        Store::acknowledge_non_founder_notices_for_issue_on(
            tx,
            &current.repo,
            current.issue,
            ended_at,
        )?;
    }
    Ok(())
}

/// Input entry for [`Store::reserve_lanes_atomic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReservation {
    pub attempt_id: String,
    pub issue: u64,
    pub route: String,
    pub account: LaneAccount,
    pub role: Option<GenerationRole>,
    pub skill: Option<String>,
    pub role_selection: Option<LaneRoleSelection>,
    pub workspace_path: Option<String>,
    pub capability_id: Option<String>,
    pub started_at: i64,
}

/// Tri-state field update distinguishing preserve (`Keep`), replace (`Set`), and null (`Clear`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldUpdate<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

/// Explicit binding update passed to [`Store::update_lane_capability`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaneBindingUpdate {
    pub capability: FieldUpdate<LaneCapability>,
    pub port_base: FieldUpdate<u16>,
}

#[derive(Clone, Copy)]
pub struct LaneThreadIdUpdate<'a> {
    pub attempt_id: &'a str,
    pub thread_id: &'a str,
    pub expected_route: &'a str,
    pub expected_pid: u32,
    pub expected_capability_id: &'a str,
}

/// Conflict detail returned by [`Store::reserve_lanes_atomic`] when an issue already has
/// an active lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReservationConflict {
    pub issue: u64,
    pub existing_attempt_id: String,
    pub existing_state: LaneState,
}
