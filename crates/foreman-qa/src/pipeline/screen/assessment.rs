use foreman_protocol::observability::ScreenPhase;
use serde::{Serialize, Serializer, ser::SerializeStruct};

use super::{ScreenRun, ScreenSpec};
use crate::diff::{RgbaImage, decode_png_rgba, encode_png_rgba, mark_findings};
use crate::error::{QaError, QaResult};
use crate::pipeline::{AssessmentCompleteness, VisionAssessmentRequest};
use crate::vision::{
    AssessmentAccess, AssessmentAnswer, AssessmentFacts, BaseEvidenceAttachment, FindingRoute,
    FindingRoutingFacts, PriorFindings, QaFinding, QaVerdict, VisionPayload, VisionScenarioInput,
    VisionShortCircuit, build_vision_payload_with_base, compute_assessment_verdict,
    evaluate_vision_short_circuit, route_finding,
};

type ScreenImages = (Vec<u8>, Vec<u8>);

enum Prepared {
    Proven(QaVerdict),
    Review {
        payload: VisionPayload,
        actual: RgbaImage,
    },
}

pub(super) struct Assessment {
    pub(super) verdict: QaVerdict,
    pub(super) findings: Vec<QaFinding>,
    pub(super) marked: Option<Vec<u8>>,
    pub(super) diagnostics: Option<AssessmentDiagnostics>,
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
        can_short_circuit: bool,
    ) -> QaResult<(ScreenImages, Assessment)> {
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
            Prepared::Proven(verdict) => Assessment {
                verdict,
                findings: Vec::new(),
                marked: None,
                diagnostics: None,
            },
            Prepared::Review { payload, actual } => self.review(screen, payload, actual).await?,
        };
        Ok((images, assessment))
    }

    async fn review(
        &self,
        screen: &ScreenSpec,
        payload: VisionPayload,
        actual: RgbaImage,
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
        let findings = output
            .findings
            .into_iter()
            .map(|finding| {
                let route = route_finding(&FindingRoutingFacts {
                    superseded: finding.superseded,
                    declared: finding.declared,
                    check_status: finding.check_status,
                    tolerated: finding.tolerated,
                    missed_earlier: finding.missed_earlier,
                    pre_existing: finding.pre_existing,
                });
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
        let facts = AssessmentFacts {
            blocked: output.blocked,
            unresolved_prior: output.unresolved_prior,
            blocking_discrepancies: boxes.len(),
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
        let marked = if boxes.is_empty() {
            None
        } else {
            Some(
                tokio::task::spawn_blocking(move || {
                    encode_png_rgba(&mark_findings(&actual, &boxes)?)
                })
                .await
                .map_err(|error| QaError::Vision(format!("mark/encode task failed: {error}")))??,
            )
        };
        Ok(Assessment {
            verdict,
            findings,
            marked,
            diagnostics: Some(diagnostics),
        })
    }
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
            let base = baseline.map(|png_bytes| BaseEvidenceAttachment {
                label: "main".to_owned(),
                png_bytes,
            });
            let payload =
                build_vision_payload_with_base(scenario, &reference, &actual, &diff, base)?;
            Ok(Prepared::Review { payload, actual })
        }
    }
}
