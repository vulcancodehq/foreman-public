mod pulls;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};

use foreman_contract::config::parse_config;
use foreman_contract::health::detect_release_source;
use foreman_git::RepoSlug;
use foreman_protocol::{IssueRelationKind, MergeableLocal};
use foreman_store::{
    IssueRecord, IssueRelation, PrFilesUpdate, PullRecord, RelationRead, RepoRecord,
};
use tracing::{info, warn};

use crate::core::{DaemonCore, WeakLockMap, quota_reset};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{StoredIssue, store_issue_version};
use crate::sidecar::{MAX_MAIN_HEALTH_COMMITS, StoredReleaseSource, main_commits_to_stored};
use crate::snapshot_builder::RelationCompleteness;

use super::visual_qa::{DefaultHead, reconcile_default_visual_qa};
use super::watch::rate_limit::reconcile_rate_limits;
use super::{
    DeltaFetchOutcome, HydratedRelations, RepoConfigRead, SyncContext, TrackerDeltaClient,
    is_zero_sha, sync_sha, valid_candidate,
};

use self::pulls::SyncPullsOutcome;

const RELATION_REFRESH_INTERVAL_SECS: i64 = 300;
const MAX_RELATION_FOLLOW_UPS: usize = 2;
/// How far GitHub's clock may lag foremand's when an issue's time is compared with the last sync.
const ISSUE_CHANGE_SKEW_SECS: i64 = 60;
const MAIN_HEALTH_REFRESH_INTERVAL_SECS: i64 = 300;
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
    /// For reads that a webhook or gate waits for.
    foreground: Arc<dyn TrackerDeltaClient>,
    last_relation_refresh: Mutex<HashMap<String, i64>>,
    last_main_health: Mutex<HashMap<String, MainHealthRefresh>>,
    completed_health: Mutex<HashSet<String>>,
    config_locks: WeakLockMap<String>,
}

struct MainHealthRefresh {
    head: String,
    at: i64,
}

struct SyncPass<'a> {
    ctx: &'a SyncContext,
    slug: &'a RepoSlug,
    /// Repeats lane settlement, conflict checks and reads even where GitHub shows no change.
    recovering: bool,
    found: SweepFindings,
}

impl SyncPass<'_> {
    /// Like [`SyncContext::or_recover_later`], but an exhausted GitHub quota ends the pass.
    fn or_recover_later<T>(
        &self,
        step: impl Display,
        result: ForemandResult<T>,
    ) -> ForemandResult<Option<T>> {
        let result = end_on_exhausted_quota(result)?;
        Ok(self.ctx.or_recover_later(self.slug.as_str(), step, result))
    }
}

/// What a sync learned that no webhook had stored, and the events that followed, by kind.
#[derive(Default)]
struct SweepFindings {
    changes: BTreeMap<&'static str, usize>,
    events: BTreeMap<&'static str, usize>,
}

impl SweepFindings {
    fn add(&mut self, kind: &'static str, count: usize) {
        if count > 0 {
            *self.changes.entry(kind).or_default() += count;
        }
    }
}

pub(super) struct RefreshedPullFiles {
    pub(super) base_sha: String,
    pub(super) files: Vec<String>,
}

impl DeltaSyncer {
    pub fn new(client: Arc<dyn TrackerDeltaClient>) -> Self {
        Self {
            foreground: client.foreground().unwrap_or_else(|| client.clone()),
            client,
            last_relation_refresh: Mutex::default(),
            last_main_health: Mutex::default(),
            completed_health: Mutex::default(),
            config_locks: WeakLockMap::new(128),
        }
    }

    /// Serializes catch-up per repository and rechecks mergeability against the current default head.
    /// Settles an owed recovery only if every step finished and nothing has failed since it began.
    pub async fn sync_repo(
        &self,
        ctx: &SyncContext,
        repo: &str,
    ) -> ForemandResult<DeltaSyncReport> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let name = slug.as_str();
        let lock = ctx.core.repo_sync_lock(name);
        let guard = lock.lock().await;
        let attempt = ctx.recovery.begin(name, ctx.core.clock.now_unix());
        let mut pass = SyncPass {
            ctx,
            slug: &slug,
            recovering: attempt.owed,
            found: SweepFindings::default(),
        };
        let result = self.run_pass(&mut pass).await;
        if let Some(reset) = result.as_ref().err().and_then(quota_reset) {
            ctx.quota_pause.extend(reset);
        }
        drop(guard);
        self.report_rate_limits(&ctx.core).await;
        if let Ok((_, open)) = &result {
            super::pr_check::sync_pr_checks(ctx, name, open);
        }
        ctx.settle_follow_ups(name).await;
        let SweepFindings { changes, events } = pass.found;
        info!(
            repo = name,
            recovering = attempt.owed,
            completed = result.is_ok(),
            ?changes,
            ?events,
            "catch-up sync findings"
        );
        match result {
            Ok((report, _)) => {
                ctx.recovery.settle(name, attempt);
                Ok(report)
            }
            Err(error) => {
                ctx.owe_recovery(name);
                Err(error)
            }
        }
    }

    pub(super) async fn report_rate_limits(&self, core: &DaemonCore) {
        if let Some(governor) = self.client.rate_limit_governor()
            && let Err(err) = reconcile_rate_limits(core, governor).await
        {
            warn!(error = %err, "could not commit GitHub quota alerts");
        }
    }

    async fn run_pass(
        &self,
        pass: &mut SyncPass<'_>,
    ) -> ForemandResult<(DeltaSyncReport, Vec<PullRecord>)> {
        let (ctx, name) = (pass.ctx, pass.slug.as_str());
        let core = &ctx.core;
        let store = &core.store;

        let mut record = self.load_repo(ctx, name).await?;
        let sync_watermark = core.clock.now_unix().saturating_sub(1);
        let branch = self
            .client
            .fetch_default_branch_sha(pass.slug, &record.default_branch)
            .await;
        let branch = end_on_exhausted_quota(branch)?;
        self.sync_config(pass, &mut record, branch.is_ok()).await?;
        refresh_sync_catalog(pass, &record).await?;
        let issues = self.sync_issues(pass, &record).await?;

        let pulls = self.sync_pulls(pass, &record).await?;
        let open = observe_open_pulls(core, name).await?;
        settle_merged_lanes(pass, &pulls).await;
        let refresh_files = !pulls.not_modified || pass.recovering;
        self.hydrate_open_pulls(pass, &record, &open, refresh_files)
            .await?;
        let (relations_hydrated, relation_completeness) =
            self.sync_relations(pass, &issues).await?;

        self.reconcile_default_branch(pass, &record, branch?)
            .await?;
        let checked = recheck_open_pulls(pass, &record, &open, &pulls).await?;

        self.reconcile_repo_watch(pass, &open).await?;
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
        pass: &mut SyncPass<'_>,
        record: &RepoRecord,
        observed: Option<String>,
    ) -> ForemandResult<()> {
        let current = self.refresh_default_branch(pass, record, observed).await?;
        if let Some(head) = current.as_deref() {
            let refreshed = self.refresh_release_source(pass, record, head).await;
            let step = "reading the release workflows";
            pass.or_recover_later(step, refreshed)?;
        }
        let head = current.as_deref().map(DefaultHead::Observed);
        reconcile_default_visual_qa(pass.ctx, record, head).await;
        Ok(())
    }

    /// Detects the release checks of a repository that declares none. A failed read keeps the
    /// previous source.
    async fn refresh_release_source(
        &self,
        pass: &SyncPass<'_>,
        record: &RepoRecord,
        head: &str,
    ) -> ForemandResult<()> {
        let config = record.config_yaml.as_deref().map(parse_config);
        let Some(Ok(config)) = config else {
            return Ok(());
        };
        if config.release.is_some() {
            return Ok(());
        }
        let current = StoredReleaseSource::read(record)
            .is_some_and(|stored| stored.commit == head && stored.config_sha == record.config_sha);
        if current {
            return Ok(());
        }
        let files = self.client.fetch_workflow_files(pass.slug, head).await?;
        let Some(files) = files else {
            return Ok(());
        };
        let detected = StoredReleaseSource {
            commit: head.to_owned(),
            config_sha: record.config_sha.clone(),
            source: detect_release_source(&config, &record.default_branch, &files),
        };
        let json = serde_json::to_string(&detected)?;
        let store = &pass.ctx.core.store;
        store
            .set_repo_release_source(pass.slug.as_str(), &json)
            .await?;
        Ok(())
    }

    /// Stores what `.github/foreman.yml` on the default branch now holds, and returns the kind of
    /// change. A missing file removes a configuration read from GitHub only if `branch_exists`.
    /// Until a change is stored, `record` keeps the stored configuration.
    async fn refresh_config(
        &self,
        client: &dyn TrackerDeltaClient,
        core: &DaemonCore,
        record: &mut RepoRecord,
        branch_exists: bool,
    ) -> ForemandResult<Option<&'static str>> {
        let slug = RepoSlug::parse(&record.repo)?.canonical();
        let name = slug.as_str();
        let lock = self.config_locks.get(name.to_owned());
        let _guard = lock.lock().await;
        if let Some(stored) = core.store.get_repo(name).await? {
            record.config_yaml = stored.config_yaml;
            record.config_sha = stored.config_sha;
        }
        let read = client
            .fetch_repo_config(&slug, &record.default_branch, record.config_sha.as_deref())
            .await?;
        let (config, change) = match read {
            RepoConfigRead::Unchanged => return Ok(None),
            RepoConfigRead::Updated { yaml, sha } => {
                core.update_repo_config(name, &yaml, &sha).await?;
                let changed = record.config_yaml.as_ref() != Some(&yaml);
                (Some((yaml, sha)), changed.then_some("config_updated"))
            }
            RepoConfigRead::Deleted => {
                let Some(sha) = record.config_sha.as_deref().filter(|_| branch_exists) else {
                    return Ok(None);
                };
                if !core.store.clear_repo_config(name, sha).await? {
                    return Ok(None);
                }
                core.report_unmergeable_visual_qa(name, None).await?;
                (None, Some("config_deleted"))
            }
        };
        (record.config_yaml, record.config_sha) = config.unzip();
        Ok(change)
    }

    async fn sync_config(
        &self,
        pass: &mut SyncPass<'_>,
        record: &mut RepoRecord,
        branch_exists: bool,
    ) -> ForemandResult<()> {
        let change = self
            .refresh_config(&*self.client, &pass.ctx.core, record, branch_exists)
            .await;
        let step = "reading .github/foreman.yml";
        if let Some(kind) = pass.or_recover_later(step, change)?.flatten() {
            pass.found.add(kind, 1);
        }
        Ok(())
    }

    /// Applies the configuration on the default branch after a push, which proves that the branch
    /// exists.
    pub(super) async fn refresh_pushed_config(&self, ctx: &SyncContext, record: &mut RepoRecord) {
        let refreshed = self
            .refresh_config(&*self.foreground, &ctx.core, record, true)
            .await;
        let step = "reading a pushed .github/foreman.yml";
        ctx.or_recover_later(&record.repo, step, refreshed);
    }

    /// Returns the stored head, which a push may have moved past `observed`.
    async fn refresh_default_branch(
        &self,
        pass: &mut SyncPass<'_>,
        record: &RepoRecord,
        observed: Option<String>,
    ) -> ForemandResult<Option<String>> {
        let (core, slug) = (&pass.ctx.core, pass.slug);
        let (repo, known) = (slug.as_str(), record.default_sha.as_deref());
        let observed = observed
            .map(|raw| sync_sha(&raw, "default branch"))
            .transpose()?;
        self.refresh_main_health(pass, &record.default_branch, observed.as_deref())
            .await?;
        if let Some(head) = observed
            .as_deref()
            .or(known)
            .filter(|sha| !is_zero_sha(sha))
        {
            pass.ctx.mirror_default_head(record, head).await;
        }
        if let Some(observed) = observed
            && !is_zero_sha(&observed)
            && known != Some(observed.as_str())
            && core
                .update_repo_default_sha_if_expected(repo, known, &observed)
                .await?
        {
            pass.found.add("default_branch_moved", 1);
        }
        let stored = core.store.get_repo(repo).await?;
        Ok(stored.and_then(|repo| repo.default_sha))
    }

    /// Skips a head read recently, unless the pass recovers. Webhooks report check changes sooner.
    async fn refresh_main_health(
        &self,
        pass: &mut SyncPass<'_>,
        default_branch: &str,
        head: Option<&str>,
    ) -> ForemandResult<()> {
        let (ctx, slug) = (pass.ctx, pass.slug);
        let core = &ctx.core;
        let now = core.clock.now_unix();
        let refreshes = || {
            self.last_main_health
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        let recent = refreshes().get(slug.as_str()).is_some_and(|last| {
            Some(last.head.as_str()) == head
                && !interval_elapsed(last.at, now, MAIN_HEALTH_REFRESH_INTERVAL_SECS)
        });
        if recent && !pass.recovering {
            return Ok(());
        }
        let mut recorded = false;
        for _ in 0..MAX_MAIN_HEALTH_READS {
            let read = core.store.begin_main_health_read(slug.as_str());
            let Some(commits) = self
                .client
                .fetch_default_branch_commits(slug, default_branch, MAX_MAIN_HEALTH_COMMITS)
                .await?
            else {
                return Ok(());
            };
            let fetched = main_commits_to_stored(commits);
            let merged = core.store.merge_main_health_read(read, fetched).await?;
            if merged.changed && !recorded {
                recorded = true;
                pass.found.add("main_health_changed", 1);
            }
            if merged.confirmed {
                if let Some(head) = head.map(ToOwned::to_owned) {
                    let refresh = MainHealthRefresh { head, at: now };
                    refreshes().insert(slug.as_str().to_owned(), refresh);
                }
                return Ok(());
            }
        }
        ctx.owe_recovery(slug.as_str());
        Ok(())
    }

    async fn sync_issues(
        &self,
        pass: &mut SyncPass<'_>,
        repo: &RepoRecord,
    ) -> ForemandResult<SyncIssuesOutcome> {
        let (core, slug) = (&pass.ctx.core, pass.slug);
        let DeltaFetchOutcome::Modified { items, etag } = self
            .client
            .fetch_issues_delta(slug, repo.last_sync_at, repo.etag_issues.as_deref())
            .await?
        else {
            return Ok(SyncIssuesOutcome {
                not_modified: true,
                upserted: 0,
                changed: HashSet::new(),
                etag: repo.etag_issues.clone(),
            });
        };
        let since = repo
            .last_sync_at
            .map_or(i64::MIN, |last| last.saturating_sub(ISSUE_CHANGE_SKEW_SECS));
        let mut changed: HashSet<_> = items
            .iter()
            .filter(|issue| issue.updated_at <= 0 || issue.updated_at >= since)
            .map(|issue| issue.number)
            .collect();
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
        let mut all_stored = Ok(());
        for issue in records {
            let number = issue.number;
            match store_fetched_issue(core, issue).await {
                Ok(Some(finding)) => {
                    changed.insert(number);
                    if let Some(kind) = finding {
                        pass.found.add(kind, 1);
                    }
                }
                Ok(None) => {}
                Err(error) => all_stored = all_stored.and(Err(error)),
            }
        }
        all_stored?;
        Ok(SyncIssuesOutcome {
            not_modified: false,
            upserted,
            changed,
            etag,
        })
    }

    /// Reads the relations of the open issues in `issues`. When a repair is due it reads every open
    /// issue, because GitHub need not report a relation change as an issue change. Issues that open
    /// meanwhile are read too, each once and in at most [`MAX_RELATION_FOLLOW_UPS`] more reads. Any
    /// that remain leave the relations incomplete.
    async fn sync_relations(
        &self,
        pass: &mut SyncPass<'_>,
        issues: &SyncIssuesOutcome,
    ) -> ForemandResult<(bool, RelationCompleteness)> {
        let (core, slug) = (&pass.ctx.core, pass.slug);
        let name = slug.as_str();
        let now = core.clock.now_unix();
        let completeness = core.relation_completeness(name);
        let refresh_due = self
            .last_relation_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_none_or(|&last| interval_elapsed(last, now, RELATION_REFRESH_INTERVAL_SECS));
        let repair = refresh_due || pass.recovering || !completeness.is_fully_complete();
        if !repair && issues.changed.is_empty() {
            return Ok((false, completeness));
        }
        let open = core.store.list_issues(name, Some("open")).await?;
        let (asked, skipped): (Vec<u64>, Vec<u64>) = open
            .into_iter()
            .map(|issue| issue.number)
            .partition(|number| repair || issues.changed.contains(number));
        let mut settled = skipped
            .into_iter()
            .flat_map(|issue| IssueRelation::KINDS.map(|kind| (issue, kind)))
            .collect();
        let mut hydrated = repair || !asked.is_empty();
        let read = core.store.begin_relation_read(name);
        let answer = if hydrated {
            self.client.fetch_issue_relations(slug, &asked).await?
        } else {
            HydratedRelations::complete(Vec::new())
        };
        let mut missed = store_relations(pass, read, &asked, answer, &mut settled).await?;
        let mut requested: HashSet<_> = asked.into_iter().collect();
        let mut follow_up = None;
        for _ in 0..MAX_RELATION_FOLLOW_UPS {
            let opened: BTreeSet<_> = missed
                .iter()
                .flatten()
                .map(|&(issue, _)| issue)
                .filter(|issue| !requested.contains(issue))
                .collect();
            if opened.is_empty() {
                break;
            }
            follow_up.get_or_insert_with(|| core.begin_relation_follow_up(name));
            requested.extend(&opened);
            hydrated = true;
            let asked: Vec<_> = opened.into_iter().collect();
            let read = core.store.begin_relation_read(name);
            let answer = self.client.fetch_issue_relations(slug, &asked).await?;
            missed = store_relations(pass, read, &asked, answer, &mut settled).await?;
        }
        let completeness = missed.map_or_else(RelationCompleteness::default, |missed| {
            let complete = |kind| missed.iter().all(|&(_, missed)| missed != kind);
            RelationCompleteness {
                sub_issues_complete: complete(IssueRelationKind::SubIssue),
                blocked_by_complete: complete(IssueRelationKind::BlockedBy),
            }
        });
        core.set_relation_completeness(name, completeness);
        drop(follow_up);
        if !completeness.is_fully_complete() {
            pass.ctx.owe_recovery(name);
        } else if repair {
            self.last_relation_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.to_owned(), now);
        }
        Ok((hydrated, completeness))
    }

    pub(super) async fn refresh_pull_files(
        &self,
        core: &DaemonCore,
        repo: &str,
        pr_number: u64,
        head_sha: &str,
    ) -> ForemandResult<Option<RefreshedPullFiles>> {
        Self::store_pull_files(&*self.foreground, core, repo, pr_number, head_sha).await
    }

    async fn store_pull_files(
        client: &dyn TrackerDeltaClient,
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
        let Some(files) = client.fetch_pull_files(&slug, pr_number).await? else {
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
}

struct SyncIssuesOutcome {
    not_modified: bool,
    upserted: usize,
    /// Issues that GitHub changed since the last sync, including those a webhook already stored,
    /// and older ones whose stored version was missing or outdated.
    changed: HashSet<u64>,
    etag: Option<String>,
}

fn is_auth_or_broker(error: &ForemandError) -> bool {
    matches!(
        error,
        ForemandError::Broker(_) | ForemandError::BrokerUnavailable(_)
    ) || matches!(error, ForemandError::GitHub(error) if error.is_unauthorized())
}

/// Whether a failed read dooms the rest of the sync: no credential, or no quota left.
pub(super) fn stops_sync(error: &ForemandError) -> bool {
    is_auth_or_broker(error) || quota_reset(error).is_some()
}

/// The outer error is an exhausted GitHub quota. The inner result is any other outcome.
fn end_on_exhausted_quota<T>(result: ForemandResult<T>) -> ForemandResult<ForemandResult<T>> {
    match result {
        Err(error) if quota_reset(&error).is_some() => Err(error),
        result => Ok(result),
    }
}

fn interval_elapsed(last: i64, now: i64, interval: i64) -> bool {
    now < last || now.saturating_sub(last) >= interval
}

async fn refresh_sync_catalog(pass: &SyncPass<'_>, record: &RepoRecord) -> ForemandResult<()> {
    let core = &pass.ctx.core;
    if core.tracker_write().is_none() {
        return Ok(());
    }
    let name = pass.slug.as_str();
    match core.refresh_repo_catalog(record).await {
        Ok(catalog) if catalog.usable_for(&record.default_branch) => {}
        Ok(_) => pass.ctx.owe_recovery(name),
        Err(error) if stops_sync(&error) => return Err(error),
        Err(error) => {
            pass.ctx
                .or_recover_later(name, "refreshing repository catalog", Err::<(), _>(error));
        }
    }
    Ok(())
}

type RelationOwners = HashSet<(u64, IssueRelationKind)>;

/// Stores GitHub's `answer` about the relations of `asked` and returns the open issues whose
/// relations are still unknown, or `None` if a later read was already stored. `settled` holds those
/// whose stored relations are current. An issue leaves it on closing, which removes its relations.
async fn store_relations(
    pass: &mut SyncPass<'_>,
    read: RelationRead,
    asked: &[u64],
    answer: HydratedRelations,
    settled: &mut RelationOwners,
) -> ForemandResult<Option<RelationOwners>> {
    let (fetched, relations) = answer.into_fetched(asked);
    let store = &pass.ctx.core.store;
    let Some(applied) = store.apply_relation_read(read, fetched, relations).await? else {
        return Ok(None);
    };
    for relation in applied.changed {
        if asked.contains(&relation.parent_or_blocked) {
            let change = match relation.kind {
                IssueRelationKind::SubIssue => "sub_issue_changed",
                IssueRelationKind::BlockedBy => "blocked_by_changed",
            };
            pass.found.add(change, 1);
        }
    }
    let (kept, missed) = applied
        .unread
        .into_iter()
        .partition(|owner| settled.contains(owner));
    *settled = kept;
    settled.extend(applied.read);
    Ok(Some(missed))
}

/// Returns `None` if the stored issue was newer or the same version. Otherwise returns the kind of
/// change, if the version changed anything that foremand stores.
async fn store_fetched_issue(
    core: &DaemonCore,
    issue: IssueRecord,
) -> ForemandResult<Option<Option<&'static str>>> {
    let (repo, number) = (issue.repo.clone(), issue.number);
    let replaced = Arc::new(Mutex::new(None));
    let compared = Arc::clone(&replaced);
    let stored = store_issue_version(core, &repo, number, move |previous| {
        *compared.lock().unwrap_or_else(|e| e.into_inner()) = previous.cloned();
        issue
    })
    .await?;
    let StoredIssue::Current(stored) = stored else {
        return Ok(None);
    };
    let replaced = replaced.lock().unwrap_or_else(|e| e.into_inner()).take();
    Ok(match replaced {
        None => Some(Some("issue_new")),
        Some(old) if issue_differs(&old, &stored) => Some(Some("issue_changed")),
        Some(old) => (old.updated_at != stored.updated_at).then_some(None),
    })
}

/// Ignores the order of labels, and the time, which GitHub also moves for changes that foremand
/// does not store.
fn issue_differs(stored: &IssueRecord, fetched: &IssueRecord) -> bool {
    let content = |issue: &IssueRecord| {
        let mut issue = issue.clone();
        issue.labels.sort_unstable();
        IssueRecord {
            foreman_block_json: None,
            updated_at: 0,
            ..issue
        }
    };
    content(stored) != content(fetched)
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

async fn settle_merged_lanes(pass: &SyncPass<'_>, pulls: &SyncPullsOutcome) {
    if pulls.newly_merged_or_closed || pass.recovering {
        let (ctx, repo) = (pass.ctx, pass.slug.as_str());
        let settled = ctx.lifecycle.verify_ingested_pulls(repo).await;
        ctx.or_recover_later(repo, "settling lanes of merged and closed PRs", settled);
    }
}

async fn recheck_open_pulls(
    pass: &mut SyncPass<'_>,
    repo: &RepoRecord,
    open: &[PullRecord],
    pulls: &SyncPullsOutcome,
) -> ForemandResult<Option<Vec<u64>>> {
    let stored = pass.ctx.core.store.get_repo(&repo.repo).await?;
    let Some(base_sha) = stored.and_then(|repo| repo.default_sha) else {
        return Ok(None);
    };
    let recheck_all = pass.recovering || repo.default_sha.as_ref() != Some(&base_sha);
    let tracker = pass.ctx.tracker();
    let candidates: Vec<_> = open
        .iter()
        .filter(|pr| tracker.targets_default_branch(repo, pr.number))
        .filter(|pr| {
            recheck_all
                || pulls.changed_open.contains(&pr.number)
                || pr.mergeable_local == MergeableLocal::Unknown
        })
        .filter_map(|pr| valid_candidate(pr.number, &pr.head_sha))
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    let checks = pass
        .ctx
        .run_conflict_check_for_candidates(&repo.repo, &base_sha, candidates)
        .await?;
    Ok(Some(
        checks.into_iter().map(|check| check.pr_number).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use foreman_runtime::BoxFuture;
    use foreman_store::test_support::make_repo;
    use foreman_test_support::{TestGitRepo, git};
    use serde_json::{Value, json};

    use super::*;
    use crate::ingress::{DeltaIssue, DeltaPull};
    use crate::test_support::{InertDeltaClient, WhClient, test_daemon_config};
    use crate::{ForemandBuilder, ForemandDaemon, InMemoryBrokerClient};

    struct DefaultHeadOnGitHub(Mutex<String>);

    impl TrackerDeltaClient for DefaultHeadOnGitHub {
        fn fetch_issues_delta<'a>(
            &'a self,
            slug: &'a RepoSlug,
            since: Option<i64>,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
            InertDeltaClient.fetch_issues_delta(slug, since, etag)
        }

        fn fetch_pulls_delta<'a>(
            &'a self,
            slug: &'a RepoSlug,
            state: &'a str,
            since: Option<i64>,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
            InertDeltaClient.fetch_pulls_delta(slug, state, since, etag)
        }

        fn fetch_default_branch_sha<'a>(
            &'a self,
            _: &'a RepoSlug,
            _: &'a str,
        ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
            Box::pin(async { Ok(Some(self.0.lock().unwrap().clone())) })
        }

        fn fetch_issue_relations<'a>(
            &'a self,
            slug: &'a RepoSlug,
            issues: &'a [u64],
        ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
            InertDeltaClient.fetch_issue_relations(slug, issues)
        }
    }

    const REPO: &str = "acme/app";
    const SECRET: &str = "default-head-test";

    struct Rig {
        tmp: tempfile::TempDir,
        remote: TestGitRepo,
        first: String,
        github: Arc<DefaultHeadOnGitHub>,
        daemon: ForemandDaemon,
    }

    impl Rig {
        async fn start() -> Self {
            let remote = TestGitRepo::empty();
            let first = remote.commit_file("a.txt", b"0", "first");
            remote.push_ref("main");
            let tmp = tempfile::tempdir().unwrap();
            let github = Arc::new(DefaultHeadOnGitHub(Mutex::new(first.clone())));
            let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), Some(SECRET)))
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .with_delta_client(github.clone())
                .start()
                .await
                .unwrap();
            let mut record = make_repo(REPO);
            record.checkout_path = Some(remote.origin_url().to_owned());
            record.default_sha = None;
            daemon.core().store.upsert_repo(record).await.unwrap();
            Self {
                tmp,
                remote,
                first,
                github,
                daemon,
            }
        }

        fn hooks(&self) -> WhClient {
            WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET))
        }

        async fn sync(&self) {
            let ctx = self.daemon.sync_context().unwrap();
            let syncer = ctx.delta_syncer.as_ref().unwrap();
            syncer.sync_repo(ctx, REPO).await.unwrap();
        }

        fn mirror(&self) -> std::path::PathBuf {
            let root = &self.daemon.core().config.mirrors_root;
            root.join("mirrors/acme/app.git")
        }

        async fn stored_head(&self) -> Option<String> {
            let repo = self.daemon.core().store.get_repo(REPO).await;
            repo.unwrap().unwrap().default_sha
        }

        fn owes_recovery(&self) -> bool {
            let recovery = &self.daemon.sync_context().unwrap().recovery;
            recovery.retry_times().contains_key(REPO)
        }

        async fn push(&self, delivery: &str, head: &str) -> (u16, Value) {
            let push = push_of(head).to_string();
            let hooks = self.hooks();
            hooks
                .raw(Some("push"), Some(delivery), None, push.as_bytes())
                .await
        }
    }

    fn push_of(head: &str) -> Value {
        json!({"repository": {"full_name": REPO}, "ref": "refs/heads/main", "after": head})
    }

    #[tokio::test]
    async fn a_default_head_that_the_remote_lacks_is_stored_and_owes_a_recovery() {
        let rig = Rig::start().await;
        rig.sync().await;
        assert!(!rig.owes_recovery());
        let absent = "d".repeat(40);
        rig.github.0.lock().unwrap().clone_from(&absent);
        rig.sync().await;
        assert_eq!(rig.stored_head().await, Some(absent));
        assert!(rig.owes_recovery());
        rig.daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_push_fails_until_the_mirror_holds_its_head() {
        let rig = Rig::start().await;
        let store = &rig.daemon.core().store;
        store
            .update_repo_default_sha(REPO, &rig.first)
            .await
            .unwrap();
        let second = rig.remote.commit_on_branch("main", "a.txt", b"1", "second");
        let origin = std::path::Path::new(rig.remote.origin_url());
        let away = origin.with_extension("away");
        assert!(!rig.owes_recovery());

        for (delivery, head) in [("same-head", &rig.first), ("new-head", &second)] {
            std::fs::rename(origin, &away).unwrap();
            if head == &second {
                std::fs::remove_dir_all(rig.mirror()).unwrap();
            }
            for attempt in 1..=2 {
                let (status, reply) = rig.push(delivery, head).await;
                assert_ne!(status, 200, "{delivery} {attempt}: {reply}");
                assert!(rig.owes_recovery(), "{delivery} {attempt}");
                assert_eq!(rig.stored_head().await.as_ref(), Some(head), "{delivery}");
            }
            std::fs::rename(&away, origin).unwrap();
            for delivery in [delivery.to_owned(), format!("{delivery}-again")] {
                let (status, reply) = rig.push(&delivery, head).await;
                assert_eq!(status, 200, "{delivery}: {reply}");
                assert_eq!(reply["detail"]["skipped"], "no_op_same_sha", "{delivery}");
            }
        }
        rig.daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn every_new_default_head_can_be_fetched_from_the_mirror() {
        let rig = Rig::start().await;
        let Rig {
            tmp, remote, first, ..
        } = &rig;
        let hooks = rig.hooks();
        let judge = tmp.path().join("judge");
        std::fs::create_dir(&judge).unwrap();
        git(&judge, &["init", "--quiet"]);
        let mirror = rig.mirror();
        assert!(!mirror.exists());

        for (step, by) in ["first sync", "later sync", "push", "merge"]
            .into_iter()
            .enumerate()
        {
            let head = if step == 0 {
                first.clone()
            } else {
                remote.commit_on_branch("main", "a.txt", by.as_bytes(), by)
            };
            match by {
                "push" => {
                    hooks.ok("push", by, push_of(&head)).await;
                }
                "merge" => {
                    let merge = json!({
                        "action": "closed", "repository": {"full_name": REPO},
                        "pull_request": {
                            "number": 7, "state": "closed", "merged": true, "draft": false,
                            "merge_commit_sha": head, "body": "",
                            "head": {"sha": first, "ref": "lane"},
                            "base": {"sha": first, "ref": "main"},
                        }
                    });
                    hooks.ok("pull_request", by, merge).await;
                }
                _ => {
                    rig.github.0.lock().unwrap().clone_from(&head);
                    rig.sync().await;
                }
            }
            assert_eq!(rig.stored_head().await.as_ref(), Some(&head), "{by}");
            let source = mirror.to_str().unwrap();
            git(
                &judge,
                &["fetch", "--quiet", "--no-tags", "--", source, &head],
            );
            assert_eq!(git(&judge, &["rev-parse", "FETCH_HEAD"]), head, "{by}");
        }
        rig.daemon.shutdown().await.unwrap();
    }

    struct BlockingIssuesDeltaClient {
        issues_entered: Arc<tokio::sync::Notify>,
        release_issues: Arc<tokio::sync::Notify>,
        config_yaml: String,
    }

    impl TrackerDeltaClient for BlockingIssuesDeltaClient {
        fn fetch_issues_delta<'a>(
            &'a self,
            _slug: &'a RepoSlug,
            _since: Option<i64>,
            _etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
            Box::pin(async {
                self.issues_entered.notify_one();
                self.release_issues.notified().await;
                Ok(DeltaFetchOutcome::NotModified)
            })
        }

        fn fetch_pulls_delta<'a>(
            &'a self,
            slug: &'a RepoSlug,
            state: &'a str,
            since: Option<i64>,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
            InertDeltaClient.fetch_pulls_delta(slug, state, since, etag)
        }

        fn fetch_default_branch_sha<'a>(
            &'a self,
            _slug: &'a RepoSlug,
            _branch: &'a str,
        ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
            Box::pin(async { Ok(Some("a".repeat(40))) })
        }

        fn fetch_repo_config<'a>(
            &'a self,
            _slug: &'a RepoSlug,
            _branch: &'a str,
            _current_sha: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<RepoConfigRead>> {
            let yaml = self.config_yaml.clone();
            Box::pin(async move {
                Ok(RepoConfigRead::Updated {
                    yaml,
                    sha: "b".repeat(40),
                })
            })
        }

        fn fetch_issue_relations<'a>(
            &'a self,
            slug: &'a RepoSlug,
            issues: &'a [u64],
        ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
            InertDeltaClient.fetch_issue_relations(slug, issues)
        }
    }

    #[tokio::test]
    async fn sync_populates_repo_config_before_issue_pagination_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let issues_entered = Arc::new(tokio::sync::Notify::new());
        let release_issues = Arc::new(tokio::sync::Notify::new());
        let expected_yaml = "contract: 2\nareas: [core]\n".to_owned();
        let client = Arc::new(BlockingIssuesDeltaClient {
            issues_entered: Arc::clone(&issues_entered),
            release_issues: Arc::clone(&release_issues),
            config_yaml: expected_yaml.clone(),
        });
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), Some(SECRET)))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_delta_client(client)
            .start()
            .await
            .unwrap();
        let mut record = make_repo(REPO);
        record.config_yaml = None;
        record.config_sha = None;
        daemon.core().store.upsert_repo(record).await.unwrap();

        let ctx = daemon.sync_context().unwrap().clone();
        let syncer = ctx.delta_syncer.as_ref().unwrap().clone();
        let task = tokio::spawn(async move { syncer.sync_repo(&ctx, REPO).await });

        issues_entered.notified().await;
        let stored = daemon.core().store.get_repo(REPO).await.unwrap().unwrap();
        assert_eq!(stored.config_yaml.as_deref(), Some(expected_yaml.as_str()));

        release_issues.notify_one();
        task.await.unwrap().unwrap();
        daemon.shutdown().await.unwrap();
    }
}
