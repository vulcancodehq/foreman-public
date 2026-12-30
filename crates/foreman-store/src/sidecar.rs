//! Atomic SQLite WAL CRUD for `foremand`'s daemon sidecar state (`0005_daemon_sidecar_state.sql`):
//! `pr_files`, `pr_attention_timestamps`, `main_health_commits`, `pending_revocations`,
//! and `revoked_capabilities`. Also the pull request ledger and late-conflict disarms
//! kept in `repo_watch_state`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use foreman_protocol::LaneResumeReason;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreResult, u64_to_sql};
use crate::events::{read_watch_row, write_watch_row};
use crate::sql::{RowExt as _, query_vec};
use crate::store::Store;
use crate::tracker::PullRecord;

pub const MAX_MAIN_HEALTH_COMMITS: usize = 5;
pub const MAX_CHECKS_PER_COMMIT: usize = 256;
const FORGET_CAPABILITY_TOKEN: &str = "UPDATE lanes SET token_sha256 = NULL, token_exp_unix = NULL
     WHERE capability_id = ?1 AND token_sha256 IS NOT NULL";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPrFiles {
    pub head_sha: String,
    pub files: Vec<String>,
}

pub struct PrFilesUpdate<'a> {
    pub repo: &'a str,
    pub pr_number: u64,
    pub head_sha: &'a str,
    pub files: Vec<String>,
    pub updated_at: i64,
}

/// Stable per-PR observation timestamps preventing `pulls.updated_at` bumps from resetting disarmed age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrAttentionTimestamp {
    pub first_seen_at: i64,
    pub last_auto_merge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCommitCheck {
    pub name: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMainHealthCommit {
    pub oid: String,
    pub checks: Vec<StoredCommitCheck>,
}

/// Outcome of merging a default-branch health read into SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainHealthMerge {
    /// Whether GitHub confirmed the stored default-branch head.
    pub confirmed: bool,
    /// Whether the persisted commit window changed after webhook precedence and caps.
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRevocationRecord {
    pub cap_id: String,
    pub exp_unix: i64,
}

/// What a stored pull request change still requires of foremand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullFollowUp {
    WakeLanes(LaneResumeReason),
    Arm { head_sha: String },
}

impl PullFollowUp {
    fn is_same_work(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::WakeLanes(reason), Self::WakeLanes(other)) => reason == other,
            (Self::Arm { .. }, Self::Arm { .. }) => true,
            _ => false,
        }
    }
}

/// A [`PullFollowUp`] that stays stored until [`Store::settle_follow_up`] clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedFollowUp {
    id: u64,
    pub pr: u64,
    pub action: PullFollowUp,
    /// The attempts this wake needs no more work for.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub settled_lanes: BTreeSet<String>,
}

impl OwedFollowUp {
    /// Higher than the ID of everything the repository owed before.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether both are the same obligation, however many lanes each has settled. The same work
    /// owed again later is another obligation.
    pub fn is_same(&self, other: &Self) -> bool {
        self.id == other.id && self.pr == other.pr && self.action == other.action
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct PullLedger {
    last_id: u64,
    follow_ups: Vec<OwedFollowUp>,
    base_refs: BTreeMap<u64, String>,
    merged_pulls: BTreeMap<u64, MergedPull>,
}

/// A merge recorded for a pull request that was known while it was open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedPull {
    pub base_ref: String,
    /// GitHub's time when the merge was first recorded. Later edits do not move it.
    pub merged_at: i64,
}

/// Kept beside the watch baseline in `repo_watch_state`, because a repository that is still silent
/// has no baseline. A colon cannot occur in a repository slug.
fn ledger_key(repo: &str) -> String {
    format!("follow-ups:{}", canonical_repo(repo))
}

fn read_ledger_on(conn: &Connection, repo: &str) -> StoreResult<PullLedger> {
    let (_, ledger) = read_watch_row(conn, &ledger_key(repo))?;
    Ok(ledger.unwrap_or_default())
}

fn update_ledger_on<T>(
    tx: &Transaction<'_>,
    repo: &str,
    now: i64,
    update: impl FnOnce(&mut PullLedger) -> T,
) -> StoreResult<T> {
    let key = ledger_key(repo);
    let (stored, ledger) = read_watch_row(tx, &key)?;
    let mut ledger = ledger.unwrap_or_default();
    let updated = update(&mut ledger);
    write_watch_row(tx, &key, stored.as_deref(), &ledger, now)?;
    Ok(updated)
}

/// A pull request that `foreman disarm --late-conflict` disarms at one head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateConflictDisarmRecord {
    pub head_sha: String,
    pub blocker: u64,
    pub recorded_at: i64,
    pub phase: LateConflictDisarmPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LateConflictDisarmPhase {
    /// GitHub has not confirmed the disarm, so no alert may be suppressed yet.
    Pending,
    Held,
}

type LateConflictDisarms = BTreeMap<u64, LateConflictDisarmRecord>;

fn late_conflicts_key(repo: &str) -> String {
    format!("late-conflicts:{}", canonical_repo(repo))
}

pub(crate) fn read_late_conflict_disarms_on(
    conn: &Connection,
    repo: &str,
) -> StoreResult<LateConflictDisarms> {
    let (_, disarms) = read_watch_row(conn, &late_conflicts_key(repo))?;
    Ok(disarms.unwrap_or_default())
}

pub(crate) fn update_late_conflict_disarm_on(
    tx: &Transaction<'_>,
    repo: &str,
    pr: u64,
    now: i64,
    update: impl FnOnce(Option<LateConflictDisarmRecord>) -> Option<LateConflictDisarmRecord>,
) -> StoreResult<()> {
    let key = late_conflicts_key(repo);
    let (stored, disarms) = read_watch_row::<LateConflictDisarms>(tx, &key)?;
    let mut disarms = disarms.unwrap_or_default();
    let previous = disarms.remove(&pr);
    let next = update(previous.clone());
    if next == previous {
        return Ok(());
    }
    disarms.extend(next.map(|disarm| (pr, disarm)));
    write_watch_row(tx, &key, stored.as_deref(), &disarms, now)
}

pub(crate) fn record_pull_ledger(
    tx: &Transaction<'_>,
    pull: &PullRecord,
    follow_ups: Vec<PullFollowUp>,
    base_ref: Option<String>,
    now: i64,
) -> StoreResult<Vec<OwedFollowUp>> {
    let open = pull.state.eq_ignore_ascii_case("open");
    let oldest_lane = if open {
        None
    } else {
        oldest_unsettled_lane_on(tx, &pull.repo)?
    };
    update_ledger_on(tx, &pull.repo, now, |ledger| {
        if !open {
            let known = ledger.base_refs.remove(&pull.number);
            ledger.record_merge(pull, known, base_ref, oldest_lane);
        } else if let Some(name) = base_ref {
            ledger.base_refs.insert(pull.number, name);
        }
        follow_ups
            .into_iter()
            .map(|action| ledger.owe(pull.number, action))
            .collect()
    })
}

fn oldest_unsettled_lane_on(tx: &Transaction<'_>, repo: &str) -> StoreResult<Option<i64>> {
    Ok(tx.query_row(
        "SELECT MIN(started_at) FROM lanes
         WHERE repo = ?1 AND state IN ('starting', 'running', 'parked_armed', 'resuming', 'exited')",
        [repo],
        |row| row.get(0),
    )?)
}

/// Adds the lanes that `settled` lists to the same stored follow-up.
pub(crate) fn settle_lanes_on(
    tx: &Transaction<'_>,
    repo: &str,
    settled: OwedFollowUp,
    now: i64,
) -> StoreResult<()> {
    update_ledger_on(tx, repo, now, |ledger| {
        let mut owed = ledger.follow_ups.iter_mut();
        if let Some(owed) = owed.find(|owed| owed.is_same(&settled)) {
            owed.settled_lanes.extend(settled.settled_lanes);
        }
    })
}

pub(crate) fn settle_arm_on(
    tx: &Transaction<'_>,
    repo: &str,
    pr: u64,
    now: i64,
) -> StoreResult<()> {
    let is_settled =
        |owed: &OwedFollowUp| owed.pr == pr && matches!(owed.action, PullFollowUp::Arm { .. });
    if !read_ledger_on(tx, repo)?.follow_ups.iter().any(is_settled) {
        return Ok(());
    }
    update_ledger_on(tx, repo, now, |ledger| {
        ledger.follow_ups.retain(|owed| !is_settled(owed));
    })
}

impl PullLedger {
    /// Drops the merges that no unsettled lane is old enough to match.
    fn record_merge(
        &mut self,
        pull: &PullRecord,
        known: Option<String>,
        observed: Option<String>,
        oldest_lane: Option<i64>,
    ) {
        if pull.state.eq_ignore_ascii_case("merged")
            && let Some(known) = known
        {
            let merge = MergedPull {
                base_ref: observed.unwrap_or(known),
                merged_at: pull.updated_at,
            };
            self.merged_pulls.insert(pull.number, merge);
        }
        self.merged_pulls.retain(|&number, merge| {
            number == pull.number || oldest_lane.is_some_and(|start| merge.merged_at >= start)
        });
    }

    fn owe(&mut self, pr: u64, action: PullFollowUp) -> OwedFollowUp {
        let stored = self.follow_ups.iter().map(|owed| owed.id).max();
        self.last_id = self.last_id.max(stored.unwrap_or_default()) + 1;
        let owed = OwedFollowUp {
            id: self.last_id,
            pr,
            action,
            settled_lanes: BTreeSet::new(),
        };
        self.follow_ups
            .retain(|old| old.pr != pr || !owed.action.is_same_work(&old.action));
        self.follow_ups.push(owed.clone());
        owed
    }
}

fn canonical_repo(repo: &str) -> String {
    repo.trim().to_ascii_lowercase()
}

/// Normalizes a GitHub check status or conclusion string into `foreman-contract` uppercase vocabulary.
pub fn normalize_check_state(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "failure" | "failed" => "FAILURE".to_owned(),
        "timed_out" => "TIMED_OUT".to_owned(),
        "action_required" => "ACTION_REQUIRED".to_owned(),
        "cancelled" | "canceled" => "CANCELLED".to_owned(),
        "startup_failure" => "STARTUP_FAILURE".to_owned(),
        "error" => "ERROR".to_owned(),
        "success" | "passed" => "SUCCESS".to_owned(),
        "neutral" => "NEUTRAL".to_owned(),
        "skipped" => "SKIPPED".to_owned(),
        "queued" | "in_progress" | "pending" | "waiting" | "requested" => "PENDING".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

pub(crate) fn read_attention_timestamps_tx(
    conn: &rusqlite::Connection,
    repo: &str,
) -> StoreResult<HashMap<u64, PrAttentionTimestamp>> {
    let rows = query_vec(
        conn,
        "SELECT pr_number, first_seen_at, last_auto_merge, disabled_at
         FROM pr_attention_timestamps WHERE repo = ?1",
        [canonical_repo(repo)],
        |row| {
            Ok((
                row.get_u64(0, "pr_number")?,
                PrAttentionTimestamp {
                    first_seen_at: row.get(1)?,
                    last_auto_merge: row.get_bool(2, "last_auto_merge")?,
                    disabled_at: row.get(3)?,
                },
            ))
        },
    )?;
    Ok(rows.into_iter().collect())
}

fn read_main_health_tx(
    conn: &rusqlite::Connection,
    repo: &str,
) -> StoreResult<Vec<StoredMainHealthCommit>> {
    query_vec(
        conn,
        "SELECT oid, checks_json FROM main_health_commits WHERE repo = ?1 ORDER BY position ASC",
        [repo],
        |row| {
            Ok(StoredMainHealthCommit {
                oid: row.get(0)?,
                checks: row.get_json(1)?,
            })
        },
    )
}

fn write_main_health_tx(
    tx: &Transaction<'_>,
    repo: &str,
    commits: &[StoredMainHealthCommit],
) -> StoreResult<()> {
    tx.execute("DELETE FROM main_health_commits WHERE repo = ?1", [repo])?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO main_health_commits (repo, position, oid, checks_json)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (pos, commit) in commits.iter().take(MAX_MAIN_HEALTH_COMMITS).enumerate() {
        let checks_json = serde_json::to_string(&commit.checks)?;
        stmt.execute(params![repo, pos as i64, &commit.oid, &checks_json])?;
    }
    Ok(())
}

fn normalize_main_health(commits: Vec<StoredMainHealthCommit>) -> Vec<StoredMainHealthCommit> {
    let mut deduped = Vec::with_capacity(commits.len().min(MAX_MAIN_HEALTH_COMMITS));
    let mut seen = HashSet::new();
    for mut c in commits {
        if deduped.len() >= MAX_MAIN_HEALTH_COMMITS {
            break;
        }
        if !seen.insert(c.oid.to_ascii_lowercase()) {
            continue;
        }
        c.checks.truncate(MAX_CHECKS_PER_COMMIT);
        for chk in &mut c.checks {
            chk.state = normalize_check_state(&chk.state);
        }
        deduped.push(c);
    }
    deduped
}

fn find_commit<'a>(
    commits: &'a [StoredMainHealthCommit],
    oid: &str,
) -> Option<&'a StoredMainHealthCommit> {
    commits.iter().find(|c| c.oid.eq_ignore_ascii_case(oid))
}

fn record_check(checks: &mut Vec<StoredCommitCheck>, check: StoredCommitCheck) {
    if let Some(existing) = checks
        .iter_mut()
        .find(|c| check_identity(c) == check_identity(&check))
    {
        *existing = check;
    } else {
        push_check(checks, check);
    }
}

fn push_check(checks: &mut Vec<StoredCommitCheck>, check: StoredCommitCheck) {
    if checks.len() >= MAX_CHECKS_PER_COMMIT {
        checks.remove(0);
    }
    checks.push(check);
}

/// Without an issuer, only the job id tells a check run from a commit status of the same name.
fn check_identity(check: &StoredCommitCheck) -> (&str, Option<&str>, bool) {
    let issuer = check.issuer.as_deref();
    (&check.name, issuer, issuer.is_none() && check.job.is_some())
}

type CheckKey = (String, String, Option<String>, bool);

fn check_key(oid: &str, check: &StoredCommitCheck) -> CheckKey {
    let (name, issuer, unissued_run) = check_identity(check);
    let issuer = issuer.map(ToOwned::to_owned);
    (
        oid.to_ascii_lowercase(),
        name.to_owned(),
        issuer,
        unissued_run,
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Default)]
struct WritesDuringRead {
    pushed: bool,
    checks: HashSet<CheckKey>,
}

/// One read of a repository's default-branch commits from GitHub. The store tracks what webhooks
/// write to those commits until this is merged or dropped.
#[derive(Debug)]
pub struct MainHealthRead {
    repo: String,
    writes: Arc<Mutex<WritesDuringRead>>,
}

/// The reads in progress. Only the writer notes writes, so a merge sees every write before it.
#[derive(Debug, Default)]
pub(crate) struct MainHealthReads(Mutex<Vec<(String, Weak<Mutex<WritesDuringRead>>)>>);

impl MainHealthReads {
    fn begin(&self, repo: String) -> MainHealthRead {
        let writes = Arc::default();
        let mut reads = lock(&self.0);
        reads.retain(|(_, read)| read.strong_count() > 0);
        reads.push((repo.clone(), Arc::downgrade(&writes)));
        MainHealthRead { repo, writes }
    }

    fn note(&self, repo: &str, write: impl Fn(&mut WritesDuringRead)) {
        for (_, read) in lock(&self.0).iter().filter(|(name, _)| name == repo) {
            if let Some(writes) = read.upgrade() {
                write(&mut lock(&writes));
            }
        }
    }
}

/// Returns whether the effective persisted window (up to [`MAX_MAIN_HEALTH_COMMITS`]) differs,
/// ignoring incidental check ordering within each commit.
fn main_health_window_changed(
    before: &[StoredMainHealthCommit],
    after: &[StoredMainHealthCommit],
) -> bool {
    let mut left = before.iter().take(MAX_MAIN_HEALTH_COMMITS);
    let mut right = after.iter().take(MAX_MAIN_HEALTH_COMMITS);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return false,
            (Some(a), Some(b)) => {
                if !a.oid.eq_ignore_ascii_case(&b.oid) || !same_commit_checks(&a.checks, &b.checks)
                {
                    return true;
                }
            }
            _ => return true,
        }
    }
}

fn same_commit_checks(a: &[StoredCommitCheck], b: &[StoredCommitCheck]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let cmp = |x: &&StoredCommitCheck, y: &&StoredCommitCheck| {
        (&x.name, &x.state, &x.issuer, x.run, x.job, &x.url)
            .cmp(&(&y.name, &y.state, &y.issuer, y.run, y.job, &y.url))
    };
    let mut left: Vec<_> = a.iter().collect();
    let mut right: Vec<_> = b.iter().collect();
    left.sort_by(cmp);
    right.sort_by(cmp);
    left == right
}

/// Returns the merged commits, and whether GitHub confirms their head.
fn merge_main_health(
    stored: Vec<StoredMainHealthCommit>,
    mut fetched: Vec<StoredMainHealthCommit>,
    during: &WritesDuringRead,
) -> (Vec<StoredMainHealthCommit>, bool) {
    for StoredMainHealthCommit { oid, checks } in &mut fetched {
        let Some(current) = find_commit(&stored, oid) else {
            continue;
        };
        let written = |check: &StoredCommitCheck| during.checks.contains(&check_key(oid, check));
        checks.retain(|check| !written(check));
        for check in current.checks.iter().filter(|check| written(check)) {
            push_check(checks, check.clone());
        }
    }
    let Some(pushed) = stored.first().filter(|_| during.pushed) else {
        return (fetched, true);
    };
    let position = fetched
        .iter()
        .position(|c| c.oid.eq_ignore_ascii_case(&pushed.oid));
    if position == Some(0) {
        return (fetched, true);
    }
    let below_pushed = position.map_or(0, |position| position + 1);
    let mut merged: Vec<_> = stored
        .into_iter()
        .map(|c| find_commit(&fetched, &c.oid).cloned().unwrap_or(c))
        .collect();
    for commit in fetched.into_iter().skip(below_pushed) {
        if find_commit(&merged, &commit.oid).is_none() {
            merged.push(commit);
        }
    }
    (merged, false)
}

impl Store {
    pub async fn owed_follow_ups(&self, repo: &str) -> StoreResult<Vec<OwedFollowUp>> {
        let repo = repo.to_owned();
        self.read(move |conn| Ok(read_ledger_on(conn, &repo)?.follow_ups))
            .await
    }

    pub async fn settle_follow_up(
        &self,
        repo: &str,
        settled: OwedFollowUp,
        now: i64,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            update_ledger_on(tx, &repo, now, |ledger| {
                ledger.follow_ups.retain(|owed| !owed.is_same(&settled));
            })
        })
        .await
    }

    /// Records that an owed wake has settled the lanes that `settled` lists, and is still owed.
    pub async fn settle_lanes(
        &self,
        repo: &str,
        settled: OwedFollowUp,
        now: i64,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| settle_lanes_on(tx, &repo, settled, now))
            .await
    }

    /// The base branch GitHub last named for an open pull request.
    pub async fn pull_base_ref(&self, repo: &str, pr: u64) -> StoreResult<Option<String>> {
        let repo = repo.to_owned();
        self.read(move |conn| Ok(read_ledger_on(conn, &repo)?.base_refs.remove(&pr)))
            .await
    }

    /// Merges that an unsettled lane of the repository can still match, by pull request.
    pub async fn merged_pulls(&self, repo: &str) -> StoreResult<BTreeMap<u64, MergedPull>> {
        let repo = repo.to_owned();
        self.read(move |conn| Ok(read_ledger_on(conn, &repo)?.merged_pulls))
            .await
    }

    pub async fn set_pr_files(&self, update: PrFilesUpdate<'_>) -> StoreResult<()> {
        let PrFilesUpdate {
            repo,
            pr_number,
            head_sha,
            files,
            updated_at,
        } = update;
        let repo = canonical_repo(repo);
        let pr_sql = u64_to_sql(pr_number, "pr_number")?;
        let head_sha = head_sha.to_owned();
        let files_json = serde_json::to_string(&files)?;
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO pr_files (repo, pr_number, head_sha, files_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(repo, pr_number) DO UPDATE SET
                     head_sha = excluded.head_sha,
                     files_json = excluded.files_json,
                     updated_at = excluded.updated_at",
                params![&repo, pr_sql, &head_sha, &files_json, updated_at],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn list_pr_files_for_repo(
        &self,
        repo: &str,
    ) -> StoreResult<HashMap<u64, StoredPrFiles>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::list_pr_files_for_repo_on(conn, &repo))
            .await
    }

    pub(crate) fn list_pr_files_for_repo_on(
        conn: &Connection,
        repo: &str,
    ) -> StoreResult<HashMap<u64, StoredPrFiles>> {
        let rows = query_vec(
            conn,
            "SELECT pr_number, head_sha, files_json FROM pr_files WHERE repo = ?1",
            [canonical_repo(repo)],
            |row| {
                Ok((
                    row.get_u64(0, "pr_number")?,
                    StoredPrFiles {
                        head_sha: row.get(1)?,
                        files: row.get_json(2)?,
                    },
                ))
            },
        )?;
        Ok(rows.into_iter().collect())
    }

    /// Removes cached files and attention timestamp for a single closed/merged PR atomically.
    pub async fn delete_pr_files(&self, repo: &str, pr_number: u64) -> StoreResult<bool> {
        let repo = canonical_repo(repo);
        let pr_sql = u64_to_sql(pr_number, "pr_number")?;
        self.write_tx(move |tx| {
            let f = tx.execute(
                "DELETE FROM pr_files WHERE repo = ?1 AND pr_number = ?2",
                params![&repo, pr_sql],
            )?;
            let t = tx.execute(
                "DELETE FROM pr_attention_timestamps WHERE repo = ?1 AND pr_number = ?2",
                params![&repo, pr_sql],
            )?;
            Ok(f > 0 || t > 0)
        })
        .await
    }

    /// Deletes cached changed files for `(repo, pr_number)` if its stored `head_sha` differs.
    pub async fn invalidate_pr_files_if_head_differs(
        &self,
        repo: &str,
        pr_number: u64,
        new_head_sha: &str,
    ) -> StoreResult<bool> {
        let repo = canonical_repo(repo);
        let pr_sql = u64_to_sql(pr_number, "pr_number")?;
        let new_head = new_head_sha.to_owned();
        self.write_tx(move |tx| {
            let n = tx.execute(
                "DELETE FROM pr_files
                 WHERE repo = ?1 AND pr_number = ?2 AND LOWER(head_sha) != LOWER(?3)",
                params![&repo, pr_sql, &new_head],
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// Prunes `pr_files` and `pr_attention_timestamps` entries for `repo` not in `keep_pr_numbers`.
    pub async fn prune_pr_files(
        &self,
        repo: &str,
        keep_pr_numbers: HashSet<u64>,
    ) -> StoreResult<usize> {
        let repo = canonical_repo(repo);
        let keep: Vec<i64> = keep_pr_numbers
            .into_iter()
            .filter_map(|number| i64::try_from(number).ok())
            .collect();
        let keep = serde_json::to_string(&keep)?;
        self.write_tx(move |tx| {
            let prune = |table| -> StoreResult<usize> {
                let mut stmt = tx.prepare_cached(&format!(
                    "DELETE FROM {table} WHERE repo = ?1
                     AND pr_number NOT IN (SELECT value FROM json_each(?2))
                     RETURNING pr_number"
                ))?;
                let mut rows = stmt.query(params![repo, keep])?;
                let mut count = 0;
                while let Some(row) = rows.next()? {
                    row.get_u64(0, "pr_number")?;
                    count += 1;
                }
                Ok(count)
            };
            let dropped = prune("pr_files")?;
            prune("pr_attention_timestamps")?;
            Ok(dropped)
        })
        .await
    }

    pub async fn clear_late_conflict_disarm(
        &self,
        repo: &str,
        pr: u64,
        now: i64,
    ) -> StoreResult<()> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| update_late_conflict_disarm_on(tx, &repo, pr, now, |_| None))
            .await
    }

    /// Atomically observes open PRs for `repo`, preserving immutable `first_seen_at`, recording
    /// `disabled_at` on `auto_merge: true -> false`, clearing it on `false -> true`, and pruning
    /// closed PR timestamps.
    pub async fn observe_open_pulls(
        &self,
        repo: &str,
        pulls: Vec<PullRecord>,
        now_unix: i64,
    ) -> StoreResult<HashMap<u64, PrAttentionTimestamp>> {
        let repo_read = repo.to_owned();
        let existing = self
            .read(move |conn| read_attention_timestamps_tx(conn, &repo_read))
            .await?;
        self.observe_open_pulls_from_snapshot(repo, &pulls, existing, now_unix)
            .await
    }

    /// Reuses timestamps from a read snapshot on the warm path.
    pub async fn observe_open_pulls_from_snapshot(
        &self,
        repo: &str,
        pulls: &[PullRecord],
        existing: HashMap<u64, PrAttentionTimestamp>,
        now_unix: i64,
    ) -> StoreResult<HashMap<u64, PrAttentionTimestamp>> {
        let mut open_seen: HashSet<u64> = HashSet::new();
        let mut needs_write = false;
        for pr in pulls
            .iter()
            .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
        {
            open_seen.insert(pr.number);
            match existing.get(&pr.number) {
                Some(entry)
                    if entry.last_auto_merge == pr.auto_merge
                        && (!pr.auto_merge || entry.disabled_at.is_none()) => {}
                _ => {
                    needs_write = true;
                    break;
                }
            }
        }
        if !needs_write && existing.len() == open_seen.len() {
            return Ok(existing);
        }

        let repo = canonical_repo(repo);
        let pulls = pulls.to_vec();
        self.write_tx(move |tx| {
            let mut map = read_attention_timestamps_tx(tx, &repo)?;
            let open_prs: Vec<&PullRecord> = pulls
                .iter()
                .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
                .collect();
            let open_nums: HashSet<u64> = open_prs.iter().map(|pr| pr.number).collect();

            let stale_nums: Vec<u64> = map
                .keys()
                .copied()
                .filter(|n| !open_nums.contains(n))
                .collect();
            for n in stale_nums {
                map.remove(&n);
                let n_sql = u64_to_sql(n, "pr_number")?;
                tx.execute(
                    "DELETE FROM pr_attention_timestamps WHERE repo = ?1 AND pr_number = ?2",
                    params![&repo, n_sql],
                )?;
            }

            for pr in open_prs {
                let previous = map.get(&pr.number);
                let entry = PrAttentionTimestamp {
                    first_seen_at: previous
                        .map_or(pr.updated_at.min(now_unix), |ts| ts.first_seen_at),
                    last_auto_merge: pr.auto_merge,
                    disabled_at: previous.filter(|_| !pr.auto_merge).and_then(|ts| {
                        if ts.last_auto_merge {
                            Some(now_unix)
                        } else {
                            ts.disabled_at
                        }
                    }),
                };
                if map.insert(pr.number, entry) != Some(entry) {
                    let pr_sql = u64_to_sql(pr.number, "pr_number")?;
                    tx.execute(
                        "INSERT INTO pr_attention_timestamps
                            (repo, pr_number, first_seen_at, last_auto_merge, disabled_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(repo, pr_number) DO UPDATE SET
                             last_auto_merge = excluded.last_auto_merge,
                             disabled_at = excluded.disabled_at",
                        params![
                            &repo,
                            pr_sql,
                            entry.first_seen_at,
                            entry.last_auto_merge,
                            entry.disabled_at
                        ],
                    )?;
                }
            }
            Ok(map)
        })
        .await
    }

    pub async fn replace_main_health_commits(
        &self,
        repo: &str,
        commits: Vec<StoredMainHealthCommit>,
    ) -> StoreResult<()> {
        let repo = canonical_repo(repo);
        let commits = normalize_main_health(commits);
        self.write_tx(move |tx| write_main_health_tx(tx, &repo, &commits))
            .await
    }

    /// Call before reading the commits from GitHub, then pass the result to
    /// [`Store::merge_main_health_read`].
    #[must_use]
    pub fn begin_main_health_read(&self, repo: &str) -> MainHealthRead {
        self.main_health_reads().begin(canonical_repo(repo))
    }

    /// Stores the commits that `read` fetched, but keeps every check written since it began.
    ///
    /// `confirmed` is `false` if a push arrived since then and GitHub's list has a different head.
    /// `changed` reports whether the effective persisted commit window changed.
    pub async fn merge_main_health_read(
        &self,
        read: MainHealthRead,
        fetched: Vec<StoredMainHealthCommit>,
    ) -> StoreResult<MainHealthMerge> {
        let fetched = normalize_main_health(fetched);
        self.write_tx(move |tx| {
            let stored = read_main_health_tx(tx, &read.repo)?;
            let (merged, confirmed) =
                merge_main_health(stored.clone(), fetched, &lock(&read.writes));
            let changed = main_health_window_changed(&stored, &merged);
            if changed {
                write_main_health_tx(tx, &read.repo, &merged)?;
            }
            Ok(MainHealthMerge { confirmed, changed })
        })
        .await
    }

    pub async fn record_main_health_head_commit(&self, repo: &str, oid: &str) -> StoreResult<()> {
        let repo = canonical_repo(repo);
        let oid = oid.to_owned();
        let reads = Arc::clone(self.main_health_reads());
        self.write_tx(move |tx| {
            reads.note(&repo, |during| during.pushed = true);
            let mut list = read_main_health_tx(tx, &repo)?;
            if list
                .first()
                .is_some_and(|c| c.oid.eq_ignore_ascii_case(&oid))
            {
                return Ok(());
            }
            if let Some(pos) = list.iter().position(|c| c.oid.eq_ignore_ascii_case(&oid)) {
                let existing = list.remove(pos);
                list.insert(0, existing);
            } else {
                list.insert(
                    0,
                    StoredMainHealthCommit {
                        oid,
                        checks: Vec::new(),
                    },
                );
                list.truncate(MAX_MAIN_HEALTH_COMMITS);
            }
            write_main_health_tx(tx, &repo, &list)
        })
        .await
    }

    pub async fn upsert_main_health_commit_check(
        &self,
        repo: &str,
        oid: &str,
        mut check: StoredCommitCheck,
        insert_if_head: bool,
    ) -> StoreResult<bool> {
        let repo = canonical_repo(repo);
        let oid = oid.to_owned();
        check.state = normalize_check_state(&check.state);
        let reads = Arc::clone(self.main_health_reads());
        self.write_tx(move |tx| {
            let mut list = read_main_health_tx(tx, &repo)?;
            let found_idx = list.iter().position(|c| c.oid.eq_ignore_ascii_case(&oid));
            let target = if let Some(idx) = found_idx {
                &mut list[idx]
            } else if insert_if_head {
                reads.note(&repo, |during| during.pushed = true);
                list.insert(
                    0,
                    StoredMainHealthCommit {
                        oid,
                        checks: Vec::new(),
                    },
                );
                list.truncate(MAX_MAIN_HEALTH_COMMITS);
                &mut list[0]
            } else {
                return Ok(false);
            };
            let key = check_key(&target.oid, &check);
            reads.note(&repo, |during| {
                during.checks.insert(key.clone());
            });
            record_check(&mut target.checks, check);
            write_main_health_tx(tx, &repo, &list)?;
            Ok(true)
        })
        .await
    }

    pub async fn list_main_health_commits(
        &self,
        repo: &str,
    ) -> StoreResult<Option<Vec<StoredMainHealthCommit>>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::list_main_health_commits_on(conn, &repo))
            .await
    }

    pub(crate) fn list_main_health_commits_on(
        conn: &Connection,
        repo: &str,
    ) -> StoreResult<Option<Vec<StoredMainHealthCommit>>> {
        let list = read_main_health_tx(conn, &canonical_repo(repo))?;
        Ok((!list.is_empty()).then_some(list))
    }

    pub async fn record_capability_revocation(
        &self,
        cap_id: &str,
        exp_unix: i64,
    ) -> StoreResult<()> {
        let cap_id = cap_id.to_owned();
        self.write_tx(move |tx| Self::record_capability_revocation_on(tx, &cap_id, exp_unix))
            .await
    }

    pub(crate) fn record_capability_revocation_on(
        tx: &Transaction<'_>,
        cap_id: &str,
        exp_unix: i64,
    ) -> StoreResult<()> {
        tx.execute(
            "INSERT INTO revoked_capabilities (cap_id, exp_unix) VALUES (?1, ?2)
             ON CONFLICT(cap_id) DO UPDATE SET exp_unix = MAX(exp_unix, excluded.exp_unix)",
            params![cap_id, exp_unix],
        )?;
        Self::forget_capability_token_on(tx, cap_id)
    }

    fn forget_capability_token_on(tx: &Transaction<'_>, cap_id: &str) -> StoreResult<()> {
        tx.execute(FORGET_CAPABILITY_TOKEN, params![cap_id])?;
        Ok(())
    }

    pub async fn is_capability_revoked(&self, cap_id: &str, now_unix: i64) -> StoreResult<bool> {
        let cap_id = cap_id.to_owned();
        self.read(move |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM revoked_capabilities WHERE cap_id = ?1 AND exp_unix > ?2)
                     OR EXISTS(SELECT 1 FROM pending_revocations WHERE cap_id = ?1 AND exp_unix > ?2)",
                params![cap_id, now_unix],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn prune_expired_capability_revocations(&self, now_unix: i64) -> StoreResult<usize> {
        self.write_tx(move |tx| {
            Ok(tx.execute(
                "DELETE FROM revoked_capabilities WHERE exp_unix <= ?1",
                [now_unix],
            )?)
        })
        .await
    }

    pub async fn enqueue_pending_revocation(&self, cap_id: &str, exp_unix: i64) -> StoreResult<()> {
        let cap_id = cap_id.to_owned();
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO pending_revocations (cap_id, exp_unix) VALUES (?1, ?2)
                 ON CONFLICT(cap_id) DO UPDATE SET exp_unix = MAX(exp_unix, excluded.exp_unix)",
                params![&cap_id, exp_unix],
            )?;
            Self::forget_capability_token_on(tx, &cap_id)
        })
        .await
    }

    pub async fn list_unexpired_pending_revocations(
        &self,
        now_unix: i64,
    ) -> StoreResult<Vec<PendingRevocationRecord>> {
        self.read(move |conn| {
            query_vec(
                conn,
                "SELECT cap_id, exp_unix FROM pending_revocations
                 WHERE exp_unix > ?1 ORDER BY cap_id ASC",
                [now_unix],
                |row| {
                    Ok(PendingRevocationRecord {
                        cap_id: row.get(0)?,
                        exp_unix: row.get(1)?,
                    })
                },
            )
        })
        .await
    }

    pub async fn remove_pending_revocation(&self, cap_id: &str) -> StoreResult<bool> {
        let cap_id = cap_id.to_owned();
        self.write_tx(move |tx| {
            let n = tx.execute(
                "DELETE FROM pending_revocations WHERE cap_id = ?1",
                [&cap_id],
            )?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn prune_expired_pending_revocations(&self, now_unix: i64) -> StoreResult<usize> {
        self.write_tx(move |tx| {
            let n = tx.execute(
                "DELETE FROM pending_revocations WHERE exp_unix <= ?1",
                [now_unix],
            )?;
            Ok(n)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempStore, make_pull, make_repo, starting_lane};
    use crate::tracker::PullEffects;
    use crate::{SchemaProfile, run_migrations};
    use foreman_protocol::LaneState;

    type Rows = &'static [(&'static str, &'static str)];

    enum Webhook {
        Push(&'static str),
        Check(&'static str, &'static str),
    }
    use Webhook::{Check, Push};

    /// Name, commits before the read, webhooks during it, fetched commits, merged commits, and
    /// expected `(confirmed, changed)`.
    type Case = (
        &'static str,
        Rows,
        &'static [Webhook],
        Rows,
        Rows,
        MainHealthMerge,
    );

    fn check(check: &str) -> StoredCommitCheck {
        let (name, state) = check.split_once(':').unwrap();
        StoredCommitCheck {
            name: name.to_owned(),
            state: state.to_owned(),
            ..StoredCommitCheck::default()
        }
    }

    fn commits(rows: Rows) -> Vec<StoredMainHealthCommit> {
        rows.iter()
            .map(|&(oid, checks)| StoredMainHealthCommit {
                oid: oid.to_owned(),
                checks: checks.split_whitespace().map(check).collect(),
            })
            .collect()
    }

    #[test]
    fn forgetting_a_capability_token_does_not_scan_the_lane_history() {
        for profile in [SchemaProfile::Full, SchemaProfile::Foremand] {
            let mut conn = Connection::open_in_memory().unwrap();
            run_migrations(&mut conn, profile.builtin_migrations(), 0).unwrap();
            let plan = query_vec(
                &conn,
                &format!("EXPLAIN QUERY PLAN {FORGET_CAPABILITY_TOKEN}"),
                ["cap"],
                |row| Ok(row.get::<_, String>(3)?),
            )
            .unwrap();
            assert_eq!(
                plan,
                ["SEARCH lanes USING INDEX idx_lanes_capability_token (capability_id=?)"]
            );
        }
    }

    #[tokio::test]
    async fn settling_a_follow_up_keeps_the_same_work_owed_again() {
        let store = TempStore::open().unwrap();
        let repo = "org/app";
        store.upsert_repo(make_repo(repo)).await.unwrap();
        let wake = PullFollowUp::WakeLanes(LaneResumeReason::CheckFailed);
        let arm = |head: &str| PullFollowUp::Arm {
            head_sha: head.to_owned(),
        };
        let mut owed = Vec::new();
        for follow_up in [wake.clone(), arm("a"), wake, arm("b")] {
            let effects = PullEffects {
                follow_ups: vec![follow_up],
                ..PullEffects::default()
            };
            let write = store.upsert_pull_with_effects(make_pull(repo, 1, "a", "b"), effects, 1);
            owed.extend(write.await.unwrap().follow_ups);
        }
        let [first_wake, first_arm, wake, arm] = owed.try_into().unwrap();
        for settled in [first_wake, first_arm] {
            store.settle_follow_up(repo, settled, 2).await.unwrap();
        }
        let left = store.owed_follow_ups(repo).await.unwrap();
        assert_eq!(left, [wake.clone(), arm.clone()]);
        for settled in [wake, arm] {
            store.settle_follow_up(repo, settled, 3).await.unwrap();
        }
        assert!(store.owed_follow_ups(repo).await.unwrap().is_empty());
        assert!(!store.has_repo_watch_state(repo).await.unwrap());

        let mut settled = None;
        for head in ["a", "a", "b"] {
            let effects = PullEffects {
                follow_ups: vec![PullFollowUp::Arm {
                    head_sha: head.to_owned(),
                }],
                ..PullEffects::default()
            };
            let write = store.upsert_pull_with_effects(make_pull(repo, 1, head, "b"), effects, 4);
            let owed = write.await.unwrap().follow_ups;
            if let Some(stale) = settled.take() {
                store.settle_follow_up(repo, stale, 5).await.unwrap();
            }
            assert_eq!(store.owed_follow_ups(repo).await.unwrap(), owed, "{head}");
            for arm in owed {
                store.settle_follow_up(repo, arm.clone(), 5).await.unwrap();
                settled = Some(arm);
            }
        }
    }

    #[tokio::test]
    async fn a_merge_is_kept_while_an_unsettled_lane_can_match_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = Store::open(&path).unwrap();
        let repo = "org/app";
        store.upsert_repo(make_repo(repo)).await.unwrap();
        let record = async |store: &Store, pr: u64, state: &str, at: i64| {
            let mut pull = make_pull(repo, pr, "a", "b");
            pull.state = state.to_owned();
            pull.updated_at = at;
            let effects = PullEffects {
                base_ref: Some("main".to_owned()),
                ..PullEffects::default()
            };
            store
                .upsert_pull_with_effects(pull, effects, at)
                .await
                .unwrap();
            let merges = store.merged_pulls(repo).await.unwrap();
            merges
                .into_iter()
                .map(|(pr, merge)| (pr, merge.merged_at))
                .collect::<Vec<_>>()
        };
        for (id, started_at) in [("old", 100), ("new", 200)] {
            let lane = crate::LaneRecord {
                state: LaneState::Exited,
                started_at,
                ..starting_lane(id, repo, started_at.unsigned_abs(), 1)
            };
            store.insert_lane(lane).await.unwrap();
        }
        for pr in 1..=6 {
            record(&store, pr, "open", 50).await;
        }
        assert_eq!(record(&store, 1, "merged", 99).await, [(1, 99)]);
        assert_eq!(record(&store, 2, "merged", 100).await, [(2, 100)]);
        assert_eq!(record(&store, 2, "merged", 300).await, [(2, 100)]);
        assert_eq!(record(&store, 3, "closed", 150).await, [(2, 100)]);
        assert_eq!(record(&store, 9, "merged", 150).await, [(2, 100)]);
        store.shutdown().await.unwrap();

        let store = Store::open(&path).unwrap();
        let both = [(2, 100), (4, 250)];
        assert_eq!(record(&store, 4, "merged", 250).await, both);
        let ended = |ended_at| crate::LaneTransition::Retired { ended_at };
        store.transition_lane("old", ended(260)).await.unwrap();
        assert_eq!(record(&store, 3, "closed", 260).await, [(4, 250)]);
        store.transition_lane("new", ended(270)).await.unwrap();
        assert_eq!(record(&store, 5, "merged", 280).await, [(5, 280)]);
        assert_eq!(record(&store, 6, "merged", 290).await, [(6, 290)]);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_read_never_replaces_what_webhooks_wrote_while_it_ran() {
        let outcome = |confirmed, changed| MainHealthMerge { confirmed, changed };
        let cases: &[Case] = &[
            (
                "no webhook",
                &[("b", "CI:PENDING"), ("a", "")],
                &[],
                &[("c", ""), ("b", "CI:SUCCESS"), ("a", "")],
                &[("c", ""), ("b", "CI:SUCCESS"), ("a", "")],
                outcome(true, true),
            ),
            (
                "the branch was reset without a webhook",
                &[("c", ""), ("b", ""), ("a", "")],
                &[],
                &[("b", ""), ("a", "")],
                &[("b", ""), ("a", "")],
                outcome(true, true),
            ),
            (
                "same checks in another order are unchanged",
                &[("b", "CI:SUCCESS lint:SUCCESS")],
                &[],
                &[("b", "lint:SUCCESS CI:SUCCESS")],
                &[("b", "CI:SUCCESS lint:SUCCESS")],
                outcome(true, false),
            ),
            (
                "only the written check wins",
                &[("b", "CI:FAILURE lint:PENDING")],
                &[Check("b", "CI:SUCCESS")],
                &[("b", "CI:FAILURE lint:SUCCESS")],
                &[("b", "lint:SUCCESS CI:SUCCESS")],
                outcome(true, true),
            ),
            (
                "the read lists the written check twice",
                &[("b", "CI:FAILURE")],
                &[Check("b", "CI:SUCCESS")],
                &[("b", "CI:FAILURE CI:FAILURE")],
                &[("b", "CI:SUCCESS")],
                outcome(true, false),
            ),
            (
                "a check goes back to its value before the read",
                &[("b", "CI:FAILURE")],
                &[Check("b", "CI:SUCCESS"), Check("b", "CI:FAILURE")],
                &[("b", "CI:SUCCESS")],
                &[("b", "CI:FAILURE")],
                outcome(true, false),
            ),
            (
                "the read saw the push",
                &[("a", "")],
                &[Push("b"), Check("b", "CI:SUCCESS")],
                &[("b", "CI:PENDING lint:SUCCESS"), ("a", "")],
                &[("b", "lint:SUCCESS CI:SUCCESS"), ("a", "")],
                outcome(true, true),
            ),
            (
                "the read saw only the first of two pushes",
                &[("a", "")],
                &[Push("b"), Push("c")],
                &[("b", "CI:FAILURE"), ("a", "CI:SUCCESS")],
                &[("c", ""), ("b", "CI:FAILURE"), ("a", "CI:SUCCESS")],
                outcome(false, true),
            ),
            (
                "a push arrives during the first read",
                &[],
                &[Push("c")],
                &[("b", ""), ("a", "")],
                &[("c", ""), ("b", ""), ("a", "")],
                outcome(false, true),
            ),
            (
                "a forced push drops a commit that only the read saw",
                &[("a", "")],
                &[Push("b")],
                &[("c", ""), ("b", "CI:SUCCESS"), ("a", "")],
                &[("b", "CI:SUCCESS"), ("a", "")],
                outcome(false, true),
            ),
            (
                "a forced push goes back to a stored commit",
                &[("c", ""), ("b", "CI:PENDING"), ("a", "")],
                &[Push("b")],
                &[("c", ""), ("b", "CI:SUCCESS"), ("a", "")],
                &[("b", "CI:SUCCESS"), ("c", ""), ("a", "")],
                outcome(false, true),
            ),
            (
                "the branch moves away and back",
                &[("b", ""), ("a", "")],
                &[Push("c"), Push("b")],
                &[("c", ""), ("b", ""), ("a", "")],
                &[("b", ""), ("c", ""), ("a", "")],
                outcome(false, false),
            ),
            (
                "five pushes, and the read saw a sixth",
                &[("a", "")],
                &[Push("b"), Push("c"), Push("d"), Push("e"), Push("f")],
                &[("g", ""), ("f", ""), ("e", ""), ("d", ""), ("c", "")],
                &[("f", ""), ("e", ""), ("d", ""), ("c", ""), ("b", "")],
                outcome(false, false),
            ),
        ];
        let store = TempStore::open().unwrap();
        for (case, before, webhooks, fetched, after, expected) in cases {
            let repo = format!("org/{}", case.replace([' ', ','], "-"));
            store.upsert_repo(make_repo(&repo)).await.unwrap();
            let before = store.replace_main_health_commits(&repo, commits(before));
            before.await.unwrap();
            let read = store.begin_main_health_read(&repo);
            for webhook in *webhooks {
                match webhook {
                    Push(oid) => store
                        .record_main_health_head_commit(&repo, oid)
                        .await
                        .unwrap(),
                    Check(oid, state) => {
                        let write =
                            store.upsert_main_health_commit_check(&repo, oid, check(state), false);
                        assert!(write.await.unwrap(), "{case}");
                    }
                }
            }
            let merge = store.merge_main_health_read(read, commits(fetched));
            assert_eq!(merge.await.unwrap(), *expected, "{case}");
            let stored = store.list_main_health_commits(&repo).await.unwrap();
            assert_eq!(stored, Some(commits(after)), "{case}");

            let read = store.begin_main_health_read(&repo);
            let second = store
                .merge_main_health_read(read, commits(fetched))
                .await
                .unwrap();
            let expect_second_change =
                main_health_window_changed(&commits(after), &commits(fetched));
            assert_eq!(
                second,
                outcome(true, expect_second_change),
                "{case}: the next read is undisturbed"
            );
            let stored = store.list_main_health_commits(&repo).await.unwrap();
            let expected_after = if expect_second_change { fetched } else { after };
            assert_eq!(stored, Some(commits(expected_after)), "{case}");
        }
    }
}
