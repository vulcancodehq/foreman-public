//! Visual QA baselines, runs, obligations, PR checks, and measure decisions
//! (`qa_baselines`, `qa_runs`, `qa_obligations`, `pr_checks`, `measure_pr_decisions`, `measure_tickets`).

use foreman_protocol::wire_enum;
pub use foreman_protocol::{
    MeasureConclusionKind as MeasureConclusion, MeasureVerdictKind as MeasureVerdict,
};
use rusqlite::{Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult, bool_to_sql, u64_to_sql};
use crate::scheduler::parse_rfc3339_to_unix;
use crate::sql::{RowExt as _, opt_u64_to_sql, query_opt, query_vec};
use crate::store::Store;

fn canonical_non_empty(
    value: &str,
    field: &'static str,
    label: &'static str,
) -> StoreResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidValue {
            field,
            detail: format!("{label} must not be empty"),
        });
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn canonical_repo(repo: &str, field: &'static str) -> StoreResult<String> {
    canonical_non_empty(repo, field, "repository slug")
}

fn canonical_sha(sha: &str, field: &'static str) -> StoreResult<String> {
    canonical_non_empty(sha, field, "commit SHA")
}

wire_enum!(
    /// Lifecycle stage of a QA run (`qa_runs.stage`).
    "snake_case",
    pub enum QaRunStage {
        Capture,
        Diff,
        Assess,
        Publish,
        Gate,
        Done,
        Failed,
        Blocked,
    }
);
wire_enum!(
    /// Settled verdict of a QA run (`qa_runs.verdict`).
    "snake_case",
    pub enum QaRunVerdict {
        Passed,
        Failed,
        Blocked,
        Inconclusive,
        Delegated,
    }
);
wire_enum!(
    /// Visual classification attested for a PR head (`qa_obligations.classification`).
    "kebab-case",
    pub enum QaClassification {
        Ui,
        NonUi,
        Unknown,
    }
);
wire_enum!(
    /// Fulfillment status of a visual QA obligation (`qa_obligations.status`).
    "snake_case",
    pub enum QaObligationStatus {
        Pending,
        Assessed,
        Published,
        Approved,
        ChangesRequested,
        Waived,
    }
);
wire_enum!(
    /// Execution state of a PR check run (`pr_checks.state`).
    "snake_case",
    pub enum PrCheckState {
        Running,
        Finished,
        Interrupted,
        Refused,
    }
);
wire_enum!(
    /// Check-run conclusion (`pr_checks.conclusion`).
    "snake_case",
    pub enum PrCheckConclusion {
        Success,
        Failure,
        TimedOut,
    }
);
wire_enum!(
    /// Publication status of a PR check on GitHub (`pr_checks.pub_status`).
    "snake_case",
    pub enum PrCheckPubStatus {
        None,
        Pending,
        InProgress,
        Completed,
    }
);
wire_enum!(
    /// Lifecycle status of a performance measurement ticket (`measure_tickets.status`).
    "snake_case",
    pub enum MeasureTicketStatus {
        Issued,
        Claimed,
        Imported,
        Expired,
    }
);

/// Cached `main` visual baseline artifact record (`qa_baselines` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaBaselineRecord {
    pub repo: String,
    pub base_sha: String,
    pub scenario_id: String,
    pub viewport_key: String,
    pub dep_manifest_hash: String,
    pub recipe_revision: String,
    pub screenshot_sha256: String,
    pub artifacts_dir: String,
    pub measurements_json: String,
    /// When the baseline was last written or served.
    pub created_at: i64,
}

impl QaBaselineRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            base_sha: row.get(1)?,
            scenario_id: row.get(2)?,
            viewport_key: row.get(3)?,
            dep_manifest_hash: row.get(4)?,
            recipe_revision: row.get(5)?,
            screenshot_sha256: row.get(6)?,
            artifacts_dir: row.get(7)?,
            measurements_json: row.get(8)?,
            created_at: row.get(9)?,
        })
    }
}

pub struct QaBaselineQuery<'a> {
    pub repo: &'a str,
    pub base_sha: &'a str,
    pub scenario_id: &'a str,
    pub viewport_key: &'a str,
    pub dep_manifest_hash: &'a str,
    pub recipe_revision: &'a str,
}

/// Limits on the base commits kept for each `(repo, scenario_id, viewport_key)`.
#[derive(Debug, Clone, Copy)]
pub struct QaBaselineLimits {
    pub most_recent: u32,
    pub used_since: i64,
}

/// Visual QA run execution record (`qa_runs` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaRunRecord {
    pub run_id: String,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub review_id: String,
    pub stable_id: String,
    pub run_name: String,
    pub viewport_key: String,
    pub dep_manifest_hash: String,
    pub recipe_revision: String,
    pub actual_screenshot_sha256: String,
    pub reference_screenshot_sha256: Option<String>,
    pub stage: QaRunStage,
    pub verdict: Option<QaRunVerdict>,
    pub reused_from_run: Option<String>,
    pub baseline_hit: bool,
    pub evidence_commit: Option<String>,
    pub evidence_files_json: Option<String>,
    pub review_id_gh: Option<u64>,
    pub review_url: Option<String>,
    pub gate_check_run_id: Option<u64>,
    pub findings_json: String,
    pub result_json: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

pub struct QaDefaultRunRecord {
    pub repo: String,
    pub pr: u64,
    pub commit_sha: String,
    pub policy_digest: String,
    pub verdict: QaRunVerdict,
    pub scenario: Option<String>,
    pub detail: Option<String>,
    pub scenarios_json: String,
    pub recorded_at: i64,
}

impl QaRunRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            run_id: row.get(0)?,
            repo: row.get(1)?,
            pr: row.get_u64(2, "qa_runs.pr")?,
            head_sha: row.get(3)?,
            base_sha: row.get(4)?,
            review_id: row.get(5)?,
            stable_id: row.get(6)?,
            run_name: row.get(7)?,
            viewport_key: row.get(8)?,
            dep_manifest_hash: row.get(9)?,
            recipe_revision: row.get(10)?,
            actual_screenshot_sha256: row.get(11)?,
            reference_screenshot_sha256: row.get(12)?,
            stage: row.get_enum(13)?,
            verdict: row.get_opt_enum(14)?,
            reused_from_run: row.get(15)?,
            baseline_hit: row.get_bool(16, "qa_runs.baseline_hit")?,
            evidence_commit: row.get(17)?,
            evidence_files_json: row.get(18)?,
            review_id_gh: row.get_opt_u64(19, "qa_runs.review_id_gh")?,
            review_url: row.get(20)?,
            gate_check_run_id: row.get_opt_u64(21, "qa_runs.gate_check_run_id")?,
            findings_json: row.get(22)?,
            result_json: row.get(23)?,
            started_at: row.get(24)?,
            ended_at: row.get(25)?,
        })
    }
}

/// Exact-match query parameters for [`Store::find_latest_passing_qa_run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReuseQuery {
    pub repo: String,
    pub stable_id: String,
    pub base_sha: String,
    pub viewport_key: String,
    pub dep_manifest_hash: String,
    pub recipe_revision: String,
    pub actual_screenshot_sha256: String,
    pub reference_screenshot_sha256: Option<String>,
}

/// Visual QA obligation attested for a PR head (`qa_obligations` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaObligationRecord {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub review_id: String,
    pub base_sha: String,
    pub classification: QaClassification,
    pub policy_digest: String,
    pub override_json: Option<String>,
    pub delegation_json: Option<String>,
    pub attestation_check_id: Option<u64>,
    pub status: QaObligationStatus,
    pub updated_at: i64,
}

impl QaObligationRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            pr: row.get_u64(1, "qa_obligations.pr")?,
            head_sha: row.get(2)?,
            review_id: row.get(3)?,
            base_sha: row.get(4)?,
            classification: row.get_enum(5)?,
            policy_digest: row.get(6)?,
            override_json: row.get(7)?,
            delegation_json: row.get(8)?,
            attestation_check_id: row.get_opt_u64(9, "qa_obligations.attestation_check_id")?,
            status: row.get_enum(10)?,
            updated_at: row.get(11)?,
        })
    }
}

/// Single-pass PR check run record (`pr_checks` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckRecord {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub name: String,
    pub round: u32,
    pub attempt: u32,
    pub run_id: String,
    pub state: PrCheckState,
    pub conclusion: Option<PrCheckConclusion>,
    pub verified: bool,
    pub config_commit: String,
    pub config_digest: String,
    pub dep_manifest_hash: Option<String>,
    pub check_run_id: Option<u64>,
    pub pub_status: PrCheckPubStatus,
    pub reasons_json: String,
    pub result_json: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

impl PrCheckRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            pr: row.get_u64(1, "pr_checks.pr")?,
            head_sha: row.get(2)?,
            name: row.get(3)?,
            round: row.get_u32(4, "pr_checks.round")?,
            attempt: row.get_u32(5, "pr_checks.attempt")?,
            run_id: row.get(6)?,
            state: row.get_enum(7)?,
            conclusion: row.get_opt_enum(8)?,
            verified: row.get_bool(9, "pr_checks.verified")?,
            config_commit: row.get(10)?,
            config_digest: row.get(11)?,
            dep_manifest_hash: row.get(12)?,
            check_run_id: row.get_opt_u64(13, "pr_checks.check_run_id")?,
            pub_status: row.get_enum(14)?,
            reasons_json: row.get(15)?,
            result_json: row.get(16)?,
            started_at: row.get(17)?,
            ended_at: row.get(18)?,
        })
    }
}

/// Request payload for atomically claiming a `(repo, pr, head_sha)` PR check slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCheckClaimRequest {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub name: String,
    pub round: u32,
    pub run_id: String,
    pub config_commit: String,
    pub config_digest: String,
    pub dep_manifest_hash: Option<String>,
    pub started_at: i64,
}

/// Discriminated outcome of [`Store::claim_pr_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrCheckClaimOutcome {
    Claimed(PrCheckRecord),
    AlreadyRunning(PrCheckRecord),
    AlreadyVerified(PrCheckRecord),
}

/// Performance measurement decision record (`measure_pr_decisions` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureDecisionRecord {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub declaration_identity: String,
    pub verdict: MeasureVerdict,
    pub decision_digest: String,
    pub decision_json: String,
    pub check_run_id: Option<u64>,
    pub external_id: Option<String>,
    pub conclusion: Option<MeasureConclusion>,
    pub decided_at: i64,
}

#[cfg(any(test, feature = "test-support"))]
impl MeasureDecisionRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            pr: row.get_u64(1, "measure_pr_decisions.pr")?,
            head_sha: row.get(2)?,
            declaration_identity: row.get(3)?,
            verdict: row.get_enum(4)?,
            decision_digest: row.get(5)?,
            decision_json: row.get(6)?,
            check_run_id: row.get_opt_u64(7, "measure_pr_decisions.check_run_id")?,
            external_id: row.get(8)?,
            conclusion: row.get_opt_enum(9)?,
            decided_at: row.get(10)?,
        })
    }
}

/// Persisted performance measurement ticket (`measure_tickets` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureTicketRecord {
    pub ticket_id: String,
    pub repo: String,
    pub pr: Option<u64>,
    pub issue: Option<u64>,
    pub head_sha: String,
    pub status: MeasureTicketStatus,
    pub claimed_by: Option<String>,
    pub payload_json: String,
    pub created_at: String,
    pub updated_at: String,
}

impl MeasureTicketRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            ticket_id: row.get(0)?,
            repo: row.get(1)?,
            pr: row.get_opt_u64(2, "measure_tickets.pr")?,
            issue: row.get_opt_u64(3, "measure_tickets.issue")?,
            head_sha: row.get(4)?,
            status: row.get_enum(5)?,
            claimed_by: row.get(6)?,
            payload_json: row.get(7)?,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        })
    }
}

pub struct MeasureTicketClaimRequest<'a> {
    pub repo: &'a str,
    pub ticket_id: &'a str,
    pub claimer: &'a str,
    pub now_unix: i64,
    pub now_rfc3339: &'a str,
}

pub struct MeasureTicketUpdateRequest<'a> {
    pub repo: &'a str,
    pub ticket_id: &'a str,
    pub expected_statuses: &'a [MeasureTicketStatus],
    pub next_status: MeasureTicketStatus,
    pub next_payload_json: String,
    pub updated_at: String,
}

/// Outcome of building a claimed ticket payload inside a claim transaction.
pub type MeasureTicketClaimPayload = Result<String, &'static str>;

/// Discriminated outcome of [`Store::claim_measure_ticket_atomic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasureTicketClaimOutcome {
    Claimed(MeasureTicketRecord),
    AlreadyClaimed(MeasureTicketRecord),
    Expired(MeasureTicketRecord),
    Refused {
        record: MeasureTicketRecord,
        reason: &'static str,
    },
    NotFound,
    WrongRepo,
}

/// Discriminated outcome of [`Store::update_measure_ticket_atomic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasureTicketUpdateOutcome {
    Updated(MeasureTicketRecord),
    StatusConflict { current: MeasureTicketRecord },
    NotFound,
    WrongRepo,
}

const QA_BASELINE_SELECT: &str = "\
SELECT repo, base_sha, scenario_id, viewport_key, dep_manifest_hash,
       recipe_revision, screenshot_sha256, artifacts_dir, measurements_json, created_at
FROM qa_baselines";

const QA_RUN_SELECT: &str = "\
SELECT run_id, repo, pr, head_sha, base_sha, review_id, stable_id, run_name,
       viewport_key, dep_manifest_hash, recipe_revision, actual_screenshot_sha256,
       reference_screenshot_sha256, stage, verdict, reused_from_run, baseline_hit,
       evidence_commit, evidence_files_json, review_id_gh, review_url, gate_check_run_id,
       findings_json, result_json, started_at, ended_at
FROM qa_runs";

const QA_OBLIGATION_SELECT: &str = "\
SELECT repo, pr, head_sha, review_id, base_sha, classification, policy_digest,
       override_json, delegation_json, attestation_check_id, status, updated_at
FROM qa_obligations";

const PR_CHECK_SELECT: &str = "\
SELECT repo, pr, head_sha, name, round, attempt, run_id, state,
       conclusion, verified, config_commit, config_digest,
       dep_manifest_hash, check_run_id, pub_status,
       reasons_json, result_json, started_at, ended_at
FROM pr_checks";

#[cfg(any(test, feature = "test-support"))]
const MEASURE_DECISION_SELECT: &str = "\
SELECT repo, pr, head_sha, declaration_identity, verdict, decision_digest,
       decision_json, check_run_id, external_id, conclusion, decided_at
FROM measure_pr_decisions";

const MEASURE_TICKET_SELECT: &str = "\
SELECT ticket_id, repo, pr, issue, head_sha, status, claimed_by,
       payload_json, created_at, updated_at
FROM measure_tickets";

fn upsert_pr_check_tx(tx: &Transaction<'_>, record: &PrCheckRecord) -> StoreResult<()> {
    let pr_sql = u64_to_sql(record.pr, "pr_checks.pr")?;
    let check_run_id = opt_u64_to_sql(record.check_run_id, "pr_checks.check_run_id")?;
    tx.execute(
        "INSERT INTO pr_checks (
             repo, pr, head_sha, name, round, attempt, run_id, state,
             conclusion, verified, config_commit, config_digest,
             dep_manifest_hash, check_run_id, pub_status,
             reasons_json, result_json, started_at, ended_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
         ON CONFLICT(repo, pr, head_sha) DO UPDATE SET
             name=excluded.name, round=excluded.round, attempt=excluded.attempt,
             run_id=excluded.run_id, state=excluded.state, conclusion=excluded.conclusion,
             verified=excluded.verified, config_commit=excluded.config_commit,
             config_digest=excluded.config_digest, dep_manifest_hash=excluded.dep_manifest_hash,
             check_run_id=excluded.check_run_id, pub_status=excluded.pub_status,
             reasons_json=excluded.reasons_json, result_json=excluded.result_json,
             started_at=excluded.started_at, ended_at=excluded.ended_at",
        params![
            &record.repo,
            pr_sql,
            &record.head_sha,
            &record.name,
            i64::from(record.round),
            i64::from(record.attempt),
            &record.run_id,
            record.state.as_str(),
            record.conclusion.map(PrCheckConclusion::as_str),
            bool_to_sql(record.verified),
            &record.config_commit,
            &record.config_digest,
            &record.dep_manifest_hash,
            check_run_id,
            record.pub_status.as_str(),
            &record.reasons_json,
            &record.result_json,
            record.started_at,
            record.ended_at,
        ],
    )?;
    Ok(())
}

fn check_qa_run_identity(tx: &Transaction<'_>, record: &QaRunRecord, pr: i64) -> StoreResult<()> {
    let existing_identity = query_opt(
        tx,
        "SELECT repo, pr, head_sha, review_id, run_name FROM qa_runs WHERE run_id = ?1",
        params![&record.run_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    )?;
    if let Some((e_repo, e_pr, e_head, e_review, e_run_name)) = existing_identity
        && (e_repo != record.repo
            || e_pr != pr
            || e_head != record.head_sha
            || e_review != record.review_id
            || e_run_name != record.run_name)
    {
        return Err(StoreError::InvalidValue {
            field: "qa_runs.run_id",
            detail: format!(
                "run_id '{}' already belongs to a different QA run identity",
                record.run_id
            ),
        });
    }
    Ok(())
}

impl Store {
    /// Inserts or updates a cached `main` baseline keyed by
    /// `(repo, base_sha, scenario_id, viewport_key, dep_manifest_hash, recipe_revision)`.
    pub async fn upsert_qa_baseline(&self, mut record: QaBaselineRecord) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "qa_baselines.repo")?;
        record.base_sha = canonical_sha(&record.base_sha, "qa_baselines.base_sha")?;
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO qa_baselines (
                     repo, base_sha, scenario_id, viewport_key, dep_manifest_hash,
                     recipe_revision, screenshot_sha256, artifacts_dir, measurements_json, created_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(repo, base_sha, scenario_id, viewport_key, dep_manifest_hash, recipe_revision)
                 DO UPDATE SET
                     screenshot_sha256=excluded.screenshot_sha256,
                     artifacts_dir=excluded.artifacts_dir,
                     measurements_json=excluded.measurements_json,
                     created_at=excluded.created_at",
                params![
                    record.repo,
                    record.base_sha,
                    record.scenario_id,
                    record.viewport_key,
                    record.dep_manifest_hash,
                    record.recipe_revision,
                    record.screenshot_sha256,
                    record.artifacts_dir,
                    record.measurements_json,
                    record.created_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches a baseline by exact `(repo, base_sha, scenario_id, viewport_key, dep_manifest_hash, recipe_revision)`.
    pub async fn get_qa_baseline(
        &self,
        query: QaBaselineQuery<'_>,
    ) -> StoreResult<Option<QaBaselineRecord>> {
        let QaBaselineQuery {
            repo,
            base_sha,
            scenario_id,
            viewport_key,
            dep_manifest_hash,
            recipe_revision,
        } = query;
        let repo = canonical_repo(repo, "qa_baselines.repo")?;
        let base_sha = canonical_sha(base_sha, "qa_baselines.base_sha")?;
        let (scenario_id, viewport_key, dep_manifest_hash, recipe_revision) = (
            scenario_id.to_owned(),
            viewport_key.to_owned(),
            dep_manifest_hash.to_owned(),
            recipe_revision.to_owned(),
        );
        self.read(move |conn| {
            query_opt(
                conn,
                &format!(
                    "{QA_BASELINE_SELECT} \
                     WHERE repo = ?1 AND base_sha = ?2 AND scenario_id = ?3 \
                       AND viewport_key = ?4 AND dep_manifest_hash = ?5 AND recipe_revision = ?6"
                ),
                params![
                    repo,
                    base_sha,
                    scenario_id,
                    viewport_key,
                    dep_manifest_hash,
                    recipe_revision,
                ],
                QaBaselineRecord::from_row,
            )
        })
        .await
    }

    /// Lists every row of `repo` whose `(scenario_id, viewport_key, base_sha)` group exceeds
    /// `limits`, with each group's rows adjacent. A group is as recent as its newest `created_at`,
    /// and `base_sha` breaks ties.
    pub async fn list_superseded_qa_baselines(
        &self,
        repo: &str,
        limits: QaBaselineLimits,
    ) -> StoreResult<Vec<QaBaselineRecord>> {
        let repo = canonical_repo(repo, "qa_baselines.repo")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "WITH ranked AS (
                         SELECT scenario_id, viewport_key, base_sha, MAX(created_at) AS used_at,
                                ROW_NUMBER() OVER (
                                    PARTITION BY scenario_id, viewport_key
                                    ORDER BY MAX(created_at) DESC, base_sha DESC
                                ) AS position
                         FROM qa_baselines
                         WHERE repo = ?1
                         GROUP BY scenario_id, viewport_key, base_sha
                     )
                     {QA_BASELINE_SELECT}
                     WHERE repo = ?1 AND (scenario_id, viewport_key, base_sha) IN (
                         SELECT scenario_id, viewport_key, base_sha FROM ranked
                         WHERE position > ?2 OR used_at < ?3
                     )
                     ORDER BY scenario_id, viewport_key, base_sha"
                ),
                params![repo, limits.most_recent, limits.used_since],
                QaBaselineRecord::from_row,
            )
        })
        .await
    }

    /// Deletes `records` in one transaction, keeping any row whose `created_at` has changed.
    pub async fn delete_unchanged_qa_baselines(
        &self,
        records: Vec<QaBaselineRecord>,
    ) -> StoreResult<()> {
        self.write_tx(move |tx| {
            let mut delete = tx.prepare_cached(
                "DELETE FROM qa_baselines
                 WHERE repo = ?1 AND base_sha = ?2 AND scenario_id = ?3 AND viewport_key = ?4
                   AND dep_manifest_hash = ?5 AND recipe_revision = ?6 AND created_at = ?7",
            )?;
            for record in &records {
                delete.execute(params![
                    record.repo,
                    record.base_sha,
                    record.scenario_id,
                    record.viewport_key,
                    record.dep_manifest_hash,
                    record.recipe_revision,
                    record.created_at,
                ])?;
            }
            Ok(())
        })
        .await
    }

    /// Inserts or updates a QA run keyed by `run_id`, refusing if an existing `run_id`
    /// belongs to a different `(repo, pr, head_sha, review_id, run_name)` identity.
    pub async fn upsert_qa_run(&self, mut record: QaRunRecord) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "qa_runs.repo")?;
        record.head_sha = canonical_sha(&record.head_sha, "qa_runs.head_sha")?;
        record.base_sha = canonical_sha(&record.base_sha, "qa_runs.base_sha")?;
        if let Some(ref commit) = record.evidence_commit {
            record.evidence_commit = Some(canonical_sha(commit, "qa_runs.evidence_commit")?);
        }
        self.write_tx(move |tx| {
            let pr = u64_to_sql(record.pr, "qa_runs.pr")?;
            check_qa_run_identity(tx, &record, pr)?;

            let review_id_gh = opt_u64_to_sql(record.review_id_gh, "qa_runs.review_id_gh")?;
            let gate_check_run_id =
                opt_u64_to_sql(record.gate_check_run_id, "qa_runs.gate_check_run_id")?;
            tx.execute(
                "INSERT INTO qa_runs (
                     run_id, repo, pr, head_sha, base_sha, review_id, stable_id, run_name,
                     viewport_key, dep_manifest_hash, recipe_revision, actual_screenshot_sha256,
                     reference_screenshot_sha256, stage, verdict, reused_from_run, baseline_hit,
                     evidence_commit, evidence_files_json, review_id_gh, review_url,
                     gate_check_run_id, findings_json, result_json, started_at, ended_at
                 ) VALUES (
                     ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,
                     ?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26
                 )
                 ON CONFLICT(run_id) DO UPDATE SET
                     viewport_key=excluded.viewport_key,
                     dep_manifest_hash=excluded.dep_manifest_hash,
                     recipe_revision=excluded.recipe_revision,
                     actual_screenshot_sha256=excluded.actual_screenshot_sha256,
                     reference_screenshot_sha256=excluded.reference_screenshot_sha256,
                     stage=excluded.stage, verdict=excluded.verdict,
                     reused_from_run=excluded.reused_from_run, baseline_hit=excluded.baseline_hit,
                     evidence_commit=excluded.evidence_commit,
                     evidence_files_json=excluded.evidence_files_json,
                     review_id_gh=excluded.review_id_gh, review_url=excluded.review_url,
                     gate_check_run_id=excluded.gate_check_run_id,
                     findings_json=excluded.findings_json, result_json=excluded.result_json,
                     ended_at=excluded.ended_at",
                params![
                    record.run_id,
                    record.repo,
                    pr,
                    record.head_sha,
                    record.base_sha,
                    record.review_id,
                    record.stable_id,
                    record.run_name,
                    record.viewport_key,
                    record.dep_manifest_hash,
                    record.recipe_revision,
                    record.actual_screenshot_sha256,
                    record.reference_screenshot_sha256,
                    record.stage.as_str(),
                    record.verdict.map(QaRunVerdict::as_str),
                    record.reused_from_run,
                    bool_to_sql(record.baseline_hit),
                    record.evidence_commit,
                    record.evidence_files_json,
                    review_id_gh,
                    record.review_url,
                    gate_check_run_id,
                    record.findings_json,
                    record.result_json,
                    record.started_at,
                    record.ended_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn upsert_qa_default_run(&self, record: QaDefaultRunRecord) -> StoreResult<()> {
        let repo = canonical_repo(&record.repo, "qa_default_runs.repo")?;
        let commit = canonical_sha(&record.commit_sha, "qa_default_runs.commit_sha")?;
        let pr = u64_to_sql(record.pr, "qa_default_runs.pr")?;
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO qa_default_runs (
                     repo, pr, commit_sha, policy_digest, verdict, scenario, detail,
                     scenarios_json, recorded_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 ON CONFLICT(repo, pr, commit_sha, policy_digest) DO UPDATE SET
                     verdict=excluded.verdict, scenario=excluded.scenario, detail=excluded.detail,
                     scenarios_json=excluded.scenarios_json, recorded_at=excluded.recorded_at",
                params![
                    repo,
                    pr,
                    commit,
                    record.policy_digest,
                    record.verdict.as_str(),
                    record.scenario,
                    record.detail,
                    record.scenarios_json,
                    record.recorded_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists all QA runs for `(repo, pr, head_sha)` ordered by `started_at ASC, run_id ASC`.
    pub async fn list_qa_runs_for_pr_head(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
    ) -> StoreResult<Vec<QaRunRecord>> {
        let repo = canonical_repo(repo, "qa_runs.repo")?;
        let pr_sql = u64_to_sql(pr, "qa_runs.pr")?;
        let head_sha = canonical_sha(head_sha, "qa_runs.head_sha")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{QA_RUN_SELECT} WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3 \
                     ORDER BY started_at ASC, run_id ASC"
                ),
                params![repo, pr_sql, head_sha],
                QaRunRecord::from_row,
            )
        })
        .await
    }

    /// Finds the most recent completed passing QA run matching all pass-reuse invariants via
    /// `idx_qa_runs_pass_reuse`.
    pub async fn find_latest_passing_qa_run(
        &self,
        mut query: PassReuseQuery,
    ) -> StoreResult<Option<QaRunRecord>> {
        query.repo = canonical_repo(&query.repo, "qa_runs.repo")?;
        query.base_sha = canonical_sha(&query.base_sha, "qa_runs.base_sha")?;
        self.read(move |conn| {
            query_opt(
                conn,
                &format!(
                    "{QA_RUN_SELECT} \
                     WHERE repo = ?1 AND stable_id = ?2 AND base_sha = ?3 \
                       AND viewport_key = ?4 AND dep_manifest_hash = ?5 \
                       AND recipe_revision = ?6 AND actual_screenshot_sha256 = ?7 \
                       AND reference_screenshot_sha256 IS ?8 \
                       AND stage = 'done' AND verdict = 'passed' \
                     ORDER BY started_at DESC, run_id DESC LIMIT 1"
                ),
                params![
                    query.repo,
                    query.stable_id,
                    query.base_sha,
                    query.viewport_key,
                    query.dep_manifest_hash,
                    query.recipe_revision,
                    query.actual_screenshot_sha256,
                    query.reference_screenshot_sha256,
                ],
                QaRunRecord::from_row,
            )
        })
        .await
    }

    /// Inserts or updates a visual QA obligation keyed by `(repo, pr, head_sha, review_id)`.
    pub async fn upsert_qa_obligation(&self, mut record: QaObligationRecord) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "qa_obligations.repo")?;
        record.head_sha = canonical_sha(&record.head_sha, "qa_obligations.head_sha")?;
        record.base_sha = canonical_sha(&record.base_sha, "qa_obligations.base_sha")?;
        self.write_tx(move |tx| {
            let pr = u64_to_sql(record.pr, "qa_obligations.pr")?;
            let attestation_check_id = opt_u64_to_sql(
                record.attestation_check_id,
                "qa_obligations.attestation_check_id",
            )?;
            tx.execute(
                "INSERT INTO qa_obligations (
                     repo, pr, head_sha, review_id, base_sha, classification, policy_digest,
                     override_json, delegation_json, attestation_check_id, status, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(repo, pr, head_sha, review_id) DO UPDATE SET
                     base_sha=excluded.base_sha, classification=excluded.classification,
                     policy_digest=excluded.policy_digest, override_json=excluded.override_json,
                     delegation_json=excluded.delegation_json,
                     attestation_check_id=excluded.attestation_check_id,
                     status=excluded.status, updated_at=excluded.updated_at",
                params![
                    record.repo,
                    pr,
                    record.head_sha,
                    record.review_id,
                    record.base_sha,
                    record.classification.as_str(),
                    record.policy_digest,
                    record.override_json,
                    record.delegation_json,
                    attestation_check_id,
                    record.status.as_str(),
                    record.updated_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches a visual QA obligation by `(repo, pr, head_sha, review_id)`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn get_qa_obligation(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        review_id: &str,
    ) -> StoreResult<Option<QaObligationRecord>> {
        let repo = canonical_repo(repo, "qa_obligations.repo")?;
        let pr_sql = u64_to_sql(pr, "qa_obligations.pr")?;
        let head_sha = canonical_sha(head_sha, "qa_obligations.head_sha")?;
        let review_id = review_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!(
                    "{QA_OBLIGATION_SELECT} \
                     WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3 AND review_id = ?4"
                ),
                params![repo, pr_sql, head_sha, review_id],
                QaObligationRecord::from_row,
            )
        })
        .await
    }

    /// Lists all visual QA obligations for `(repo, pr, head_sha)` ordered by `review_id ASC`.
    pub async fn list_qa_obligations(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
    ) -> StoreResult<Vec<QaObligationRecord>> {
        let repo = canonical_repo(repo, "qa_obligations.repo")?;
        let pr_sql = u64_to_sql(pr, "qa_obligations.pr")?;
        let head_sha = canonical_sha(head_sha, "qa_obligations.head_sha")?;
        self.read(move |conn| {
            query_vec(
                conn,
                &format!(
                    "{QA_OBLIGATION_SELECT} \
                     WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3 \
                     ORDER BY review_id ASC"
                ),
                params![repo, pr_sql, head_sha],
                QaObligationRecord::from_row,
            )
        })
        .await
    }

    /// Atomically claims `(repo, pr, head_sha)` for a single-pass PR check inside a
    /// `BEGIN IMMEDIATE` transaction, preventing duplicate concurrent executions while allowing
    /// re-execution when `config_digest` or `name` changes.
    pub async fn claim_pr_check(
        &self,
        mut req: PrCheckClaimRequest,
    ) -> StoreResult<PrCheckClaimOutcome> {
        req.repo = canonical_repo(&req.repo, "pr_checks.repo")?;
        req.head_sha = canonical_sha(&req.head_sha, "pr_checks.head_sha")?;
        req.config_commit = canonical_sha(&req.config_commit, "pr_checks.config_commit")?;
        self.write_tx(move |tx| {
            let pr_sql = u64_to_sql(req.pr, "pr_checks.pr")?;
            let existing = query_opt(
                tx,
                &format!("{PR_CHECK_SELECT} WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3"),
                params![&req.repo, pr_sql, &req.head_sha],
                PrCheckRecord::from_row,
            )?;

            let next_attempt = match existing {
                Some(row) if row.state == PrCheckState::Running => {
                    return Ok(PrCheckClaimOutcome::AlreadyRunning(row));
                }
                Some(row)
                    if row.state == PrCheckState::Finished
                        && row.verified
                        && row.config_digest == req.config_digest
                        && row.name == req.name =>
                {
                    return Ok(PrCheckClaimOutcome::AlreadyVerified(row));
                }
                Some(row) => row.attempt.saturating_add(1),
                None => 1,
            };

            let record = PrCheckRecord {
                repo: req.repo,
                pr: req.pr,
                head_sha: req.head_sha,
                name: req.name,
                round: req.round,
                attempt: next_attempt,
                run_id: req.run_id,
                state: PrCheckState::Running,
                conclusion: None,
                verified: false,
                config_commit: req.config_commit,
                config_digest: req.config_digest,
                dep_manifest_hash: req.dep_manifest_hash,
                check_run_id: None,
                pub_status: PrCheckPubStatus::Pending,
                reasons_json: "[]".to_owned(),
                result_json: None,
                started_at: req.started_at,
                ended_at: None,
            };
            upsert_pr_check_tx(tx, &record)?;
            Ok(PrCheckClaimOutcome::Claimed(record))
        })
        .await
    }

    /// Fenced update for an owned `pr_checks` claim matching `(repo, pr, head_sha, run_id)`.
    ///
    /// Fails closed with [`StoreError::NotFound`] if the row no longer belongs to `record.run_id`
    /// (preventing a stale worker from overwriting a newer attempt's claim).
    pub async fn update_pr_check_for_run(&self, mut record: PrCheckRecord) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "pr_checks.repo")?;
        record.head_sha = canonical_sha(&record.head_sha, "pr_checks.head_sha")?;
        record.config_commit = canonical_sha(&record.config_commit, "pr_checks.config_commit")?;
        self.write_tx(move |tx| {
            let pr_sql = u64_to_sql(record.pr, "pr_checks.pr")?;
            let check_run_id = opt_u64_to_sql(record.check_run_id, "pr_checks.check_run_id")?;
            let updated = tx.execute(
                "UPDATE pr_checks SET
                     name=?5, round=?6, attempt=?7, state=?8, conclusion=?9, verified=?10,
                     config_commit=?11, config_digest=?12, dep_manifest_hash=?13,
                     check_run_id=?14, pub_status=?15, reasons_json=?16, result_json=?17,
                     started_at=?18, ended_at=?19
                 WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3 AND run_id = ?4",
                params![
                    &record.repo,
                    pr_sql,
                    &record.head_sha,
                    &record.run_id,
                    &record.name,
                    i64::from(record.round),
                    i64::from(record.attempt),
                    record.state.as_str(),
                    record.conclusion.map(PrCheckConclusion::as_str),
                    bool_to_sql(record.verified),
                    &record.config_commit,
                    &record.config_digest,
                    &record.dep_manifest_hash,
                    check_run_id,
                    record.pub_status.as_str(),
                    &record.reasons_json,
                    &record.result_json,
                    record.started_at,
                    record.ended_at,
                ],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    entity: "pr_check",
                    key: format!(
                        "{}#{}@{} (run_id={})",
                        record.repo, record.pr, record.head_sha, record.run_id
                    ),
                });
            }
            Ok(())
        })
        .await
    }

    /// Fetches a PR check record by `(repo, pr, head_sha)`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn get_pr_check(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
    ) -> StoreResult<Option<PrCheckRecord>> {
        let repo = canonical_repo(repo, "pr_checks.repo")?;
        let pr_sql = u64_to_sql(pr, "pr_checks.pr")?;
        let head_sha = canonical_sha(head_sha, "pr_checks.head_sha")?;
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{PR_CHECK_SELECT} WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3"),
                params![repo, pr_sql, head_sha],
                PrCheckRecord::from_row,
            )
        })
        .await
    }

    /// Inserts or updates a performance measurement decision (`measure_pr_decisions` table).
    pub async fn upsert_measure_decision(
        &self,
        mut record: MeasureDecisionRecord,
    ) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "measure_pr_decisions.repo")?;
        record.head_sha = canonical_sha(&record.head_sha, "measure_pr_decisions.head_sha")?;
        self.write_tx(move |tx| {
            let pr_sql = u64_to_sql(record.pr, "measure_pr_decisions.pr")?;
            let check_run_id =
                opt_u64_to_sql(record.check_run_id, "measure_pr_decisions.check_run_id")?;
            tx.execute(
                "INSERT INTO measure_pr_decisions (
                     repo, pr, head_sha, declaration_identity, verdict, decision_digest,
                     decision_json, check_run_id, external_id, conclusion, decided_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT(repo, pr, head_sha, declaration_identity) DO UPDATE SET
                     verdict=excluded.verdict, decision_digest=excluded.decision_digest,
                     decision_json=excluded.decision_json, check_run_id=excluded.check_run_id,
                     external_id=excluded.external_id, conclusion=excluded.conclusion,
                     decided_at=excluded.decided_at",
                params![
                    record.repo,
                    pr_sql,
                    record.head_sha,
                    record.declaration_identity,
                    record.verdict.as_str(),
                    record.decision_digest,
                    record.decision_json,
                    check_run_id,
                    record.external_id,
                    record.conclusion.map(MeasureConclusion::as_str),
                    record.decided_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches a measurement decision by `(repo, pr, head_sha, declaration_identity)`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn get_measure_decision(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        declaration_identity: &str,
    ) -> StoreResult<Option<MeasureDecisionRecord>> {
        let repo = canonical_repo(repo, "measure_pr_decisions.repo")?;
        let pr_sql = u64_to_sql(pr, "measure_pr_decisions.pr")?;
        let head_sha = canonical_sha(head_sha, "measure_pr_decisions.head_sha")?;
        let decl = declaration_identity.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!(
                    "{MEASURE_DECISION_SELECT} \
                     WHERE repo = ?1 AND pr = ?2 AND head_sha = ?3 AND declaration_identity = ?4"
                ),
                params![repo, pr_sql, head_sha, decl],
                MeasureDecisionRecord::from_row,
            )
        })
        .await
    }

    /// Inserts a new measurement ticket inside a `BEGIN IMMEDIATE` transaction.
    pub async fn create_measure_ticket(&self, mut record: MeasureTicketRecord) -> StoreResult<()> {
        record.repo = canonical_repo(&record.repo, "measure_tickets.repo")?;
        record.head_sha = canonical_sha(&record.head_sha, "measure_tickets.head_sha")?;
        if record.ticket_id.trim().is_empty() {
            return Err(StoreError::InvalidValue {
                field: "measure_tickets.ticket_id",
                detail: "ticket_id must not be empty".to_owned(),
            });
        }
        self.write_tx(move |tx| {
            let pr_sql = opt_u64_to_sql(record.pr, "measure_tickets.pr")?;
            let issue_sql = opt_u64_to_sql(record.issue, "measure_tickets.issue")?;
            tx.execute(
                "INSERT INTO measure_tickets (
                     ticket_id, repo, pr, issue, head_sha, status, claimed_by,
                     payload_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    record.ticket_id,
                    record.repo,
                    pr_sql,
                    issue_sql,
                    record.head_sha,
                    record.status.as_str(),
                    record.claimed_by,
                    record.payload_json,
                    record.created_at,
                    record.updated_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Fetches a measurement ticket by `ticket_id`.
    pub async fn get_measure_ticket(
        &self,
        ticket_id: &str,
    ) -> StoreResult<Option<MeasureTicketRecord>> {
        let ticket_id = ticket_id.to_owned();
        self.read(move |conn| {
            query_opt(
                conn,
                &format!("{MEASURE_TICKET_SELECT} WHERE ticket_id = ?1"),
                params![ticket_id],
                MeasureTicketRecord::from_row,
            )
        })
        .await
    }

    /// Lists measurement tickets for `repo`, optionally filtered by `status`,
    /// ordered by `created_at ASC, rowid ASC`.
    pub async fn list_measure_tickets(
        &self,
        repo: &str,
        status: Option<MeasureTicketStatus>,
    ) -> StoreResult<Vec<MeasureTicketRecord>> {
        let repo = canonical_repo(repo, "measure_tickets.repo")?;
        self.read(move |conn| match status {
            Some(st) => query_vec(
                conn,
                &format!(
                    "{MEASURE_TICKET_SELECT} \
                     WHERE repo = ?1 AND status = ?2 \
                     ORDER BY created_at ASC, rowid ASC"
                ),
                params![repo, st.as_str()],
                MeasureTicketRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{MEASURE_TICKET_SELECT} \
                     WHERE repo = ?1 \
                     ORDER BY created_at ASC, rowid ASC"
                ),
                params![repo],
                MeasureTicketRecord::from_row,
            ),
        })
        .await
    }

    /// Atomically claims an `issued` measurement ticket inside a `BEGIN IMMEDIATE` transaction
    /// with expiry verification, guaranteeing at most one winner across concurrent callers.
    /// The callback reloads the ticket and the repository's tickets before any state changes.
    pub async fn claim_measure_ticket_atomic<F>(
        &self,
        request: MeasureTicketClaimRequest<'_>,
        build_claimed_payload: F,
    ) -> StoreResult<MeasureTicketClaimOutcome>
    where
        F: FnOnce(&str, &[MeasureTicketRecord]) -> StoreResult<MeasureTicketClaimPayload>
            + Send
            + 'static,
    {
        let MeasureTicketClaimRequest {
            repo,
            ticket_id,
            claimer,
            now_unix,
            now_rfc3339,
        } = request;
        let repo = canonical_repo(repo, "measure_tickets.repo")?;
        let (ticket_id, claimer) = (ticket_id.to_owned(), claimer.trim().to_owned());
        if claimer.is_empty() {
            return Err(StoreError::InvalidValue {
                field: "measure_tickets.claimed_by",
                detail: "claimer must not be empty".to_owned(),
            });
        }
        let updated_at = now_rfc3339.to_owned();
        self.write_tx(move |tx| {
            let Some(mut row) = query_opt(
                tx,
                &format!("{MEASURE_TICKET_SELECT} WHERE ticket_id = ?1"),
                params![&ticket_id],
                MeasureTicketRecord::from_row,
            )?
            else {
                return Ok(MeasureTicketClaimOutcome::NotFound);
            };
            if !row.repo.eq_ignore_ascii_case(&repo) {
                return Ok(MeasureTicketClaimOutcome::WrongRepo);
            }
            if row.status == MeasureTicketStatus::Expired {
                return Ok(MeasureTicketClaimOutcome::Expired(row));
            }
            if row.status != MeasureTicketStatus::Issued {
                return Ok(MeasureTicketClaimOutcome::AlreadyClaimed(row));
            }
            let expires = serde_json::from_str::<serde_json::Value>(&row.payload_json)
                .ok()
                .and_then(|v| {
                    v.get("expires_at")?
                        .as_str()
                        .and_then(parse_rfc3339_to_unix)
                });
            if expires.is_none_or(|expires| expires <= now_unix) {
                return Ok(MeasureTicketClaimOutcome::Expired(row));
            }
            let repo_tickets = query_vec(
                tx,
                &format!(
                    "{MEASURE_TICKET_SELECT} WHERE repo = ?1 ORDER BY created_at ASC, rowid ASC"
                ),
                params![&repo],
                MeasureTicketRecord::from_row,
            )?;
            let next_payload = match build_claimed_payload(&row.payload_json, &repo_tickets)? {
                Ok(payload) => payload,
                Err(reason) => {
                    return Ok(MeasureTicketClaimOutcome::Refused {
                        record: row,
                        reason,
                    });
                }
            };
            let changed = tx.execute(
                "UPDATE measure_tickets
                 SET status = 'claimed', claimed_by = ?2, payload_json = ?3, updated_at = ?4
                 WHERE ticket_id = ?1 AND status = 'issued'",
                params![&ticket_id, &claimer, &next_payload, &updated_at],
            )?;
            if changed == 0 {
                return Ok(MeasureTicketClaimOutcome::AlreadyClaimed(row));
            }
            row.status = MeasureTicketStatus::Claimed;
            row.claimed_by = Some(claimer);
            row.payload_json = next_payload;
            row.updated_at = updated_at;
            Ok(MeasureTicketClaimOutcome::Claimed(row))
        })
        .await
    }

    /// Atomically transitions a measurement ticket's status and payload inside a `BEGIN IMMEDIATE`
    /// transaction, verifying the current status is in `expected_statuses`.
    pub async fn update_measure_ticket_atomic(
        &self,
        request: MeasureTicketUpdateRequest<'_>,
    ) -> StoreResult<MeasureTicketUpdateOutcome> {
        let MeasureTicketUpdateRequest {
            repo,
            ticket_id,
            expected_statuses,
            next_status,
            next_payload_json,
            updated_at,
        } = request;
        let repo = canonical_repo(repo, "measure_tickets.repo")?;
        let ticket_id = ticket_id.to_owned();
        let expected: Vec<MeasureTicketStatus> = expected_statuses.to_vec();
        self.write_tx(move |tx| {
            let Some(mut row) = query_opt(
                tx,
                &format!("{MEASURE_TICKET_SELECT} WHERE ticket_id = ?1"),
                params![&ticket_id],
                MeasureTicketRecord::from_row,
            )?
            else {
                return Ok(MeasureTicketUpdateOutcome::NotFound);
            };
            if !row.repo.eq_ignore_ascii_case(&repo) {
                return Ok(MeasureTicketUpdateOutcome::WrongRepo);
            }
            if !expected.contains(&row.status) {
                return Ok(MeasureTicketUpdateOutcome::StatusConflict { current: row });
            }
            tx.execute(
                "UPDATE measure_tickets
                 SET status = ?2, payload_json = ?3, updated_at = ?4
                 WHERE ticket_id = ?1",
                params![
                    &ticket_id,
                    next_status.as_str(),
                    &next_payload_json,
                    &updated_at,
                ],
            )?;
            row.status = next_status;
            row.payload_json = next_payload_json;
            row.updated_at = updated_at;
            Ok(MeasureTicketUpdateOutcome::Updated(row))
        })
        .await
    }
}
