use foreman_protocol::observability::ScreenPhase;
use serde::{Serialize, Serializer, ser::SerializeStruct};

use super::{ScreenRun, ScreenSpec};
use crate::diff::{RgbaImage, decode_png_rgba, encode_png_rgba, mark_findings};
use crate::error::{QaError, QaResult};
use crate::pipeline::{AssessmentCompleteness, RawVisionFinding, VisionAssessmentRequest};
use crate::vision::{
    AssessmentAccess, AssessmentAnswer, AssessmentFacts, BaseEvidenceAttachment, FindingRoute,
    PriorFindings, QaFinding, QaVerdict, VisionPayload, VisionScenarioInput, VisionShortCircuit,
    build_vision_payload_with_base, compute_assessment_verdict, corroborate_finding,
    evaluate_vision_short_circuit, route_finding,
};

type ScreenImages = (Vec<u8>, Vec<u8>);

enum Prepared {
    Proven(QaVerdict),
    Review {
        payload: VisionPayload,
        pixels: ScreenPixels,
    },
}

struct ScreenPixels {
    reference: RgbaImage,
    actual: RgbaImage,
    baseline: Option<RgbaImage>,
}

pub(super) struct Assessment {
    pub(super) verdict: QaVerdict,
    pub(super) findings: Vec<QaFinding>,
    pub(super) marked: Option<Vec<u8>>,
    pub(super) diagnostics: Option<AssessmentDiagnostics>,
}

impl Assessment {
    fn proven(verdict: QaVerdict) -> Self {
        Self {
            verdict,
            findings: Vec::new(),
            marked: None,
            diagnostics: None,
        }
    }
}

pub(super) struct AssessmentDiagnostics {
    facts: AssessmentFacts,
}

impl AssessmentDiagnostics {
    fn answered(&self) -> bool {
        self.facts.answered == AssessmentAnswer::Answered
    }

    fn blocked(&self) -> bool {
        self.facts.blocked == AssessmentAccess::Blocked
    }

    fn unresolved_prior(&self) -> bool {
        self.facts.unresolved_prior == PriorFindings::Unresolved
    }

    fn warn_if_non_passing(&self, screen: &ScreenSpec, verdict: QaVerdict) {
        if verdict != QaVerdict::Passed {
            tracing::warn!(
                scenario_id = %screen.scenario_id,
                review_id = %screen.review_id,
                verdict = verdict.as_str(),
                answered = self.answered(),
                blocked = self.blocked(),
                incomplete = self.facts.incomplete,
                limitations = self.facts.limitations,
                unresolved_prior = self.unresolved_prior(),
                decision_requested = self.facts.decision_requested,
                blocking_discrepancies = self.facts.blocking_discrepancies,
                unverified = self.facts.unverified,
                "Visual QA assessment ended without a pass"
            );
        }
    }
}

impl Serialize for AssessmentDiagnostics {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = serializer.serialize_struct("AssessmentDiagnostics", 8)?;
        fields.serialize_field("answered", &self.answered())?;
        fields.serialize_field("blocked", &self.blocked())?;
        fields.serialize_field("incomplete", &self.facts.incomplete)?;
        fields.serialize_field("limitations", &self.facts.limitations)?;
        fields.serialize_field("unresolved_prior", &self.unresolved_prior())?;
        fields.serialize_field("decision_requested", &self.facts.decision_requested)?;
        fields.serialize_field("blocking_discrepancies", &self.facts.blocking_discrepancies)?;
        fields.serialize_field("unverified", &self.facts.unverified)?;
        fields.end()
    }
}

impl ScreenRun {
    pub(super) async fn assess(
        &self,
        screen: &ScreenSpec,
        images: ScreenImages,
        baseline: Option<Vec<u8>>,
        reused_from_run: Option<&str>,
    ) -> QaResult<(ScreenImages, Assessment)> {
        if reused_from_run.is_some() {
            return Ok((images, Assessment::proven(QaVerdict::Passed)));
        }
        let can_short_circuit = screen.reference_is_passing_baseline;
        let scenario = VisionScenarioInput {
            scenario_id: screen.scenario_id.clone(),
            review_id: screen.review_id.clone(),
            viewport_key: screen.viewport_key.clone(),
            acceptance_details: screen.acceptance_details.clone(),
            accepted_differences: screen.accepted_differences.clone(),
            private_contents: screen.private_contents.clone(),
        };
        let _permit = self
            .vision
            .acquire()
            .await
            .map_err(|_| QaError::Vision("vision semaphore closed".into()))?;
        let _time = self.recorder.enter(ScreenPhase::Vision);
        let (images, prepared) = tokio::task::spawn_blocking(move || {
            let prepared = prepare(&scenario, &images, baseline, can_short_circuit)?;
            Ok::<_, QaError>((images, prepared))
        })
        .await
        .map_err(|error| {
            QaError::Vision(format!("diff/payload blocking task failed: {error}"))
        })??;

        let assessment = match prepared {
            Prepared::Proven(verdict) => Assessment::proven(verdict),
            Prepared::Review { payload, pixels } => self.review(screen, payload, pixels).await?,
        };
        Ok((images, assessment))
    }

    async fn review(
        &self,
        screen: &ScreenSpec,
        payload: VisionPayload,
        pixels: ScreenPixels,
    ) -> QaResult<Assessment> {
        let output = self
            .assessor
            .assess(&VisionAssessmentRequest {
                scenario_id: screen.scenario_id.clone(),
                review_id: screen.review_id.clone(),
                viewport_key: screen.viewport_key.clone(),
                payload,
                transcript: self.recorder.invoke_vision(),
            })
            .await?;
        let raw_findings = output.findings;
        let (findings, blocking_discrepancies, marked) =
            tokio::task::spawn_blocking(move || settle_findings(raw_findings, &pixels))
                .await
                .map_err(|error| {
                    QaError::Vision(format!("finding routing task failed: {error}"))
                })??;
        let facts = AssessmentFacts {
            blocked: output.blocked,
            unresolved_prior: output.unresolved_prior,
            blocking_discrepancies,
            answered: output.answered.into(),
            incomplete: output.incomplete == AssessmentCompleteness::Incomplete,
            limitations: output.limitations,
            decision_requested: output.decision_requested,
            unverified: findings
                .iter()
                .filter(|finding| finding.route == FindingRoute::Unverified)
                .count(),
        };
        let verdict = compute_assessment_verdict(&facts);
        let diagnostics = AssessmentDiagnostics { facts };
        diagnostics.warn_if_non_passing(screen, verdict);
        Ok(Assessment {
            verdict,
            findings,
            marked,
            diagnostics: Some(diagnostics),
        })
    }
}

fn settle_findings(
    raw: Vec<RawVisionFinding>,
    pixels: &ScreenPixels,
) -> QaResult<(Vec<QaFinding>, usize, Option<Vec<u8>>)> {
    let findings = raw
        .into_iter()
        .map(|finding| {
            let route = route_finding(&corroborate_finding(
                &finding,
                &pixels.reference,
                &pixels.actual,
                pixels.baseline.as_ref(),
            ));
            QaFinding {
                id: finding.id,
                detail_id: finding.detail_id,
                kind: finding.kind,
                severity: finding.severity,
                expected: finding.expected,
                actual: finding.actual,
                correction: finding.correction,
                reference_region: finding.reference_region,
                actual_region: finding.actual_region,
                route,
            }
        })
        .collect::<Vec<_>>();
    let boxes = findings
        .iter()
        .filter(|finding| finding.route == FindingRoute::Blocking)
        .map(|finding| finding.actual_region)
        .collect::<Vec<_>>();
    let marked = if boxes.is_empty() {
        None
    } else {
        Some(encode_png_rgba(&mark_findings(&pixels.actual, &boxes)?)?)
    };
    Ok((findings, boxes.len(), marked))
}

fn prepare(
    scenario: &VisionScenarioInput,
    (reference, actual): &ScreenImages,
    baseline: Option<Vec<u8>>,
    can_short_circuit: bool,
) -> QaResult<Prepared> {
    let reference = decode_png_rgba(reference)?;
    let actual = decode_png_rgba(actual)?;
    match evaluate_vision_short_circuit(&reference, &actual, can_short_circuit)? {
        VisionShortCircuit::SkipVision { verdict, .. } => Ok(Prepared::Proven(verdict)),
        VisionShortCircuit::RunVision { diff } => {
            let decoded = baseline
                .as_deref()
                .and_then(|png_bytes| decode_png_rgba(png_bytes).ok());
            let base =
                baseline
                    .filter(|_| decoded.is_some())
                    .map(|png_bytes| BaseEvidenceAttachment {
                        label: "main".to_owned(),
                        png_bytes,
                    });
            let payload =
                build_vision_payload_with_base(scenario, &reference, &actual, &diff, base)?;
            Ok(Prepared::Review {
                payload,
                pixels: ScreenPixels {
                    reference,
                    actual,
                    baseline: decoded,
                },
            })
        }
    }
}
