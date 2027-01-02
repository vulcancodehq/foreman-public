//! Issues, native issue relations (including recursive `--under <epic>` traversal),
//! and pull requests persistence.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foreman_protocol::{IssueRelationKind, MergeableLocal, WatchEvent};
use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, bool_to_sql, u64_to_sql};
use crate::events::commit_pull_events;
use crate::sidecar::{
    LateConflictDisarmPhase, LateConflictDisarmRecord, OwedFollowUp, PullFollowUp,
    record_pull_ledger, update_late_conflict_disarm_on,
};
use crate::sql::{RowExt as _, query_opt, query_vec};
use crate::store::Store;

const ISSUE_SELECT: &str = "\
SELECT repo, number, state, title, body, labels_json,
       milestone, issue_type, foreman_block_json, updated_at
FROM issues";

const PULL_SELECT: &str = "\
SELECT repo, number, head_sha, base_sha, merge_base_sha, branch, state,
       draft, auto_merge, mergeable_local, conflicting_files_json,
       checks_json, reviews_json, closing_issues_json, updated_at
FROM pulls";

const RELATION_SELECT: &str =
    "SELECT parent_or_blocked, child_or_blocker, kind FROM issue_relations";

/// Persisted GitHub issue snapshot row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueRecord {
    pub repo: String,
    pub number: u64,
    pub state: String,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub issue_type: Option<String>,
    pub foreman_block_json: Option<String>,
    pub updated_at: i64,
}

impl IssueRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            number: row.get_u64(1, "issues.number")?,
            state: row.get(2)?,
            title: row.get(3)?,
            body: row.get(4)?,
            labels: row.get_json(5)?,
            milestone: row.get(6)?,
            issue_type: row.get(7)?,
            foreman_block_json: row.get(8)?,
            updated_at: row.get(9)?,
        })
    }

    /// Whether both are the same GitHub version. Ignores label order.
    fn same_version(&self, other: &Self) -> bool {
        self.updated_at == other.updated_at
            && self.state == other.state
            && self.title == other.title
            && self.body == other.body
            && self.milestone == other.milestone
            && self.issue_type == other.issue_type
            && self.sorted_labels() == other.sorted_labels()
    }

    fn sorted_labels(&self) -> Vec<&str> {
        let mut labels: Vec<_> = self.labels.iter().map(String::as_str).collect();
        labels.sort_unstable();
        labels
    }
}

/// How often each issue was written since the store opened, and which relations were. Only the
/// writer changes the counts or reads them, so a count and a row read together always match.
#[derive(Debug, Default)]
pub(crate) struct IssueChanges {
    issues: Mutex<HashMap<(String, u64), u64>>,
    relations: Mutex<RelationWrites>,
}

/// The order of relation reads and single-edge writes since the store opened.
#[derive(Debug, Default)]
struct RelationWrites {
    last: u64,
    by_repo: HashMap<String, RepoRelationWrites>,
}

#[derive(Debug, Default)]
struct RepoRelationWrites {
    /// When the newest applied read began. Older reads are refused.
    newest_read: u64,
    /// Edges written since then, including ones that were deleted or already present.
    edges: HashMap<IssueRelation, u64>,
}

impl RelationWrites {
    fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    fn repo(&mut self, repo: &str) -> &mut RepoRelationWrites {
        self.by_repo.entry(repo.to_owned()).or_default()
    }
}

/// When a read of relations from GitHub began, relative to other reads and to relation writes.
#[derive(Debug)]
pub struct RelationRead {
    repo: String,
    begun: u64,
}

/// What [`Store::apply_relation_read`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRelationRead {
    /// The edges added or removed.
    pub changed: Vec<IssueRelation>,
    /// Open issues, with the kind of relations that the read fetched in full.
    pub read: HashSet<(u64, IssueRelationKind)>,
    /// Open issues, with the kind of relations that the read did not fetch in full.
    pub unread: Vec<(u64, IssueRelationKind)>,
}

impl IssueChanges {
    fn relations(&self) -> MutexGuard<'_, RelationWrites> {
        self.relations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, repo: &str, number: u64) -> u64 {
        let counts = self.issues.lock().unwrap_or_else(PoisonError::into_inner);
        counts.get(&(repo.to_owned(), number)).copied().unwrap_or(0)
    }

    fn record(&self, repo: &str, number: u64) {
        let mut counts = self.issues.lock().unwrap_or_else(PoisonError::into_inner);
        *counts.entry((repo.to_owned(), number)).or_default() += 1;
    }
}

/// An issue row, or its absence, that can later be replaced only if nothing wrote it meanwhile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueSnapshot {
    pub issue: Option<IssueRecord>,
    change: u64,
}

/// What became of one of GitHub's versions of an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueVersionWrite {
    /// The row now holds this version.
    Stored(IssueRecord),
    /// This newer row was kept.
    Outdated(IssueRecord),
    /// The row has the same `updated_at` but other content, and was kept. GitHub's one-second
    /// times cannot tell which version is newer.
    Undecided(IssueSnapshot),
}

/// Directed native GitHub relationship between two issues in a repository.
///
/// - For [`IssueRelationKind::SubIssue`]: `parent_or_blocked` is the parent epic/issue and
///   `child_or_blocker` is the sub-issue.
/// - For [`IssueRelationKind::BlockedBy`]: `parent_or_blocked` is the blocked issue and
///   `child_or_blocker` is the blocking issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IssueRelation {
    pub parent_or_blocked: u64,
    pub child_or_blocker: u64,
    pub kind: IssueRelationKind,
}

impl IssueRelation {
    pub const KINDS: [IssueRelationKind; 2] =
        [IssueRelationKind::SubIssue, IssueRelationKind::BlockedBy];

    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            parent_or_blocked: row.get_u64(0, "issue_relations.parent_or_blocked")?,
            child_or_blocker: row.get_u64(1, "issue_relations.child_or_blocker")?,
            kind: row.get_enum(2)?,
        })
    }
}

/// Persisted pull request row with locally computed mergeability verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRecord {
    pub repo: String,
    pub number: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub merge_base_sha: Option<String>,
    pub branch: String,
    pub state: String,
    pub draft: bool,
    pub auto_merge: bool,
    pub mergeable_local: MergeableLocal,
    pub conflicting_files: Option<Vec<String>>,
    pub checks_json: String,
    pub reviews_json: String,
    pub closing_issues: Vec<u64>,
    pub updated_at: i64,
}

impl PullRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            number: row.get_u64(1, "pulls.number")?,
            head_sha: row.get(2)?,
            base_sha: row.get(3)?,
            merge_base_sha: row.get(4)?,
            branch: row.get(5)?,
            state: row.get(6)?,
            draft: row.get_bool(7, "pulls.draft")?,
            auto_merge: row.get_bool(8, "pulls.auto_merge")?,
            mergeable_local: row.get_enum(9)?,
            conflicting_files: row.get_opt_json(10)?,
            checks_json: row.get(11)?,
            reviews_json: row.get(12)?,
            closing_issues: row.get_json(13)?,
            updated_at: row.get(14)?,
        })
    }
}

/// What a pull request change announces, and what foremand must then do about it.
#[derive(Debug, Default)]
pub struct PullEffects {
    pub events: Vec<WatchEvent>,
    pub follow_ups: Vec<PullFollowUp>,
    /// The base branch, when GitHub named it. The row holds only its SHA.
    pub base_ref: Option<String>,
}

/// The stored form of [`PullEffects`].
#[derive(Debug)]
pub struct CommittedPullEffects {
    pub events: Vec<(i64, WatchEvent)>,
    pub follow_ups: Vec<OwedFollowUp>,
}

pub struct PullMergeStatusUpdate<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub mergeable: MergeableLocal,
    pub conflicting_files: Option<Vec<String>>,
    pub merge_base_sha: Option<String>,
    pub updated_at: i64,
}

impl Store {
    /// Inserts or updates a single issue row, whatever its time.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn upsert_issue(&self, issue: IssueRecord) -> StoreResult<()> {
        self.upsert_issues(vec![issue]).await
    }

    /// Atomically inserts or updates a batch of issue rows, whatever their times.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn upsert_issues(&self, issues: Vec<IssueRecord>) -> StoreResult<()> {
        let changes = Arc::clone(self.issue_changes());
        self.write_tx(move |tx| {
            issues
                .iter()
                .try_for_each(|issue| write_issue(tx, &changes, issue))
        })
        .await
    }

    /// Stores the version of an issue that `version` builds from the current row, unless that row
    /// is newer or [undecided](IssueVersionWrite::Undecided).
    pub async fn store_issue_version(
        &self,
        repo: &str,
        number: u64,
        version: impl FnOnce(Option<&IssueRecord>) -> IssueRecord + Send + 'static,
    ) -> StoreResult<IssueVersionWrite> {
        let repo = repo.to_owned();
        let changes = Arc::clone(self.issue_changes());
        self.write_tx(move |tx| {
            let snapshot = Self::issue_snapshot_on(tx, &changes, &repo, number)?;
            let issue = version(snapshot.issue.as_ref());
            settle_issue(tx, &changes, snapshot, issue)
        })
        .await
    }

    /// Stores GitHub's versions of issues in one transaction, and returns the
    /// [undecided](IssueVersionWrite::Undecided) ones.
    pub async fn store_issue_versions(
        &self,
        issues: Vec<IssueRecord>,
    ) -> StoreResult<Vec<IssueRecord>> {
        if issues.is_empty() {
            return Ok(issues);
        }
        let changes = Arc::clone(self.issue_changes());
        self.write_tx(move |tx| {
            let mut undecided = Vec::new();
            for issue in issues {
                let snapshot = Self::issue_snapshot_on(tx, &changes, &issue.repo, issue.number)?;
                let write = settle_issue(tx, &changes, snapshot, issue.clone())?;
                if matches!(write, IssueVersionWrite::Undecided(_)) {
                    undecided.push(issue);
                }
            }
            Ok(undecided)
        })
        .await
    }

    /// Stores what `version` builds from the current row, whatever the times, and returns it.
    pub async fn overwrite_issue(
        &self,
        repo: &str,
        number: u64,
        version: impl FnOnce(Option<IssueRecord>) -> IssueRecord + Send + 'static,
    ) -> StoreResult<IssueRecord> {
        let repo = repo.to_owned();
        let changes = Arc::clone(self.issue_changes());
        self.write_tx(move |tx| {
            let issue = version(Self::get_issue_on(tx, &repo, number)?);
            write_issue(tx, &changes, &issue)?;
            Ok(issue)
        })
        .await
    }

    /// Takes a snapshot for [`Self::replace_issue`]. Take it before reading GitHub.
    pub async fn issue_snapshot(&self, repo: &str, number: u64) -> StoreResult<IssueSnapshot> {
        let repo = repo.to_owned();
        let changes = Arc::clone(self.issue_changes());
        self.write_conn(move |conn| Self::issue_snapshot_on(conn, &changes, &repo, number))
            .await
    }

    fn issue_snapshot_on(
        conn: &Connection,
        changes: &IssueChanges,
        repo: &str,
        number: u64,
    ) -> StoreResult<IssueSnapshot> {
        Ok(IssueSnapshot {
            issue: Self::get_issue_on(conn, repo, number)?,
            change: changes.count(repo, number),
        })
    }

    /// Stores GitHub's answer to a read made after `expected` was taken. Returns `false` if the row
    /// was written meanwhile, even with the same content, unless it already holds the answer.
    pub async fn replace_issue(
        &self,
        expected: IssueSnapshot,
        issue: IssueRecord,
    ) -> StoreResult<bool> {
        let changes = Arc::clone(self.issue_changes());
        self.write_tx(move |tx| {
            let current = Self::issue_snapshot_on(tx, &changes, &issue.repo, issue.number)?;
            if let Some(stored) = current
                .issue
                .as_ref()
                .filter(|row| row.same_version(&issue))
            {
                confirm_issue(tx, &changes, stored)?;
                return Ok(true);
            }
            let unchanged = current == expected;
            if unchanged {
                write_issue(tx, &changes, &issue)?;
            }
            Ok(unchanged)
        })
        .await
    }

    /// Stores GitHub's version of an issue together with the relations GitHub returned with it, or
    /// neither if the row is newer or [undecided](IssueVersionWrite::Undecided).
    ///
    /// `tied` is the undecided row an earlier read left. This version replaces it if nothing wrote
    /// the row since. Relations missing from `relations` are kept.
    pub async fn store_issue_with_relations(
        &self,
        issue: IssueRecord,
        relations: Vec<IssueRelation>,
        tied: Option<IssueSnapshot>,
    ) -> StoreResult<IssueVersionWrite> {
        let repo = issue.repo.clone();
        let written = relations.clone();
        let store = move |tx: &Transaction<'_>, changes: &IssueChanges| {
            let current = Self::issue_snapshot_on(tx, changes, &issue.repo, issue.number)?;
            let write = match settle_issue(tx, changes, current, issue.clone())? {
                IssueVersionWrite::Undecided(current) if tied.as_ref() == Some(&current) => {
                    write_issue(tx, changes, &issue)?;
                    IssueVersionWrite::Stored(issue.clone())
                }
                write => write,
            };
            if matches!(write, IssueVersionWrite::Stored(_)) {
                for &relation in &relations {
                    insert_issue_relation(tx, &issue.repo, relation)?;
                }
            }
            Ok(write)
        };
        self.write_relations(repo, store, |write, writes, order| {
            if matches!(write, IssueVersionWrite::Stored(_)) {
                writes.edges.extend(written.into_iter().map(|r| (r, order)));
            }
        })
        .await
    }

    /// Fetches a single issue by `(repo, number)`.
    pub async fn get_issue(&self, repo: &str, number: u64) -> StoreResult<Option<IssueRecord>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::get_issue_on(conn, &repo, number))
            .await
    }

    fn get_issue_on(
        conn: &Connection,
        repo: &str,
        number: u64,
    ) -> StoreResult<Option<IssueRecord>> {
        query_opt(
            conn,
            &format!("{ISSUE_SELECT} WHERE repo = ?1 AND number = ?2"),
            params![repo, u64_to_sql(number, "issues.number")?],
            IssueRecord::from_row,
        )
    }

    /// Lists issues for `repo`, optionally filtered by `state`, ordered by issue number ascending.
    pub async fn list_issues(
        &self,
        repo: &str,
        state: Option<&str>,
    ) -> StoreResult<Vec<IssueRecord>> {
        let repo = repo.to_owned();
        let state = state.map(ToOwned::to_owned);
        self.read(move |conn| Self::list_issues_on(conn, &repo, state.as_deref()))
            .await
    }

    pub(crate) fn list_issues_on(
        conn: &Connection,
        repo: &str,
        state: Option<&str>,
    ) -> StoreResult<Vec<IssueRecord>> {
        match state {
            Some(state_filter) => query_vec(
                conn,
                &format!("{ISSUE_SELECT} WHERE repo = ?1 AND state = ?2 ORDER BY number ASC"),
                params![repo, state_filter],
                IssueRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!("{ISSUE_SELECT} WHERE repo = ?1 ORDER BY number ASC"),
                params![repo],
                IssueRecord::from_row,
            ),
        }
    }

    /// Replaces all `issue_relations` rows for `repo` atomically.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn replace_issue_relations(
        &self,
        repo: &str,
        relations: Vec<IssueRelation>,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "DELETE FROM issue_relations WHERE repo = ?1",
                params![&repo],
            )?;
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO issue_relations (
                     repo, parent_or_blocked, child_or_blocker, kind
                 ) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for rel in relations {
                let parent =
                    u64_to_sql(rel.parent_or_blocked, "issue_relations.parent_or_blocked")?;
                let child = u64_to_sql(rel.child_or_blocker, "issue_relations.child_or_blocker")?;
                stmt.execute(params![&repo, parent, child, rel.kind.as_str()])?;
            }
            Ok(())
        })
        .await
    }

    /// Call before reading relations from GitHub, then pass the result to
    /// [`Self::apply_relation_read`].
    #[must_use]
    pub fn begin_relation_read(&self, repo: &str) -> RelationRead {
        RelationRead {
            repo: repo.to_owned(),
            begun: self.issue_changes().relations().next(),
        }
    }

    /// Runs `op` in a transaction. Once it has committed, and before any other write, `publish`
    /// records the relations written, at the place in the order that was taken before `op` ran.
    async fn write_relations<T: Send + 'static>(
        &self,
        repo: String,
        op: impl FnOnce(&Transaction<'_>, &IssueChanges) -> StoreResult<T> + Send + 'static,
        publish: impl FnOnce(&T, &mut RepoRelationWrites, u64) + Send + 'static,
    ) -> StoreResult<T> {
        let changes = Arc::clone(self.issue_changes());
        self.write_conn(move |conn| {
            let order = changes.relations().next();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = op(&tx, &changes)?;
            tx.commit()?;
            publish(&value, changes.relations().repo(&repo), order);
            Ok(value)
        })
        .await
    }

    /// Atomically stores the relations of the open issues in `fetched`, which GitHub returned in
    /// full, and removes those of every issue that is not open. Keeps the relations of other open
    /// issues, and every edge written since `read` began.
    ///
    /// Returns `None` and stores nothing if a read that began later was already applied. Skips
    /// relations that are not in `fetched`, or whose issue numbers are non-positive or outside
    /// signed 64-bit SQLite range.
    pub async fn apply_relation_read(
        &self,
        read: RelationRead,
        mut fetched: HashSet<(u64, IssueRelationKind)>,
        relations: Vec<IssueRelation>,
    ) -> StoreResult<Option<AppliedRelationRead>> {
        let RelationRead { repo, begun } = read;
        let published = repo.clone();
        let apply = move |tx: &Transaction<'_>, changes: &IssueChanges| {
            if changes.relations().repo(&repo).newest_read > begun {
                return Ok(None);
            }
            let open: HashSet<u64> = query_vec(
                tx,
                "SELECT number FROM issues WHERE repo = ?1 AND state = 'open'",
                params![repo],
                |row| row.get_u64(0, "issues.number"),
            )?
            .into_iter()
            .collect();
            fetched.retain(|(number, _)| open.contains(number));
            let storable = |number| number > 0 && i64::try_from(number).is_ok();
            let wanted: HashSet<_> = relations
                .into_iter()
                .filter(|r| fetched.contains(&(r.parent_or_blocked, r.kind)))
                .filter(|r| storable(r.parent_or_blocked) && storable(r.child_or_blocker))
                .collect();
            let replaced: HashSet<_> = Self::list_issue_relations_on(tx, &repo, None)?
                .into_iter()
                .filter(|r| {
                    !open.contains(&r.parent_or_blocked)
                        || fetched.contains(&(r.parent_or_blocked, r.kind))
                })
                .collect();
            let mut changed: Vec<_> = wanted.symmetric_difference(&replaced).copied().collect();
            {
                let mut writes = changes.relations();
                let edges = &writes.repo(&repo).edges;
                changed.retain(|relation| edges.get(relation).is_none_or(|&write| write < begun));
            }
            for &relation in &changed {
                if wanted.contains(&relation) {
                    insert_issue_relation(tx, &repo, relation)?;
                } else {
                    remove_issue_relation(tx, &repo, relation)?;
                }
            }
            let unread = open
                .into_iter()
                .flat_map(|number| IssueRelation::KINDS.map(|kind| (number, kind)))
                .filter(|owner| !fetched.contains(owner))
                .collect();
            Ok(Some(AppliedRelationRead {
                changed,
                read: fetched,
                unread,
            }))
        };
        self.write_relations(published, apply, move |applied, writes, _| {
            if applied.is_some() {
                writes.newest_read = begun;
                writes.edges.retain(|_, write| *write > begun);
            }
        })
        .await
    }

    /// Inserts a single issue relation edge if it does not already exist.
    pub async fn upsert_issue_relation(
        &self,
        repo: &str,
        relation: IssueRelation,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.write_relations(
            repo.to_owned(),
            move |tx, _| insert_issue_relation(tx, &repo, relation),
            move |_, writes, order| {
                writes.edges.insert(relation, order);
            },
        )
        .await
    }

    /// Atomically deletes a single issue relation edge. Returns `true` if a row was removed.
    pub async fn delete_issue_relation(
        &self,
        repo: &str,
        parent_or_blocked: u64,
        child_or_blocker: u64,
        kind: IssueRelationKind,
    ) -> StoreResult<bool> {
        let repo = repo.to_owned();
        let relation = IssueRelation {
            parent_or_blocked,
            child_or_blocker,
            kind,
        };
        self.write_relations(
            repo.to_owned(),
            move |tx, _| remove_issue_relation(tx, &repo, relation),
            move |_, writes, order| {
                writes.edges.insert(relation, order);
            },
        )
        .await
    }

    /// Lists issue relations for `repo`, optionally filtered by `kind`.
    pub async fn list_issue_relations(
        &self,
        repo: &str,
        kind: Option<IssueRelationKind>,
    ) -> StoreResult<Vec<IssueRelation>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::list_issue_relations_on(conn, &repo, kind))
            .await
    }

    pub(crate) fn list_issue_relations_on(
        conn: &Connection,
        repo: &str,
        kind: Option<IssueRelationKind>,
    ) -> StoreResult<Vec<IssueRelation>> {
        match kind {
            Some(kind_filter) => query_vec(
                conn,
                &format!(
                    "{RELATION_SELECT} WHERE repo = ?1 AND kind = ?2 \
                             ORDER BY parent_or_blocked ASC, child_or_blocker ASC"
                ),
                params![repo, kind_filter.as_str()],
                IssueRelation::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{RELATION_SELECT} WHERE repo = ?1 \
                             ORDER BY kind ASC, parent_or_blocked ASC, child_or_blocker ASC"
                ),
                params![repo],
                IssueRelation::from_row,
            ),
        }
    }

    /// Computes all transitive `sub_issue` descendants under `epic_issue` using a
    /// cycle-safe recursive CTE (`UNION` deduplication on a covering index).
    ///
    /// Returns strictly distinct issue numbers ordered ascending, excluding `epic_issue`
    /// itself even if a cycle points back to the root.
    pub async fn descendants_under(&self, repo: &str, epic_issue: u64) -> StoreResult<Vec<u64>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::descendants_under_on(conn, &repo, epic_issue))
            .await
    }

    pub(crate) fn descendants_under_on(
        conn: &Connection,
        repo: &str,
        epic_issue: u64,
    ) -> StoreResult<Vec<u64>> {
        let epic_sql = u64_to_sql(epic_issue, "issue_relations.parent_or_blocked")?;
        query_vec(
            conn,
            "WITH RECURSIVE subtree(issue_num) AS (
                 SELECT child_or_blocker
                 FROM issue_relations
                 WHERE repo = ?1
                   AND kind = ?2
                   AND parent_or_blocked = ?3
                 UNION
                 SELECT r.child_or_blocker
                 FROM subtree s
                 CROSS JOIN issue_relations r
                   ON r.repo = ?1
                  AND r.kind = ?2
                  AND r.parent_or_blocked = s.issue_num
             )
             SELECT issue_num
             FROM subtree
             WHERE issue_num != ?3
             ORDER BY issue_num ASC",
            params![repo, IssueRelationKind::SubIssue.as_str(), epic_sql],
            |row| row.get_u64(0, "issue_relations.child_or_blocker"),
        )
    }

    /// Inserts or updates a pull request row.
    pub async fn upsert_pull(&self, pull: PullRecord) -> StoreResult<()> {
        self.upsert_pull_with_late_conflict(pull, None).await
    }

    /// Stores a pull request row together with `disarm`. Without one, an earlier disarm stays only
    /// if GitHub confirmed it and the pull request is still open and disarmed at its head.
    pub async fn upsert_pull_with_late_conflict(
        &self,
        pull: PullRecord,
        disarm: Option<LateConflictDisarmRecord>,
    ) -> StoreResult<()> {
        self.write_tx(move |tx| Self::upsert_pull_on(tx, &pull, disarm))
            .await
    }

    /// Stores a pull request row and its effects together, so a failure stores neither. A
    /// repository without a watch baseline stays silent, but its follow-ups are still owed.
    pub async fn upsert_pull_with_effects(
        &self,
        pull: PullRecord,
        effects: PullEffects,
        now: i64,
    ) -> StoreResult<CommittedPullEffects> {
        let retention = (
            self.config().event_retention_secs,
            self.config().event_max_rows,
        );
        let PullEffects {
            events,
            follow_ups,
            base_ref,
        } = effects;
        self.write_tx(move |tx| {
            Self::upsert_pull_on(tx, &pull, None)?;
            Ok(CommittedPullEffects {
                events: commit_pull_events(tx, &pull.repo, events, now, retention)?,
                follow_ups: record_pull_ledger(tx, &pull, follow_ups, base_ref, now)?,
            })
        })
        .await
    }

    fn upsert_pull_on(
        tx: &Transaction<'_>,
        pull: &PullRecord,
        late_conflict: Option<LateConflictDisarmRecord>,
    ) -> StoreResult<()> {
        let number = u64_to_sql(pull.number, "pulls.number")?;
        let conflicting_files_json = pull
            .conflicting_files
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let closing_issues_json = serde_json::to_string(&pull.closing_issues)?;
        let merged = pull.state.eq_ignore_ascii_case("merged");
        let terminal_changed = (!merged || !pull.closing_issues.is_empty())
            && terminal_pull_changed(tx, pull, number, &closing_issues_json)?;
        if merged || terminal_changed {
            Self::acknowledge_notices_for_pull_on(tx, &pull.repo, number, pull.updated_at)?;
        }
        if terminal_changed {
            for &issue in &pull.closing_issues {
                Self::acknowledge_issue_notices_on(tx, &pull.repo, issue, pull.updated_at, merged)?;
            }
        }
        update_late_conflict_disarm_on(tx, &pull.repo, pull.number, pull.updated_at, |stored| {
            late_conflict.or_else(|| {
                stored.filter(|disarm| {
                    disarm.phase == LateConflictDisarmPhase::Held
                        && pull.state.eq_ignore_ascii_case("open")
                        && !pull.auto_merge
                        && disarm.head_sha.eq_ignore_ascii_case(&pull.head_sha)
                })
            })
        })?;
        tx.execute(
            "INSERT INTO pulls (
                 repo, number, head_sha, base_sha, merge_base_sha, branch, state,
                 draft, auto_merge, mergeable_local, conflicting_files_json,
                 checks_json, reviews_json, closing_issues_json, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(repo, number) DO UPDATE SET
                 head_sha = excluded.head_sha,
                 base_sha = excluded.base_sha,
                 merge_base_sha = excluded.merge_base_sha,
                 branch = excluded.branch,
                 state = excluded.state,
                 draft = excluded.draft,
                 auto_merge = excluded.auto_merge,
                 mergeable_local = excluded.mergeable_local,
                 conflicting_files_json = excluded.conflicting_files_json,
                 checks_json = excluded.checks_json,
                 reviews_json = excluded.reviews_json,
                 closing_issues_json = excluded.closing_issues_json,
                 updated_at = excluded.updated_at",
            params![
                pull.repo,
                number,
                pull.head_sha,
                pull.base_sha,
                pull.merge_base_sha,
                pull.branch,
                pull.state,
                bool_to_sql(pull.draft),
                bool_to_sql(pull.auto_merge),
                pull.mergeable_local.as_str(),
                conflicting_files_json,
                pull.checks_json,
                pull.reviews_json,
                closing_issues_json,
                pull.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Fetches a pull request row by `(repo, number)`.
    pub async fn get_pull(&self, repo: &str, number: u64) -> StoreResult<Option<PullRecord>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::get_pull_on(conn, &repo, number))
            .await
    }

    pub(crate) fn get_pull_on(
        conn: &Connection,
        repo: &str,
        number: u64,
    ) -> StoreResult<Option<PullRecord>> {
        let number = u64_to_sql(number, "pulls.number")?;
        query_opt(
            conn,
            &format!("{PULL_SELECT} WHERE repo = ?1 AND number = ?2"),
            params![repo, number],
            PullRecord::from_row,
        )
    }

    /// Lists pull requests for `repo`, optionally filtered by `state`, ordered by PR number ascending.
    pub async fn list_pulls(
        &self,
        repo: &str,
        state: Option<&str>,
    ) -> StoreResult<Vec<PullRecord>> {
        let repo = repo.to_owned();
        let state = state.map(ToOwned::to_owned);
        self.read(move |conn| Self::list_pulls_on(conn, &repo, state.as_deref()))
            .await
    }

    pub(crate) fn list_pulls_on(
        conn: &Connection,
        repo: &str,
        state: Option<&str>,
    ) -> StoreResult<Vec<PullRecord>> {
        match state {
            Some(state_filter) => query_vec(
                conn,
                &format!("{PULL_SELECT} WHERE repo = ?1 AND state = ?2 ORDER BY number ASC"),
                params![repo, state_filter],
                PullRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!("{PULL_SELECT} WHERE repo = ?1 ORDER BY number ASC"),
                params![repo],
                PullRecord::from_row,
            ),
        }
    }

    /// Atomically updates `pulls.mergeable_local`, `conflicting_files_json`, and (when `Some`)
    /// `merge_base_sha`. Returns `true` if the PR row existed and was updated.
    pub async fn update_pull_merge_status(
        &self,
        update: PullMergeStatusUpdate<'_>,
    ) -> StoreResult<bool> {
        let PullMergeStatusUpdate {
            repo,
            pr,
            mergeable,
            conflicting_files,
            merge_base_sha,
            updated_at,
        } = update;
        let repo = repo.to_owned();
        let pr_sql = u64_to_sql(pr, "pulls.number")?;
        self.write_tx(move |tx| {
            let conflicting_files_json = conflicting_files
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let changed = tx.execute(
                "UPDATE pulls
                 SET mergeable_local = ?3,
                     conflicting_files_json = ?4,
                     merge_base_sha = COALESCE(?5, merge_base_sha),
                     updated_at = ?6
                 WHERE repo = ?1 AND number = ?2",
                params![
                    repo,
                    pr_sql,
                    mergeable.as_str(),
                    conflicting_files_json,
                    merge_base_sha,
                    updated_at,
                ],
            )?;
            Ok(changed > 0)
        })
        .await
    }
}

fn settle_issue(
    tx: &Transaction<'_>,
    changes: &IssueChanges,
    snapshot: IssueSnapshot,
    issue: IssueRecord,
) -> StoreResult<IssueVersionWrite> {
    if let Some(stored) = &snapshot.issue {
        match issue.updated_at.cmp(&stored.updated_at) {
            Ordering::Less => return Ok(IssueVersionWrite::Outdated(stored.clone())),
            Ordering::Equal if issue.same_version(stored) => {
                confirm_issue(tx, changes, stored)?;
                return Ok(IssueVersionWrite::Stored(stored.clone()));
            }
            Ordering::Equal => return Ok(IssueVersionWrite::Undecided(snapshot)),
            Ordering::Greater => {}
        }
    }
    write_issue(tx, changes, &issue)?;
    Ok(IssueVersionWrite::Stored(issue))
}

/// Counts a write that repeats the row, because a GitHub answer still in flight may be older.
fn confirm_issue(
    tx: &Transaction<'_>,
    changes: &IssueChanges,
    stored: &IssueRecord,
) -> StoreResult<()> {
    changes.record(&stored.repo, stored.number);
    if stored.state.eq_ignore_ascii_case("closed") {
        Store::acknowledge_notices_for_issue_on(
            tx,
            &stored.repo,
            stored.number,
            stored.updated_at,
        )?;
    }
    Ok(())
}

fn write_issue(
    tx: &Transaction<'_>,
    changes: &IssueChanges,
    issue: &IssueRecord,
) -> StoreResult<()> {
    confirm_issue(tx, changes, issue)?;
    tx.prepare_cached(
        "INSERT INTO issues (
             repo, number, state, title, body, labels_json,
             milestone, issue_type, foreman_block_json, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(repo, number) DO UPDATE SET
             state = excluded.state,
             title = excluded.title,
             body = excluded.body,
             labels_json = excluded.labels_json,
             milestone = excluded.milestone,
             issue_type = excluded.issue_type,
             foreman_block_json = excluded.foreman_block_json,
             updated_at = excluded.updated_at",
    )?
    .execute(params![
        issue.repo,
        u64_to_sql(issue.number, "issues.number")?,
        issue.state,
        issue.title,
        issue.body,
        serde_json::to_string(&issue.labels)?,
        issue.milestone,
        issue.issue_type,
        issue.foreman_block_json,
        issue.updated_at,
    ])?;
    Ok(())
}

fn insert_issue_relation(
    tx: &Transaction<'_>,
    repo: &str,
    relation: IssueRelation,
) -> StoreResult<()> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO issue_relations (
             repo, parent_or_blocked, child_or_blocker, kind
         ) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        repo,
        u64_to_sql(
            relation.parent_or_blocked,
            "issue_relations.parent_or_blocked"
        )?,
        u64_to_sql(
            relation.child_or_blocker,
            "issue_relations.child_or_blocker"
        )?,
        relation.kind.as_str(),
    ])?;
    Ok(())
}

fn remove_issue_relation(
    tx: &Transaction<'_>,
    repo: &str,
    relation: IssueRelation,
) -> StoreResult<bool> {
    let deleted = tx
        .prepare_cached(
            "DELETE FROM issue_relations
             WHERE repo = ?1 AND parent_or_blocked = ?2 AND child_or_blocker = ?3 AND kind = ?4",
        )?
        .execute(params![
            repo,
            u64_to_sql(
                relation.parent_or_blocked,
                "issue_relations.parent_or_blocked"
            )?,
            u64_to_sql(
                relation.child_or_blocker,
                "issue_relations.child_or_blocker"
            )?,
            relation.kind.as_str(),
        ])?;
    Ok(deleted > 0)
}

fn terminal_pull_changed(
    conn: &Connection,
    pull: &PullRecord,
    number: i64,
    closing_issues_json: &str,
) -> StoreResult<bool> {
    if !(pull.state.eq_ignore_ascii_case("closed") || pull.state.eq_ignore_ascii_case("merged")) {
        return Ok(false);
    }
    let unchanged = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pulls
         WHERE repo = ?1 AND number = ?2 AND state = ?3 COLLATE NOCASE
           AND closing_issues_json = ?4)",
        params![pull.repo, number, pull.state, closing_issues_json],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(!unchanged)
}
