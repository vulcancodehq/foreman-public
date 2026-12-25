//! Cached `main` visual baselines and pre-capture dependency-manifest reuse decisions.

use std::path::Path;

use foreman_git::{ManifestEnvSalt, ManifestHash, compute_dependency_manifest_hash};
use foreman_store::{PassReuseQuery, QaBaselineLimits, QaBaselineQuery, QaBaselineRecord, Store};
use serde::{Deserialize, Serialize};

use crate::error::QaResult;
use crate::pipeline::baseline_files::BaselineFile;

const RETAINED_BASES_PER_SCREEN: u32 = 8;
const RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

/// Lookup key identifying one cached `main` baseline screen.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaselineKey {
    pub repo: String,
    pub base_sha: String,
    pub scenario_id: String,
    pub viewport_key: String,
}

/// The `qa_baselines` rows that share one PNG and exceed a retention limit.
#[derive(Debug)]
pub struct SupersededBaseline {
    key: BaselineKey,
    rows: Vec<QaBaselineRecord>,
}

impl SupersededBaseline {
    pub fn key(&self) -> &BaselineKey {
        &self.key
    }
}

/// Discriminated reuse decision for a QA screen before/after capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ReusablePassDecision {
    /// A prior passing run verified this exact `(stable_id, base_sha, viewport_key,
    /// dep_manifest_hash, recipe_revision, actual_screenshot_sha256, reference_screenshot_sha256)`.
    ReuseCached {
        from_run_id: String,
        screenshot_sha256: String,
    },
    /// A cached `main` baseline is available; skip cold base-commit replay and compare directly.
    CompareAgainstBaseline(QaBaselineRecord),
    /// No valid baseline exists for `(base_sha, dep_manifest_hash, recipe_revision)`; capture base.
    NeedsBaselineCapture,
}

pub struct BaselineReuse<'a> {
    pub stable_id: &'a str,
    pub dep_manifest_hash: &'a str,
    pub recipe_revision: &'a str,
    pub actual_screenshot_sha256: Option<&'a str>,
    pub reference_screenshot_sha256: Option<&'a str>,
}

/// Helper wrapping [`Store`] for cached `main` baseline management and reuse lookup.
#[derive(Debug, Clone)]
pub struct BaselineStore {
    store: Store,
}

impl BaselineStore {
    /// Creates a new [`BaselineStore`] backed by `store`.
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Computes the workspace dependency manifest hash using `foreman-git`.
    pub fn compute_dep_manifest_hash(
        workspace_root: &Path,
        env_salt: &ManifestEnvSalt,
    ) -> QaResult<ManifestHash> {
        Ok(compute_dependency_manifest_hash(workspace_root, env_salt)?)
    }

    /// Stores (or updates) a `main` visual baseline record in SQLite.
    pub async fn put_baseline(&self, record: QaBaselineRecord) -> QaResult<()> {
        self.store.upsert_qa_baseline(record).await?;
        Ok(())
    }

    /// Looks up a cached `main` baseline matching exact `(repo, base_sha, scenario_id, viewport_key,
    /// dep_manifest_hash, recipe_revision)`.
    pub async fn lookup_matching_baseline(
        &self,
        key: &BaselineKey,
        dep_manifest_hash: &str,
        recipe_revision: &str,
    ) -> QaResult<Option<QaBaselineRecord>> {
        Ok(self
            .store
            .get_qa_baseline(QaBaselineQuery {
                repo: &key.repo,
                base_sha: &key.base_sha,
                scenario_id: &key.scenario_id,
                viewport_key: &key.viewport_key,
                dep_manifest_hash,
                recipe_revision,
            })
            .await?)
    }

    /// Lists the baselines of `repo` beyond the retention limits at `now_unix`. The caller must
    /// exempt the default-branch head and the base commits in use.
    pub async fn superseded(&self, repo: &str, now_unix: i64) -> QaResult<Vec<SupersededBaseline>> {
        let limits = QaBaselineLimits {
            most_recent: RETAINED_BASES_PER_SCREEN,
            used_since: now_unix.saturating_sub(RETENTION_SECS),
        };
        let mut groups: Vec<SupersededBaseline> = Vec::new();
        for row in self
            .store
            .list_superseded_qa_baselines(repo, limits)
            .await?
        {
            let key = BaselineKey {
                repo: row.repo.clone(),
                base_sha: row.base_sha.clone(),
                scenario_id: row.scenario_id.clone(),
                viewport_key: row.viewport_key.clone(),
            };
            match groups.last_mut() {
                Some(group) if group.key == key => group.rows.push(row),
                _ => groups.push(SupersededBaseline {
                    key,
                    rows: vec![row],
                }),
            }
        }
        Ok(groups)
    }

    /// Removes the group's PNG below `root` without following symlinks. A missing file, or a key
    /// that cannot name one, counts as removed.
    pub fn remove_file(root: &Path, group: &SupersededBaseline) -> QaResult<()> {
        BaselineFile::new(root, &group.key).map_or(Ok(()), |file| file.remove())
    }

    /// Deletes the rows of `groups` in one transaction, keeping rows written or served since
    /// [`Self::superseded`] read them.
    pub async fn delete_rows(&self, groups: Vec<SupersededBaseline>) -> QaResult<()> {
        let rows = groups.into_iter().flat_map(|group| group.rows).collect();
        self.store.delete_unchanged_qa_baselines(rows).await?;
        Ok(())
    }

    /// Evaluates whether a screen can reuse a strictly matching prior passing run, compare against
    /// a cached `main` baseline without replaying the base commit, or needs a fresh baseline capture.
    ///
    /// Never infers pass reuse from `qa_baselines` alone: `ReuseCached` requires an existing
    /// completed passing `qa_runs` record matching all 8 reuse invariants including both actual
    /// and reference screenshot SHA-256 digests.
    pub async fn decide_reuse(
        &self,
        key: &BaselineKey,
        reuse: BaselineReuse<'_>,
    ) -> QaResult<ReusablePassDecision> {
        let BaselineReuse {
            stable_id,
            dep_manifest_hash,
            recipe_revision,
            actual_screenshot_sha256,
            reference_screenshot_sha256,
        } = reuse;
        if let Some(actual_sha) = actual_screenshot_sha256
            && let Some(prior_pass) = self
                .store
                .find_latest_passing_qa_run(PassReuseQuery {
                    repo: key.repo.clone(),
                    stable_id: stable_id.to_owned(),
                    base_sha: key.base_sha.clone(),
                    viewport_key: key.viewport_key.clone(),
                    dep_manifest_hash: dep_manifest_hash.to_owned(),
                    recipe_revision: recipe_revision.to_owned(),
                    actual_screenshot_sha256: actual_sha.to_owned(),
                    reference_screenshot_sha256: reference_screenshot_sha256.map(ToOwned::to_owned),
                })
                .await?
        {
            return Ok(ReusablePassDecision::ReuseCached {
                from_run_id: prior_pass.run_id,
                screenshot_sha256: actual_sha.to_owned(),
            });
        }

        match self
            .lookup_matching_baseline(key, dep_manifest_hash, recipe_revision)
            .await?
        {
            Some(record) => Ok(ReusablePassDecision::CompareAgainstBaseline(record)),
            None => Ok(ReusablePassDecision::NeedsBaselineCapture),
        }
    }
}
