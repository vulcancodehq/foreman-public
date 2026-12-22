use super::*;

#[tokio::test]
async fn evidence_upload_ref_race_advances_shas_skips_blob_reupload_and_rejects_public_or_mismatch()
{
    let mock_server = MockServer::start().await;
    let github = Arc::new(test_github_client(&mock_server));
    let img_bytes = make_png(16, 16, [10, 20, 30, 255], None);
    let planned = plan_evidence_images(&[EvidenceImageInput {
        repo_path: "acme/app/pr-5/run/actual.png".to_owned(),
        bytes: img_bytes.clone(),
        primary: true,
    }])
    .unwrap();

    Mock::given(method("GET"))
        .and(path("/repos/acme/public-ev"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "private": false,
            "default_branch": "main"
        })))
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/public-ev/git/blobs"))
        .respond_with(BlobEchoResponder)
        .expect(0)
        .mount(&mock_server)
        .await;
    assert!(matches!(
        publish_evidence_images_with(
            &github,
            &SecretString::from("ev"),
            PublishEvidenceRequest {
                evidence_repo: "acme/public-ev",
                product_repo: "acme/app",
                planned: &planned,
                upload_concurrency: 4,
            },
        )
        .await,
        Err(QaError::InvalidEvidenceRepo(_))
    ));

    let too_many: Vec<EvidenceImageInput> = (0..=MAX_EVIDENCE_IMAGES_PER_HEAD)
        .map(|i| EvidenceImageInput {
            repo_path: format!("acme/app/pr-5/run/img-{i}.png"),
            bytes: vec![i as u8],
            primary: true,
        })
        .collect();
    assert!(matches!(
        plan_evidence_images(&too_many),
        Err(QaError::EvidenceVerification(_))
    ));

    let (p1, p2) = ("1".repeat(40), "a".repeat(40));
    let (t1, t2) = ("2".repeat(40), "b".repeat(40));
    let (c1, c2) = ("3".repeat(40), "c".repeat(40));

    let ev_mocks = [
        (
            "GET",
            "/repos/acme/evidence".to_owned(),
            200,
            serde_json::json!({ "private": true, "default_branch": "main" }),
            None,
        ),
        (
            "GET",
            "/repos/acme/evidence/git/ref/heads/main".to_owned(),
            200,
            serde_json::json!({ "object": { "sha": p1 } }),
            Some(1),
        ),
        (
            "GET",
            "/repos/acme/evidence/git/ref/heads/main".to_owned(),
            200,
            serde_json::json!({ "object": { "sha": p2 } }),
            None,
        ),
        (
            "GET",
            format!("/repos/acme/evidence/git/commits/{p1}"),
            200,
            serde_json::json!({ "tree": { "sha": t1 } }),
            None,
        ),
        (
            "GET",
            format!("/repos/acme/evidence/git/commits/{p2}"),
            200,
            serde_json::json!({ "tree": { "sha": t2 } }),
            None,
        ),
        (
            "POST",
            "/repos/acme/evidence/git/trees".to_owned(),
            201,
            serde_json::json!({ "sha": t1 }),
            Some(1),
        ),
        (
            "POST",
            "/repos/acme/evidence/git/trees".to_owned(),
            201,
            serde_json::json!({ "sha": t2 }),
            None,
        ),
        (
            "POST",
            "/repos/acme/evidence/git/commits".to_owned(),
            201,
            serde_json::json!({ "sha": c1 }),
            Some(1),
        ),
        (
            "POST",
            "/repos/acme/evidence/git/commits".to_owned(),
            201,
            serde_json::json!({ "sha": c2 }),
            None,
        ),
        (
            "PATCH",
            "/repos/acme/evidence/git/refs/heads/main".to_owned(),
            422,
            serde_json::json!({ "message": "not fast forward" }),
            Some(1),
        ),
    ];
    for (verb, route, code, body, lim) in ev_mocks {
        mount_json(&mock_server, verb, &route, (code, body), lim).await;
    }
    for p in [&p1, &p2] {
        Mock::given(method("GET"))
            .and(path("/repos/acme/evidence/contents/acme/app/pr-5/run"))
            .and(query_param("ref", p.as_str()))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({ "message": "Not Found" })),
            )
            .mount(&mock_server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/repos/acme/evidence/git/blobs"))
        .respond_with(BlobEchoResponder)
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/evidence/git/refs/heads/main"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "object": { "sha": c2 } })),
        )
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/evidence/contents/acme/app/pr-5/run"))
        .and(query_param("ref", c2.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "type": "file",
                "path": "acme/app/pr-5/run/actual.png",
                "sha": planned[0].blob_sha,
                "size": img_bytes.len()
            }])),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let outcome = publish_evidence_images_with(
        &github,
        &SecretString::from("ev"),
        PublishEvidenceRequest {
            evidence_repo: "acme/evidence",
            product_repo: "acme/app",
            planned: &planned,
            upload_concurrency: 4,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.commit, c2);
    assert_eq!(outcome.uploaded_blobs, 1);

    let bad_server = MockServer::start().await;
    let bad_gh = Arc::new(test_github_client(&bad_server));
    mount_json(
        &bad_server,
        "GET",
        "/repos/acme/ev-bad",
        (
            200,
            serde_json::json!({ "private": true, "default_branch": "main" }),
        ),
        None,
    )
    .await;
    mount_json(
        &bad_server,
        "GET",
        "/repos/acme/ev-bad/git/ref/heads/main",
        (200, serde_json::json!({ "object": { "sha": p1 } })),
        None,
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/ev-bad/contents/acme/app/pr-5/run"))
        .and(query_param("ref", p1.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "type": "file",
                "path": "acme/app/pr-5/run/actual.png",
                "sha": "0".repeat(40),
                "size": img_bytes.len()
            }])),
        )
        .mount(&bad_server)
        .await;
    assert!(matches!(
        publish_evidence_images_with(
            &bad_gh,
            &SecretString::from("ev"),
            PublishEvidenceRequest {
                evidence_repo: "acme/ev-bad",
                product_repo: "acme/app",
                planned: &planned,
                upload_concurrency: 4,
            },
        )
        .await,
        Err(QaError::EvidenceVerification(_))
    ));
}

#[tokio::test]
async fn existing_immutable_evidence_is_verified_in_one_read() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let github = Arc::new(test_github_client(&server));
    let commit = "1".repeat(40);
    let png = make_png(4, 4, [12, 34, 56, 255], None);
    let planned = plan_evidence_images(&[EvidenceImageInput {
        repo_path: "run/actual.png".into(),
        bytes: png,
        primary: true,
    }])
    .unwrap();
    mount_json(
        &server,
        "GET",
        "/repos/acme/ev",
        (
            200,
            serde_json::json!({"private": true, "default_branch": "main"}),
        ),
        None,
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/repos/acme/ev/git/ref/heads/main",
        (200, serde_json::json!({"object": {"sha": commit}})),
        None,
    )
    .await;
    Mock::given(method("GET")).and(path("/repos/acme/ev/contents/run"))
        .and(query_param("ref", commit.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{
            "type": "file", "path": planned[0].path, "sha": planned[0].blob_sha, "size": planned[0].size
        }])))
        .expect(1).mount(&server).await;
    let result = publish_evidence_images_with(
        &github,
        &SecretString::from("token"),
        PublishEvidenceRequest {
            evidence_repo: "acme/ev",
            product_repo: "acme/app",
            planned: &planned,
            upload_concurrency: 2,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.commit, commit);
    assert_eq!((result.uploaded_blobs, result.reused_blobs), (0, 1));
}
