pub mod baseline;
pub mod diff;
pub mod error;
pub mod gate;
pub mod github_evidence;
pub mod pipeline;
pub mod pr_check;
pub mod publish;
pub mod status;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod vision;

pub use foreman_protocol;

pub use baseline::{BaselineKey, BaselineReuse, BaselineStore, ReusablePassDecision};
pub use diff::{
    BASELINE_MAX_CHANNEL_DIFF, BASELINE_MAX_VERTICAL_SHIFT, BaselineMatchResult, DiffReport,
    MAX_CROP_HEIGHT, MAX_DECODED_BYTES, MAX_DIFFERENCE_REGIONS, MAX_ENCODED_PNG_BYTES,
    MAX_IMAGE_DIMENSION, PixelBox, RgbaImage, TILE_SIZE, baseline_match, compute_region_ssim,
    crop_region_png, crop_rgba, decode_png_rgba, diff_images, encode_png_rgba, git_blob_sha1,
    mark_findings, sha256_hex,
};
pub use error::{QaError, QaResult};
pub use gate::{
    AppIdentities, EvidenceVerification, GateConclusion, GateEvaluation, GateEvaluationInput,
    PairReviewCheckSummary, QaReviewSummary, VisualAttestation, evaluate_qa_gate,
    publish_qa_gate_check, update_qa_gate_check,
};
pub use github_evidence::{
    GateChecksRequest, GateChecksSnapshot, PersistedEvidenceRequest, QaReviewAuthorPin,
    blocking_findings_to_review_entries, fetch_gate_checks_with, list_pr_reviews_paginated,
    map_verdict_to_store, parse_attestation_text, parse_gate_reasons, verify_evidence_readback,
    verify_persisted_evidence_readback_with,
};
pub use pipeline::{
    AssessmentCompleteness, AssessmentConclusion, AssessmentRecorder, DefaultAssessment,
    DefaultFailure, DefaultOutcome, PipelineConfig, PipelineSummary, QaPipeline, RawVisionFinding,
    SanitizedDetail, ScreenRunSummary, ScreenSpec, VisionAssessmentOutput, VisionAssessmentRequest,
    VisionAssessor,
};
pub use pr_check::{
    BoxFuture, CaptureExecutor, CaptureOutput, CaptureRequest, CaptureWorkKind, PrCheckOutcome,
    PrCheckRequest, PrCheckRunMode, run_pr_check,
};
pub use publish::{
    DEFAULT_UPLOAD_CONCURRENCY, EvidenceImageInput, EvidenceUploadOutcome,
    MAX_EVIDENCE_IMAGES_PER_HEAD, MAX_REF_UPDATE_RETRIES, ParsedQaReview, PlannedEvidenceImage,
    PublishEvidenceRequest, PublishReviewRequest, PublishedEvidenceFile, PublishedReview,
    ReviewBody, ReviewEvent, ReviewFindingEntry, ReviewFindingRegions, ReviewRoundReceipt,
    format_qa_review_body, is_hex_64, is_safe_run_name, parse_qa_review_body, plan_evidence_images,
    publish_evidence_images_with, publish_pr_review, validate_evidence_repo,
};
pub use status::{
    CodeRoleJobState, CodeRoleStatus, GateCheckSnapshot, LackReason, OutstandingRole, QaRoleStatus,
    QaStatusInput, QaStatusProjection, RoleKind, RoleLack, RoleState, evaluate_qa_status,
};
pub use vision::{
    AssessmentAccess, AssessmentAnswer, AssessmentFacts, BaseEvidenceAttachment,
    DETERMINISTIC_ROUTING_VERSION, DiscrepancyKind, FindingCheckStatus, FindingDeclaration,
    FindingLifecycle, FindingRoute, FindingRoutingFacts, MAX_VISION_PAYLOAD_BYTES,
    MAX_VISION_PAYLOAD_FILES, PriorFindings, QaFinding, QaSeverity, QaVerdict, VisionPayload,
    VisionPayloadImage, VisionScenarioInput, VisionShortCircuit, build_vision_payload,
    compute_assessment_verdict, corroborate_finding, evaluate_vision_short_circuit, fold_verdicts,
    route_finding,
};
