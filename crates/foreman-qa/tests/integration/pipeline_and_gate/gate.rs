use foreman_contract::gates::{
    GATE_CODE_REVIEW, GATE_VISUAL_QA, GateState, GateStatus, VerificationGate, all_gates_passed,
};
use foreman_qa::{QaReviewAuthorPin, QaStatusInput, list_pr_reviews_paginated};
use serde_json::json;

use super::*;

#[test]
fn code_status_projects_only_the_pinned_reviewer_check() {
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let ids = AppIdentities {
        qa_app_id: 101,
        reviewer_app_id: 202,
        foreman_app_id: 303,
    };
    for (app, check_head, status, conclusion, expected, verdict) in [
        (
            202,
            &head,
            "completed",
            Some("success"),
            RoleState::Approved,
            Some("approved"),
        ),
        (202, &head, "in_progress", None, RoleState::Pending, None),
        (
            202,
            &head,
            "completed",
            Some("failure"),
            RoleState::ChangesRequested,
            Some("failure"),
        ),
        (
            202,
            &base,
            "completed",
            Some("success"),
            RoleState::Stale,
            None,
        ),
        (
            999,
            &head,
            "completed",
            Some("success"),
            RoleState::Missing,
            None,
        ),
    ] {
        let mut input = status_input_base(&head, &base, Some(ids));
        input.code_job = CodeRoleJobState::GitHubCheck(PairReviewCheckSummary {
            head_sha: check_head.clone(),
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
            author_app_id: app,
        });
        let code = evaluate_qa_status(&input).code;
        assert_eq!(code.state, expected);
        assert_eq!(code.verdict.as_deref(), verdict);
        assert_eq!(code.round, None);
        assert_eq!(
            code.lacks.first().map(|lack| lack.reason),
            (expected != RoleState::Approved).then_some(LackReason::CodeReview)
        );
    }
}

#[tokio::test]
async fn qa_gate_and_status_enforce_security_boundaries_and_fail_closed() {
    let (head, base, ev_commit) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let ids = AppIdentities {
        qa_app_id: 101,
        reviewer_app_id: 202,
        foreman_app_id: 303,
    };

    for (q, r, f) in [(1, 1, 3), (1, 2, 1), (1, 2, 2), (0, 2, 3)] {
        let bad = AppIdentities {
            qa_app_id: q,
            reviewer_app_id: r,
            foreman_app_id: f,
        };
        let err = evaluate_qa_gate(&gate_input_base(&head, &base, &ev_commit, bad)).unwrap_err();
        assert!(matches!(err, QaError::AppIdentityCollision(_)));
        let st = evaluate_qa_status(&status_input_base(&head, &base, Some(bad)));
        assert!(!st.decided);
        assert_eq!(st.qa.lacks[0].reason, LackReason::QaDelegation);
    }

    let mut same_repo = gate_input_base(&head, &base, &ev_commit, ids);
    same_repo.repo = "Acme/App".to_owned();
    same_repo.evidence_repo = "acme/app".to_owned();
    assert!(matches!(
        evaluate_qa_gate(&same_repo),
        Err(QaError::InvalidEvidenceRepo(_))
    ));

    let round = ReviewRoundReceipt {
        receipt_sha256: "2".repeat(64),
        review_id: "1".repeat(64),
        run: "round-1".to_owned(),
        verdict: QaVerdict::Passed,
    };
    let review_body = format_qa_review_body(foreman_qa::ReviewBody {
        repo: "acme/app",
        pr: 7,
        head_sha: &head,
        verdict: QaVerdict::Passed,
        rounds: &[round],
        findings: &[],
        evidence_commit: Some(&ev_commit),
    })
    .unwrap();
    let qa_rev = QaReviewSummary {
        id: 10,
        commit_id: head.clone(),
        state: "APPROVED".to_owned(),
        body: review_body,
        author_app_id: ids.qa_app_id,
    };
    let valid_att = VisualAttestation {
        head_sha: head.clone(),
        base_sha: base.clone(),
        classification: QaClassification::Ui,
        policy_digest: "p".repeat(64),
        obligations: vec!["1".repeat(64)],
        override_policy_digest: None,
        delegated: false,
        author_app_id: ids.foreman_app_id,
        external_id: format!("foreman-visual-attest:v1:7:{head}"),
    };
    let pair_ok = PairReviewCheckSummary {
        head_sha: head.clone(),
        status: "completed".to_owned(),
        conclusion: Some("success".to_owned()),
        author_app_id: ids.reviewer_app_id,
    };

    let mut empty_override = gate_input_base(&head, &base, &ev_commit, ids);
    empty_override.pr = 7;
    empty_override.attestation = Some(VisualAttestation {
        policy_digest: String::new(),
        override_policy_digest: Some(String::new()),
        ..valid_att.clone()
    });
    assert_ne!(
        evaluate_qa_gate(&empty_override).unwrap().conclusion,
        GateConclusion::Success
    );

    let mut spoofed_att = gate_input_base(&head, &base, &ev_commit, ids);
    spoofed_att.pr = 7;
    spoofed_att.attestation = Some(VisualAttestation {
        classification: QaClassification::NonUi,
        obligations: vec![],
        author_app_id: 999,
        ..valid_att.clone()
    });

    let mut unverified = gate_input_base(&head, &base, &ev_commit, ids);
    unverified.pr = 7;
    unverified.attestation = Some(valid_att.clone());
    unverified.pair_review_check = Some(pair_ok.clone());
    unverified.qa_reviews = vec![qa_rev.clone()];
    unverified.evidence_verification = EvidenceVerification::Unverified {
        reason: "hash_mismatch".to_owned(),
    };

    for (name, input, expected_conclusion) in [
        ("spoofed_att", spoofed_att, GateConclusion::ActionRequired),
        ("unverified_ev", unverified, GateConclusion::Failure),
    ] {
        let eval = evaluate_qa_gate(&input).unwrap();
        assert_eq!(eval.conclusion, expected_conclusion, "case {name}");
    }

    let server = MockServer::start().await;
    let github = test_github_client(&server);
    let token = SecretString::from("qa");
    let mut input = gate_input_base(&head, &base, &ev_commit, ids);
    input.pr = 7;
    input.attestation = Some(valid_att.clone());
    input.pair_review_check = Some(pair_ok);
    let review = |id, user| {
        json!({
            "id": id, "commit_id": head, "state": "APPROVED", "body": qa_rev.body, "user": user,
        })
    };
    let bot = json!({ "login": "Example-QA[BoT]", "type": "Bot" });
    let positive = review(10, bot.clone());
    let mut explicit_qa = review(10, serde_json::Value::Null);
    explicit_qa["performed_via_github_app"] = json!({ "id": ids.qa_app_id });
    let mut explicit_reviewer = positive.clone();
    explicit_reviewer["performed_via_github_app"] = json!({ "id": ids.reviewer_app_id });
    let verified = Some("example-qa");
    let pass = (GateConclusion::Success, &[][..]);
    let missing = (GateConclusion::InProgress, &["qa_review_missing"][..]);
    let multiple = (GateConclusion::Failure, &["multiple_live_qa_reviews"][..]);
    for (name, slug, reviews, (conclusion, reasons)) in [
        ("verified bot", verified, vec![positive.clone()], pass),
        (
            "two live bot reviews",
            verified,
            vec![positive.clone(), review(11, bot)],
            multiple,
        ),
        ("no verified slug", None, vec![positive], missing),
        ("explicit QA App ID", None, vec![explicit_qa], pass),
        (
            "explicit reviewer App ID",
            verified,
            vec![explicit_reviewer],
            missing,
        ),
        (
            "human",
            verified,
            vec![review(
                10,
                json!({"login": "example-qa[bot]", "type": "User"}),
            )],
            missing,
        ),
        (
            "different bot",
            verified,
            vec![review(
                10,
                json!({"login": "example-reviewer[bot]", "type": "Bot"}),
            )],
            missing,
        ),
        (
            "unknown user type",
            verified,
            vec![review(10, json!({"login": "example-qa[bot]"}))],
            missing,
        ),
        (
            "malformed slug",
            Some("example_qa"),
            vec![review(
                10,
                json!({"login": "example_qa[bot]", "type": "Bot"}),
            )],
            missing,
        ),
    ] {
        mount_json(
            &server,
            "GET",
            "/repos/acme/app/pulls/7/reviews",
            (200, json!(reviews)),
            Some(1),
        )
        .await;
        input.qa_reviews = list_pr_reviews_paginated(
            &github,
            &token,
            &input.repo,
            input.pr,
            QaReviewAuthorPin {
                app_id: ids.qa_app_id,
                slug,
            },
        )
        .await
        .unwrap();
        let eval = evaluate_qa_gate(&input).unwrap();
        assert_eq!(eval.conclusion, conclusion, "case {name}");
        assert_eq!(eval.reasons, reasons, "case {name}");
    }

    for (author_app_id, reason, expected_decided, expected_state, expect_gate_none) in [
        (
            ids.qa_app_id,
            "evidence_readback_unverified",
            false,
            RoleState::ChangesRequested,
            false,
        ),
        (9999, "spoofed", true, RoleState::Approved, true),
    ] {
        let mut st_in = status_input_base(&head, &base, Some(ids));
        st_in.pr = 7;
        st_in.code_job = CodeRoleJobState::Finished {
            head_sha: head.clone(),
            round: 1,
            approved: true,
            verdict: Some("approve".to_owned()),
            reviewer_approved_on_github: true,
        };
        st_in.attestation = Some(valid_att.clone());
        st_in.qa_reviews = vec![qa_rev.clone()];
        st_in.gate_check = Some(GateCheckSnapshot {
            head_sha: head.clone(),
            conclusion: GateConclusion::Failure,
            reasons: vec![reason.to_owned()],
            author_app_id,
        });
        let st = evaluate_qa_status(&st_in);
        assert_eq!(st.decided, expected_decided);
        assert_eq!(st.qa.state, expected_state);
        assert_eq!(st.qa.gate.is_none(), expect_gate_none);
    }

    let checks_unreadable = QaStatusInput {
        checks_readable: false,
        visual_qa_required_check: false,
        ..status_input_base(&head, &base, Some(ids))
    };
    let stale_code_review = QaStatusInput {
        code_job: CodeRoleJobState::Finished {
            head_sha: base.clone(),
            round: 1,
            approved: true,
            verdict: None,
            reviewer_approved_on_github: true,
        },
        ..status_input_base(&head, &base, Some(ids))
    };
    let code_changes_requested = QaStatusInput {
        code_job: CodeRoleJobState::Finished {
            head_sha: head.clone(),
            round: 1,
            approved: false,
            verdict: None,
            reviewer_approved_on_github: false,
        },
        ..status_input_base(&head, &base, Some(ids))
    };
    for (input, gate_id, expected_state, lack) in [
        (
            checks_unreadable,
            GATE_VISUAL_QA,
            GateState::Blocked,
            LackReason::CheckRunsUnreadable,
        ),
        (
            status_input_base(&head, &base, None),
            GATE_VISUAL_QA,
            GateState::Blocked,
            LackReason::QaDelegation,
        ),
        (
            stale_code_review,
            GATE_CODE_REVIEW,
            GateState::Pending,
            LackReason::CodeReview,
        ),
        (
            code_changes_requested,
            GATE_CODE_REVIEW,
            GateState::ChangesRequested,
            LackReason::CodeReview,
        ),
    ] {
        let gates = evaluate_qa_status(&input).verification_gates();
        let gate = gates
            .iter()
            .find(|gate| gate.gate.gate_id == gate_id)
            .unwrap();
        assert_eq!(gate.state, expected_state, "{gate_id}: {lack:?}");
        assert_eq!(gate.lacks, [<&str>::from(lack)]);
    }
}

#[test]
fn shared_gate_status_retains_pair_status_wire_shape() {
    let head = "a".repeat(40);
    let mut input = status_input_base(&head, &"b".repeat(40), None);
    input.visual_qa_required_check = false;
    input.code_job = CodeRoleJobState::Finished {
        head_sha: head.clone(),
        round: 1,
        approved: true,
        verdict: Some("approved".into()),
        reviewer_approved_on_github: false,
    };

    let status = evaluate_qa_status(&input);
    let mut gates = status.verification_gates();
    assert_eq!(
        gates
            .iter()
            .map(|gate| (gate.gate.gate_id.as_str(), gate.state))
            .collect::<Vec<_>>(),
        [
            (GATE_CODE_REVIEW, GateState::Passed),
            (GATE_VISUAL_QA, GateState::Waived)
        ],
    );
    assert!(all_gates_passed(&gates));
    gates.push(GateStatus {
        gate: VerificationGate {
            gate_id: "accessibility".into(),
            check_name: "Accessibility".into(),
        },
        head_sha: Some(head.clone()),
        state: GateState::Pending,
        lacks: vec!["check_missing".into()],
        artifacts_url: None,
    });
    assert!(!all_gates_passed(&gates));
    assert_eq!(
        serde_json::to_value(status).unwrap(),
        serde_json::json!({
            "version": 1, "repo": "acme/app", "pr": 1, "head_sha": head, "decided": true,
            "code": { "required": true, "state": "approved", "verdict": "approved", "round": 1, "head_sha": head, "lacks": [] },
            "qa": { "required": false, "state": "not_required", "verdict": null, "round": null, "head_sha": null,
                "findings": [], "gate": null, "lacks": []
            },
            "outstanding": []
        })
    );
}
