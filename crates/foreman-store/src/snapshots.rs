use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::u64_to_sql;
use crate::lanes::select_lane_tx;
use crate::sidecar::{StoredPrFiles, read_attention_timestamps_tx, read_late_conflict_disarms_on};
use crate::{
    IssueRecord, IssueRelation, LaneRecord, LateConflictDisarmRecord, NoticeRecord,
    PrAttentionTimestamp, PullRecord, RateLimitRecord, RepoRecord, Store, StoreError, StoreResult,
    StoredMainHealthCommit,
};

pub struct RepoPlanRows {
    pub issues: Vec<IssueRecord>,
    pub relations: Vec<IssueRelation>,
    pub pulls: Vec<PullRecord>,
    pub lanes: Vec<LaneRecord>,
    pub pr_files: HashMap<u64, StoredPrFiles>,
    pub main_commits: Option<Vec<StoredMainHealthCommit>>,
    pub late_conflict_disarms: BTreeMap<u64, LateConflictDisarmRecord>,
}

impl RepoPlanRows {
    fn read(conn: &Connection, repo: &str) -> StoreResult<Self> {
        Ok(Self {
            issues: Store::list_issues_on(conn, repo, None)?,
            relations: Store::list_issue_relations_on(conn, repo, None)?,
            pulls: Store::list_pulls_on(conn, repo, None)?,
            lanes: Store::list_lanes_for_repo_on(conn, repo)?,
            pr_files: Store::list_pr_files_for_repo_on(conn, repo)?,
            main_commits: Store::list_main_health_commits_on(conn, repo)?,
            late_conflict_disarms: read_late_conflict_disarms_on(conn, repo)?,
        })
    }
}

pub struct RepoSnapshot {
    pub repo: RepoRecord,
    pub plan: RepoPlanRows,
    pub pr_timestamps: HashMap<u64, PrAttentionTimestamp>,
    pub open_notices: Vec<NoticeRecord>,
    pub rate_limits: Vec<RateLimitRecord>,
    pub scoped_descendants: BTreeSet<u64>,
    pub event_cursor: i64,
}

pub struct StatusSnapshot {
    pub repos: Vec<RepoRecord>,
    pub active_lanes: Vec<LaneRecord>,
    pub open_notices: Vec<NoticeRecord>,
    pub event_cursor: i64,
    /// Stored default-branch commits, newest first, of each repository that has any.
    pub main_health_commits: HashMap<String, Vec<StoredMainHealthCommit>>,
}

pub struct PullStatusSnapshot {
    pub lane: Option<LaneRecord>,
    pub repo: RepoRecord,
    pub pull: Option<PullRecord>,
    pub merge_sha: Option<String>,
    pub event_cursor: i64,
}

impl Store {
    pub async fn load_admission_rows(&self, repo: &str) -> StoreResult<(RepoRecord, RepoPlanRows)> {
        let repo = repo.to_owned();
        self.read_tx(move |tx| Ok((require_repo(tx, &repo)?, RepoPlanRows::read(tx, &repo)?)))
            .await
    }

    pub async fn load_repo_plan_rows(&self, repo: &str) -> StoreResult<RepoPlanRows> {
        let repo = repo.to_owned();
        self.read_tx(move |tx| RepoPlanRows::read(tx, &repo)).await
    }

    /// Reads the bootstrap plan and its event cursor at the same database revision.
    pub async fn load_repo_snapshot_tx(
        &self,
        repo: &str,
        under: Vec<u64>,
    ) -> StoreResult<RepoSnapshot> {
        let repo = repo.to_owned();
        self.read_tx(move |tx| {
            let record = require_repo(tx, &repo)?;
            let mut scoped_descendants = BTreeSet::new();
            for root in under {
                scoped_descendants.extend(Self::descendants_under_on(tx, &repo, root)?);
            }
            Ok(RepoSnapshot {
                repo: record,
                plan: RepoPlanRows::read(tx, &repo)?,
                pr_timestamps: read_attention_timestamps_tx(tx, &repo)?,
                open_notices: Self::list_notices_on(tx, Some(&repo), false)?,
                rate_limits: Self::list_rate_limits_on(tx)?,
                scoped_descendants,
                event_cursor: Self::latest_event_cursor_for_repo_on(tx, Some(&repo))?,
            })
        })
        .await
    }

    pub async fn load_status_snapshot(&self, repo: Option<&str>) -> StoreResult<StatusSnapshot> {
        let repo = repo.map(str::to_owned);
        self.read_tx(move |tx| {
            let repo = repo.as_deref();
            let repos = match repo {
                Some(name) => vec![require_repo(tx, name)?],
                None => Self::list_repos_on(tx)?,
            };
            let mut main_health_commits = HashMap::new();
            for record in &repos {
                if let Some(commits) = Self::list_main_health_commits_on(tx, &record.repo)? {
                    main_health_commits.insert(record.repo.clone(), commits);
                }
            }
            Ok(StatusSnapshot {
                repos,
                main_health_commits,
                active_lanes: Self::list_active_lanes_on(tx, None)?,
                open_notices: Self::list_notices_on(tx, repo, false)?,
                event_cursor: Self::latest_event_cursor_for_repo_on(tx, repo)?,
            })
        })
        .await
    }

    /// Reads one pull request, its repository's event cursor and the lane of `attempt_id`, when
    /// given, at the same database revision.
    pub async fn load_pull_status_snapshot_tx(
        &self,
        repo: &str,
        pr: u64,
        attempt_id: Option<&str>,
    ) -> StoreResult<PullStatusSnapshot> {
        let (repo, attempt_id) = (repo.to_owned(), attempt_id.map(str::to_owned));
        self.read_tx(move |tx| {
            let lane = match &attempt_id {
                Some(attempt_id) => select_lane_tx(tx, attempt_id)?,
                None => None,
            };
            let record = require_repo(tx, &repo)?;
            let pull = Self::get_pull_on(tx, &repo, pr)?;
            let merge_sha = match &pull {
                Some(pull) if pull.state.eq_ignore_ascii_case("merged") => {
                    latest_merge_sha(tx, &repo, pr)?
                        .filter(|sha| !sha.eq_ignore_ascii_case(&pull.head_sha))
                }
                _ => None,
            };
            Ok(PullStatusSnapshot {
                lane,
                repo: record,
                pull,
                merge_sha,
                event_cursor: Self::latest_event_cursor_for_repo_on(tx, Some(&repo))?,
            })
        })
        .await
    }
}

fn latest_merge_sha(conn: &Connection, repo: &str, pr: u64) -> StoreResult<Option<String>> {
    let merge_sha: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.merge_sha') FROM events
             WHERE repo = ?1 AND pr = ?2 AND event_type = 'pr_merged'
             ORDER BY seq DESC LIMIT 1",
            params![repo, u64_to_sql(pr, "events.pr")?],
            |row| row.get(0),
        )
        .optional()?;
    Ok(merge_sha.flatten())
}

fn require_repo(conn: &Connection, repo: &str) -> StoreResult<RepoRecord> {
    Store::get_repo_on(conn, repo)?.ok_or_else(|| StoreError::NotFound {
        entity: "repo",
        key: repo.to_owned(),
    })
}
