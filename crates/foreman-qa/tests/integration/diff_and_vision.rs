use std::collections::BTreeMap;

use foreman_github::SecretString;
use foreman_qa::test_support::{fill_rect, solid_image};
use foreman_qa::{
    AssessmentFacts, BaseEvidenceAttachment, BaselineKey, BaselineStore, FindingCheckStatus,
    FindingRoute, FindingRoutingFacts, PixelBox, QaError, QaVerdict, ReusablePassDecision,
    VisionScenarioInput, VisionShortCircuit, build_vision_payload, compute_assessment_verdict,
    encode_png_rgba, evaluate_vision_short_circuit, route_finding, sha256_hex,
};
use foreman_store::{QaBaselineRecord, Store};
use tempfile::tempdir;

#[tokio::test]
async fn decide_reuse_refuses_broken_baseline_without_matching_passing_run() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("reuse.sqlite")).unwrap();
    let bs = BaselineStore::new(store.clone());

    let key = BaselineKey {
        repo: "acme/app".to_owned(),
        base_sha: "b".repeat(40),
        scenario_id: "home".to_owned(),
        viewport_key: "1280x800".to_owned(),
    };
    let shot_sha = "c".repeat(64);
    bs.put_baseline(QaBaselineRecord {
        repo: key.repo.clone(),
        base_sha: key.base_sha.clone(),
        scenario_id: key.scenario_id.clone(),
        viewport_key: key.viewport_key.clone(),
        dep_manifest_hash: "d".repeat(64),
        recipe_revision: "v1".to_owned(),
        screenshot_sha256: shot_sha.clone(),
        artifacts_dir: "/tmp/base".to_owned(),
        measurements_json: "{}".to_owned(),
        created_at: 1_700_000_000,
    })
    .await
    .unwrap();

    let decision = bs
        .decide_reuse(
            &key,
            foreman_qa::baseline::BaselineReuse {
                stable_id: &"s".repeat(64),
                dep_manifest_hash: &"d".repeat(64),
                recipe_revision: "v1",
                actual_screenshot_sha256: Some(&shot_sha),
                reference_screenshot_sha256: Some(&"r".repeat(64)),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        decision,
        ReusablePassDecision::CompareAgainstBaseline(_)
    ));
    store.shutdown().await.unwrap();
}

#[test]
fn finding_routing_verdict_short_circuit_and_secret_redaction() {
    let base_facts = || FindingRoutingFacts {
        superseded: false.into(),
        declared: true.into(),
        check_status: FindingCheckStatus::Verified,
        tolerated: false,
        missed_earlier: false,
        pre_existing: false,
    };
    for (facts, expected) in [
        (
            FindingRoutingFacts {
                superseded: true.into(),
                ..base_facts()
            },
            FindingRoute::Superseded,
        ),
        (
            FindingRoutingFacts {
                declared: false.into(),
                ..base_facts()
            },
            FindingRoute::Undeclared,
        ),
        (
            FindingRoutingFacts {
                check_status: FindingCheckStatus::UnknownOrNonImageEvidence,
                ..base_facts()
            },
            FindingRoute::Undeclared,
        ),
        (
            FindingRoutingFacts {
                check_status: FindingCheckStatus::FailedCheck {
                    reason: "oob".to_owned(),
                },
                ..base_facts()
            },
            FindingRoute::Unverified,
        ),
        (
            FindingRoutingFacts {
                tolerated: true,
                ..base_facts()
            },
            FindingRoute::Tolerated,
        ),
        (
            FindingRoutingFacts {
                missed_earlier: true,
                ..base_facts()
            },
            FindingRoute::MissedEarlier,
        ),
        (
            FindingRoutingFacts {
                pre_existing: true,
                ..base_facts()
            },
            FindingRoute::PreExisting,
        ),
        (base_facts(), FindingRoute::Blocking),
    ] {
        assert_eq!(route_finding(&facts), expected);
    }

    let clean = AssessmentFacts {
        blocked: false.into(),
        unresolved_prior: false.into(),
        blocking_discrepancies: 0,
        answered: true.into(),
        incomplete: false,
        limitations: false,
        unverified: 0,
        decision_requested: false,
    };
    for (facts, expected) in [
        (clean, QaVerdict::Passed),
        (
            AssessmentFacts {
                blocking_discrepancies: 1,
                ..clean
            },
            QaVerdict::Failed,
        ),
        (
            AssessmentFacts {
                blocked: true.into(),
                ..clean
            },
            QaVerdict::Blocked,
        ),
        (
            AssessmentFacts {
                unresolved_prior: true.into(),
                ..clean
            },
            QaVerdict::Inconclusive,
        ),
    ] {
        assert_eq!(compute_assessment_verdict(&facts), expected);
    }

    let reference = solid_image(64, 64, [240, 240, 240, 255]);
    assert!(matches!(
        evaluate_vision_short_circuit(&reference, &reference, true).unwrap(),
        VisionShortCircuit::SkipVision {
            verdict: QaVerdict::Passed,
            ..
        }
    ));
    assert!(matches!(
        evaluate_vision_short_circuit(&reference, &reference, false).unwrap(),
        VisionShortCircuit::RunVision { .. }
    ));

    let mut amb_ref = solid_image(64, 160, [100, 100, 100, 255]);
    fill_rect(
        &mut amb_ref,
        PixelBox {
            x: 0,
            y: 40,
            width: 64,
            height: 16,
        },
        [10, 10, 10, 255],
    );
    assert!(matches!(
        evaluate_vision_short_circuit(&amb_ref, &solid_image(64, 160, [100, 100, 100, 255]), true)
            .unwrap(),
        VisionShortCircuit::RunVision { .. }
    ));

    let mut actual = reference.clone();
    fill_rect(
        &mut actual,
        PixelBox {
            x: 16,
            y: 16,
            width: 16,
            height: 16,
        },
        [20, 20, 20, 255],
    );
    let VisionShortCircuit::RunVision { diff } =
        evaluate_vision_short_circuit(&reference, &actual, true).unwrap()
    else {
        panic!("expected RunVision");
    };

    let mut private_contents = BTreeMap::new();
    private_contents.insert(
        "customer_email".to_owned(),
        SecretString::from("secret@example.com"),
    );
    let scenario = VisionScenarioInput {
        scenario_id: "checkout".to_owned(),
        review_id: "a".repeat(64),
        viewport_key: "1280x800".to_owned(),
        acceptance_details: vec!["Header stays crisp".to_owned()],
        accepted_differences: vec![],
        private_contents,
    };
    assert!(!format!("{scenario:?}").contains("secret@example.com"));

    let payload = build_vision_payload(
        &scenario,
        &reference,
        &actual,
        &diff,
        &[
            BaseEvidenceAttachment {
                label: "main".to_owned(),
                png_bytes: encode_png_rgba(&reference).unwrap(),
            },
            BaseEvidenceAttachment {
                label: "main".to_owned(),
                png_bytes: encode_png_rgba(&reference).unwrap(),
            },
        ],
    )
    .unwrap();

    let input_text = String::from_utf8(payload.input_json).unwrap();
    assert!(!input_text.contains("secret@example.com"));
    assert_eq!(
        payload
            .redacted_content_digests
            .get("customer_email")
            .map(String::as_str),
        Some(format!("sha256:{}", sha256_hex(b"secret@example.com")).as_str())
    );
    let names: Vec<&str> = payload.images.iter().map(|i| i.name.as_str()).collect();
    for expected in [
        "reference.png",
        "actual.png",
        "region-1-reference.png",
        "region-1-actual.png",
        "base-evidence-1-main.png",
        "base-evidence-2-main.png",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }

    let overflow: Vec<BaseEvidenceAttachment> = (0..130)
        .map(|i| BaseEvidenceAttachment {
            label: format!("b{i}"),
            png_bytes: vec![1, 2, 3],
        })
        .collect();
    assert!(matches!(
        build_vision_payload(&scenario, &reference, &actual, &diff, &overflow),
        Err(QaError::PayloadCapExceeded(_))
    ));
}
