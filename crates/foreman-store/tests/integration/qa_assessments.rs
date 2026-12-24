use foreman_protocol::observability::{
    AssessmentStatus, AssessmentTargetKind, CaptureStatus, CorrelationSource, QaPhases,
    ScreenPhase, ScreenStatus,
};
use foreman_store::test_support::TempStore;
use foreman_store::{
    AssessmentOutcome, NewQaAssessment, NewQaAssessmentScreen, QaAssessmentEnd, QaAssessmentFilter,
    QaAssessmentPosition, QaRunVerdict, SchemaProfile, ScreenResult, UnfinishedScreen,
    interrupt_qa_assessments_on,
};

fn store() -> TempStore {
    TempStore::open_with_profile(SchemaProfile::Qad).unwrap()
}

fn assessment(id: &str, started_at_ms: i64, scenarios: &[&str]) -> NewQaAssessment {
    NewQaAssessment {
        assessment_id: id.into(),
        request_task_id: format!("task-{id}"),
        repo: "acme/app".into(),
        pr: 7,
        head_sha: "head".into(),
        base_sha: "base".into(),
        target_kind: AssessmentTargetKind::PrScreens,
        corr_issue: None,
        corr_attempt_id: None,
        harness: None,
        model: None,
        effort: None,
        started_at_ms,
        screens: scenarios
            .iter()
            .map(|scenario| NewQaAssessmentScreen {
                scenario_id: (*scenario).into(),
                review_id: "review".into(),
                run_name: "run".into(),
                viewport_key: "desktop".into(),
            })
            .collect(),
    }
}

fn end(outcome: AssessmentOutcome) -> QaAssessmentEnd {
    QaAssessmentEnd {
        outcome,
        ended_at_ms: 50,
        duration_ms: Some(40),
        phases: QaPhases::default(),
        capture_status: CaptureStatus::Complete,
        transcript_bytes: Some(10),
        bytes_dropped: Some(0),
    }
}

fn failed(phase: ScreenPhase) -> ScreenResult {
    ScreenResult::Failed {
        phase: Some(phase),
        error_code: "capture_failed",
    }
}

#[tokio::test]
async fn an_assessment_ends_as_its_screens_did() {
    use AssessmentOutcome::{AlreadyAssessed, Finished};
    use QaRunVerdict::{Blocked, Failed, Inconclusive, Passed};
    use ScreenResult::Assessed;
    let store = store();
    let refused = |publishing| AssessmentOutcome::Failed {
        error_code: "github_error".into(),
        publishing,
    };
    let cancelled = || AssessmentOutcome::Cancelled {
        error_code: "cancelled".into(),
        publishing: false,
    };
    type Screens = Vec<Option<ScreenResult>>;
    let cases: Vec<(
        Screens,
        AssessmentOutcome,
        AssessmentStatus,
        Vec<ScreenStatus>,
    )> = vec![
        (vec![], Finished, AssessmentStatus::Skipped, vec![]),
        (
            vec![
                Some(Assessed(Passed)),
                Some(Assessed(Failed)),
                Some(Assessed(Blocked)),
                Some(Assessed(Inconclusive)),
            ],
            Finished,
            AssessmentStatus::Completed,
            vec![
                ScreenStatus::Completed,
                ScreenStatus::Completed,
                ScreenStatus::Blocked,
                ScreenStatus::Inconclusive,
            ],
        ),
        (
            vec![
                Some(Assessed(Passed)),
                Some(failed(ScreenPhase::Vision)),
                None,
            ],
            refused(false),
            AssessmentStatus::Partial,
            vec![
                ScreenStatus::Completed,
                ScreenStatus::Failed,
                ScreenStatus::Skipped,
            ],
        ),
        (
            vec![None],
            refused(false),
            AssessmentStatus::Failed,
            vec![ScreenStatus::Skipped],
        ),
        (
            vec![Some(Assessed(Passed))],
            refused(true),
            AssessmentStatus::Failed,
            vec![ScreenStatus::Completed],
        ),
        (
            vec![Some(Assessed(Passed)), None],
            cancelled(),
            AssessmentStatus::Cancelled,
            vec![ScreenStatus::Completed, ScreenStatus::Skipped],
        ),
        (
            vec![None, None],
            AlreadyAssessed,
            AssessmentStatus::AlreadyAssessed,
            vec![ScreenStatus::AlreadyAssessed; 2],
        ),
    ];
    for (n, (results, outcome, status, screens)) in cases.into_iter().enumerate() {
        let id = format!("a{n}");
        let scenarios = vec!["home"; results.len()];
        store
            .insert_qa_assessment(assessment(&id, 10, &scenarios))
            .await
            .unwrap();
        for (index, result) in (0..).zip(results) {
            if let Some(result) = result {
                store.start_qa_screen(&id, index).await.unwrap();
                let finished = store.finish_qa_screen(&id, index, result, true);
                finished.await.unwrap();
            }
        }
        let publishing = matches!(
            outcome,
            AssessmentOutcome::Failed {
                publishing: true,
                ..
            }
        );
        store.finish_qa_assessment(&id, end(outcome)).await.unwrap();
        let detail = store.qa_assessment_detail(&id).await.unwrap().unwrap();
        assert_eq!(detail.assessment.status, status, "{id}");
        assert_eq!(detail.assessment.duration_ms, Some(40));
        let found: Vec<_> = detail.screens.iter().map(|screen| screen.status).collect();
        assert_eq!(found, screens, "{id}");
        if publishing {
            assert_eq!(detail.screens[0].failing_phase, Some(ScreenPhase::Publish));
            assert_eq!(detail.screens[0].verdict.as_deref(), Some("passed"));
        }
    }
    let counted = store.qa_assessment_detail("a1").await.unwrap().unwrap();
    let counted = counted.assessment;
    assert_eq!(
        (
            counted.screens_total,
            counted.screens_passed,
            counted.screens_failed,
            counted.vision_invoked
        ),
        (4, 1, 1, 4)
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cut_off_screen_keeps_its_step_and_a_late_result_changes_nothing() {
    let store = store();
    let new = assessment("a", 10, &["running", "pending"]);
    store.insert_qa_assessment(new).await.unwrap();
    store.start_qa_screen("a", 0).await.unwrap();
    let ended = end(AssessmentOutcome::Cancelled {
        error_code: "cancelled".into(),
        publishing: false,
    });
    let cut_off = UnfinishedScreen {
        index: 0,
        phase: Some(ScreenPhase::Vision),
        vision_invoked: true,
    };
    store.cut_off_qa_screens("a", vec![cut_off]).await.unwrap();
    store.finish_qa_assessment("a", ended).await.unwrap();
    let before = store.qa_assessment_detail("a").await.unwrap().unwrap();
    let [cut, waiting] = before.screens.as_slice() else {
        panic!("{before:?}")
    };
    assert_eq!(
        (cut.status, cut.failing_phase, cut.vision_invoked),
        (ScreenStatus::Cancelled, Some(ScreenPhase::Vision), true)
    );
    assert_eq!(
        (
            waiting.status,
            waiting.failing_phase,
            waiting.vision_invoked
        ),
        (ScreenStatus::Skipped, None, false)
    );
    assert_eq!(before.assessment.vision_invoked, 1);

    let late = ScreenResult::Assessed(QaRunVerdict::Passed);
    let late = store.finish_qa_screen("a", 0, late, true).await.unwrap();
    assert_eq!(late, None);
    store
        .cut_off_qa_screens(
            "a",
            vec![UnfinishedScreen {
                phase: None,
                ..cut_off
            }],
        )
        .await
        .unwrap();
    store.start_qa_screen("a", 1).await.unwrap();
    let again = end(AssessmentOutcome::Finished);
    store.finish_qa_assessment("a", again).await.unwrap();
    let after = store.qa_assessment_detail("a").await.unwrap().unwrap();
    assert_eq!(after, before);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_ends_only_what_was_unfinished() {
    let store = store();
    let new = assessment("stale", 10, &["done", "failed", "running", "pending"]);
    store.insert_qa_assessment(new).await.unwrap();
    for index in 0..3 {
        store.start_qa_screen("stale", index).await.unwrap();
    }
    let blocked = ScreenResult::Assessed(QaRunVerdict::Blocked);
    store
        .finish_qa_screen("stale", 0, blocked, true)
        .await
        .unwrap();
    let result = failed(ScreenPhase::CaptureBase);
    store
        .finish_qa_screen("stale", 1, result, false)
        .await
        .unwrap();
    let settled = assessment("settled", 11, &["done"]);
    store.insert_qa_assessment(settled).await.unwrap();
    let passed = ScreenResult::Assessed(QaRunVerdict::Passed);
    store
        .finish_qa_screen("settled", 0, passed, false)
        .await
        .unwrap();
    let mut still_open = end(AssessmentOutcome::Finished);
    still_open.capture_status = CaptureStatus::Active;
    store
        .finish_qa_assessment("settled", still_open)
        .await
        .unwrap();

    let interrupted = store.write_tx(interrupt_qa_assessments_on).await.unwrap();
    assert_eq!(interrupted, 1);
    let stale = store.qa_assessment_detail("stale").await.unwrap().unwrap();
    assert_eq!(stale.assessment.status, AssessmentStatus::Interrupted);
    assert_eq!(stale.assessment.capture_status, CaptureStatus::Interrupted);
    assert_eq!(stale.assessment.duration_ms, None);
    let statuses: Vec<_> = stale.screens.iter().map(|screen| screen.status).collect();
    assert_eq!(
        statuses,
        [
            ScreenStatus::Blocked,
            ScreenStatus::Failed,
            ScreenStatus::Interrupted,
            ScreenStatus::Cancelled
        ]
    );
    assert_eq!(stale.screens[0].verdict.as_deref(), Some("blocked"));
    assert_eq!(
        stale.screens[1].failing_phase,
        Some(ScreenPhase::CaptureBase)
    );
    let settled = store
        .qa_assessment_detail("settled")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.assessment.status, AssessmentStatus::Completed);
    assert_eq!(
        settled.assessment.capture_status,
        CaptureStatus::Interrupted
    );
    assert_eq!(settled.assessment.duration_ms, Some(40));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn assessments_are_listed_newest_first_and_found_by_what_they_were_about() {
    let store = store();
    for (id, started, scenarios) in [
        ("c", 20, vec!["home"]),
        ("a", 30, vec!["home", "home", "cart"]),
        ("b", 20, vec!["cart"]),
        ("d", 10, vec![]),
        ("later", 99, vec!["home"]),
    ] {
        let mut new = assessment(id, started, &scenarios);
        if id == "b" {
            new.corr_issue = Some(41);
            new.corr_attempt_id = Some("attempt".into());
            new.target_kind = AssessmentTargetKind::DefaultBranch;
        }
        store.insert_qa_assessment(new).await.unwrap();
    }
    let none = QaAssessmentFilter::default;
    let mut after = None;
    let mut seen = Vec::new();
    loop {
        let page = store
            .list_qa_assessments(none(), 50, after, 1)
            .await
            .unwrap();
        let Some(row) = page.into_iter().next() else {
            break;
        };
        after = Some(QaAssessmentPosition {
            started_at_ms: row.started_at_ms,
            assessment_id: row.assessment_id.clone(),
        });
        seen.push(row);
    }
    let ids: Vec<_> = seen.iter().map(|row| row.assessment_id.as_str()).collect();
    assert_eq!(ids, ["a", "c", "b", "d"]);
    assert_eq!(seen[2].corr_source, Some(CorrelationSource::FounderHint));
    assert_eq!(seen[0].corr_source, None);
    let scenario = |id: &str| Some(id.to_owned());
    for (filter, expected) in [
        (
            QaAssessmentFilter {
                scenario_id: scenario("home"),
                ..none()
            },
            vec!["a", "c"],
        ),
        (
            QaAssessmentFilter {
                scenario_id: scenario("cart"),
                ..none()
            },
            vec!["a", "b"],
        ),
        (
            QaAssessmentFilter {
                scenario_id: scenario("hom"),
                ..none()
            },
            vec![],
        ),
        (
            QaAssessmentFilter {
                issue: Some(41),
                ..none()
            },
            vec!["b"],
        ),
        (
            QaAssessmentFilter {
                attempt_id: Some("attempt".into()),
                ..none()
            },
            vec!["b"],
        ),
        (
            QaAssessmentFilter {
                pr: Some(8),
                ..none()
            },
            vec![],
        ),
        (
            QaAssessmentFilter {
                repo: Some("acme/other".into()),
                ..none()
            },
            vec![],
        ),
        (
            QaAssessmentFilter {
                since_ms: Some(20),
                ..none()
            },
            vec!["a", "c", "b"],
        ),
        (
            QaAssessmentFilter {
                assessment_id: Some("d".into()),
                ..none()
            },
            vec!["d"],
        ),
        (
            QaAssessmentFilter {
                target_kind: Some(AssessmentTargetKind::DefaultBranch),
                ..none()
            },
            vec!["b"],
        ),
    ] {
        let found = store.list_qa_assessments(filter.clone(), 50, None, 9).await;
        let found = found.unwrap();
        let found: Vec<_> = found.iter().map(|row| row.assessment_id.as_str()).collect();
        assert_eq!(found, expected, "{filter:?}");
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn retention_deletes_ended_assessments_with_their_screens() {
    let store = store();
    for id in ["old", "running", "open"] {
        let new = assessment(id, 10, &["home"]);
        store.insert_qa_assessment(new).await.unwrap();
    }
    let finished = end(AssessmentOutcome::Finished);
    store
        .finish_qa_assessment("old", finished.clone())
        .await
        .unwrap();
    let mut open = finished;
    open.capture_status = CaptureStatus::Active;
    store.finish_qa_assessment("open", open).await.unwrap();
    assert_eq!(store.prune_qa_assessments(49).await.unwrap(), 0);
    assert_eq!(store.prune_qa_assessments(50).await.unwrap(), 1);
    let screens: i64 = store
        .read(|conn| {
            let sql = "SELECT COUNT(*) FROM qa_assessment_screens";
            Ok(conn.query_row(sql, [], |row| row.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(screens, 2);
    store.shutdown().await.unwrap();
}
