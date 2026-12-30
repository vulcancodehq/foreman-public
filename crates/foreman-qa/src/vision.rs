mod payload;

pub(crate) use payload::build_vision_payload_with_base;
pub use payload::{
    BaseEvidenceAttachment, MAX_VISION_PAYLOAD_BYTES, MAX_VISION_PAYLOAD_FILES, VisionPayload,
    VisionPayloadImage, VisionScenarioInput, build_vision_payload,
};

use foreman_protocol::ParseEnumError;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr};

use crate::diff::{
    BaselineMatchResult, DiffReport, PixelBox, RgbaImage, baseline_match, diff_images,
};
use crate::error::QaResult;
use crate::pipeline::RawVisionFinding;

/// Version of the corroboration rules recorded with each run. Runs without it trusted model claims.
pub const DETERMINISTIC_ROUTING_VERSION: u32 = 1;

pub(crate) fn has_current_routing_version(result_json: Option<&str>) -> bool {
    result_json
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|result| result.get("deterministic_routing_version")?.as_u64())
        == Some(u64::from(DETERMINISTIC_ROUTING_VERSION))
}

/// Visual QA assessment verdict for a screen or consolidated PR head.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum QaVerdict {
    Passed,
    Failed,
    Blocked,
    Inconclusive,
}

impl QaVerdict {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Typed severity level for visual QA findings.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum QaSeverity {
    Critical,
    High,
    Medium,
    Low,
}

impl QaSeverity {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Folds multiple per-screen verdicts into a single head verdict:
/// any `Failed` fails, then any `Blocked` blocks, and only all `Passed` (non-empty) passes.
pub fn fold_verdicts(verdicts: &[QaVerdict]) -> QaVerdict {
    if verdicts.is_empty() {
        return QaVerdict::Inconclusive;
    }
    if verdicts.contains(&QaVerdict::Failed) {
        return QaVerdict::Failed;
    }
    if verdicts.contains(&QaVerdict::Blocked) {
        return QaVerdict::Blocked;
    }
    if verdicts.iter().all(|v| *v == QaVerdict::Passed) {
        QaVerdict::Passed
    } else {
        QaVerdict::Inconclusive
    }
}

/// Deterministic routing bucket for a single reviewer discrepancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingRoute {
    Superseded,
    Undeclared,
    Unverified,
    Tolerated,
    MissedEarlier,
    PreExisting,
    Blocking,
}

/// Verification state of the evidence referenced by a discrepancy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FindingCheckStatus {
    Verified,
    UnknownOrNonImageEvidence,
    FailedCheck { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum FindingLifecycle {
    Current,
    Superseded,
}

impl From<bool> for FindingLifecycle {
    fn from(superseded: bool) -> Self {
        if superseded {
            Self::Superseded
        } else {
            Self::Current
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum FindingDeclaration {
    Undeclared,
    Declared,
}

impl From<bool> for FindingDeclaration {
    fn from(declared: bool) -> Self {
        if declared {
            Self::Declared
        } else {
            Self::Undeclared
        }
    }
}

/// Facts established deterministically about one reviewer discrepancy before routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingRoutingFacts {
    pub superseded: FindingLifecycle,
    pub declared: FindingDeclaration,
    pub check_status: FindingCheckStatus,
    pub tolerated: bool,
    pub missed_earlier: bool,
    pub pre_existing: bool,
}

/// Settles a finding's routing claims against decoded pixels before [`route_finding`].
///
/// Claims that no available evidence can prove settle to the value that keeps the finding blocking
/// or unverified. `pre_existing` comes only from the merge-base pixels, never from the model.
pub fn corroborate_finding(
    finding: &RawVisionFinding,
    reference: &RgbaImage,
    actual: &RgbaImage,
    baseline: Option<&RgbaImage>,
) -> FindingRoutingFacts {
    let regions_valid = finding
        .reference_region
        .is_valid_in(reference.width, reference.height)
        && finding
            .actual_region
            .is_valid_in(actual.width, actual.height);
    let check_status = match &finding.check_status {
        failed @ FindingCheckStatus::FailedCheck { .. } => failed.clone(),
        _ if !regions_valid => FindingCheckStatus::FailedCheck {
            reason: "finding region is empty or outside its image".to_owned(),
        },
        FindingCheckStatus::UnknownOrNonImageEvidence => FindingCheckStatus::FailedCheck {
            reason: "finding cites no verifiable image evidence".to_owned(),
        },
        FindingCheckStatus::Verified => FindingCheckStatus::Verified,
    };
    let pre_existing = check_status == FindingCheckStatus::Verified
        && baseline.is_some_and(|baseline| {
            matches!(
                baseline_match(baseline, actual, Some(finding.actual_region)),
                Ok(BaselineMatchResult::Matched { .. })
            )
        });
    FindingRoutingFacts {
        superseded: FindingLifecycle::Current,
        declared: FindingDeclaration::Declared,
        check_status,
        tolerated: false,
        missed_earlier: false,
        pre_existing,
    }
}

/// Deterministically routes a discrepancy using the Pair QA precedence order:
/// `Superseded` → `Undeclared` → `Unverified` → `Tolerated` → `MissedEarlier` → `PreExisting` → `Blocking`.
pub fn route_finding(facts: &FindingRoutingFacts) -> FindingRoute {
    if facts.superseded == FindingLifecycle::Superseded {
        return FindingRoute::Superseded;
    }
    if facts.declared == FindingDeclaration::Undeclared {
        return FindingRoute::Undeclared;
    }
    match &facts.check_status {
        FindingCheckStatus::UnknownOrNonImageEvidence => return FindingRoute::Undeclared,
        FindingCheckStatus::FailedCheck { .. } => return FindingRoute::Unverified,
        FindingCheckStatus::Verified => {}
    }
    if facts.tolerated {
        return FindingRoute::Tolerated;
    }
    if facts.missed_earlier {
        return FindingRoute::MissedEarlier;
    }
    if facts.pre_existing {
        FindingRoute::PreExisting
    } else {
        FindingRoute::Blocking
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum AssessmentAnswer {
    Unanswered,
    Answered,
}

impl From<bool> for AssessmentAnswer {
    fn from(answered: bool) -> Self {
        if answered {
            Self::Answered
        } else {
            Self::Unanswered
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum AssessmentAccess {
    #[default]
    Available,
    Blocked,
}

impl From<bool> for AssessmentAccess {
    fn from(blocked: bool) -> Self {
        if blocked {
            Self::Blocked
        } else {
            Self::Available
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum PriorFindings {
    #[default]
    Resolved,
    Unresolved,
}

impl From<bool> for PriorFindings {
    fn from(unresolved: bool) -> Self {
        if unresolved {
            Self::Unresolved
        } else {
            Self::Resolved
        }
    }
}

/// Facts settled for an assessment round used to compute its deterministic [`QaVerdict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssessmentFacts {
    pub blocked: AssessmentAccess,
    pub unresolved_prior: PriorFindings,
    pub blocking_discrepancies: usize,
    pub answered: AssessmentAnswer,
    pub incomplete: bool,
    pub limitations: bool,
    pub unverified: usize,
    pub decision_requested: bool,
}

/// Computes the deterministic [`QaVerdict`] from settled [`AssessmentFacts`].
pub fn compute_assessment_verdict(facts: &AssessmentFacts) -> QaVerdict {
    if facts.blocked == AssessmentAccess::Blocked {
        return QaVerdict::Blocked;
    }
    if facts.unresolved_prior == PriorFindings::Unresolved {
        return QaVerdict::Inconclusive;
    }
    if facts.blocking_discrepancies > 0 {
        return QaVerdict::Failed;
    }
    let clean = facts.answered == AssessmentAnswer::Answered
        && !facts.incomplete
        && !facts.limitations
        && facts.unverified == 0
        && !facts.decision_requested;
    if clean {
        QaVerdict::Passed
    } else {
        QaVerdict::Inconclusive
    }
}

/// Discrepancy taxonomy matching Pair visual QA assessment schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscrepancyKind {
    SpacingSize,
    TypographySize,
    DecorativeTone,
    Format,
    PlaceholderSize,
    ControlChrome,
    TextWrap,
    PlaceholderStyle,
    Position,
    Missing,
    Extra,
    Content,
    Icon,
    Layout,
    Other,
}

/// Structured visual finding emitted by the vision assessor and routed deterministically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaFinding {
    pub id: String,
    pub detail_id: String,
    pub kind: DiscrepancyKind,
    pub severity: QaSeverity,
    pub expected: String,
    pub actual: String,
    pub correction: String,
    pub reference_region: PixelBox,
    pub actual_region: PixelBox,
    pub route: FindingRoute,
}

/// Decision on whether pixel/SSIM comparison short-circuits the Vision LLM call completely.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum VisionShortCircuit {
    /// Actual screenshot is bit-identical or within tolerance of an already-passing baseline;
    /// Vision LLM is skipped completely.
    SkipVision {
        verdict: QaVerdict,
        shift_y: i32,
        changed_pixels: u64,
        ssim: f64,
    },
    /// Visual changes exist or reference is not a passing baseline; invoke Vision LLM with diff.
    RunVision { diff: DiffReport },
}

/// Evaluates whether the Vision LLM can be skipped based on deterministic pixel/SSIM comparison.
///
/// When `reference_is_passing_baseline` is `true` and [`baseline_match`] returns
/// [`BaselineMatchResult::Matched`], Vision LLM is skipped completely with [`QaVerdict::Passed`].
/// When `baseline_match` returns [`BaselineMatchResult::Different`], reuses the computed diff
/// directly without running [`diff_images`] a second time.
pub fn evaluate_vision_short_circuit(
    reference: &RgbaImage,
    actual: &RgbaImage,
    reference_is_passing_baseline: bool,
) -> QaResult<VisionShortCircuit> {
    if reference_is_passing_baseline {
        match baseline_match(reference, actual, None)? {
            BaselineMatchResult::Matched {
                shift_y,
                changed_pixels,
                ssim,
            } => {
                return Ok(VisionShortCircuit::SkipVision {
                    verdict: QaVerdict::Passed,
                    shift_y,
                    changed_pixels,
                    ssim,
                });
            }
            BaselineMatchResult::Different {
                changed_pixels,
                ssim,
                regions,
            } => {
                let total_pixels = (actual.width as u64) * (actual.height as u64);
                let changed_ratio = if total_pixels == 0 {
                    0.0
                } else {
                    (changed_pixels as f64) / (total_pixels as f64)
                };
                return Ok(VisionShortCircuit::RunVision {
                    diff: DiffReport {
                        width: actual.width,
                        height: actual.height,
                        total_pixels,
                        changed_pixels,
                        changed_ratio,
                        ssim,
                        regions,
                    },
                });
            }
            BaselineMatchResult::Ambiguous { .. } => {}
        }
    }
    let diff = diff_images(reference, actual, 0)?;
    Ok(VisionShortCircuit::RunVision { diff })
}
