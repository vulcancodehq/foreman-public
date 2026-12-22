use std::collections::{BTreeSet, HashMap};

use rusqlite::Connection;

use crate::sidecar::{StoredPrFiles, read_attention_timestamps_tx};
use crate::{
    IssueRecord, IssueRelation, LaneRecord, NoticeRecord, PrAttentionTimestamp, PullRecord,
    RateLimitRecord, RepoRecord, Store, StoreError, StoreResult, StoredMainHealthCommit,
};

pub struct RepoPlanRows {
    pub issues: Vec<IssueRecord>,
    pub relations: Vec<IssueRelation>,
    pub pulls: Vec<PullRecord>,
    pub lanes: Vec<LaneRecord>,
    pub pr_files: HashMap<u64, StoredPrFiles>,
    pub main_commits: Option<Vec<StoredMainHealthCommit>>,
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
            Ok(StatusSnapshot {
                repos: match repo {
                    Some(name) => vec![require_repo(tx, name)?],
                    None => Self::list_repos_on(tx)?,
                },
                active_lanes: Self::list_active_lanes_on(tx, None)?,
                open_notices: Self::list_notices_on(tx, repo, false)?,
                event_cursor: Self::latest_event_cursor_for_repo_on(tx, repo)?,
            })
        })
        .await
    }
}

fn require_repo(conn: &Connection, repo: &str) -> StoreResult<RepoRecord> {
    Store::get_repo_on(conn, repo)?.ok_or_else(|| StoreError::NotFound {
        entity: "repo",
        key: repo.to_owned(),
    })
}
