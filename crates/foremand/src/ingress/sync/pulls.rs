use std::collections::HashSet;

use foreman_git::RepoSlug;
use foreman_store::sidecar::OwedFollowUp;
use foreman_store::{PullRecord, RepoRecord};

use crate::error::ForemandResult;
use crate::snapshot_builder::extract_closing_issues;

use super::super::engine::{
    CheckSnapshot, HeadObservation, PrHydrationUpdate, PullUpdate, VerificationResult,
};
use super::super::pr_check::schedule_pr_check;
use super::super::visual_qa::{
    PullPass, VisualQaTrigger, cancel_closed_visual_qa, settle_with_visual_qa,
};
use super::super::watch::WatchSource;
use super::super::{DeltaPull, TrackerDeltaClient};
use super::super::{is_zero_sha, sync_sha};
use super::{DeltaFetchOutcome, DeltaSyncer, SyncContext, SyncPass};

const CHECK_FETCH_ATTEMPTS: usize = 3;

#[derive(Default)]
struct RefreshedVerification {
    checks_read: bool,
    visual_qa_due: bool,
    owed: Vec<OwedFollowUp>,
    checks_changed: usize,
    reviews_changed: usize,
}

#[derive(Default)]
pub(super) struct SyncPullsOutcome {
    pub(super) not_modified: bool,
    pub(super) upserted: usize,
    pub(super) etag: Option<String>,
    pub(super) changed_open: HashSet<u64>,
    pub(super) newly_merged_or_closed: bool,
}

impl DeltaSyncer {
    pub(super) async fn reconcile_repo_watch(
        &self,
        pass: &mut SyncPass<'_>,
        open: &[PullRecord],
    ) -> ForemandResult<()> {
        let (ctx, repo) = (pass.ctx, pass.slug.as_str());
        let merge_states = if open.is_empty() {
            Vec::new()
        } else {
            let states = self.client.fetch_pull_merge_states(pass.slug).await;
            pass.or_recover_later("reading PR merge states", states)?
                .unwrap_or_default()
        };
        let events = ctx
            .reconcile_repo_transitions(repo, merge_states, WatchSource::Catchup)
            .await?;
        for kind in events {
            *pass.found.events.entry(kind).or_default() += 1;
        }
        Ok(())
    }

    pub(super) async fn sync_pulls(
        &self,
        pass: &mut SyncPass<'_>,
        repo: &RepoRecord,
    ) -> ForemandResult<SyncPullsOutcome> {
        let (ctx, slug) = (pass.ctx, pass.slug);
        let boot_open_only = repo.last_sync_at.is_none()
            && ctx
                .core
                .store
                .list_pulls(slug.as_str(), Some("open"))
                .await?
                .is_empty();
        let (filter, etag_in) = if boot_open_only {
            ("open", None)
        } else {
            ("all", repo.etag_pulls.as_deref())
        };
        let delta = self
            .client
            .fetch_pulls_delta(slug, filter, repo.last_sync_at, etag_in)
            .await?;
        let DeltaFetchOutcome::Modified { items, etag } = delta else {
            return Ok(SyncPullsOutcome {
                not_modified: true,
                etag: etag_in.map(ToOwned::to_owned),
                ..SyncPullsOutcome::default()
            });
        };
        let mut report = SyncPullsOutcome {
            upserted: items.len(),
            etag: etag.filter(|_| !boot_open_only),
            ..SyncPullsOutcome::default()
        };
        let tracker = ctx.tracker();
        for item in items {
            let number = item.number;
            let terminal = matches!(item.state.as_str(), "closed" | "merged");
            let mut change = None;
            if let Ok(transition) = tracker
                .apply_pull(slug.as_str(), number, |previous, _| {
                    if previous.is_some_and(|p| p.state.eq_ignore_ascii_case("merged"))
                        && !item.state.eq_ignore_ascii_case("merged")
                    {
                        return Err("stale_delta_for_merged_pr");
                    }
                    change = pull_change(&item, previous);
                    Ok(delta_pull_update(item, previous))
                })
                .await?
            {
                if let Some(kind) = change {
                    pass.found.add(kind, 1);
                }
                if transition.needs_conflict_check {
                    report.changed_open.insert(number);
                }
                report.newly_merged_or_closed |= transition.newly_merged_or_closed;
                if terminal {
                    schedule_pr_check(ctx, slug.as_str(), number);
                }
                if transition.newly_merged_or_closed {
                    cancel_closed_visual_qa(ctx, slug.as_str(), number).await;
                }
            }
        }
        Ok(report)
    }

    pub(super) async fn hydrate_open_pulls(
        &self,
        pass: &mut SyncPass<'_>,
        repo: &RepoRecord,
        pulls: &[PullRecord],
        refresh_files: bool,
    ) -> ForemandResult<()> {
        let (ctx, slug) = (pass.ctx, pass.slug);
        let name = slug.as_str();
        let core = &ctx.core;
        let cached = core.store.list_pr_files_for_repo(name).await?;
        for pr in pulls {
            let visual_trigger = if refresh_files
                || cached
                    .get(&pr.number)
                    .is_none_or(|entry| !entry.head_sha.eq_ignore_ascii_case(&pr.head_sha))
            {
                let files =
                    Self::store_pull_files(&*self.client, core, name, pr.number, &pr.head_sha)
                        .await;
                let step = format_args!("reading the files of PR #{}", pr.number);
                let files = pass.or_recover_later(step, files)?.flatten();
                VisualQaTrigger::PullUpdated(files)
            } else {
                VisualQaTrigger::Backfill
            };
            let refreshed =
                refresh_verification(&*self.client, ctx, repo, (pr.number, &pr.head_sha), true)
                    .await?;
            pass.found.add("checks_changed", refreshed.checks_changed);
            pass.found.add("reviews_changed", refreshed.reviews_changed);
            let visual_pass = PullPass {
                pr: pr.number,
                head: &pr.head_sha,
                trigger: visual_trigger,
            };
            settle_with_visual_qa(ctx, repo, visual_pass, &refreshed.owed).await;
        }
        Ok(())
    }

    /// Authoritatively refreshes check runs/statuses for an observed PR head.
    pub async fn refresh_pull_checks_for_pr(
        &self,
        ctx: &SyncContext,
        repo: &RepoRecord,
        pr_number: u64,
        head_sha: &str,
    ) -> ForemandResult<bool> {
        let refreshed =
            refresh_verification(&*self.foreground, ctx, repo, (pr_number, head_sha), false)
                .await?;
        if refreshed.visual_qa_due {
            let pass = PullPass {
                pr: pr_number,
                head: head_sha,
                trigger: VisualQaTrigger::Backfill,
            };
            settle_with_visual_qa(ctx, repo, pass, &refreshed.owed).await;
        } else {
            let tracker = ctx.tracker();
            tracker.settle_all(&repo.repo, &refreshed.owed).await;
        }
        Ok(refreshed.checks_read)
    }
}

/// Fetches again while another check update makes the fetched checks stale. After the last
/// attempt it leaves them to a recovery sync.
async fn refresh_verification(
    client: &dyn TrackerDeltaClient,
    ctx: &SyncContext,
    repo: &RepoRecord,
    (pr_number, head_sha): (u64, &str),
    with_reviews: bool,
) -> ForemandResult<RefreshedVerification> {
    let slug = RepoSlug::parse(&repo.repo)?.canonical();
    let mut refreshed = RefreshedVerification::default();
    for _ in 0..CHECK_FETCH_ATTEMPTS {
        let checks = if head_sha.is_empty() {
            None
        } else {
            let fence = ctx.core.check_fence(slug.as_str(), pr_number).await?;
            let checks = client.fetch_pull_checks(&slug, head_sha).await?;
            checks.map(|checks| CheckSnapshot { fence, checks })
        };
        let reviews = if with_reviews {
            client.fetch_pull_reviews(&slug, pr_number).await?
        } else {
            None
        };
        let checks_read = checks.is_some();
        if !checks_read && reviews.is_none() {
            return Ok(refreshed);
        }
        let update = PrHydrationUpdate {
            head_sha,
            checks,
            reviews,
        };
        let tracker = ctx.tracker();
        let applied = tracker.apply_pr_checks_and_reviews(repo, pr_number, update);
        let VerificationResult::Applied {
            owed,
            checks_passed,
            pair_review_approved,
            checks_changed,
            reviews_changed,
            stale_checks_dropped,
            ..
        } = applied.await?
        else {
            refreshed.checks_read = checks_read;
            return Ok(refreshed);
        };
        refreshed.owed.extend(owed);
        refreshed.checks_changed += usize::from(checks_changed);
        refreshed.reviews_changed += usize::from(reviews_changed);
        if !stale_checks_dropped {
            refreshed.checks_read = checks_read;
            refreshed.visual_qa_due = checks_passed || pair_review_approved;
            return Ok(refreshed);
        }
    }
    ctx.owe_recovery(&repo.repo);
    Ok(refreshed)
}

fn pull_change(fetched: &DeltaPull, stored: Option<&PullRecord>) -> Option<&'static str> {
    let Some(stored) = stored else {
        return Some("pull_new");
    };
    if !stored.state.eq_ignore_ascii_case(&fetched.state) {
        return Some(match fetched.state.to_ascii_lowercase().as_str() {
            "merged" => "pull_merged",
            "closed" => "pull_closed",
            _ => "pull_reopened",
        });
    }
    if !stored.head_sha.eq_ignore_ascii_case(&fetched.head_sha) {
        return Some("pull_head_moved");
    }
    let auto_merge_changed =
        stored.auto_merge != fetched.auto_merge && fetched.updated_at >= stored.updated_at;
    let edited = auto_merge_changed
        || stored.draft != fetched.draft
        || !stored.base_sha.eq_ignore_ascii_case(&fetched.base_sha);
    edited.then_some("pull_edited")
}

fn delta_pull_update(pr: DeltaPull, previous: Option<&PullRecord>) -> PullUpdate {
    let closing_issues = if !pr.closing_issues.is_empty() {
        pr.closing_issues
    } else if let Some(body) = &pr.body {
        extract_closing_issues(body)
    } else {
        previous
            .map(|pr| pr.closing_issues.clone())
            .unwrap_or_default()
    };
    let merge_sha = pr
        .merge_sha
        .as_deref()
        .filter(|_| pr.state.eq_ignore_ascii_case("merged"))
        .and_then(|sha| sync_sha(sha, "merge commit").ok())
        .filter(|sha| !is_zero_sha(sha));
    PullUpdate {
        head_sha: pr.head_sha,
        head_observation: HeadObservation::Observed,
        base_sha: pr.base_sha,
        base_ref: Some(pr.base_ref).filter(|name| !name.is_empty()),
        previous_base_ref: None,
        branch: pr.branch,
        state: pr.state,
        draft: pr.draft,
        auto_merge: pr.auto_merge,
        closing_issues,
        merge_sha,
        updated_at: pr.updated_at,
    }
}
