use foreman_protocol::observability::{
    ClosureFollowupResolution, ClosureFollowupSummary, ClosureGapKind, ClosureReviewSummary,
    ClosureSourceKind, LeakedStage, RefineAttemptSummary, RefineFailureCode, RefineOutcome,
};
use foreman_store::test_support::TempStore;
use foreman_store::{ClosureFollowupPosition, ClosureReviewPosition, RefineAttemptPosition};

const T0_MS: i64 = 1_700_000_000_000;
const DAY_MS: i64 = 86_400_000;

fn attempt(id: &str, repo: &str, started_at_ms: i64) -> RefineAttemptSummary {
    RefineAttemptSummary {
        attempt_id: id.into(),
        repo: repo.into(),
        issue: 7,
        body_revision: Some("ab".into()),
        started_at_ms,
        finished_at_ms: started_at_ms + 30,
        outcome: RefineOutcome::RefusedGaps,
        failure_code: Some(RefineFailureCode::DraftGaps),
        preview_ms: 20,
        apply_ms: Some(10),
        total_ms: 30,
        dry_run: true,
        gap_count: 2,
        warning_count: 1,
    }
}

#[tokio::test]
async fn attempts_survive_a_restart_and_page_across_equal_times() {
    let mut store = TempStore::open().unwrap();
    let rows = [
        attempt("d", "acme/app", T0_MS + 1),
        attempt("c", "acme/app", T0_MS),
        attempt("b", "acme/web", T0_MS),
        attempt("a", "acme/app", T0_MS),
    ];
    let expired = attempt("old", "acme/app", T0_MS - 91 * DAY_MS);
    for row in [&expired, &rows[2], &rows[0], &rows[3], &rows[1]] {
        store.record_refine_attempt(row.clone()).await.unwrap();
    }
    store.reopen().await.unwrap();
    let mut after = None;
    let mut listed = Vec::new();
    loop {
        let filter = (None, None);
        let page = store.list_refine_attempts(filter, i64::MAX, after, 1).await;
        let Some(row) = page.unwrap().pop() else {
            break;
        };
        after = Some(RefineAttemptPosition {
            started_at_ms: row.started_at_ms,
            attempt_id: row.attempt_id.clone(),
        });
        listed.push(row);
    }
    assert_eq!(listed, rows);
    for (repo, since, cutoff, expected) in [
        (Some("acme/app"), None, i64::MAX, vec!["d", "c", "a"]),
        (None, Some(T0_MS + 1), i64::MAX, vec!["d"]),
        (None, None, T0_MS, vec!["c", "b", "a"]),
    ] {
        let filter = (repo.map(str::to_owned), since);
        let page = store.list_refine_attempts(filter, cutoff, None, 10).await;
        let page = page.unwrap();
        let ids: Vec<_> = page.iter().map(|row| row.attempt_id.as_str()).collect();
        assert_eq!(ids, expected);
    }
}

#[tokio::test]
async fn closure_reviews_page_newest_first_and_expire() {
    let store = TempStore::open().unwrap();
    let review = |id: &str, created_at_ms| ClosureReviewSummary {
        review_id: id.into(),
        repo: "acme/app".into(),
        source_issue: 2,
        source_kind: ClosureSourceKind::Goal,
        reviewed_leaves: 3,
        has_rfc: true,
        product_gaps: 0,
        production_items: 1,
        created_at_ms,
    };
    let rows = [
        review("c", T0_MS + 1),
        review("b", T0_MS),
        review("a", T0_MS),
    ];
    let expired = review("old", T0_MS - 91 * DAY_MS);
    for row in [&expired, &rows[1], &rows[0], &rows[2]] {
        store.record_closure_review(row.clone()).await.unwrap();
    }
    let (mut after, mut listed) = (None, Vec::new());
    loop {
        let page = store.list_closure_reviews((None, None), i64::MAX, after, 1);
        let Some(row) = page.await.unwrap().pop() else {
            break;
        };
        after = Some(ClosureReviewPosition {
            created_at_ms: row.created_at_ms,
            review_id: row.review_id.clone(),
        });
        listed.push(row);
    }
    assert_eq!(listed, rows);
}

#[tokio::test]
async fn closure_followups_keep_their_first_record_until_it_expires() {
    let store = TempStore::open().unwrap();
    let followup = |repo: &str, followup_issue, created_at_ms| ClosureFollowupSummary {
        repo: repo.into(),
        source_issue: 2,
        followup_issue,
        wave: 1,
        resolution: ClosureFollowupResolution::Created,
        gap_kind: ClosureGapKind::SiblingParity,
        leaked_stage: LeakedStage::PairReviewer,
        created_at_ms,
    };
    let rows = [
        followup("acme/web", 9, T0_MS + 1),
        followup("acme/web", 8, T0_MS),
        followup("acme/app", 10, T0_MS),
        followup("acme/app", 9, T0_MS),
    ];
    let expired = followup("acme/web", 9, T0_MS - 91 * DAY_MS);
    let repeated = ClosureFollowupSummary {
        resolution: ClosureFollowupResolution::Reused,
        gap_kind: ClosureGapKind::Hygiene,
        ..followup("acme/app", 9, T0_MS + 1)
    };
    for row in [&expired, &rows[3], &rows[1], &rows[2], &rows[0], &repeated] {
        store.record_closure_followup(row.clone()).await.unwrap();
    }
    let (mut after, mut listed) = (None, Vec::new());
    loop {
        let page = store.list_closure_followups((None, None), i64::MAX, after, 1);
        let Some(row) = page.await.unwrap().pop() else {
            break;
        };
        after = Some(ClosureFollowupPosition {
            created_at_ms: row.created_at_ms,
            repo: row.repo.clone(),
            source_issue: row.source_issue,
            followup_issue: row.followup_issue,
        });
        listed.push(row);
    }
    assert_eq!(listed, rows);
}
