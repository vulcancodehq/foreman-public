use super::*;

#[tokio::test]
async fn publish_pr_review_supersedes_approved_and_commented_preserves_humans_and_escapes_html() {
    let mock_server = MockServer::start().await;
    let github = test_github_client(&mock_server);
    let head = "a".repeat(40);
    let ev_commit = "b".repeat(40);

    let round = ReviewRoundReceipt {
        receipt_sha256: "2".repeat(64),
        review_id: "1".repeat(64),
        run: "round-1".to_owned(),
        verdict: QaVerdict::Failed,
    };
    let finding = ReviewFindingEntry {
        id: "f-1".to_owned(),
        severity: QaSeverity::High,
        body: "Injected --> <script>alert(1)</script> [link](x)".to_owned(),
        regions: ReviewFindingRegions {
            reference: PixelBox {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            actual: PixelBox {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        },
    };
    let body = format_qa_review_body(foreman_qa::ReviewBody {
        repo: "acme/app",
        pr: 5,
        head_sha: &head,
        verdict: QaVerdict::Failed,
        rounds: std::slice::from_ref(&round),
        findings: std::slice::from_ref(&finding),
        evidence_commit: Some(&ev_commit),
    })
    .unwrap();
    let json_lines: Vec<&str> = body.lines().filter(|l| l.starts_with('{')).collect();
    assert!(
        json_lines
            .iter()
            .all(|l| !l.contains("-->") && !l.contains("<script>"))
    );
    let parsed = parse_qa_review_body(&body, "acme/app", 5, &head, "CHANGES_REQUESTED").unwrap();
    assert_eq!(parsed.evidence_commit.as_deref(), Some(ev_commit.as_str()));
    assert_eq!(parsed.findings[0].body, finding.body);

    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/5"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "head": { "sha": head } })),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/5/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": 100, "state": "APPROVED", "commit_id": head, "body": body, "user": { "login": "example-qa[bot]", "type": "Bot" } },
            { "id": 101, "state": "COMMENTED", "commit_id": head, "body": body, "user": { "login": "EXAMPLE-QA[BOT]", "type": "Bot" } },
            { "id": 102, "state": "APPROVED", "commit_id": head, "body": body, "user": { "login": "example-qa[bot]", "type": "User" } },
            { "id": 103, "state": "APPROVED", "commit_id": head, "body": body, "user": { "login": "example-reviewer[bot]", "type": "Bot" } },
            { "id": 104, "state": "APPROVED", "commit_id": head, "body": body, "performed_via_github_app": { "id": 88 }, "user": { "login": "example-qa[bot]", "type": "Bot" } }
        ])))
        .mount(&mock_server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/acme/app/pulls/5/reviews/100/dismissals"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/acme/app/pulls/5/reviews/101"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/5/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 200 })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let published = publish_pr_review(
        &github,
        &SecretString::from("qa"),
        &PublishReviewRequest {
            repo: "acme/app".to_owned(),
            pr: 5,
            head_sha: head,
            qa_app_id: 77,
            qa_app_slug: Some("example-qa".to_owned()),
            rounds: vec![round],
            findings: vec![finding],
            evidence_commit: Some(ev_commit),
        },
    )
    .await
    .unwrap();
    assert_eq!(published.superseded_reviews, 2);
    assert_eq!(published.event, ReviewEvent::RequestChanges);
    assert_eq!(published.review_id_gh, 200);
}
