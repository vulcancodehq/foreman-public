use std::collections::HashSet;

use foreman_git::RepoSlug;
use foreman_store::{PullRecord, RepoRecord};
use tracing::warn;

use crate::error::ForemandResult;
use crate::snapshot_builder::extract_closing_issues;

use super::super::engine::{HeadObservation, PrHydrationUpdate, PullUpdate, VerificationResult};
use super::super::pr_check::schedule_pr_check;
use super::super::visual_qa::{VisualQaTrigger, cancel_closed_visual_qa, reconcile_pull_visual_qa};
use super::super::watch::WatchSource;
use super::super::{DeltaPull, DeltaPullMergeState};
use super::super::{is_zero_sha, sync_sha};
use super::{DeltaFetchOutcome, DeltaSyncer, SyncContext};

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
        ctx: &SyncContext,
        slug: &RepoSlug,
        open: &[PullRecord],
    ) -> ForemandResult<()> {
        let merge_states = self.observe_pull_merge_states(slug, open).await;
        ctx.reconcile_repo_transitions(slug.as_str(), merge_states, WatchSource::Catchup)
            .await
    }

    async fn observe_pull_merge_states(
        &self,
        slug: &RepoSlug,
        open: &[PullRecord],
    ) -> Vec<DeltaPullMergeState> {
        if open.is_empty() {
            return Vec::new();
        }
        match self.client.fetch_pull_merge_states(slug).await {
            Ok(states) => states,
            Err(error) => {
                warn!(repo = slug.as_str(), %error, "could not read GitHub PR merge states");
                Vec::new()
            }
        }
    }

    pub(super) async fn sync_pulls(
        &self,
        ctx: &SyncContext,
        slug: &RepoSlug,
        repo: &RepoRecord,
    ) -> ForemandResult<SyncPullsOutcome> {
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
            if let Ok(transition) = tracker
                .apply_pull(slug.as_str(), number, |previous, _| {
                    if previous.is_some_and(|p| p.state.eq_ignore_ascii_case("merged"))
                        && !item.state.eq_ignore_ascii_case("merged")
                    {
                        return Err("stale_delta_for_merged_pr");
                    }
                    Ok(delta_pull_update(item, previous))
                })
                .await?
            {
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
        ctx: &SyncContext,
        repo: &RepoRecord,
        pulls: &[PullRecord],
        pulls_not_modified: bool,
    ) -> ForemandResult<()> {
        let name = repo.repo.as_str();
        let slug = RepoSlug::parse(name)?.canonical();
        let core = &ctx.core;
        let cached = core.store.list_pr_files_for_repo(name).await?;
        let tracker = ctx.tracker();
        for pr in pulls {
            let visual_trigger = if !pulls_not_modified
                || cached
                    .get(&pr.number)
                    .is_none_or(|entry| !entry.head_sha.eq_ignore_ascii_case(&pr.head_sha))
            {
                let files = self.refresh_pull_files(core, name, pr.number, &pr.head_sha)
                    .await
                    .inspect_err(|error| {
                        warn!(repo = name, pr = pr.number, %error, "failed to refresh PR files during catch-up");
                    })
                    .ok()
                    .flatten();
                VisualQaTrigger::PullUpdated(files)
            } else {
                VisualQaTrigger::Backfill
            };
            let checks = if pr.head_sha.is_empty() {
                None
            } else {
                self.client.fetch_pull_checks(&slug, &pr.head_sha).await?
            };
            let reviews = self.client.fetch_pull_reviews(&slug, pr.number).await?;
            if checks.is_some() || reviews.is_some() {
                tracker
                    .apply_pr_checks_and_reviews(
                        repo,
                        pr.number,
                        PrHydrationUpdate {
                            head_sha: &pr.head_sha,
                            checks,
                            reviews,
                        },
                    )
                    .await?;
            }
            reconcile_pull_visual_qa(ctx, repo, pr.number, &pr.head_sha, visual_trigger).await;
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
        let slug = RepoSlug::parse(&repo.repo)?.canonical();
        let Some(checks) = self.client.fetch_pull_checks(&slug, head_sha).await? else {
            return Ok(false);
        };
        let pair_review_passed = checks.iter().any(|check| {
            check.name == "Pair review" && check.state.eq_ignore_ascii_case("success")
        });
        let result = ctx
            .tracker()
            .apply_pr_checks_and_reviews(
                repo,
                pr_number,
                PrHydrationUpdate {
                    head_sha,
                    checks: Some(checks),
                    reviews: None,
                },
            )
            .await?;
        if matches!(result, VerificationResult::Applied { checks_passed, .. } if checks_passed || pair_review_passed)
        {
            reconcile_pull_visual_qa(ctx, repo, pr_number, head_sha, VisualQaTrigger::Backfill)
                .await;
        }
        Ok(true)
    }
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
