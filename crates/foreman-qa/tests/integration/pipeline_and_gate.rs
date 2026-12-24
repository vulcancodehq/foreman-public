mod baseline_files;
mod evidence;
mod gate;
mod history;
mod pr_check;
mod review;
mod screens;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use foreman_github::{GitHubClient, GovernorConfig, SecretString};
use foreman_qa::test_support::{
    BlobEchoResponder, MockCapture, MockQaBaseline, MockQaGitHub, MockQaGitHubSpec, MockVision,
    gate_input_base, make_qa_png as make_png, sample_screen_spec, status_input_base,
};
use foreman_qa::{
    AppIdentities, CaptureExecutor, CodeRoleJobState, EvidenceImageInput, EvidenceVerification,
    GateCheckSnapshot, GateConclusion, LackReason, MAX_EVIDENCE_IMAGES_PER_HEAD,
    PairReviewCheckSummary, PipelineConfig, PixelBox, PrCheckOutcome, PrCheckRequest,
    PrCheckRunMode, PublishEvidenceRequest, PublishReviewRequest, QaError, QaPipeline,
    QaReviewSummary, QaSeverity, QaVerdict, ReviewEvent, ReviewFindingEntry, ReviewFindingRegions,
    ReviewRoundReceipt, RoleState, VisionAssessor, VisualAttestation, encode_png_rgba,
    evaluate_qa_gate, evaluate_qa_status, format_qa_review_body, git_blob_sha1,
    parse_qa_review_body, plan_evidence_images, publish_evidence_images_with, publish_pr_review,
    run_pr_check, sha256_hex,
};
use foreman_store::{
    PrCheckConclusion, PrCheckPubStatus, PrCheckState, QaBaselineRecord, QaClassification,
    QaObligationStatus, Store,
};
use tempfile::tempdir;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn mount_json(
    server: &MockServer,
    verb: &str,
    p: &str,
    (status, body): (u16, serde_json::Value),
    up_to: Option<u64>,
) {
    let mut m = Mock::given(method(verb))
        .and(path(p))
        .respond_with(ResponseTemplate::new(status).set_body_json(body));
    if let Some(n) = up_to {
        m = m.up_to_n_times(n);
    }
    m.mount(server).await;
}

fn test_github_client(mock_server: &MockServer) -> GitHubClient {
    GitHubClient::builder()
        .api_base_url(mock_server.uri())
        .governor_config(GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        })
        .build()
        .unwrap()
}
