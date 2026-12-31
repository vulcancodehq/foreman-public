//! Strict JSON-RPC parameter/response schemas and input validation for `reviewer.sock`.

pub use foreman_ipc::CancelTarget;

use std::collections::HashSet;

use foreman_contract::evidence::{EvidenceRepeat, ScreensRequirement};
use foreman_git::{RepoSlug, validate_commit_sha, validate_git_ref};
pub use foreman_protocol::{
    CancelParams, ERR_BROKER_ERROR, ERR_CAPABILITY_REVOKED, ERR_CONCURRENCY_LIMIT, ERR_FORBIDDEN,
    ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_JOB_CONFLICT, ERR_NOT_FOUND,
    ERR_SHUTTING_DOWN, ERR_UNAUTHORIZED_CAPABILITY, ERR_UNKNOWN_OP, EmptyParams as PingParams,
    JobIdParams,
};
use foreman_protocol::{
    FailedCheckError, RpcError, is_sha256_hex, parse_strict_params as proto_parse_strict_params,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::comparison::{PerformanceGateOutcome, PerformanceIssueDeclaration};
use crate::decision::LoopDecision;
use crate::split::ModeSelection;
use crate::store::{
    FindingDisposition, FindingResolution, JobKind, JobState, PerformanceRecord, ReviewFinding,
    ReviewScope, ReviewVerdict, VerifiedCandidate,
};

pub const ERR_FORBIDDEN_OVERRIDE: &str = "forbidden_override";
pub const ERR_ROLES_FILE: &str = "roles_file";
pub const ERR_STALE_PR: &str = "stale_pr";
pub const ERR_SCOPE_MISMATCH: &str = "scope_mismatch";
pub const ERR_WORKSPACE_ERROR: &str = "workspace_error";
pub const ERR_BACKEND_ERROR: &str = "backend_error";
pub const ERR_INCOMPLETE_REVIEW: &str = "incomplete_review";
pub const ERR_TIMEOUT: &str = "timeout";
pub const ERR_CANCELLED: &str = "cancelled";

pub const MAX_INLINE_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15 * 60 * 1000;
pub const MAX_MERGE_PLAN_ISSUES: usize = 64;
pub const MAX_MERGE_PLAN_SCENARIOS: usize = 200;

const FORBIDDEN_OVERRIDE_KEYS: &[&str] = &[
    "reviewer_model",
    "reviewer_effort",
    "model",
    "effort",
    "post_as",
    "app_id",
    "private_key_path",
    "performance_app_id",
];

const FORBIDDEN_PATH_KEYS: &[&str] = &[
    "prompt_path",
    "diff_path",
    "context_path",
    "file_path",
    "notes_path",
    "message_path",
    "response_path",
    "checkout_path",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::VariantArray)]
#[strum(prefix = "reviewer.", serialize_all = "snake_case")]
pub enum ReviewerOp {
    Ping,
    Restart,
    Review,
    Discuss,
    Respond,
    Status,
    Result,
    Wait,
    Cancel,
    MergePlan,
    ListJobs,
    Transcript,
}

impl ReviewerOp {
    pub fn parse(op: &str) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|v| v.as_str() == op)
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Whether a lane has to authorize the operation with a `capability` parameter.
    pub const fn accepts_capability(self) -> bool {
        !matches!(self, Self::Ping | Self::Restart) && !self.is_founder_read()
    }

    /// Whether only the founder may call the operation, because it reads the jobs of every lane.
    pub const fn is_founder_read(self) -> bool {
        matches!(self, Self::ListJobs | Self::Transcript)
    }
}

const fn default_review_scope() -> ReviewScope {
    ReviewScope::Full
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub reviewer_id: Option<String>,
    #[serde(default = "default_review_scope")]
    pub scope: ReviewScope,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    #[serde(default)]
    pub loop_id: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub failed_check: Option<String>,
    #[serde(default)]
    pub context_text: Option<String>,
    /// The lane that the review is about. Only the founder may name it.
    #[serde(default)]
    pub corr_issue: Option<u64>,
    #[serde(default)]
    pub corr_attempt_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscussParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub reviewer_id: Option<String>,
    pub loop_id: String,
    pub round: u32,
    pub finding_id: String,
    pub message: String,
    #[serde(default)]
    pub context_text: Option<String>,
    /// The lane that the discussion is about. Only the founder may name it.
    #[serde(default)]
    pub corr_issue: Option<u64>,
    #[serde(default)]
    pub corr_attempt_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RespondParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub reviewer_id: Option<String>,
    pub loop_id: String,
    pub round: u32,
    pub finding_id: String,
    pub response: String,
    #[serde(default)]
    pub disposition: Option<FindingDisposition>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitParams {
    pub job_id: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

pub struct ParsedCancel {
    pub target: CancelTarget,
    pub reason: Option<String>,
    pub reviewer_id: Option<String>,
}

pub fn parse_cancel_params(mut params: Value) -> Result<ParsedCancel, RpcError> {
    let reviewer_id: Option<String> = params
        .as_object_mut()
        .and_then(|params| params.remove("reviewer_id"))
        .map_or(Ok(None), |value| parse_strict_params(value, "reviewer_id"))?;
    validate_reviewer_id(reviewer_id.as_deref())?;
    let p: CancelParams = parse_strict_params(params, "cancel")?;
    if let Some(ref reason) = p.reason {
        validate_inline_text("reason", reason)?;
    }
    let target = match (p.job_id, p.repo, p.pr) {
        (Some(job_id), None, None) if reviewer_id.is_none() => {
            validate_id("job_id", &job_id)?;
            CancelTarget::JobId(job_id)
        }
        (None, Some(repo), Some(pr)) => {
            let slug = parse_repo(&repo)?;
            if pr == 0 {
                return Err(RpcError::new(ERR_INVALID_PARAMS, "`pr` must be > 0"));
            }
            CancelTarget::RepoPr {
                repo: slug.canonical().as_str().to_owned(),
                pr_number: pr,
            }
        }
        _ => {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "cancel requires either `job_id` alone or both `repo` and `pr` with an optional `reviewer_id`",
            ));
        }
    };
    Ok(ParsedCancel {
        target,
        reason: p.reason,
        reviewer_id,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergePlanParams {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub default_branch: String,
    /// The caller's expectation. The performance gate judges only the identity of the trusted file.
    #[serde(default)]
    pub declaration_identity: Option<String>,
    #[serde(default)]
    pub issues: Vec<PerformanceIssueDeclaration>,
    #[serde(default)]
    pub evidence_repeat: Option<EvidenceRepeat>,
    #[serde(default)]
    pub red_commit_required: bool,
    #[serde(default)]
    pub screens: ScreensRequirement,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobHeader {
    pub job_id: String,
    pub loop_id: String,
    pub repo: String,
    pub pr: u64,
    #[serde(default = "crate::model::primary_reviewer_id")]
    pub reviewer_id: String,
    pub kind: JobKind,
    pub scope: ReviewScope,
    pub round: u32,
    pub state: JobState,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub merge_base_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatusResponse {
    #[serde(flatten)]
    pub header: JobHeader,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_run_id: Option<u64>,
}

/// A decision of `resolutions` that the daemon could not post on the PR yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingReplyResponse {
    pub finding: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResultResponse {
    #[serde(flatten)]
    pub header: JobHeader,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ReviewVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub findings: Vec<ReviewFinding>,
    /// The reviewer's decisions on earlier findings, or on the finding a discussion was about.
    pub resolutions: Vec<FindingResolution>,
    /// What to do next, as decided when the job finished. Absent from a failed job.
    #[serde(rename = "loop", skip_serializing_if = "Option::is_none")]
    pub decision: Option<LoopDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_replies: Vec<PendingReplyResponse>,
    /// How a review of the whole PR ran, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<ModeSelection>,
    /// The verifier's decision on each candidate finding of a split review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<VerifiedCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performance: Option<PerformanceRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_run_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergePlanResponse {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub arm: bool,
    pub reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_verdict: Option<ReviewVerdict>,
    pub performance: PerformanceGateOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<ReviewPanelSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewPanelSummary {
    pub tracks: Vec<ReviewTrackSummary>,
    pub approvals: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewTrackSummary {
    pub reviewer_id: String,
    pub verdict: Option<ReviewVerdict>,
}

pub fn parse_strict_params<T: serde::de::DeserializeOwned>(
    params: Value,
    label: &str,
) -> Result<T, RpcError> {
    if let Some(obj) = params.as_object() {
        for &key in FORBIDDEN_OVERRIDE_KEYS {
            if obj.contains_key(key) {
                return Err(RpcError::new(
                    ERR_FORBIDDEN_OVERRIDE,
                    format!("caller-supplied policy override field `{key}` is forbidden"),
                ));
            }
        }
        for &key in FORBIDDEN_PATH_KEYS {
            if obj.contains_key(key) {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("raw file path field `{key}` is forbidden; pass bounded inline text"),
                ));
            }
        }
    }
    proto_parse_strict_params(params, label)
}

/// Validates `reviewer.ping` params: accepts `Null` or `{}` only, rejecting unknown/override keys.
pub fn parse_ping_params(params: Value) -> Result<(), RpcError> {
    if params.is_null() {
        return Ok(());
    }
    let _: PingParams = parse_strict_params(params, "ping")?;
    Ok(())
}

pub fn parse_review_params(params: Value) -> Result<(ReviewParams, RepoSlug), RpcError> {
    let mut p: ReviewParams = parse_strict_params(params, "review")?;
    let slug = parse_repo(&p.repo)?;
    validate_reviewer_id(p.reviewer_id.as_deref())?;
    if p.pr == 0 || p.scope == ReviewScope::Discuss {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "invalid `pr` or `scope` for reviewer.review",
        ));
    }
    p.head_sha = parse_sha("head_sha", &p.head_sha)?;
    p.base_sha = parse_sha("base_sha", &p.base_sha)?;
    parse_ref("base_ref_name", &p.base_ref_name)?;
    if let Some(ref lid) = p.loop_id {
        validate_id("loop_id", lid)?;
        if p.scope == ReviewScope::NewLoop {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "a `new_loop` review starts a loop of its own, so it takes no `loop_id`",
            ));
        }
    }
    if let Some(ref n) = p.notes {
        validate_inline_text("notes", n)?;
    }
    if let Some(ref c) = p.context_text {
        validate_inline_text("context_text", c)?;
    }
    if let Some(ref fc) = p.failed_check {
        validate_failed_check(fc)?;
    }
    let has_log = p
        .context_text
        .as_ref()
        .is_some_and(|log| !log.trim().is_empty());
    if p.scope == ReviewScope::CiFix && (p.failed_check.is_none() || !has_log) {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "a `ci_fix` review needs `failed_check` and the failure's log in `context_text`",
        ));
    }
    validate_corr_issue(p.corr_issue)?;
    p.repo = slug.canonical().as_str().to_owned();
    Ok((p, slug))
}

fn validate_corr_issue(issue: Option<u64>) -> Result<(), RpcError> {
    if issue == Some(0) {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "`corr_issue` must be > 0",
        ));
    }
    Ok(())
}

pub fn parse_discuss_params(params: Value) -> Result<(DiscussParams, RepoSlug), RpcError> {
    let mut p: DiscussParams = parse_strict_params(params, "discuss")?;
    let slug = parse_repo(&p.repo)?;
    validate_reviewer_id(p.reviewer_id.as_deref())?;
    if p.pr == 0 || p.round == 0 || p.message.trim().is_empty() {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "`pr`, `round`, and non-empty `message` are required",
        ));
    }
    validate_id("loop_id", &p.loop_id)?;
    validate_id("finding_id", &p.finding_id)?;
    validate_inline_text("message", &p.message)?;
    if let Some(ref ctx) = p.context_text {
        validate_inline_text("context_text", ctx)?;
    }
    validate_corr_issue(p.corr_issue)?;
    p.repo = slug.canonical().as_str().to_owned();
    Ok((p, slug))
}

pub fn parse_respond_params(params: Value) -> Result<(RespondParams, RepoSlug), RpcError> {
    let mut p: RespondParams = parse_strict_params(params, "respond")?;
    let slug = parse_repo(&p.repo)?;
    validate_reviewer_id(p.reviewer_id.as_deref())?;
    if p.pr == 0 || p.round == 0 || p.response.trim().is_empty() {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "`pr`, `round`, and non-empty `response` are required",
        ));
    }
    validate_id("loop_id", &p.loop_id)?;
    validate_id("finding_id", &p.finding_id)?;
    validate_inline_text("response", &p.response)?;
    p.repo = slug.canonical().as_str().to_owned();
    Ok((p, slug))
}

pub fn parse_wait_params(params: Value) -> Result<(String, u64), RpcError> {
    let p: WaitParams = parse_strict_params(params, "wait")?;
    validate_id("job_id", &p.job_id)?;
    let timeout_ms = match p.timeout_ms {
        None => DEFAULT_WAIT_TIMEOUT_MS,
        Some(ms) if (1..=MAX_WAIT_TIMEOUT_MS).contains(&ms) => ms,
        Some(_) => {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("`timeout_ms` must be in 1..={MAX_WAIT_TIMEOUT_MS}"),
            ));
        }
    };
    Ok((p.job_id, timeout_ms))
}

pub fn parse_merge_plan_params(params: Value) -> Result<(MergePlanParams, RepoSlug), RpcError> {
    let mut p: MergePlanParams = parse_strict_params(params, "merge_plan")?;
    let slug = parse_repo(&p.repo)?;
    if p.pr == 0 {
        return Err(RpcError::new(ERR_INVALID_PARAMS, "`pr` must be > 0"));
    }
    p.head_sha = parse_sha("head_sha", &p.head_sha)?;
    p.base_sha = parse_sha("base_sha", &p.base_sha)?;
    parse_ref("base_ref_name", &p.base_ref_name)?;
    parse_ref("default_branch", &p.default_branch)?;
    if p.declaration_identity
        .as_deref()
        .is_some_and(|identity| !is_sha256_hex(identity))
    {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "`declaration_identity` must be 64-char lowercase hex SHA-256",
        ));
    }
    if p.issues.len() > MAX_MERGE_PLAN_ISSUES {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            format!("`issues` exceeds maximum length ({MAX_MERGE_PLAN_ISSUES})"),
        ));
    }
    let mut seen = HashSet::with_capacity(p.issues.len());
    for issue in &p.issues {
        if issue.number == 0 || !seen.insert(issue.number) {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "`issues` entries must have positive unique `number` values",
            ));
        }
        if let Some(ref digest) = issue.block_digest
            && !is_sha256_hex(digest)
        {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "`block_digest` must be 64-char lowercase hex SHA-256",
            ));
        }
    }
    if let ScreensRequirement::RegressionOnly(ref paths) = p.screens
        && (!(1..=MAX_MERGE_PLAN_SCENARIOS).contains(&paths.len())
            || paths
                .iter()
                .any(|path| path.is_empty() || path.contains(char::is_whitespace)))
    {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            format!(
                "regression-only `screens` must list 1 to {MAX_MERGE_PLAN_SCENARIOS} scenario paths without whitespace"
            ),
        ));
    }
    p.repo = slug.canonical().as_str().to_owned();
    Ok((p, slug))
}

fn validate_reviewer_id(id: Option<&str>) -> Result<(), RpcError> {
    id.map_or(Ok(()), |id| validate_id("reviewer_id", id))
}

pub fn validate_id(field: &'static str, value: &str) -> Result<(), RpcError> {
    foreman_protocol::validate_id(value)
        .then_some(())
        .ok_or_else(|| {
            RpcError::new(
                ERR_INVALID_PARAMS,
                format!("invalid identifier in `{field}`"),
            )
        })
}

pub fn validate_inline_text(field: &'static str, value: &str) -> Result<(), RpcError> {
    if value.len() > MAX_INLINE_TEXT_BYTES || value.contains('\0') {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            format!("invalid or oversized inline text in `{field}`"),
        ));
    }
    Ok(())
}

fn validate_failed_check(value: &str) -> Result<(), RpcError> {
    foreman_protocol::validate_failed_check(value).map_err(|err| {
        let msg = match err {
            FailedCheckError::TooLongOrMultiline => {
                "`failed_check` must be a single-line bounded string"
            }
            FailedCheckError::Empty => "`failed_check` must not be empty",
            FailedCheckError::VisualQaReserved => "`failed_check` must not be \"Visual QA\"",
        };
        RpcError::new(ERR_INVALID_PARAMS, msg)
    })
}

pub(crate) fn canonical_repo(repo: &str) -> Result<String, RpcError> {
    parse_repo(repo).map(|slug| slug.canonical().as_str().to_owned())
}

fn parse_repo(repo: &str) -> Result<RepoSlug, RpcError> {
    RepoSlug::parse(repo)
        .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, format!("invalid repo slug: {err}")))
}

fn parse_sha(field: &'static str, sha: &str) -> Result<String, RpcError> {
    validate_commit_sha(sha)
        .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, format!("invalid `{field}`: {err}")))
}

fn parse_ref(field: &'static str, ref_name: &str) -> Result<(), RpcError> {
    validate_git_ref(ref_name)
        .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, format!("invalid `{field}`: {err}")))
}
