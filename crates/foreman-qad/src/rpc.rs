//! Strict `#[serde(deny_unknown_fields)]` JSON-RPC schemas, dual-socket channel authorization
//! policy, and parameter validation for `qa-lane.sock` and `qa-founder.sock`.

pub use foreman_ipc::CancelTarget;

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use foreman_protocol::diag::VisualState;
pub use foreman_protocol::{
    ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_NOT_FOUND, ERR_RATE_LIMITED, ERR_SHUTTING_DOWN, ERR_UNKNOWN_OP,
};
use foreman_protocol::{PeerRole, RpcError};
use foreman_qa::pipeline::PinnedScreen;
use foreman_qa::{
    CodeRoleJobState, EvidenceImageInput, MAX_ENCODED_PNG_BYTES, MAX_EVIDENCE_IMAGES_PER_HEAD,
    ReviewFindingEntry, ReviewRoundReceipt, ScreenSpec, decode_png_rgba, is_hex_64,
    is_safe_run_name,
};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::config::validate_repo_slug;
use crate::peer::{QaChannel, is_peer_allowed_on_channel};

pub const ERR_QA_ERROR: &str = "qa_error";
pub const ERR_STORE_ERROR: &str = "store_error";
pub const ERR_CANCELLED: &str = "cancelled";

/// 21 screens * up to 3 images/screen = 63 <= 64 (`MAX_EVIDENCE_IMAGES_PER_HEAD`).
pub const MAX_SCREENS_PER_ASSESS: usize = 21;
const MAX_ROUNDS_PER_PUBLISH: usize = 64;
const MAX_FINDINGS_PER_PUBLISH: usize = 256;
const MAX_FINDING_BODY_BYTES: usize = 4096;
const MAX_PNG_B64_BYTES: usize = MAX_ENCODED_PNG_BYTES.div_ceil(3) * 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::IntoStaticStr, strum::VariantArray)]
#[strum(prefix = "qa.", serialize_all = "snake_case")]
pub enum QaOp {
    Ping,
    Restart,
    Assess,
    Cancel,
    Publish,
    Gate,
    RevokeNonUiGate,
    Status,
    WatchEvents,
    ListAssessments,
    AssessmentDetail,
    Transcript,
}

impl QaOp {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;

    pub fn parse(op: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == op)
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Lane-channel calls allow `qa.ping`, `qa.publish`, `qa.gate`, and `qa.status` for lane and
/// founder peers. Restart, assessment, cancellation, watch observations, automatic gate revocation
/// and the assessment history require the founder channel.
pub const fn is_op_allowed_on_channel(ch: QaChannel, role: Option<PeerRole>, op: QaOp) -> bool {
    if !is_peer_allowed_on_channel(ch, role) {
        return false;
    }
    match ch {
        QaChannel::Lane => matches!(op, QaOp::Ping | QaOp::Publish | QaOp::Gate | QaOp::Status),
        QaChannel::Founder => true,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssessParams<S = ScreenSpec> {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub dep_manifest_hash: String,
    pub recipe_revision: String,
    pub policy_digest: String,
    pub screens: Vec<S>,
    #[serde(default)]
    pub target: AssessmentTarget,
    #[serde(default)]
    pub run_id: Option<String>,
    /// The only lane of the pull request, if the caller knows it. It never grants access.
    #[serde(default)]
    pub corr_issue: Option<u64>,
    #[serde(default)]
    pub corr_attempt_id: Option<Uuid>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentTarget {
    #[default]
    Pull,
    DefaultBranch,
}

pub struct PublishParams {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub rounds: Vec<ReviewRoundReceipt>,
    pub findings: Vec<ReviewFindingEntry>,
    pub images: Vec<EvidenceImageInput>,
    pub evidence_commit: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateParams {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    #[serde(default)]
    pub evidence_commit: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodeJobParam {
    Missing,
    Running {
        head_sha: String,
        round: u32,
    },
    Finished {
        head_sha: String,
        round: u32,
        approved: bool,
        #[serde(default)]
        verdict: Option<String>,
    },
}

impl CodeJobParam {
    pub fn into_state(self, reviewer_approved_on_github: bool) -> CodeRoleJobState {
        match self {
            Self::Missing => CodeRoleJobState::Missing,
            Self::Running { head_sha, round } => CodeRoleJobState::Running { head_sha, round },
            Self::Finished {
                head_sha,
                round,
                approved,
                verdict,
            } => CodeRoleJobState::Finished {
                head_sha,
                round,
                approved,
                verdict,
                reviewer_approved_on_github,
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    #[serde(default)]
    pub visual_qa_required_check: bool,
    #[serde(default)]
    pub code_job: Option<CodeJobParam>,
}

fn bad(msg: impl Into<String>) -> RpcError {
    RpcError::new(ERR_INVALID_PARAMS, msg)
}
use foreman_protocol::parse_strict_params as parse_strict;

fn normalize_head(repo: &mut String, pr: u64, head_sha: &mut String) -> Result<(), RpcError> {
    *repo = validate_repo_slug(repo).map_err(|e| bad(e.to_string()))?;
    if pr == 0 {
        return Err(bad("`pr` must be > 0"));
    }
    *head_sha = parse_commit_sha("head_sha", head_sha)?;
    Ok(())
}

const fn d120() -> u64 {
    120
}
const fn dtrue() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QaCancelParams {
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
}

pub fn parse_cancel_params(params: Value) -> Result<(CancelTarget, Option<String>), RpcError> {
    let p: QaCancelParams = parse_strict(params, "cancel")?;
    if let Some(ref reason) = p.reason
        && (reason.len() > MAX_FINDING_BODY_BYTES || reason.contains('\0'))
    {
        return Err(bad("invalid or oversized `reason`"));
    }
    match (p.run_id, p.repo, p.pr) {
        (Some(run_id), None, None) => {
            validate_id("run_id", &run_id)?;
            Ok((CancelTarget::JobId(run_id), p.reason))
        }
        (None, Some(repo), Some(pr)) => {
            let repo = validate_repo_slug(&repo).map_err(|e| bad(e.to_string()))?;
            if pr == 0 {
                return Err(bad("`pr` must be > 0"));
            }
            Ok((
                CancelTarget::RepoPr {
                    repo,
                    pr_number: pr,
                },
                p.reason,
            ))
        }
        _ => Err(bad(
            "cancel requires either `run_id` or both `repo` and `pr`",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireScreen {
    scenario_id: String,
    review_id: String,
    stable_id: String,
    run_name: String,
    viewport_key: String,
    capture_command: Vec<String>,
    #[serde(default = "d120")]
    timeout_secs: u64,
    reference_png_b64: String,
    #[serde(default)]
    reference_is_passing_baseline: bool,
    #[serde(default)]
    cached_baseline_png_b64: Option<String>,
    #[serde(default)]
    acceptance_details: Vec<String>,
    #[serde(default)]
    accepted_differences: Vec<String>,
    #[serde(default)]
    private_contents: BTreeMap<String, SecretString>,
    #[serde(default)]
    recipe_path: Option<String>,
    #[serde(default)]
    recipe_revision: Option<String>,
    check_id: Option<String>,
    state: Option<VisualState>,
    #[serde(default)]
    steps: Option<Vec<Value>>,
    #[serde(default)]
    viewport_width: Option<u32>,
    #[serde(default)]
    viewport_height: Option<u32>,
    #[serde(default)]
    device_scale_factor: Option<f64>,
    #[serde(default)]
    app_origin: Option<String>,
}

pub fn parse_assess_params(params: Value) -> Result<AssessParams<PinnedScreen>, RpcError> {
    let mut p: AssessParams<WireScreen> = parse_strict(params, "assess")?;
    normalize_head(&mut p.repo, p.pr, &mut p.head_sha)?;
    let base_sha = parse_commit_sha("base_sha", &p.base_sha)?;
    if let Some(run_id) = &p.run_id {
        validate_id("run_id", run_id)?;
    }
    if p.corr_issue == Some(0) {
        return Err(bad("`corr_issue` must be > 0"));
    }
    let missing_meta = [&p.dep_manifest_hash, &p.recipe_revision, &p.policy_digest]
        .iter()
        .any(|s| s.trim().is_empty());
    if missing_meta
        || (p.target == AssessmentTarget::Pull && p.screens.is_empty())
        || p.screens.len() > MAX_SCREENS_PER_ASSESS
    {
        return Err(bad(format!(
            "invalid assess metadata or screens (1..={MAX_SCREENS_PER_ASSESS})"
        )));
    }
    let screens = p
        .screens
        .into_iter()
        .map(parse_pinned_screen)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AssessParams {
        repo: p.repo,
        pr: p.pr,
        head_sha: p.head_sha,
        base_sha,
        dep_manifest_hash: p.dep_manifest_hash,
        recipe_revision: p.recipe_revision,
        policy_digest: p.policy_digest,
        screens,
        target: p.target,
        run_id: p.run_id,
        corr_issue: p.corr_issue,
        corr_attempt_id: p.corr_attempt_id,
    })
}

fn parse_pinned_screen(screen: WireScreen) -> Result<PinnedScreen, RpcError> {
    let recipe_revision = screen
        .recipe_revision
        .as_deref()
        .map(|sha| parse_commit_sha("recipe_revision", sha))
        .transpose()?;
    Ok(PinnedScreen {
        spec: parse_screen(screen)?,
        recipe_revision,
    })
}

fn parse_screen(s: WireScreen) -> Result<ScreenSpec, RpcError> {
    validate_id("scenario_id", &s.scenario_id)?;
    validate_id("viewport_key", &s.viewport_key)?;
    let ok = is_hex_64(&s.review_id)
        && is_hex_64(&s.stable_id)
        && is_safe_run_name(&s.run_name)
        && s.capture_command
            .first()
            .is_some_and(|c| !c.trim().is_empty());
    if !ok {
        return Err(bad("invalid screen specification"));
    }
    if let Some(ref rp) = s.recipe_path {
        validate_evidence_rel_path(rp)?;
    }
    if let Some(ref id) = s.check_id {
        validate_id("check_id", id)?;
    }
    if s.state.as_ref().is_some_and(|state| !state.is_valid()) {
        return Err(bad("invalid visual state"));
    }
    if let Some(w) = s.viewport_width
        && !(1..=8192).contains(&w)
    {
        return Err(bad("`viewport_width` must be 1..=8192"));
    }
    if let Some(h) = s.viewport_height
        && !(1..=8192).contains(&h)
    {
        return Err(bad("`viewport_height` must be 1..=8192"));
    }
    if let Some(dpr) = s.device_scale_factor
        && (!dpr.is_finite() || !(0.01..=4.0).contains(&dpr))
    {
        return Err(bad("`device_scale_factor` must be 0.01..=4.0"));
    }
    let cached = s
        .cached_baseline_png_b64
        .as_deref()
        .map(|b| decode_png_b64("cached_baseline_png_b64", b))
        .transpose()?;
    Ok(ScreenSpec {
        scenario_id: s.scenario_id,
        review_id: s.review_id,
        stable_id: s.stable_id,
        run_name: s.run_name,
        viewport_key: s.viewport_key,
        capture_command: s.capture_command,
        timeout_secs: s.timeout_secs.max(1),
        reference_png: decode_png_b64("reference_png_b64", &s.reference_png_b64)?,
        reference_is_passing_baseline: s.reference_is_passing_baseline,
        cached_baseline_png: cached,
        acceptance_details: s.acceptance_details,
        accepted_differences: s.accepted_differences,
        private_contents: s.private_contents,
        recipe_path: s.recipe_path,
        check_id: s.check_id,
        state: s.state,
        steps: s.steps,
        viewport_width: s.viewport_width,
        viewport_height: s.viewport_height,
        device_scale_factor: s.device_scale_factor,
        app_origin: s.app_origin,
    })
}

pub fn parse_publish_params(params: Value) -> Result<PublishParams, RpcError> {
    parse_publish_params_with_policy(params, true)
}

pub fn parse_publish_params_with_policy(
    params: Value,
    allow_images: bool,
) -> Result<PublishParams, RpcError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WImage {
        repo_path: String,
        png_b64: String,
        #[serde(default = "dtrue")]
        primary: bool,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WPublish {
        repo: String,
        pr: u64,
        head_sha: String,
        rounds: Vec<ReviewRoundReceipt>,
        #[serde(default)]
        findings: Vec<ReviewFindingEntry>,
        #[serde(default)]
        images: Vec<WImage>,
        #[serde(default)]
        evidence_commit: Option<String>,
    }

    let mut p: WPublish = parse_strict(params, "publish")?;
    normalize_head(&mut p.repo, p.pr, &mut p.head_sha)?;
    if p.rounds.is_empty() || p.rounds.len() > MAX_ROUNDS_PER_PUBLISH {
        return Err(bad(format!(
            "`rounds` must be 1..={MAX_ROUNDS_PER_PUBLISH}"
        )));
    }
    if p.findings.len() > MAX_FINDINGS_PER_PUBLISH {
        return Err(bad(format!(
            "`findings` exceeds cap {MAX_FINDINGS_PER_PUBLISH}"
        )));
    }
    if !p.images.is_empty() && !allow_images {
        return Err(RpcError::new(
            ERR_FORBIDDEN,
            "uploading evidence images is forbidden on lane channel or for non-founder peers",
        ));
    }
    if p.images.len() > MAX_EVIDENCE_IMAGES_PER_HEAD {
        return Err(bad("images exceeds cap"));
    }
    let evidence_commit = p
        .evidence_commit
        .as_deref()
        .map(|s| parse_commit_sha("evidence_commit", s))
        .transpose()?;

    validate_publish_receipts(&p.rounds, &p.findings)?;

    let req_prefix = format!("{}/pr-{}/{}/", p.repo, p.pr, p.head_sha);
    let images = p
        .images
        .into_iter()
        .map(|i| {
            validate_evidence_rel_path(&i.repo_path)?;
            if !i.repo_path.starts_with(&req_prefix) {
                return Err(bad(format!("image path must stay within {req_prefix:?}")));
            }
            let bytes = decode_png_b64("images.png_b64", &i.png_b64)?;
            decode_png_rgba(&bytes).map_err(|e| bad(format!("invalid PNG image: {e}")))?;
            Ok(EvidenceImageInput {
                repo_path: i.repo_path,
                bytes,
                primary: i.primary,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(PublishParams {
        repo: p.repo,
        pr: p.pr,
        head_sha: p.head_sha,
        rounds: p.rounds,
        findings: p.findings,
        images,
        evidence_commit,
    })
}

fn validate_publish_receipts(
    rounds: &[ReviewRoundReceipt],
    findings: &[ReviewFindingEntry],
) -> Result<(), RpcError> {
    if rounds.iter().any(|r| {
        !is_hex_64(&r.receipt_sha256) || !is_hex_64(&r.review_id) || !is_safe_run_name(&r.run)
    }) {
        return Err(bad("invalid round receipt field"));
    }
    if findings.iter().any(|f| {
        f.id.trim().is_empty() || f.id.len() > 128 || f.body.len() > MAX_FINDING_BODY_BYTES
    }) {
        return Err(bad("invalid finding id or body length"));
    }
    Ok(())
}

pub fn parse_gate_params(params: Value) -> Result<GateParams, RpcError> {
    let mut p: GateParams = parse_strict(params, "gate")?;
    normalize_head(&mut p.repo, p.pr, &mut p.head_sha)?;
    p.base_sha = parse_commit_sha("base_sha", &p.base_sha)?;
    if let Some(ref c) = p.evidence_commit {
        p.evidence_commit = Some(parse_commit_sha("evidence_commit", c)?);
    }
    Ok(p)
}

pub fn parse_status_params(params: Value) -> Result<StatusParams, RpcError> {
    let mut p: StatusParams = parse_strict(params, "status")?;
    normalize_head(&mut p.repo, p.pr, &mut p.head_sha)?;
    p.base_sha = parse_commit_sha("base_sha", &p.base_sha)?;
    if let Some(CodeJobParam::Running { head_sha, .. } | CodeJobParam::Finished { head_sha, .. }) =
        &mut p.code_job
    {
        *head_sha = parse_commit_sha("code_job.head_sha", head_sha)?;
    }
    Ok(p)
}

pub fn parse_commit_sha(field: &'static str, sha: &str) -> Result<String, RpcError> {
    foreman_protocol::validate_commit_sha(sha.trim())
        .ok_or_else(|| bad(format!("`{field}` must be 40-char hex SHA")))
}

pub fn validate_id(field: &'static str, value: &str) -> Result<(), RpcError> {
    foreman_protocol::validate_id(value)
        .then_some(())
        .ok_or_else(|| bad(format!("invalid `{field}`")))
}

pub fn validate_evidence_rel_path(path: &str) -> Result<(), RpcError> {
    let valid = foreman_protocol::is_clean_relative_path(path)
        && !path
            .bytes()
            .any(|b| b <= 0x20 || matches!(b, b'?' | b'#' | b'%'));
    valid
        .then_some(())
        .ok_or_else(|| bad(format!("unsafe evidence path: {path:?}")))
}

fn decode_png_b64(field: &'static str, b64: &str) -> Result<Vec<u8>, RpcError> {
    if b64.is_empty() || b64.len() > MAX_PNG_B64_BYTES {
        return Err(bad(format!("`{field}` empty or exceeds cap")));
    }
    let dec = B64
        .decode(b64.as_bytes())
        .map_err(|e| bad(format!("`{field}` invalid base64: {e}")))?;
    if dec.len() > MAX_ENCODED_PNG_BYTES {
        return Err(bad(format!("`{field}` exceeds decoded cap")));
    }
    Ok(dec)
}
