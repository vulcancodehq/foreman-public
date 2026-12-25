//! Repository metadata persistence (`repos` table).

use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::sql::{query_opt, query_vec};
use crate::store::Store;

const REPO_SELECT: &str = "\
SELECT repo, checkout_path, default_branch, default_sha,
       config_yaml, config_sha, release_source_json,
       etag_issues, etag_pulls, last_sync_at
FROM repos";

/// Persisted repository configuration and sync cursor state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRecord {
    pub repo: String,
    pub checkout_path: Option<String>,
    pub default_branch: String,
    pub default_sha: Option<String>,
    pub config_yaml: Option<String>,
    pub config_sha: Option<String>,
    pub release_source_json: Option<String>,
    pub etag_issues: Option<String>,
    pub etag_pulls: Option<String>,
    pub last_sync_at: Option<i64>,
}

/// Partial repository registration/merge payload preserving existing sync cursors on update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRegistration {
    pub repo: String,
    pub checkout_path: Option<String>,
    pub default_branch: Option<String>,
    pub default_sha: Option<String>,
    pub config_yaml: Option<String>,
    pub config_sha: Option<String>,
}

impl RepoRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            repo: row.get(0)?,
            checkout_path: row.get(1)?,
            default_branch: row.get(2)?,
            default_sha: row.get(3)?,
            config_yaml: row.get(4)?,
            config_sha: row.get(5)?,
            release_source_json: row.get(6)?,
            etag_issues: row.get(7)?,
            etag_pulls: row.get(8)?,
            last_sync_at: row.get(9)?,
        })
    }
}

impl Store {
    /// Inserts or updates a repository row.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn upsert_repo(&self, record: RepoRecord) -> StoreResult<()> {
        self.write_tx(move |tx| {
            tx.execute(
                "INSERT INTO repos (
                     repo, checkout_path, default_branch, default_sha,
                     config_yaml, config_sha, release_source_json,
                     etag_issues, etag_pulls, last_sync_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(repo) DO UPDATE SET
                     checkout_path = excluded.checkout_path,
                     default_branch = excluded.default_branch,
                     default_sha = excluded.default_sha,
                     config_yaml = excluded.config_yaml,
                     config_sha = excluded.config_sha,
                     release_source_json = excluded.release_source_json,
                     etag_issues = excluded.etag_issues,
                     etag_pulls = excluded.etag_pulls,
                     last_sync_at = excluded.last_sync_at",
                params![
                    record.repo,
                    record.checkout_path,
                    record.default_branch,
                    record.default_sha,
                    record.config_yaml,
                    record.config_sha,
                    record.release_source_json,
                    record.etag_issues,
                    record.etag_pulls,
                    record.last_sync_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Atomically inserts a repository or merges caller-supplied fields while preserving
    /// existing sync cursors (`release_source_json`, `etag_issues`, `etag_pulls`, `last_sync_at`)
    /// and omitted values.
    pub async fn register_repo(&self, reg: RepoRegistration) -> StoreResult<RepoRecord> {
        self.write_tx(move |tx| {
            let insert_branch = reg.default_branch.as_deref().unwrap_or("main");
            tx.execute(
                "INSERT INTO repos (
                     repo, checkout_path, default_branch, default_sha,
                     config_yaml, config_sha, release_source_json,
                     etag_issues, etag_pulls, last_sync_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, NULL)
                 ON CONFLICT(repo) DO UPDATE SET
                     checkout_path = COALESCE(?2, repos.checkout_path),
                     default_branch = COALESCE(?7, repos.default_branch),
                     default_sha = COALESCE(?4, repos.default_sha),
                     config_yaml = COALESCE(?5, repos.config_yaml),
                     config_sha = COALESCE(?6, repos.config_sha)",
                params![
                    &reg.repo,
                    &reg.checkout_path,
                    insert_branch,
                    &reg.default_sha,
                    &reg.config_yaml,
                    &reg.config_sha,
                    &reg.default_branch,
                ],
            )?;
            let sql = format!("{REPO_SELECT} WHERE repo = ?1");
            query_opt(tx, &sql, params![&reg.repo], RepoRecord::from_row)?.ok_or_else(|| {
                StoreError::NotFound {
                    entity: "repo",
                    key: reg.repo,
                }
            })
        })
        .await
    }

    /// Fetches a repository row by `<owner>/<name>`.
    pub async fn get_repo(&self, repo: &str) -> StoreResult<Option<RepoRecord>> {
        let repo = repo.to_owned();
        self.read(move |conn| Self::get_repo_on(conn, &repo)).await
    }

    pub(crate) fn get_repo_on(conn: &Connection, repo: &str) -> StoreResult<Option<RepoRecord>> {
        query_opt(
            conn,
            &format!("{REPO_SELECT} WHERE repo = ?1"),
            params![repo],
            RepoRecord::from_row,
        )
    }

    /// Lists all tracked repositories ordered alphabetically by `repo`.
    pub async fn list_repos(&self) -> StoreResult<Vec<RepoRecord>> {
        self.read(Self::list_repos_on).await
    }

    pub(crate) fn list_repos_on(conn: &Connection) -> StoreResult<Vec<RepoRecord>> {
        query_vec(
            conn,
            &format!("{REPO_SELECT} ORDER BY repo ASC"),
            [],
            RepoRecord::from_row,
        )
    }

    /// Updates cached HTTP ETags and sync timestamp for an existing repository.
    /// Returns `true` if the repository existed and was updated.
    pub async fn update_repo_etags(
        &self,
        repo: &str,
        etag_issues: Option<String>,
        etag_pulls: Option<String>,
        last_sync_at: i64,
    ) -> StoreResult<bool> {
        let repo = repo.to_owned();
        self.write_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE repos
                 SET etag_issues = ?2, etag_pulls = ?3, last_sync_at = ?4
                 WHERE repo = ?1",
                params![repo, etag_issues, etag_pulls, last_sync_at],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Atomically updates `repos.default_sha` without clobbering concurrent ETag/config updates.
    pub async fn update_repo_default_sha(
        &self,
        repo: &str,
        default_sha: &str,
    ) -> StoreResult<bool> {
        let (repo, sha) = (repo.to_owned(), default_sha.to_owned());
        self.write_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE repos SET default_sha = ?1 WHERE repo = ?2",
                params![sha, repo],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Compare-and-swap `repos.default_sha`: updates only when the persisted SHA matches
    /// `expected_prev`, preventing a slow sync from reverting a newer push webhook.
    pub async fn update_repo_default_sha_if_expected(
        &self,
        repo: &str,
        expected_prev: Option<&str>,
        new_sha: &str,
    ) -> StoreResult<bool> {
        let (repo, sha) = (repo.to_owned(), new_sha.to_owned());
        let expected = expected_prev.map(ToOwned::to_owned);
        self.write_tx(move |tx| {
            let changed = match expected {
                Some(prev) => tx.execute(
                    "UPDATE repos SET default_sha = ?1 WHERE repo = ?2 AND default_sha = ?3",
                    params![sha, repo, prev],
                )?,
                None => tx.execute(
                    "UPDATE repos SET default_sha = ?1 WHERE repo = ?2 AND default_sha IS NULL",
                    params![sha, repo],
                )?,
            };
            Ok(changed > 0)
        })
        .await
    }

    /// Atomically updates `repos.config_yaml` and `repos.config_sha` without clobbering cursors.
    pub async fn update_repo_config(
        &self,
        repo: &str,
        config_yaml: &str,
        config_sha: &str,
    ) -> StoreResult<bool> {
        let (repo, yaml, sha) = (
            repo.to_owned(),
            config_yaml.to_owned(),
            config_sha.to_owned(),
        );
        self.write_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE repos SET config_yaml = ?1, config_sha = ?2 WHERE repo = ?3",
                params![yaml, sha, repo],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Stores where the repository's release results come from, as JSON.
    pub async fn set_repo_release_source(&self, repo: &str, source_json: &str) -> StoreResult<()> {
        let (repo, source) = (repo.to_owned(), source_json.to_owned());
        self.write_tx(move |tx| {
            tx.execute(
                "UPDATE repos SET release_source_json = ?1 WHERE repo = ?2",
                params![source, repo],
            )?;
            Ok(())
        })
        .await
    }

    /// Removes the stored configuration, unless it is no longer the blob `config_sha`.
    pub async fn clear_repo_config(&self, repo: &str, config_sha: &str) -> StoreResult<bool> {
        let (repo, sha) = (repo.to_owned(), config_sha.to_owned());
        self.write_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE repos SET config_yaml = NULL, config_sha = NULL
                 WHERE repo = ?1 AND config_sha = ?2",
                params![repo, sha],
            )?;
            Ok(changed > 0)
        })
        .await
    }
}
