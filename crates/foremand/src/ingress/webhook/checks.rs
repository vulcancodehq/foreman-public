use foreman_contract::health::{CheckLocation, check_location};
use foreman_git::validate_commit_sha;
use foreman_store::{RepoRecord, StoredCommitCheck};
use serde_json::{Value, json};

use crate::error::ForemandResult;
use crate::snapshot_builder::{StoredReview, normalize_check_state};

use super::super::engine::{CheckUpdate, VerificationResult, is_required_check};
use super::super::visual_qa::{
    CLASSIFICATION_CHECK, GATE_CHECK, PullPass, VisualQaTrigger, settle_with_visual_qa,
};
use super::wire::{Lenient, WhCheckObj, WhNumber, WhPayload, non_empty_str, parse_rfc3339_opt};
use super::{SyncContext, is_zero_sha, skip};

pub(super) async fn handle_check_run(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    action: Option<&str>,
    check_run: Option<&WhCheckObj>,
) -> ForemandResult<Value> {
    let Some(obj) = check_run else {
        return skip("missing_check_run");
    };
    let Some(raw_sha) = obj.head_sha.0.as_deref().filter(|s| !s.is_empty()) else {
        return skip("missing_head_sha");
    };
    let Ok(head_sha) = validate_commit_sha(raw_sha) else {
        return skip("invalid_head_sha");
    };
    if is_zero_sha(&head_sha) {
        return skip("invalid_head_sha");
    }
    let check_name = non_empty_str(&obj.name.0).unwrap_or("check");
    let issuer = obj
        .app
        .0
        .as_ref()
        .and_then(|a| non_empty_str(&a.slug.0).or_else(|| non_empty_str(&a.name.0)));
    let is_completed = action == Some("completed")
        || (action == Some("created")
            && obj
                .status
                .0
                .as_deref()
                .is_some_and(|status| status.eq_ignore_ascii_case("completed"))
            && non_empty_str(&obj.conclusion.0).is_some());
    let raw_state = if is_completed {
        non_empty_str(&obj.conclusion.0).or_else(|| non_empty_str(&obj.status.0))
    } else {
        non_empty_str(&obj.status.0).or_else(|| non_empty_str(&obj.conclusion.0))
    }
    .unwrap_or("pending");
    let normalized = normalize_check_state(raw_state);
    let prs = resolve_check_pull_numbers(
        ctx,
        &repo_rec.repo,
        obj.pull_requests.0.as_deref(),
        &head_sha,
    )
    .await?;
    process_check_update(
        ctx,
        repo_rec,
        CheckUpdate {
            id: obj.id.0,
            action,
            is_completed,
            check_name,
            normalized_state: &normalized,
            issuer,
            head_sha: &head_sha,
        },
        check_location(
            &repo_rec.repo,
            [obj.html_url.0.as_deref(), obj.details_url.0.as_deref()],
        ),
        &prs,
    )
    .await
}

pub(super) async fn handle_check_suite(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let action = ev.action.0.as_deref().unwrap_or("");
    let Some(suite) = ev.check_suite.0 else {
        return skip("missing_check_suite");
    };
    let head_sha = suite
        .head_sha
        .0
        .as_deref()
        .and_then(|s| validate_commit_sha(s).ok())
        .filter(|s| !is_zero_sha(s));
    let mut refreshed_prs = Vec::new();
    if action == "completed"
        && let Some(ref sha) = head_sha
        && let Some(ref syncer) = ctx.delta_syncer
    {
        let prs =
            resolve_check_pull_numbers(ctx, &repo_rec.repo, suite.pull_requests.0.as_deref(), sha)
                .await?;
        for pr_num in prs {
            let refreshed = syncer
                .refresh_pull_checks_for_pr(ctx, repo_rec, pr_num, sha)
                .await;
            let refreshed = ctx.or_recover_later(
                &repo_rec.repo,
                format_args!("reading the checks of PR #{pr_num}"),
                refreshed,
            );
            if refreshed == Some(true) {
                refreshed_prs.push(pr_num);
            }
        }
    }
    Ok(json!({ "action": action, "refreshed_prs": refreshed_prs }))
}

pub(super) async fn handle_commit_status(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let Some(raw_sha) = ev.sha.0.as_deref().filter(|s| !s.is_empty()) else {
        return skip("missing_sha");
    };
    let Ok(head_sha) = validate_commit_sha(raw_sha) else {
        return skip("invalid_sha");
    };
    if is_zero_sha(&head_sha) {
        return skip("invalid_sha");
    }
    let Some(context) = non_empty_str(&ev.context.0) else {
        return skip("missing_context");
    };
    let normalized = normalize_check_state(ev.state.0.as_deref().unwrap_or("pending"));
    let login = ev
        .commit
        .0
        .as_ref()
        .and_then(|c| c.author.0.as_ref())
        .and_then(|a| non_empty_str(&a.login.0))
        .or_else(|| ev.sender.0.as_ref().and_then(|s| non_empty_str(&s.login.0)));
    let issuer = match login {
        Some(l) => format!("status:{l}"),
        None => "status:github".to_owned(),
    };
    let prs = resolve_check_pull_numbers(
        ctx,
        &repo_rec.repo,
        ev.pull_requests.0.as_deref(),
        &head_sha,
    )
    .await?;
    process_check_update(
        ctx,
        repo_rec,
        CheckUpdate {
            id: None,
            action: None,
            is_completed: normalized != "PENDING",
            check_name: context,
            normalized_state: &normalized,
            issuer: Some(&issuer),
            head_sha: &head_sha,
        },
        CheckLocation {
            run: None,
            ..check_location(&repo_rec.repo, [ev.target_url.0.as_deref(), None])
        },
        &prs,
    )
    .await
}

async fn resolve_check_pull_numbers(
    ctx: &SyncContext,
    repo: &str,
    payload_prs: Option<&[Lenient<WhNumber>]>,
    head_sha: &str,
) -> ForemandResult<Vec<u64>> {
    let mut nums: Vec<u64> = payload_prs
        .unwrap_or(&[])
        .iter()
        .filter_map(|p| p.0.as_ref().and_then(|n| n.number.0).filter(|&n| n > 0))
        .collect();
    if nums.is_empty() && !head_sha.is_empty() {
        for pr in ctx.core.store.list_pulls(repo, Some("open")).await? {
            if pr.head_sha.eq_ignore_ascii_case(head_sha) {
                nums.push(pr.number);
            }
        }
    }
    nums.sort_unstable();
    nums.dedup();
    Ok(nums)
}

async fn process_check_update(
    ctx: &SyncContext,
    repo: &RepoRecord,
    check: CheckUpdate<'_>,
    location: CheckLocation,
    pr_numbers: &[u64],
) -> ForemandResult<Value> {
    let name = &repo.repo;
    record_commit_check(ctx, name, check, location).await?;
    let tracker = ctx.tracker();
    let mut skipped_stale = Vec::new();
    let mut woken_total = Vec::new();
    for &pr_num in pr_numbers {
        let VerificationResult::Applied {
            owed,
            checks_passed,
            ..
        } = tracker.apply_check(repo, pr_num, check).await?
        else {
            skipped_stale.push(pr_num);
            continue;
        };
        let visual_qa_due = check.is_completed
            && check.normalized_state == "SUCCESS"
            && !matches!(check.check_name, GATE_CHECK | CLASSIFICATION_CHECK)
            && (checks_passed || check.check_name == "Pair review");
        let woken = if visual_qa_due {
            let pass = PullPass {
                pr: pr_num,
                head: check.head_sha,
                trigger: VisualQaTrigger::Backfill,
            };
            settle_with_visual_qa(ctx, repo, pass, &owed).await
        } else {
            tracker.settle_all(name, &owed).await.woken
        };
        woken_total.extend(woken);
    }
    Ok(json!({
        "check_name": check.check_name, "state": check.normalized_state,
        "required": is_required_check(repo, check.check_name),
        "pr_numbers": pr_numbers, "skipped_stale_prs": skipped_stale, "woken_lanes": woken_total
    }))
}

async fn record_commit_check(
    ctx: &SyncContext,
    repo: &str,
    check: CheckUpdate<'_>,
    location: CheckLocation,
) -> ForemandResult<()> {
    let store = &ctx.core.store;
    let is_head = store
        .get_repo(repo)
        .await?
        .and_then(|r| r.default_sha)
        .is_some_and(|sha| sha.eq_ignore_ascii_case(check.head_sha));
    let entry = StoredCommitCheck {
        name: check.check_name.to_owned(),
        state: check.normalized_state.to_owned(),
        issuer: check.issuer.map(ToOwned::to_owned),
        run: location.run,
        job: check.id,
        url: location.url,
    };
    let recorded = store
        .upsert_main_health_commit_check(repo, check.head_sha, entry, is_head)
        .await;
    ctx.or_recover_later(repo, "recording a main commit check", recorded);
    Ok(())
}

pub(super) async fn handle_pull_request_review(
    ctx: &SyncContext,
    repo: &RepoRecord,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let action = ev.action.0.as_deref().unwrap_or("");
    if !matches!(action, "submitted" | "dismissed" | "edited") {
        return Ok(json!({ "skipped": "unhandled_review_action", "action": action }));
    }
    let Some(pr_number) = ev
        .pull_request
        .0
        .and_then(|pr| pr.number.0)
        .filter(|&n| n > 0)
    else {
        return skip("invalid_pr_number");
    };
    let review = ev.review.0.unwrap_or_default();
    let state = if action == "dismissed" {
        "dismissed".to_owned()
    } else {
        review.state.0.unwrap_or_default().to_ascii_lowercase()
    };
    let observed = StoredReview {
        id: review.id.0,
        author: review.user.0.and_then(|u| u.login.0),
        state: state.clone(),
        submitted_at: parse_rfc3339_opt(review.submitted_at.0.as_deref()),
        commit_id: review.commit_id.0,
        body: review.body.0,
    };
    let notify_changes = action == "submitted" && state == "changes_requested";
    let tracker = ctx.tracker();
    match tracker
        .apply_review(repo, pr_number, observed, notify_changes)
        .await?
    {
        VerificationResult::Applied { round, owed, .. } => {
            let woken = tracker.settle_all(&repo.repo, &owed).await.woken;
            Ok(json!({
                "pr_number": pr_number, "action": action, "review_state": state, "round": round, "woken_lanes": woken
            }))
        }
        VerificationResult::Closed => skip("pr_not_open"),
        VerificationResult::Unknown | VerificationResult::StaleHead => skip("unknown_pr"),
    }
}
