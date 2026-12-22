mod pulls;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use foreman_git::RepoSlug;
use foreman_protocol::{IssueRelationKind, MergeableLocal};
use foreman_store::{IssueRecord, PrFilesUpdate, PullRecord, RepoRecord};
use tracing::warn;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::store_issue;
use crate::sidecar::{MAX_MAIN_HEALTH_COMMITS, main_commits_to_stored};
use crate::snapshot_builder::RelationCompleteness;

use super::visual_qa::{DefaultHead, reconcile_default_visual_qa};
use super::watch::rate_limit::reconcile_rate_limits;
use super::{
    DeltaFetchOutcome, SyncContext, TrackerDeltaClient, is_zero_sha, sync_sha, valid_candidate,
};

use self::pulls::SyncPullsOutcome;

const RELATION_REFRESH_INTERVAL_SECS: i64 = 300;
const MAX_MAIN_HEALTH_READS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaSyncReport {
    pub repo: String,
    pub issues_not_modified: bool,
    pub issues_upserted: usize,
    pub pulls_not_modified: bool,
    pub pulls_upserted: usize,
    pub relations_hydrated: bool,
    pub relation_completeness: RelationCompleteness,
    pub conflict_checked_prs: Option<Vec<u64>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRepoFailure {
    pub repo: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncSweepReport {
    pub succeeded: Vec<DeltaSyncReport>,
    pub failed: Vec<SyncRepoFailure>,
}

/// Executes conditional `ETag` delta catch-up syncs into SQLite WAL tables.
pub struct DeltaSyncer {
    client: Arc<dyn TrackerDeltaClient>,
    last_relation_refresh: Mutex<HashMap<String, i64>>,
    completed_health: Mutex<HashSet<String>>,
}

pub(super) struct RefreshedPullFiles {
    pub(super) base_sha: String,
    pub(super) files: Vec<String>,
}

impl DeltaSyncer {
    pub fn new(client: Arc<dyn TrackerDeltaClient>) -> Self {
        Self {
            client,
            last_relation_refresh: Mutex::default(),
            completed_health: Mutex::default(),
        }
    }

    /// Serializes catch-up per repository and rechecks mergeability against the current default head.
    pub async fn sync_repo(
        &self,
        ctx: &SyncContext,
        repo: &str,
    ) -> ForemandResult<DeltaSyncReport> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let result = self.sync_repo_inner(ctx, &slug).await;
        self.report_rate_limits(&ctx.core).await;
        let (report, open) = result?;
        super::pr_check::sync_pr_checks(ctx, slug.as_str(), &open);
        Ok(report)
    }

    pub(super) async fn report_rate_limits(&self, core: &DaemonCore) {
        if let Some(governor) = self.client.rate_limit_governor()
            && let Err(err) = reconcile_rate_limits(core, governor).await
        {
            warn!(error = %err, "could not commit GitHub quota alerts");
        }
    }

    async fn sync_repo_inner(
        &self,
        ctx: &SyncContext,
        slug: &RepoSlug,
    ) -> ForemandResult<(DeltaSyncReport, Vec<PullRecord>)> {
        let name = slug.as_str();
        let core = &ctx.core;
        let store = &core.store;
        let lock = core.repo_sync_lock(name);
        let _guard = lock.lock().await;

        let mut record = self.load_repo(ctx, name).await?;
        let sync_watermark = core.clock.now_unix().saturating_sub(1);
        let issues = self.sync_issues(core, slug, &record).await?;
        self.refresh_config(core, slug, &mut record).await?;

        let pulls = self.sync_pulls(ctx, slug, &record).await?;
        let open = observe_open_pulls(core, name).await?;
        if pulls.newly_merged_or_closed {
            let _ = ctx.lifecycle.verify_ingested_pulls(name).await.inspect_err(|err| {
                warn!(repo = name, error = %err, "post-merge/close verification during delta sync failed");
            });
        }

        self.hydrate_open_pulls(ctx, &record, &open, pulls.not_modified)
            .await?;
        let (relations_hydrated, relation_completeness) = self
            .sync_relations(core, slug, issues.not_modified, core.clock.now_unix())
            .await?;

        let (base_sha, default_changed) = self.reconcile_default_branch(ctx, slug, &record).await?;
        let checked =
            recheck_open_pulls(ctx, &record, &open, &pulls, (base_sha, default_changed)).await?;

        self.reconcile_repo_watch(ctx, slug, &open).await?;
        store
            .update_repo_etags(name, issues.etag, pulls.etag, sync_watermark)
            .await?;
        let report = DeltaSyncReport {
            repo: name.to_owned(),
            issues_not_modified: issues.not_modified,
            issues_upserted: issues.upserted,
            pulls_not_modified: pulls.not_modified,
            pulls_upserted: pulls.upserted,
            relations_hydrated,
            relation_completeness,
            conflict_checked_prs: checked,
        };
        Ok((report, open))
    }

    /// Also completes the repository's saved health, once, while the commits stored with it exist.
    async fn load_repo(&self, ctx: &SyncContext, name: &str) -> ForemandResult<RepoRecord> {
        let record = ctx.core.store.get_repo(name).await?;
        let record = record.ok_or_else(|| ForemandError::NotFound {
            entity: "repo",
            key: name.to_owned(),
        })?;
        let completed = || {
            self.completed_health
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        if !completed().contains(name) {
            ctx.complete_saved_health(&record).await?;
            completed().insert(name.to_owned());
        }
        Ok(record)
    }

    async fn reconcile_default_branch(
        &self,
        ctx: &SyncContext,
        slug: &RepoSlug,
        record: &RepoRecord,
    ) -> ForemandResult<(Option<String>, bool)> {
        let current = self.refresh_default_branch(&ctx.core, slug, record).await?;
        reconcile_default_visual_qa(ctx, record, current.0.as_deref().map(DefaultHead::Observed))
            .await;
        Ok(current)
    }

    async fn refresh_config(
        &self,
        core: &DaemonCore,
        slug: &RepoSlug,
        record: &mut RepoRecord,
    ) -> ForemandResult<()> {
        match self
            .client
            .fetch_repo_config(slug, &record.default_branch, record.config_sha.as_deref())
            .await
        {
            Ok(Some((yaml, sha))) => {
                core.update_repo_config(slug.as_str(), &yaml, &sha).await?;
                record.config_yaml = Some(yaml);
                record.config_sha = Some(sha);
            }
            Ok(None) => {}
            Err(err) => {
                warn!(repo = slug.as_str(), error = %err, "config hydration failed; continuing delta sync")
            }
        }
        Ok(())
    }

    async fn refresh_default_branch(
        &self,
        core: &DaemonCore,
        slug: &RepoSlug,
        record: &RepoRecord,
    ) -> ForemandResult<(Option<String>, bool)> {
        let auth_default_sha = self
            .client
            .fetch_default_branch_sha(slug, &record.default_branch)
            .await?;
        self.refresh_main_health(core, slug, &record.default_branch)
            .await?;
        let Some(raw) = auth_default_sha else {
            return Ok((record.default_sha.clone(), false));
        };
        let observed = sync_sha(&raw, "default branch")?;
        if is_zero_sha(&observed) || record.default_sha.as_deref() == Some(observed.as_str()) {
            return Ok((record.default_sha.clone(), false));
        }
        let repo = slug.as_str();
        let swapped = core
            .update_repo_default_sha_if_expected(repo, record.default_sha.as_deref(), &observed)
            .await?;
        let current = if swapped {
            Some(observed)
        } else {
            core.store.get_repo(repo).await?.and_then(|r| r.default_sha)
        };
        Ok((current, true))
    }

    async fn refresh_main_health(
        &self,
        core: &DaemonCore,
        slug: &RepoSlug,
        default_branch: &str,
    ) -> ForemandResult<()> {
        for _ in 0..MAX_MAIN_HEALTH_READS {
            let read = core.store.begin_main_health_read(slug.as_str());
            let Some(commits) = self
                .client
                .fetch_default_branch_commits(slug, default_branch, MAX_MAIN_HEALTH_COMMITS)
                .await?
            else {
                break;
            };
            let fetched = main_commits_to_stored(commits);
            if core.store.merge_main_health_read(read, fetched).await? {
                break;
            }
        }
        Ok(())
    }

    async fn sync_issues(
        &self,
        core: &DaemonCore,
        slug: &RepoSlug,
        repo: &RepoRecord,
    ) -> ForemandResult<SyncIssuesOutcome> {
        let DeltaFetchOutcome::Modified { items, etag } = self
            .client
            .fetch_issues_delta(slug, repo.last_sync_at, repo.etag_issues.as_deref())
            .await?
        else {
            return Ok(SyncIssuesOutcome {
                not_modified: true,
                upserted: 0,
                etag: repo.etag_issues.clone(),
            });
        };
        let records: Vec<_> = items
            .into_iter()
            .map(|issue| IssueRecord {
                repo: slug.as_str().to_owned(),
                number: issue.number,
                state: issue.state,
                title: issue.title,
                body: issue.body,
                labels: issue.labels,
                milestone: issue.milestone,
                issue_type: issue.issue_type,
                foreman_block_json: None,
                updated_at: issue.updated_at,
            })
            .collect();
        let upserted = records.len();
        for undecided in core.store.store_issue_versions(records).await? {
            store_issue(core, undecided).await?;
        }
        Ok(SyncIssuesOutcome {
            not_modified: false,
            upserted,
            etag,
        })
    }

    async fn sync_relations(
        &self,
        core: &DaemonCore,
        slug: &RepoSlug,
        issues_not_modified: bool,
        now: i64,
    ) -> ForemandResult<(bool, RelationCompleteness)> {
        let name = slug.as_str();
        let completeness = core.relation_completeness(name);
        let refresh_due = self
            .last_relation_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_none_or(|&last| {
                now < last || now.saturating_sub(last) >= RELATION_REFRESH_INTERVAL_SECS
            });
        if issues_not_modified && completeness.is_fully_complete() && !refresh_due {
            return Ok((false, completeness));
        }
        let open_nums: Vec<u64> = core
            .store
            .list_issues(name, Some("open"))
            .await?
            .into_iter()
            .map(|i| i.number)
            .collect();
        let hydrated = self.client.fetch_issue_relations(slug, &open_nums).await?;
        if hydrated.completeness.sub_issues_complete {
            let subs = hydrated
                .relations
                .iter()
                .filter(|r| r.kind == IssueRelationKind::SubIssue)
                .cloned()
                .collect();
            core.replace_issue_relations_for_kind(name, IssueRelationKind::SubIssue, subs)
                .await?;
        }
        if hydrated.completeness.blocked_by_complete {
            let blks = hydrated
                .relations
                .iter()
                .filter(|r| r.kind == IssueRelationKind::BlockedBy)
                .cloned()
                .collect();
            core.replace_issue_relations_for_kind(name, IssueRelationKind::BlockedBy, blks)
                .await?;
        }
        core.set_relation_completeness(name, hydrated.completeness);
        if hydrated.completeness.is_fully_complete() {
            self.last_relation_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.to_owned(), now);
        }
        Ok((true, hydrated.completeness))
    }

    pub(super) async fn refresh_pull_files(
        &self,
        core: &DaemonCore,
        repo: &str,
        pr_number: u64,
        head_sha: &str,
    ) -> ForemandResult<Option<RefreshedPullFiles>> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let name = slug.as_str();
        let Some(pull) = core.store.get_pull(name, pr_number).await?.filter(|pr| {
            pr.state.eq_ignore_ascii_case("open") && pr.head_sha.eq_ignore_ascii_case(head_sha)
        }) else {
            return Ok(None);
        };
        let Some(files) = self.client.fetch_pull_files(&slug, pr_number).await? else {
            return Ok(None);
        };
        let lock = core.pr_lock(name, pr_number);
        let _guard = lock.lock().await;
        let Some(cur) = core.store.get_pull(name, pr_number).await? else {
            return Ok(None);
        };
        if !cur.state.eq_ignore_ascii_case("open")
            || !cur.head_sha.eq_ignore_ascii_case(head_sha)
            || !cur.base_sha.eq_ignore_ascii_case(&pull.base_sha)
        {
            return Ok(None);
        }
        core.store
            .set_pr_files(PrFilesUpdate {
                repo: name,
                pr_number,
                head_sha: &cur.head_sha,
                files: files.clone(),
                updated_at: core.clock.now_unix(),
            })
            .await?;
        Ok(Some(RefreshedPullFiles {
            base_sha: cur.base_sha,
            files,
        }))
    }

    pub async fn sync_repos(&self, ctx: &SyncContext, repos: &[String]) -> SyncSweepReport {
        let mut report = SyncSweepReport::default();
        for repo in repos {
            match self.sync_repo(ctx, repo).await {
                Ok(ok) => report.succeeded.push(ok),
                Err(err) => report.failed.push(SyncRepoFailure {
                    repo: repo.clone(),
                    error: err.to_string(),
                }),
            }
        }
        report
    }

    pub async fn sync_all_repos(&self, ctx: &SyncContext) -> SyncSweepReport {
        let repos = match ctx.core.store.list_repos().await {
            Ok(list) => list.into_iter().map(|r| r.repo).collect::<Vec<_>>(),
            Err(err) => {
                return SyncSweepReport {
                    succeeded: Vec::new(),
                    failed: vec![SyncRepoFailure {
                        repo: "_all".to_owned(),
                        error: err.to_string(),
                    }],
                };
            }
        };
        self.sync_repos(ctx, &repos).await
    }
}

struct SyncIssuesOutcome {
    not_modified: bool,
    upserted: usize,
    etag: Option<String>,
}

async fn observe_open_pulls(core: &DaemonCore, repo: &str) -> ForemandResult<Vec<PullRecord>> {
    let pulls = core.store.list_pulls(repo, None).await?;
    let open: Vec<_> = pulls
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
        .cloned()
        .collect();
    let open_nums: HashSet<_> = open.iter().map(|pr| pr.number).collect();
    let _ = core
        .store
        .prune_pr_files(repo, open_nums)
        .await
        .inspect_err(|err| {
            warn!(repo, error = %err, "failed to prune closed PR files");
        });
    Ok(open)
}

async fn recheck_open_pulls(
    ctx: &SyncContext,
    repo: &RepoRecord,
    open: &[PullRecord],
    pulls: &SyncPullsOutcome,
    default: (Option<String>, bool),
) -> ForemandResult<Option<Vec<u64>>> {
    let (Some(base_sha), default_changed) = default else {
        return Ok(None);
    };
    let tracker = ctx.tracker();
    let candidates: Vec<_> = open
        .iter()
        .filter(|pr| tracker.targets_default_branch(repo, pr.number))
        .filter(|pr| {
            default_changed
                || pulls.changed_open.contains(&pr.number)
                || pr.mergeable_local == MergeableLocal::Unknown
        })
        .filter_map(|pr| valid_candidate(pr.number, &pr.head_sha))
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    let checks = ctx
        .run_conflict_check_for_candidates(&repo.repo, &base_sha, candidates)
        .await?;
    Ok(Some(
        checks.into_iter().map(|check| check.pr_number).collect(),
    ))
}
