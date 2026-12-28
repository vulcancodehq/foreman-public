use foreman_store::test_support::{TempStore, make_pr_check_claim};
use foreman_store::{
    BUILTIN_MIGRATIONS, MeasureConclusion, MeasureDecisionRecord, MeasureTicketClaimOutcome,
    MeasureTicketClaimRequest, MeasureTicketRecord, MeasureTicketStatus,
    MeasureTicketUpdateOutcome, MeasureTicketUpdateRequest, MeasureVerdict, PassReuseQuery,
    PrCheckClaimOutcome, PrCheckConclusion, PrCheckPubStatus, PrCheckState, QaBaselineLimits,
    QaBaselineQuery, QaBaselineRecord, QaClassification, QaObligationRecord, QaObligationStatus,
    QaRunRecord, QaRunStage, QaRunVerdict, SchemaProfile, Store, StoreConfig, StoreError,
    configure_writer_connection, format_rfc3339_utc, run_migrations,
};
use rusqlite::{Connection, OpenFlags};
use tempfile::tempdir;

#[tokio::test]
async fn migration_0004_upgrades_from_0001_0003() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("upgrade.sqlite");

    {
        let mut conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .unwrap();
        configure_writer_connection(&conn).unwrap();
        let initial = run_migrations(&mut conn, &BUILTIN_MIGRATIONS[..3], 1_700_000_000).unwrap();
        assert_eq!(initial.len(), 3);
    }

    let store = Store::open_with_config(
        &db_path,
        StoreConfig {
            initial_now_unix: Some(1_700_000_500),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let applied = store.applied_migrations().await.unwrap();
    assert_eq!(applied.len(), BUILTIN_MIGRATIONS.len());
    assert_eq!(applied[3].version, 4);
    assert_eq!(applied[3].name, "0004_qa_baselines_and_runs");
    assert_eq!(applied[3].applied_at, 1_700_000_500);
    assert_eq!(applied[4].version, 5);
    assert_eq!(applied[4].name, "0005_daemon_sidecar_state");
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn qa_tables_crud_identity_guards_and_canonical_keys() {
    let store = TempStore::open().unwrap();

    let base_sha_upper = "A".repeat(40);
    let base_sha_lower = "a".repeat(40);
    let dep_a = "d".repeat(64);
    let dep_b = "e".repeat(64);

    for (dep, shot) in [(&dep_a, "b".repeat(64)), (&dep_b, "f".repeat(64))] {
        store
            .upsert_qa_baseline(QaBaselineRecord {
                repo: "VulcanCodeHQ/Foreman".to_owned(),
                base_sha: base_sha_upper.clone(),
                scenario_id: "home-screen".to_owned(),
                viewport_key: "1280x800@1x".to_owned(),
                dep_manifest_hash: dep.clone(),
                recipe_revision: "rev-1".to_owned(),
                screenshot_sha256: shot,
                artifacts_dir: "/tmp/artifacts/home".to_owned(),
                measurements_json: r#"{"lcp_ms":420}"#.to_owned(),
                created_at: 1_700_000_100,
            })
            .await
            .unwrap();
    }

    let b1 = store
        .get_qa_baseline(QaBaselineQuery {
            repo: "vulcancodehq/foreman",
            base_sha: &base_sha_lower,
            scenario_id: "home-screen",
            viewport_key: "1280x800@1x",
            dep_manifest_hash: &dep_a,
            recipe_revision: "rev-1",
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b1.repo, "vulcancodehq/foreman");
    assert_eq!(b1.base_sha, base_sha_lower);
    assert_eq!(b1.screenshot_sha256, "b".repeat(64));

    let b2 = store
        .get_qa_baseline(QaBaselineQuery {
            repo: "vulcancodehq/foreman",
            base_sha: &base_sha_lower,
            scenario_id: "home-screen",
            viewport_key: "1280x800@1x",
            dep_manifest_hash: &dep_b,
            recipe_revision: "rev-1",
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b2.screenshot_sha256, "f".repeat(64));

    let run = QaRunRecord {
        run_id: "run-001".to_owned(),
        repo: "VulcanCodeHQ/Foreman".to_owned(),
        pr: 42,
        head_sha: "C".repeat(40),
        base_sha: base_sha_upper.clone(),
        review_id: "r".repeat(64),
        stable_id: "s".repeat(64),
        run_name: "round-1".to_owned(),
        viewport_key: "1280x800@1x".to_owned(),
        dep_manifest_hash: dep_a.clone(),
        recipe_revision: "rev-1".to_owned(),
        actual_screenshot_sha256: "b".repeat(64),
        reference_screenshot_sha256: Some("b".repeat(64)),
        stage: QaRunStage::Done,
        verdict: Some(QaRunVerdict::Passed),
        reused_from_run: None,
        baseline_hit: true,
        evidence_commit: Some("E".repeat(40)),
        evidence_files_json: Some(r#"[{"path":"p/actual.png"}]"#.to_owned()),
        review_id_gh: Some(9001),
        review_url: Some(
            "https://github.com/vulcancodehq/foreman/pull/42#pullrequestreview-9001".to_owned(),
        ),
        gate_check_run_id: Some(777),
        findings_json: "[]".to_owned(),
        result_json: Some(r#"{"verdict":"passed"}"#.to_owned()),
        started_at: 1_700_000_200,
        ended_at: Some(1_700_000_215),
    };
    store.upsert_qa_run(run.clone()).await.unwrap();

    let mut next_head_run = run.clone();
    next_head_run.run_id = "run-002".to_owned();
    next_head_run.head_sha = "d".repeat(40);
    store.upsert_qa_run(next_head_run).await.unwrap();

    let mut colliding = run.clone();
    colliding.head_sha = "9".repeat(40);
    let err = store.upsert_qa_run(colliding).await.unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue {
            field: "qa_runs.run_id",
            ..
        }
    ));

    let reusable = store
        .find_latest_passing_qa_run(PassReuseQuery {
            repo: "vulcancodehq/foreman".to_owned(),
            stable_id: run.stable_id.clone(),
            base_sha: base_sha_lower.clone(),
            viewport_key: "1280x800@1x".to_owned(),
            dep_manifest_hash: dep_a.clone(),
            recipe_revision: "rev-1".to_owned(),
            actual_screenshot_sha256: "b".repeat(64),
            reference_screenshot_sha256: Some("b".repeat(64)),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reusable.run_id, "run-002");

    assert!(
        store
            .find_latest_passing_qa_run(PassReuseQuery {
                repo: "vulcancodehq/foreman".to_owned(),
                stable_id: run.stable_id.clone(),
                base_sha: base_sha_lower.clone(),
                viewport_key: "1280x800@1x".to_owned(),
                dep_manifest_hash: dep_a,
                recipe_revision: "rev-1".to_owned(),
                actual_screenshot_sha256: "b".repeat(64),
                reference_screenshot_sha256: Some("0".repeat(64)),
            })
            .await
            .unwrap()
            .is_none()
    );

    let obligation = QaObligationRecord {
        repo: "VulcanCodeHQ/Foreman".to_owned(),
        pr: 42,
        head_sha: "C".repeat(40),
        review_id: run.review_id.clone(),
        base_sha: base_sha_upper,
        classification: QaClassification::Ui,
        policy_digest: "p".repeat(64),
        override_json: None,
        delegation_json: None,
        attestation_check_id: Some(555),
        status: QaObligationStatus::Approved,
        updated_at: 1_700_000_220,
    };
    store.upsert_qa_obligation(obligation).await.unwrap();
    assert_eq!(
        store
            .get_qa_obligation("vulcancodehq/foreman", 42, &"c".repeat(40), &run.review_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        QaObligationStatus::Approved
    );

    let measure = MeasureDecisionRecord {
        repo: "VulcanCodeHQ/Foreman".to_owned(),
        pr: 42,
        head_sha: "C".repeat(40),
        declaration_identity: "m".repeat(64),
        verdict: MeasureVerdict::Passed,
        decision_digest: "f".repeat(64),
        decision_json: r#"{"verdict":"passed"}"#.to_owned(),
        check_run_id: Some(888),
        external_id: Some("pair-measure:v1:42".to_owned()),
        conclusion: Some(MeasureConclusion::Success),
        decided_at: 1_700_000_230,
    };
    store
        .upsert_measure_decision(measure.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .get_measure_decision(
                "vulcancodehq/foreman",
                42,
                &"c".repeat(40),
                &measure.declaration_identity
            )
            .await
            .unwrap()
            .unwrap()
            .conclusion,
        Some(MeasureConclusion::Success)
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn claim_pr_check_contention_sha_normalization_config_digest_and_fencing() {
    let store = TempStore::open().unwrap();
    let head_lower = "a".repeat(40);
    let head_upper = "A".repeat(40);

    let claim = |repo: &str,
                 head: &str,
                 run_id: &str,
                 cfg_commit: &str,
                 cfg_dig: &str,
                 dep: Option<String>,
                 ts: i64| {
        let mut req = make_pr_check_claim(repo, 17, head, run_id, ts);
        req.name = "pair-pr-check".to_owned();
        req.config_commit = cfg_commit.to_owned();
        req.config_digest = cfg_dig.to_owned();
        req.dep_manifest_hash = dep;
        req
    };

    let mut handles = Vec::new();
    for idx in 0..8usize {
        let s = store.clone();
        let req = claim(
            if idx % 2 == 0 { "Org/App" } else { "org/app" },
            if idx % 2 == 0 {
                &head_lower
            } else {
                &head_upper
            },
            &format!("run-{idx}"),
            &"B".repeat(40),
            &"3".repeat(64),
            Some("4".repeat(64)),
            1_700_000_300 + idx as i64,
        );
        handles.push(tokio::spawn(
            async move { s.claim_pr_check(req).await.unwrap() },
        ));
    }

    let mut claimed = Vec::new();
    let mut already_running = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            PrCheckClaimOutcome::Claimed(rec) => claimed.push(rec),
            PrCheckClaimOutcome::AlreadyRunning(_) => already_running += 1,
            PrCheckClaimOutcome::AlreadyVerified(_) => panic!("unexpected verified state"),
        }
    }
    assert_eq!(claimed.len(), 1);
    assert_eq!(already_running, 7);
    assert_eq!(claimed[0].head_sha, head_lower);

    let mut stale_worker_rec = claimed[0].clone();
    stale_worker_rec.state = PrCheckState::Interrupted;
    stale_worker_rec.ended_at = Some(1_700_000_350);
    store
        .update_pr_check_for_run(stale_worker_rec.clone())
        .await
        .unwrap();

    let retry = store
        .claim_pr_check(claim(
            "org/app",
            &head_upper,
            "run-attempt-2",
            &"b".repeat(40),
            &"3".repeat(64),
            Some("4".repeat(64)),
            1_700_000_400,
        ))
        .await
        .unwrap();
    let mut active = match retry {
        PrCheckClaimOutcome::Claimed(rec) => rec,
        other => panic!("expected Claimed, got {other:?}"),
    };
    assert_eq!(active.attempt, 2);

    let stale_err = store
        .update_pr_check_for_run(stale_worker_rec)
        .await
        .unwrap_err();
    assert!(matches!(
        stale_err,
        StoreError::NotFound {
            entity: "pr_check",
            ..
        }
    ));

    active.state = PrCheckState::Finished;
    active.conclusion = Some(PrCheckConclusion::Success);
    active.verified = true;
    active.pub_status = PrCheckPubStatus::Completed;
    active.check_run_id = Some(12345);
    active.ended_at = Some(1_700_000_450);
    store.update_pr_check_for_run(active).await.unwrap();

    let same_cfg = store
        .claim_pr_check(claim(
            "org/app",
            &head_lower,
            "run-after",
            &"b".repeat(40),
            &"3".repeat(64),
            None,
            1_700_000_500,
        ))
        .await
        .unwrap();
    assert!(matches!(same_cfg, PrCheckClaimOutcome::AlreadyVerified(_)));

    let new_cfg = store
        .claim_pr_check(claim(
            "org/app",
            &head_lower,
            "run-new-cfg",
            &"b".repeat(40),
            &"9".repeat(64),
            None,
            1_700_000_600,
        ))
        .await
        .unwrap();
    let claimed_new = match new_cfg {
        PrCheckClaimOutcome::Claimed(rec) => rec,
        other => panic!("expected re-claim on config_digest change, got {other:?}"),
    };
    assert_eq!(claimed_new.attempt, 3);

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn measure_tickets_crud_expiry_and_concurrent_single_winner_claim() {
    let store = TempStore::open().unwrap();

    let now_unix = 1_750_000_000i64;
    let now_str = format_rfc3339_utc(now_unix);
    let future_exp = format_rfc3339_utc(now_unix + 3600);
    let past_exp = format_rfc3339_utc(now_unix - 10);
    let head_sha = "a".repeat(40);

    let active_ticket = MeasureTicketRecord {
        ticket_id: "ticket-race-1".to_owned(),
        repo: "Acme/App".to_owned(),
        pr: Some(12),
        issue: Some(7),
        head_sha: head_sha.clone(),
        status: MeasureTicketStatus::Issued,
        claimed_by: None,
        payload_json: format!(r#"{{"expires_at":"{future_exp}","stage":"candidate"}}"#),
        created_at: now_str.clone(),
        updated_at: now_str.clone(),
    };
    store
        .create_measure_ticket(active_ticket.clone())
        .await
        .unwrap();

    assert!(store.create_measure_ticket(active_ticket).await.is_err());

    let expired_ticket = MeasureTicketRecord {
        ticket_id: "ticket-expired-1".to_owned(),
        repo: "acme/app".to_owned(),
        pr: None,
        issue: Some(7),
        head_sha: head_sha.clone(),
        status: MeasureTicketStatus::Issued,
        claimed_by: None,
        payload_json: format!(r#"{{"expires_at":"{past_exp}","stage":"baseline"}}"#),
        created_at: now_str.clone(),
        updated_at: now_str.clone(),
    };
    store.create_measure_ticket(expired_ticket).await.unwrap();

    let listed = store
        .list_measure_tickets("ACME/APP", Some(MeasureTicketStatus::Issued))
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed
            .iter()
            .map(|record| record.ticket_id.as_str())
            .collect::<Vec<_>>(),
        ["ticket-race-1", "ticket-expired-1"]
    );

    assert_eq!(
        store
            .claim_measure_ticket_atomic(
                MeasureTicketClaimRequest {
                    repo: "other/repo",
                    ticket_id: "ticket-race-1",
                    claimer: "worker-a",
                    now_unix,
                    now_rfc3339: &now_str,
                },
                |p, _| Ok(Ok(p.to_owned())),
            )
            .await
            .unwrap(),
        MeasureTicketClaimOutcome::WrongRepo
    );
    assert!(matches!(
        store
            .claim_measure_ticket_atomic(
                MeasureTicketClaimRequest {
                    repo: "acme/app",
                    ticket_id: "ticket-expired-1",
                    claimer: "worker-a",
                    now_unix,
                    now_rfc3339: &now_str,
                },
                |p, _| Ok(Ok(p.to_owned())),
            )
            .await
            .unwrap(),
        MeasureTicketClaimOutcome::Expired(_)
    ));

    let mut handles = Vec::new();
    for idx in 0..8usize {
        let s = store.clone();
        let ts = now_str.clone();
        handles.push(tokio::spawn(async move {
            let claimer = format!("worker-{idx}");
            let claimer_payload = claimer.clone();
            s.claim_measure_ticket_atomic(
                MeasureTicketClaimRequest {
                    repo: "acme/app",
                    ticket_id: "ticket-race-1",
                    claimer: &claimer,
                    now_unix,
                    now_rfc3339: &ts,
                },
                move |raw, _| {
                    Ok(Ok(format!(
                        r#"{{"claimed_by":"{claimer_payload}","prev":{raw}}}"#
                    )))
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            MeasureTicketClaimOutcome::Claimed(_) => winners += 1,
            MeasureTicketClaimOutcome::AlreadyClaimed(_) => conflicts += 1,
            other => panic!("unexpected claim outcome: {other:?}"),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 7);

    let conflict = store
        .update_measure_ticket_atomic(MeasureTicketUpdateRequest {
            repo: "acme/app",
            ticket_id: "ticket-race-1",
            expected_statuses: &[MeasureTicketStatus::Issued],
            next_status: MeasureTicketStatus::Imported,
            next_payload_json: r#"{"state":"imported"}"#.to_owned(),
            updated_at: format_rfc3339_utc(now_unix + 5),
        })
        .await
        .unwrap();
    assert!(matches!(
        conflict,
        MeasureTicketUpdateOutcome::StatusConflict { .. }
    ));

    let imported = store
        .update_measure_ticket_atomic(MeasureTicketUpdateRequest {
            repo: "acme/app",
            ticket_id: "ticket-race-1",
            expected_statuses: &[MeasureTicketStatus::Claimed],
            next_status: MeasureTicketStatus::Imported,
            next_payload_json: r#"{"state":"imported"}"#.to_owned(),
            updated_at: format_rfc3339_utc(now_unix + 5),
        })
        .await
        .unwrap();
    assert!(
        matches!(imported, MeasureTicketUpdateOutcome::Updated(r) if r.status == MeasureTicketStatus::Imported)
    );

    let fetched = store
        .get_measure_ticket("ticket-race-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.status, MeasureTicketStatus::Imported);

    for (tid, status, payload) in [
        (
            "ticket-status-expired",
            MeasureTicketStatus::Expired,
            format!(r#"{{"expires_at":"{future_exp}"}}"#),
        ),
        (
            "ticket-missing-exp",
            MeasureTicketStatus::Issued,
            r#"{"stage":"baseline"}"#.to_owned(),
        ),
        (
            "ticket-malformed-exp",
            MeasureTicketStatus::Issued,
            r#"{"expires_at":"not-a-timestamp"}"#.to_owned(),
        ),
    ] {
        store
            .create_measure_ticket(MeasureTicketRecord {
                ticket_id: tid.to_owned(),
                repo: "acme/app".to_owned(),
                pr: None,
                issue: Some(7),
                head_sha: head_sha.clone(),
                status,
                claimed_by: None,
                payload_json: payload,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();
        assert!(
            matches!(
                store
                    .claim_measure_ticket_atomic(
                        MeasureTicketClaimRequest {
                            repo: "acme/app",
                            ticket_id: tid,
                            claimer: "worker-z",
                            now_unix,
                            now_rfc3339: &now_str,
                        },
                        |p, _| Ok(Ok(p.to_owned())),
                    )
                    .await
                    .unwrap(),
                MeasureTicketClaimOutcome::Expired(_)
            ),
            "expected Expired for {tid}"
        );
    }

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0008_measure_pr_decisions_under_foremand_promotes_cleanly_to_full() {
    let head = "a".repeat(40);
    let decl = "d".repeat(64);

    let foremand = TempStore::open_with_profile(SchemaProfile::Foremand).unwrap();
    assert!(
        foremand
            .get_measure_decision("acme/app", 9, &head, &decl)
            .await
            .unwrap()
            .is_none()
    );
    foremand
        .upsert_measure_decision(MeasureDecisionRecord {
            repo: "Acme/App".to_owned(),
            pr: 9,
            head_sha: head.to_ascii_uppercase(),
            declaration_identity: decl.clone(),
            verdict: MeasureVerdict::Passed,
            decision_digest: "e".repeat(64),
            decision_json: r#"{"verdict":"passed"}"#.to_owned(),
            check_run_id: Some(77),
            external_id: Some("foreman-performance:v1:9".to_owned()),
            conclusion: Some(MeasureConclusion::Success),
            decided_at: 1_760_000_000,
        })
        .await
        .unwrap();
    let got = foremand
        .get_measure_decision("acme/app", 9, &head, &decl)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.check_run_id, Some(77));
    foremand.shutdown().await.unwrap();

    let full = Store::open_with_config(
        foremand.path(),
        StoreConfig::default().with_schema_profile(SchemaProfile::Full),
    )
    .unwrap();
    let after = full
        .get_measure_decision("acme/app", 9, &head, &decl)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.verdict, MeasureVerdict::Passed);
    full.shutdown().await.unwrap();
}

fn baseline(base: char, dep: &str, created_at: i64) -> QaBaselineRecord {
    QaBaselineRecord {
        repo: "acme/app".to_owned(),
        base_sha: base.to_string().repeat(40),
        scenario_id: "home".to_owned(),
        viewport_key: "desktop".to_owned(),
        dep_manifest_hash: dep.to_owned(),
        recipe_revision: "recipe".to_owned(),
        screenshot_sha256: "0".repeat(64),
        artifacts_dir: String::new(),
        measurements_json: "{}".to_owned(),
        created_at,
    }
}

#[tokio::test]
async fn baselines_beyond_either_limit_are_superseded_and_deleted_unless_rewritten() {
    let store = TempStore::open().unwrap();
    let other = |scenario_id: &str, viewport_key: &str, repo: &str, created_at| QaBaselineRecord {
        scenario_id: scenario_id.to_owned(),
        viewport_key: viewport_key.to_owned(),
        repo: repo.to_owned(),
        ..baseline('9', "dep-1", created_at)
    };
    for record in [
        baseline('a', "dep-1", 100),
        baseline('a', "dep-2", 900),
        baseline('b', "dep-1", 500),
        baseline('c', "dep-1", 500),
        baseline('d', "dep-1", 300),
        baseline('d', "dep-2", 400),
        other("home", "mobile", "acme/app", 200),
        other("removed", "desktop", "acme/app", 199),
        other("home", "desktop", "acme/other", 1),
    ] {
        store.upsert_qa_baseline(record).await.unwrap();
    }
    let limits = QaBaselineLimits {
        most_recent: 2,
        used_since: 200,
    };
    let superseded = store
        .list_superseded_qa_baselines("Acme/App", limits)
        .await
        .unwrap();
    let mut listed = superseded.clone();
    listed.sort_by_key(|row| row.created_at);
    assert_eq!(
        listed,
        [
            other("removed", "desktop", "acme/app", 199),
            baseline('d', "dep-1", 300),
            baseline('d', "dep-2", 400),
            baseline('b', "dep-1", 500),
        ]
    );

    let served_again = baseline('d', "dep-2", 401);
    store
        .upsert_qa_baseline(served_again.clone())
        .await
        .unwrap();
    store
        .delete_unchanged_qa_baselines(superseded)
        .await
        .unwrap();
    let everything = QaBaselineLimits {
        most_recent: 0,
        used_since: 0,
    };
    let mut kept = store
        .list_superseded_qa_baselines("acme/app", everything)
        .await
        .unwrap();
    kept.sort_by_key(|row| row.created_at);
    assert_eq!(
        kept,
        [
            baseline('a', "dep-1", 100),
            other("home", "mobile", "acme/app", 200),
            served_again,
            baseline('c', "dep-1", 500),
            baseline('a', "dep-2", 900),
        ]
    );
    let untouched = store
        .list_superseded_qa_baselines("acme/other", everything)
        .await
        .unwrap();
    assert_eq!(untouched.len(), 1);
    store.shutdown().await.unwrap();
}
