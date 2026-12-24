use foreman_ipc::transcript::TranscriptScope;
use serde::Deserialize;

use crate::diff::PixelBox;
use crate::error::QaResult;
use crate::pr_check::BoxFuture;
use crate::vision::{
    AssessmentAccess, DiscrepancyKind, FindingCheckStatus, FindingDeclaration, FindingLifecycle,
    PriorFindings, QaSeverity, VisionPayload,
};

const fn default_declared() -> FindingDeclaration {
    FindingDeclaration::Declared
}

const fn default_current() -> FindingLifecycle {
    FindingLifecycle::Current
}

const fn default_verified() -> FindingCheckStatus {
    FindingCheckStatus::Verified
}

/// Raw finding returned by a [`VisionAssessor`] prior to deterministic [`route_finding`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawVisionFinding {
    pub id: String,
    pub detail_id: String,
    pub kind: DiscrepancyKind,
    pub severity: QaSeverity,
    pub expected: String,
    pub actual: String,
    pub correction: String,
    pub reference_region: PixelBox,
    pub actual_region: PixelBox,
    #[serde(default = "default_current")]
    pub superseded: FindingLifecycle,
    #[serde(default = "default_declared")]
    pub declared: FindingDeclaration,
    #[serde(default = "default_verified")]
    pub check_status: FindingCheckStatus,
    #[serde(default)]
    pub tolerated: bool,
    #[serde(default)]
    pub missed_earlier: bool,
    #[serde(default)]
    pub pre_existing: bool,
}

/// Request delivered to a [`VisionAssessor`].
#[derive(Debug, Clone)]
pub struct VisionAssessmentRequest {
    pub scenario_id: String,
    pub review_id: String,
    pub viewport_key: String,
    pub payload: VisionPayload,
    /// Receives the output of the model's process, whether or not it holds an assessment.
    pub transcript: TranscriptScope,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum AssessmentCompleteness {
    #[default]
    Complete,
    Incomplete,
}

impl From<bool> for AssessmentCompleteness {
    fn from(incomplete: bool) -> Self {
        if incomplete {
            Self::Incomplete
        } else {
            Self::Complete
        }
    }
}

/// Raw assessment returned by a [`VisionAssessor`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisionAssessmentOutput {
    pub answered: bool,
    #[serde(default)]
    pub blocked: AssessmentAccess,
    #[serde(default)]
    pub incomplete: AssessmentCompleteness,
    #[serde(default)]
    pub limitations: bool,
    #[serde(default)]
    pub unresolved_prior: PriorFindings,
    #[serde(default)]
    pub decision_requested: bool,
    #[serde(default)]
    pub findings: Vec<RawVisionFinding>,
}

/// Vision LLM assessor abstraction for decoupled Stage 2 execution and deterministic testing.
pub trait VisionAssessor: Send + Sync {
    fn assess<'a>(
        &'a self,
        request: &'a VisionAssessmentRequest,
    ) -> BoxFuture<'a, QaResult<VisionAssessmentOutput>>;
}
