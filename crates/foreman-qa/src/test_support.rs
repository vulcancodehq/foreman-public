mod github;

pub use github::{BlobEchoResponder, MockQaBaseline, MockQaGitHub, MockQaGitHubSpec};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::{
    AppIdentities, BoxFuture, CaptureExecutor, CaptureOutput, CaptureRequest, CaptureWorkKind,
    CodeRoleJobState, DiscrepancyKind, EvidenceVerification, FindingCheckStatus,
    GateEvaluationInput, PixelBox, QaError, QaResult, QaSeverity, QaStatusInput, RawVisionFinding,
    RgbaImage, ScreenSpec, VisionAssessmentOutput, VisionAssessmentRequest, VisionAssessor,
    encode_png_rgba,
};

/// Returns a solid RGBA image filled with `rgba`.
pub fn solid_image(width: u32, height: u32, rgba: [u8; 4]) -> RgbaImage {
    RgbaImage::new(width, height, rgba.repeat((width * height) as usize)).expect("solid image")
}

/// Fills rectangle `b` inside `img` with `rgba`.
pub fn fill_rect(img: &mut RgbaImage, b: PixelBox, rgba: [u8; 4]) {
    for y in b.y..(b.y + b.height) {
        for x in b.x..(b.x + b.width) {
            let off = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
            img.pixels[off..off + 4].copy_from_slice(&rgba);
        }
    }
}

/// Generates a synthetic PNG with background `bg` and optional patched [`PixelBox`].
pub fn make_qa_png(
    width: u32,
    height: u32,
    bg: [u8; 4],
    patch: Option<(PixelBox, [u8; 4])>,
) -> Vec<u8> {
    let mut img = solid_image(width, height, bg);
    if let Some((b, color)) = patch {
        fill_rect(&mut img, b, color);
    }
    encode_png_rgba(&img).expect("encode png")
}

/// Constructs a baseline [`ScreenSpec`] with sensible test defaults.
pub fn sample_screen_spec(
    scenario_id: &str,
    review_id: String,
    stable_id: String,
    reference_png: Vec<u8>,
) -> ScreenSpec {
    ScreenSpec {
        scenario_id: scenario_id.to_owned(),
        review_id,
        stable_id,
        run_name: "round-1".to_owned(),
        viewport_key: "1280x800".to_owned(),
        capture_command: vec!["capture".to_owned()],
        timeout_secs: 30,
        reference_png,
        reference_is_passing_baseline: false,
        cached_baseline_png: None,
        acceptance_details: vec!["Detail".to_owned()],
        accepted_differences: Vec::new(),
        private_contents: BTreeMap::new(),
        recipe_path: None,
        check_id: None,
        state: None,
        steps: None,
        viewport_width: None,
        viewport_height: None,
        device_scale_factor: None,
        app_origin: None,
    }
}

/// Returns a base [`GateEvaluationInput`] with empty attestation/reviews for mutation in tables.
pub fn gate_input_base(
    head_sha: &str,
    base_sha: &str,
    ev_commit: &str,
    app_identities: AppIdentities,
) -> GateEvaluationInput {
    GateEvaluationInput {
        repo: "acme/app".to_owned(),
        pr: 1,
        head_sha: head_sha.to_owned(),
        base_sha: base_sha.to_owned(),
        app_identities,
        evidence_repo: "acme/app-evidence".to_owned(),
        attestation: None,
        pair_review_check: None,
        qa_reviews: Vec::new(),
        evidence_verification: EvidenceVerification::Verified {
            commit: ev_commit.to_owned(),
            file_count: 1,
        },
    }
}

/// Returns a base [`QaStatusInput`] for mutation in table-driven status tests.
pub fn status_input_base(
    head_sha: &str,
    base_sha: &str,
    app_identities: Option<AppIdentities>,
) -> QaStatusInput {
    QaStatusInput {
        repo: "acme/app".to_owned(),
        pr: 1,
        head_sha: head_sha.to_owned(),
        base_sha: base_sha.to_owned(),
        code_job: CodeRoleJobState::Missing,
        app_identities,
        ping_error: false,
        checks_readable: true,
        visual_qa_required_check: true,
        attestation: None,
        gate_check: None,
        qa_reviews: Vec::new(),
    }
}

/// Configurable mock [`CaptureExecutor`] shared across `foreman-qa` and `foreman-qad` tests.
pub struct MockCapture {
    pub screenshots: BTreeMap<String, Vec<u8>>,
    pub total_calls: AtomicUsize,
    pub base_calls: AtomicUsize,
    pub fail_base: bool,
    pub timeout: bool,
    pub fail_err: bool,
    pub measurements_json: String,
    pub stdout_summary: String,
    pub active_captures: Arc<AtomicUsize>,
}

impl MockCapture {
    pub fn new(screenshots: BTreeMap<String, Vec<u8>>) -> Self {
        Self {
            screenshots,
            total_calls: AtomicUsize::new(0),
            base_calls: AtomicUsize::new(0),
            fail_base: false,
            timeout: false,
            fail_err: false,
            measurements_json: "{}".to_owned(),
            stdout_summary: "ok".to_owned(),
            active_captures: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl CaptureExecutor for MockCapture {
    fn execute_capture<'a>(
        &'a self,
        request: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>> {
        Box::pin(async move {
            self.active_captures.fetch_add(1, Ordering::SeqCst);
            self.total_calls.fetch_add(1, Ordering::SeqCst);
            if request.work_kind == CaptureWorkKind::ScreenBase {
                self.base_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_base {
                    self.active_captures.fetch_sub(1, Ordering::SeqCst);
                    return Ok(CaptureOutput {
                        exit_code: 1,
                        timed_out: false,
                        screenshot_png: Some(make_qa_png(8, 8, [0, 0, 0, 255], None)),
                        measurements_json: None,
                        stdout_summary: "base failed".to_owned(),
                        artifacts_dir: None,
                    });
                }
            }
            if self.fail_err {
                self.active_captures.fetch_sub(1, Ordering::SeqCst);
                return Err(QaError::Capture("injected capture error".to_owned()));
            }
            let out = CaptureOutput {
                exit_code: if self.timeout { 124 } else { 0 },
                timed_out: self.timeout,
                screenshot_png: self.screenshots.get(&request.scenario_id).cloned(),
                measurements_json: Some(self.measurements_json.clone()),
                stdout_summary: self.stdout_summary.clone(),
                artifacts_dir: Some("/tmp/mock".to_owned()),
            };
            self.active_captures.fetch_sub(1, Ordering::SeqCst);
            Ok(out)
        })
    }
}

/// Configurable mock [`VisionAssessor`] shared across `foreman-qa` and `foreman-qad` tests.
pub struct MockVision {
    pub calls: AtomicUsize,
    pub fail_scenarios: Vec<String>,
    pub capture_in_flight_seen: AtomicBool,
    pub active_captures: Arc<AtomicUsize>,
    pub finding_box: PixelBox,
}

impl MockVision {
    pub fn new(fail_scenarios: Vec<String>, active_captures: Arc<AtomicUsize>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_scenarios,
            capture_in_flight_seen: AtomicBool::new(false),
            active_captures,
            finding_box: PixelBox {
                x: 8,
                y: 8,
                width: 16,
                height: 16,
            },
        }
    }
}

impl VisionAssessor for MockVision {
    fn assess<'a>(
        &'a self,
        request: &'a VisionAssessmentRequest,
    ) -> BoxFuture<'a, QaResult<VisionAssessmentOutput>> {
        Box::pin(async move {
            if self.active_captures.load(Ordering::SeqCst) > 0 {
                self.capture_in_flight_seen.store(true, Ordering::SeqCst);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            let findings = if self.fail_scenarios.contains(&request.scenario_id) {
                vec![RawVisionFinding {
                    id: format!("{}-f1", request.scenario_id),
                    detail_id: "detail-1".to_owned(),
                    kind: DiscrepancyKind::Content,
                    severity: QaSeverity::High,
                    expected: "Original header".to_owned(),
                    actual: "Altered header".to_owned(),
                    correction: "Restore header".to_owned(),
                    reference_region: self.finding_box,
                    actual_region: self.finding_box,
                    superseded: false.into(),
                    declared: true.into(),
                    check_status: FindingCheckStatus::Verified,
                    tolerated: false,
                    missed_earlier: false,
                    pre_existing: false,
                }]
            } else {
                Vec::new()
            };
            Ok(VisionAssessmentOutput {
                answered: true,
                blocked: false.into(),
                incomplete: false.into(),
                limitations: false,
                unresolved_prior: false.into(),
                decision_requested: false,
                findings,
            })
        })
    }
}
