//! Metadata-only telemetry records that may leave the host.
//!
//! Every value is a number, a validated identifier or a member of a closed set. Stored text that is
//! none of these is replaced by a fixed word or `null`, and never copied.

use std::str::FromStr;

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::capability::LaneAccount;
use crate::ids::{RepoSlug, sha256_hex, validate_commit_sha};
use crate::models::HarnessKind;
use crate::observability::{
    AssessmentStatus, AssessmentSummary, AssessmentTargetKind, CaptureStatus,
    ClosureFollowupSummary, ClosureReviewSummary, CorrelationSource, DispositionCounts,
    GenerationExitCode, GenerationOutcome, GenerationRole, GenerationRoute, GenerationSummary,
    ParkDisposition, QaPhases, RefineAttemptSummary, RefineFailureCode, RefineOutcome,
    ReviewJobSummary, ReviewPhases, SeverityCounts, StreamMetrics, VerifierCounts,
};
use crate::types::LaneState;
use crate::wire_enum;

pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;

const PRIMARY_REVIEWER: &str = "primary";

const REPO_PSEUDONYM_HEX: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
enum ExportSkill {
    #[serde(rename = "pair:implement")]
    Implement,
    #[serde(rename = "pair:design")]
    Design,
    #[serde(rename = "custom")]
    Custom,
}

impl ExportSkill {
    fn of(skill: &str) -> Option<Self> {
        match skill {
            _ if skill.trim().is_empty() => None,
            "pair:implement" => Some(Self::Implement),
            "pair:design" => Some(Self::Design),
            _ => Some(Self::Custom),
        }
    }
}

wire_enum!(
    "snake_case",
    pub enum ExportHarness {
        Claude,
        Codex,
        Agy,
        Explicit,
        Unknown,
    }
);

impl From<HarnessKind> for ExportHarness {
    fn from(harness: HarnessKind) -> Self {
        match harness {
            HarnessKind::Claude => Self::Claude,
            HarnessKind::Codex => Self::Codex,
            HarnessKind::Agy => Self::Agy,
        }
    }
}

wire_enum!(
    "snake_case",
    pub enum ExportJobKind {
        Review,
        Discuss,
        Other,
    }
);

wire_enum!(
    "snake_case",
    pub enum ExportScope {
        Full,
        FollowUp,
        NewLoop,
        Rebase,
        CiFix,
        Discuss,
        Other,
    }
);

wire_enum!(
    "snake_case",
    pub enum ExportJobState {
        Queued,
        Running,
        Completed,
        Failed,
        Stale,
        Cancelled,
        Other,
    }
);

wire_enum!(
    "snake_case",
    pub enum ExportVerdict {
        Approve,
        RequestChanges,
        Comment,
        Other,
    }
);

wire_enum!(
    /// Error codes that the sidecars store. Any other code is `other`.
    "snake_case",
    pub enum ExportErrorCode {
        BackendError,
        BrokerError,
        Cancelled,
        CaptureFailed,
        ConcurrencyLimit,
        Conflict,
        DaemonRestarted,
        EvidenceError,
        Forbidden,
        GitError,
        GithubError,
        ImageError,
        IncompleteReview,
        InternalError,
        InvalidInput,
        InvalidJson,
        InvalidParams,
        IoError,
        NotFound,
        PayloadTooLarge,
        QaError,
        RateLimited,
        ScopeMismatch,
        ShuttingDown,
        StalePr,
        StoreError,
        Timeout,
        VisionFailed,
        WorkspaceError,
        Other,
    }
);

fn closed<T: FromStr>(raw: &str, other: T) -> T {
    raw.parse().unwrap_or(other)
}

/// Looks up `raw` in a fixed table and returns the table's own entry.
pub type Lookup = fn(raw: &str) -> Option<&'static str>;

/// The model, effort and provider names that may be exported.
#[derive(Debug, Clone, Copy)]
pub struct ExportCatalogue {
    pub model: Lookup,
    pub effort: Lookup,
    /// Whether a stored provider is a valid slug, which is then exported as is.
    pub provider: fn(raw: &str) -> bool,
}

impl ExportCatalogue {
    fn model(self, model: Option<&str>) -> Option<&'static str> {
        let model = model.filter(|model| !model.trim().is_empty())?;
        Some((self.model)(model).unwrap_or("custom"))
    }

    fn effort(self, effort: Option<&str>) -> Option<&'static str> {
        effort.and_then(self.effort)
    }

    fn provider(self, provider: Option<&str>) -> Option<String> {
        provider
            .filter(|provider| (self.provider)(provider))
            .map(str::to_owned)
    }
}

#[derive(Debug, Serialize)]
struct LanePhases {
    provision_ms: Option<u64>,
    spawn_ms: Option<u64>,
    first_observed_pr_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct LaneGenerationRecord {
    repo: String,
    issue: u64,
    pr: Option<u64>,
    attempt_id: Uuid,
    attempt_num: u32,
    generation: u32,
    role: Option<GenerationRole>,
    skill: Option<ExportSkill>,
    route: GenerationRoute,
    account: LaneAccount,
    provider: Option<String>,
    harness: ExportHarness,
    model: Option<&'static str>,
    effort: Option<&'static str>,
    started_at_ms: i64,
    ended_at_ms: Option<i64>,
    duration_ms: Option<u64>,
    phases_ms: LanePhases,
    current_lane_state: LaneState,
    outcome: Option<GenerationOutcome>,
    exit_code: Option<GenerationExitCode>,
    park_disposition: Option<ParkDisposition>,
    rounds_reported: Option<u64>,
    followups_count: Option<u64>,
    auto_compact_tokens: Option<u64>,
    #[serde(flatten)]
    metrics: StreamMetrics,
    capture_status: CaptureStatus,
    bytes_captured: Option<u64>,
    bytes_dropped: Option<u64>,
}

#[derive(Debug, Serialize)]
struct ReviewJobRecord {
    repo: String,
    pr: u64,
    head_sha: Option<String>,
    origin_issue: Option<u64>,
    origin_attempt_id: Option<Uuid>,
    corr_issue: Option<u64>,
    corr_attempt_id: Option<Uuid>,
    corr_source: Option<CorrelationSource>,
    loop_id: Option<Uuid>,
    job_id: Uuid,
    reviewer_id: String,
    job_kind: ExportJobKind,
    scope: ExportScope,
    round: u32,
    state: ExportJobState,
    verdict: Option<ExportVerdict>,
    harness: Option<ExportHarness>,
    model: Option<&'static str>,
    effort: Option<&'static str>,
    admitted_at_ms: Option<i64>,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
    duration_ms: Option<u64>,
    phases_ms: Option<ReviewPhases>,
    findings_by_severity: Option<SeverityCounts>,
    resolutions_by_disposition: Option<DispositionCounts>,
    verifier_decisions: Option<VerifierCounts>,
    discussion_exchanges: u64,
    error_code: Option<ExportErrorCode>,
    capture_status: CaptureStatus,
    transcript_bytes: Option<u64>,
    bytes_dropped: Option<u64>,
}

#[derive(Debug, Serialize)]
struct QaAssessmentRecord {
    repo: String,
    pr: Option<u64>,
    head_sha: Option<String>,
    corr_issue: Option<u64>,
    corr_attempt_id: Option<Uuid>,
    corr_source: Option<CorrelationSource>,
    assessment_id: Uuid,
    target_kind: AssessmentTargetKind,
    status: AssessmentStatus,
    screens_total: u64,
    screens_passed: u64,
    screens_failed: u64,
    vision_invoked: u64,
    harness: Option<ExportHarness>,
    model: Option<&'static str>,
    effort: Option<&'static str>,
    started_at_ms: i64,
    ended_at_ms: Option<i64>,
    duration_ms: Option<u64>,
    phases_ms: Option<QaPhases>,
    error_code: Option<ExportErrorCode>,
    capture_status: CaptureStatus,
    transcript_bytes: Option<u64>,
    bytes_dropped: Option<u64>,
}

#[derive(Debug, Serialize)]
struct RefineStages {
    preview_ms: u64,
    apply_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct RefineAttemptRecord {
    repo: String,
    issue: u64,
    attempt_id: Uuid,
    dry_run: bool,
    outcome: RefineOutcome,
    failure_code: Option<RefineFailureCode>,
    started_at_ms: i64,
    ended_at_ms: i64,
    duration_ms: u64,
    phases_ms: RefineStages,
    gap_count: u64,
    warning_count: u64,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Body {
    LaneGeneration(Box<LaneGenerationRecord>),
    ReviewJob(Box<ReviewJobRecord>),
    QaAssessment(Box<QaAssessmentRecord>),
    RefineAttempt(Box<RefineAttemptRecord>),
    ClosureReview(Box<ClosureReviewSummary>),
    ClosureFollowup(Box<ClosureFollowupSummary>),
}

/// One exported line. Only [`TelemetryExporter`] makes one, so it holds no stored free text.
#[derive(Debug, Serialize)]
pub struct TelemetryExportRecord {
    schema_version: u32,
    #[serde(flatten)]
    body: Body,
}

impl From<Body> for TelemetryExportRecord {
    fn from(body: Body) -> Self {
        Self {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            body,
        }
    }
}

/// Turns stored rows into records.
#[derive(Debug)]
pub struct TelemetryExporter {
    catalogue: ExportCatalogue,
    scrub_repo_names: bool,
}

impl TelemetryExporter {
    pub fn new(catalogue: ExportCatalogue, scrub_repo_names: bool) -> Self {
        Self {
            catalogue,
            scrub_repo_names,
        }
    }

    fn repo(&self, repo: &str) -> Option<String> {
        let name = RepoSlug::parse(repo).ok()?.canonical_key();
        Some(if self.scrub_repo_names {
            let digest = sha256_hex(name.as_bytes());
            format!("repo-{}", &digest[..REPO_PSEUDONYM_HEX])
        } else {
            name
        })
    }

    /// Returns `None` if the row's repository or ID is not valid.
    pub fn lane_generation(&self, row: &GenerationSummary) -> Option<TelemetryExportRecord> {
        let model = self.catalogue.model(row.model.as_deref());
        let harness = match (row.harness, model) {
            (Some(harness), _) => harness.into(),
            (None, None) => ExportHarness::Explicit,
            (None, Some(_)) => ExportHarness::Unknown,
        };
        let record = LaneGenerationRecord {
            repo: self.repo(&row.repo)?,
            issue: row.issue,
            pr: row.pr,
            attempt_id: uuid(&row.attempt_id)?,
            attempt_num: row.attempt_num,
            generation: row.generation,
            role: row.role,
            skill: row.skill.as_deref().and_then(ExportSkill::of),
            route: row.route,
            account: row.account,
            provider: self
                .catalogue
                .provider(row.provider.as_deref())
                .filter(|_| row.account == LaneAccount::Routed),
            harness,
            model,
            effort: self.catalogue.effort(row.effort.as_deref()),
            started_at_ms: row.started_at_ms,
            ended_at_ms: row.ended_at_ms,
            duration_ms: row.duration_ms,
            phases_ms: LanePhases {
                provision_ms: row.provision_ms,
                spawn_ms: row.spawn_ms,
                first_observed_pr_ms: row.first_observed_pr_ms,
            },
            current_lane_state: row.current_lane_state,
            outcome: row.outcome,
            exit_code: row.exit_code,
            park_disposition: row.park_disposition,
            rounds_reported: row.rounds_reported,
            followups_count: row.followups_count,
            auto_compact_tokens: row.auto_compact_tokens,
            metrics: row.metrics,
            capture_status: row.capture_status,
            bytes_captured: row.bytes_captured,
            bytes_dropped: row.bytes_dropped,
        };
        Some(Body::LaneGeneration(Box::new(record)).into())
    }

    /// Returns `None` if the row's repository or ID is not valid.
    pub fn review_job(&self, row: &ReviewJobSummary) -> Option<TelemetryExportRecord> {
        let record = ReviewJobRecord {
            repo: self.repo(&row.repo)?,
            pr: row.pr,
            head_sha: validate_commit_sha(&row.head_sha),
            origin_issue: row.origin_issue,
            origin_attempt_id: row.origin_attempt_id.as_deref().and_then(uuid),
            corr_issue: row.corr_issue,
            corr_attempt_id: row.corr_attempt_id.as_deref().and_then(uuid),
            corr_source: row.corr_source,
            loop_id: uuid(&row.loop_id),
            job_id: uuid(&row.job_id)?,
            reviewer_id: reviewer_alias(&row.reviewer_id),
            job_kind: closed(&row.kind, ExportJobKind::Other),
            scope: closed(&row.scope, ExportScope::Other),
            round: row.round,
            state: closed(&row.state, ExportJobState::Other),
            verdict: row
                .verdict
                .as_deref()
                .map(|verdict| closed(verdict, ExportVerdict::Other)),
            harness: row.harness.map(Into::into),
            model: self.catalogue.model(row.model.as_deref()),
            effort: self.catalogue.effort(row.effort.as_deref()),
            admitted_at_ms: row.admitted_at_ms,
            started_at_ms: row.started_at_ms,
            ended_at_ms: row.completed_at_ms,
            duration_ms: row.duration_ms,
            phases_ms: row.phases_ms,
            findings_by_severity: row.findings_by_severity,
            resolutions_by_disposition: row.resolutions_by_disposition,
            verifier_decisions: row.verifier_decisions,
            discussion_exchanges: row.discussion_exchanges,
            error_code: row.error_code.as_deref().map(error_code),
            capture_status: row.capture_status,
            transcript_bytes: row.transcript_bytes,
            bytes_dropped: row.bytes_dropped,
        };
        Some(Body::ReviewJob(Box::new(record)).into())
    }

    /// Returns `None` if the row's repository or ID is not valid.
    pub fn qa_assessment(&self, row: &AssessmentSummary) -> Option<TelemetryExportRecord> {
        let record = QaAssessmentRecord {
            repo: self.repo(&row.repo)?,
            pr: row.pr,
            head_sha: validate_commit_sha(&row.head_sha),
            corr_issue: row.corr_issue,
            corr_attempt_id: row.corr_attempt_id.as_deref().and_then(uuid),
            corr_source: row.corr_source,
            assessment_id: uuid(&row.assessment_id)?,
            target_kind: row.target_kind,
            status: row.status,
            screens_total: row.screens_total,
            screens_passed: row.screens_passed,
            screens_failed: row.screens_failed,
            vision_invoked: row.vision_invoked,
            harness: row.harness.map(Into::into),
            model: self.catalogue.model(row.model.as_deref()),
            effort: self.catalogue.effort(row.effort.as_deref()),
            started_at_ms: row.started_at_ms,
            ended_at_ms: row.ended_at_ms,
            duration_ms: row.duration_ms,
            phases_ms: row.phases_ms,
            error_code: row.error_code.as_deref().map(error_code),
            capture_status: row.capture_status,
            transcript_bytes: row.transcript_bytes,
            bytes_dropped: row.bytes_dropped,
        };
        Some(Body::QaAssessment(Box::new(record)).into())
    }

    /// Returns `None` if the row's repository or ID is not valid.
    pub fn refine_attempt(&self, row: &RefineAttemptSummary) -> Option<TelemetryExportRecord> {
        let record = RefineAttemptRecord {
            repo: self.repo(&row.repo)?,
            issue: row.issue,
            attempt_id: uuid(&row.attempt_id)?,
            dry_run: row.dry_run,
            outcome: row.outcome,
            failure_code: row.failure_code,
            started_at_ms: row.started_at_ms,
            ended_at_ms: row.finished_at_ms,
            duration_ms: row.total_ms,
            phases_ms: RefineStages {
                preview_ms: row.preview_ms,
                apply_ms: row.apply_ms,
            },
            gap_count: row.gap_count,
            warning_count: row.warning_count,
        };
        Some(Body::RefineAttempt(Box::new(record)).into())
    }

    /// Returns `None` if the row's repository or ID is not valid.
    pub fn closure_review(&self, row: &ClosureReviewSummary) -> Option<TelemetryExportRecord> {
        let record = ClosureReviewSummary {
            repo: self.repo(&row.repo)?,
            review_id: uuid(&row.review_id)?.to_string(),
            ..row.clone()
        };
        Some(Body::ClosureReview(Box::new(record)).into())
    }

    /// Returns `None` if the row's repository is not valid.
    pub fn closure_followup(&self, row: &ClosureFollowupSummary) -> Option<TelemetryExportRecord> {
        let record = ClosureFollowupSummary {
            repo: self.repo(&row.repo)?,
            ..row.clone()
        };
        Some(Body::ClosureFollowup(Box::new(record)).into())
    }
}

/// Numbers a secondary reviewer by the first 60 bits of the digest of its ID.
fn reviewer_alias(id: &str) -> String {
    if id == PRIMARY_REVIEWER {
        return PRIMARY_REVIEWER.to_owned();
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    format!("secondary-{}", (u64::from_be_bytes(first) >> 4) + 1)
}

fn uuid(id: &str) -> Option<Uuid> {
    Uuid::try_parse(id)
        .ok()
        .filter(|uuid| uuid.to_string() == id)
}

fn error_code(code: &str) -> ExportErrorCode {
    closed(code, ExportErrorCode::Other)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::{Value, json};

    use super::*;

    const ID: &str = "6fa459ea-ee8a-4ca4-894e-db77e160355e";

    fn exporter() -> TelemetryExporter {
        let catalogue = ExportCatalogue {
            model: |id| (id == "opus").then_some("opus"),
            effort: |_| None,
            provider: |id| id == "opencode",
        };
        TelemetryExporter::new(catalogue, false)
    }

    fn job(changes: Value) -> ReviewJobSummary {
        let mut row = json!({
            "job_id": ID, "loop_id": ID, "repo": "acme/app", "pr": 9, "head_sha": "",
            "reviewer_id": "primary", "kind": "review", "scope": "full", "round": 1,
            "state": "completed", "order_ts_ms": 1, "discussion_exchanges": 0,
            "capture_status": "complete",
        });
        let changes = changes.as_object().unwrap().clone();
        row.as_object_mut().unwrap().extend(changes);
        serde_json::from_value(row).unwrap()
    }

    fn exported(exporter: &TelemetryExporter, changes: Value) -> Option<Value> {
        let record = exporter.review_job(&job(changes))?;
        Some(serde_json::to_value(record).unwrap())
    }

    #[test]
    fn every_secondary_reviewer_has_its_own_number() {
        let exporter = exporter();
        let alias = |id: &str| {
            let record = exported(&exporter, json!({"reviewer_id": id})).unwrap();
            record["reviewer_id"].as_str().unwrap().to_owned()
        };
        for (id, expected) in [
            ("primary", "primary"),
            ("deep", "secondary-524125930856471380"),
            ("fast", "secondary-78210693152372842"),
            ("Primary", "secondary-1080319412043033076"),
            ("", "secondary-1025426827051516354"),
        ] {
            assert_eq!(alias(id), expected, "{id}");
        }
        let mut seen = HashSet::new();
        for id in (0..3_000).map(|n| format!("r{n}")) {
            let shown = alias(&id);
            let number = shown.strip_prefix("secondary-").unwrap();
            assert!(number.parse::<u64>().unwrap() > 0, "{shown}");
            assert!(seen.insert(shown), "{id}");
        }
        assert_eq!(alias("deep"), "secondary-524125930856471380");
    }

    #[test]
    fn only_canonical_ids_are_exported() {
        let exporter = exporter();
        for id in [ID.to_uppercase(), ID.replace('-', ""), format!("{{{ID}}}")] {
            assert!(exported(&exporter, json!({"job_id": id})).is_none());
            let changes = json!({"loop_id": id, "origin_attempt_id": id, "corr_attempt_id": id});
            let record = exported(&exporter, changes).unwrap();
            let linked = ["loop_id", "origin_attempt_id", "corr_attempt_id"];
            assert_eq!(linked.map(|name| &record[name]), [&Value::Null; 3], "{id}");
        }
    }

    #[test]
    fn a_generation_exports_only_a_valid_provider() {
        for (account, provider, expected) in [
            ("routed", json!("opencode"), json!("opencode")),
            ("routed", json!("../secret"), json!(null)),
            ("routed", json!(null), json!(null)),
            ("primary", json!("opencode"), json!(null)),
        ] {
            let row = serde_json::from_value(json!({
                "attempt_id": ID, "generation": 1, "repo": "acme/app", "issue": 7,
                "attempt_num": 1, "current_lane_state": "exited", "route": account,
                "account": account, "provider": provider, "started_at_ms": 1,
                "capture_status": "complete",
            }))
            .unwrap();
            let record = exporter().lane_generation(&row).unwrap();
            let record = serde_json::to_value(record).unwrap();
            assert_eq!(
                record.get("provider"),
                Some(&expected),
                "{account} {provider}"
            );
        }
    }

    #[test]
    fn a_blank_model_is_unknown() {
        let exporter = exporter();
        for (model, expected) in [
            (json!(null), json!(null)),
            (json!(""), json!(null)),
            (json!(" \t"), json!(null)),
            (json!("opus"), json!("opus")),
            (json!("mine"), json!("custom")),
        ] {
            let record = exported(&exporter, json!({"model": model})).unwrap();
            assert_eq!(record["model"], expected, "{model}");
        }
    }
}
