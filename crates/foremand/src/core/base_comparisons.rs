use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use foreman_contract::body::{ForemanLane, valid_foreman_block};
use foreman_contract::config::{ForemanConfig, parse_config};
use foreman_contract::planner::symbols::symbol_paths;
use foreman_contract::snapshot::{BaseComparison, ComparisonStatus, FileTextPair};
use foreman_protocol::{is_zero_sha, validate_commit_sha};
use foreman_store::{IssueRecord, RepoRecord};
use futures_util::{StreamExt, stream};
use tokio::sync::Semaphore;
use tracing::warn;

use super::{DaemonCore, WeakLockMap, canonical_repo_key};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::snapshot_builder::base_names_commit;

const FETCH_CONCURRENCY: usize = 4;
const SYMBOL_FILE_LIMIT: usize = 10;

pub(super) struct BaseComparisonCache {
    repos: Mutex<HashMap<String, Arc<RepoBaseComparisons>>>,
    requests: Semaphore,
}

struct RepoBaseComparisons {
    head_sha: String,
    entries: Mutex<HashMap<String, CachedBaseComparison>>,
    fetch_locks: WeakLockMap<String>,
}

impl RepoBaseComparisons {
    fn entries(&self) -> MutexGuard<'_, HashMap<String, CachedBaseComparison>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct CachedBaseComparison {
    comparison: BaseComparison,
    fetched_text_paths: BTreeSet<String>,
}

impl Default for BaseComparisonCache {
    fn default() -> Self {
        Self {
            repos: Mutex::default(),
            requests: Semaphore::new(FETCH_CONCURRENCY),
        }
    }
}

impl BaseComparisonCache {
    fn repo(&self, name: &str) -> Option<Arc<RepoBaseComparisons>> {
        self.repos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    async fn for_head<Fut: Future<Output = ForemandResult<bool>>>(
        &self,
        repo: &str,
        head: &str,
        is_current: impl Fn() -> Fut,
    ) -> ForemandResult<Option<Arc<RepoBaseComparisons>>> {
        loop {
            let cached = self.repo(repo);
            if cached.as_ref().is_some_and(|cache| cache.head_sha == head) {
                return Ok(cached);
            }
            if !is_current().await? {
                return Ok(None);
            }
            if let Some(cache) = self.advance(repo, head, cached.as_ref()) {
                return Ok(Some(cache));
            }
        }
    }

    fn advance(
        &self,
        repo: &str,
        head: &str,
        observed: Option<&Arc<RepoBaseComparisons>>,
    ) -> Option<Arc<RepoBaseComparisons>> {
        let mut repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        let current = repos.get(repo);
        if let Some(current) = current.filter(|current| current.head_sha == head) {
            return Some(Arc::clone(current));
        }
        if current.map(Arc::as_ptr) != observed.map(Arc::as_ptr) {
            return None;
        }
        let next = Arc::new(RepoBaseComparisons {
            head_sha: head.to_owned(),
            entries: Mutex::default(),
            fetch_locks: WeakLockMap::new(128),
        });
        repos.insert(repo.to_owned(), Arc::clone(&next));
        Some(next)
    }

    async fn hydrate_base(
        &self,
        cache: &RepoBaseComparisons,
        github: &GitHubGateway<'_>,
        base: &str,
        watched: BTreeSet<String>,
    ) -> ForemandResult<()> {
        let lock = cache.fetch_locks.get(base.to_owned());
        let _fetch = lock.lock().await;
        let cached = cache.entries().contains_key(base);
        if !cached {
            let _slot = self
                .requests
                .acquire()
                .await
                .map_err(|error| ForemandError::Plan(error.to_string()))?;
            let comparison = github
                .compare(base, &cache.head_sha)
                .await?
                .into_base_comparison();
            cache.entries().insert(
                base.to_owned(),
                CachedBaseComparison {
                    comparison,
                    fetched_text_paths: BTreeSet::new(),
                },
            );
        }
        let paths = {
            let entries = cache.entries();
            let CachedBaseComparison {
                comparison,
                fetched_text_paths,
            } = &entries[base];
            if comparison.status != ComparisonStatus::Ahead || comparison.truncated {
                return Ok(());
            }
            watched
                .into_iter()
                .filter(|path| {
                    !fetched_text_paths.contains(path)
                        && comparison.files.binary_search(path).is_ok()
                })
                .take(SYMBOL_FILE_LIMIT.saturating_sub(fetched_text_paths.len()))
                .collect::<Vec<_>>()
        };
        stream::iter(paths)
            .for_each_concurrent(FETCH_CONCURRENCY, |path| async move {
                match tokio::try_join!(
                    self.file_text(github, base, &path),
                    self.file_text(github, &cache.head_sha, &path),
                ) {
                    Ok((base_text, main)) => {
                        if let Some(entry) = cache.entries().get_mut(base) {
                            entry.fetched_text_paths.insert(path.clone());
                            entry.comparison.texts.get_or_insert_with(BTreeMap::new)
                                .insert(path, FileTextPair { base: base_text, main });
                        }
                    }
                    Err(error) => warn!(repo = github.repo(), base, head = cache.head_sha, path, %error, "base comparison file text unavailable"),
                }
            })
            .await;
        Ok(())
    }

    async fn file_text(
        &self,
        github: &GitHubGateway<'_>,
        sha: &str,
        path: &str,
    ) -> ForemandResult<Option<String>> {
        let _slot = self
            .requests
            .acquire()
            .await
            .map_err(|error| ForemandError::Plan(error.to_string()))?;
        github.file_at_ref(sha, path).await
    }
}

impl DaemonCore {
    pub(super) fn cached_base_comparisons(
        &self,
        repo: &RepoRecord,
    ) -> HashMap<String, BaseComparison> {
        let Some(cache) = self
            .base_comparisons
            .repo(&canonical_repo_key(&repo.repo))
            .filter(|cache| {
                repo.default_sha
                    .as_deref()
                    .is_some_and(|head| cache.head_sha.eq_ignore_ascii_case(head))
            })
        else {
            return HashMap::new();
        };
        cache
            .entries()
            .iter()
            .map(|(base, entry)| (base.clone(), entry.comparison.clone()))
            .collect()
    }

    async fn comparison_context<'a>(
        &'a self,
        repo: &'a str,
        head: Option<&str>,
    ) -> ForemandResult<Option<(Arc<RepoBaseComparisons>, GitHubGateway<'a>)>> {
        let (Some(writer), Some(head)) = (self.tracker_write(), head.and_then(comparison_head_sha))
        else {
            return Ok(None);
        };
        let key = canonical_repo_key(repo);
        let cache = self
            .base_comparisons
            .for_head(&key, &head, || async {
                let current = self
                    .store
                    .get_repo(&key)
                    .await?
                    .and_then(|record| record.default_sha);
                Ok(current.is_some_and(|sha| sha.eq_ignore_ascii_case(&head)))
            })
            .await?;
        Ok(cache.map(|cache| (cache, GitHubGateway::new(writer.as_ref(), repo))))
    }

    pub(crate) async fn hydrate_repo_base_comparisons(
        &self,
        record: &RepoRecord,
        issues: &[IssueRecord],
        config_override: Option<&str>,
    ) -> ForemandResult<()> {
        let repo = record.repo.as_str();
        let Some((cache, github)) = self
            .comparison_context(repo, record.default_sha.as_deref())
            .await?
        else {
            return Ok(());
        };
        let head = cache.head_sha.as_str();
        let config = config_override
            .or(record.config_yaml.as_deref())
            .and_then(|yaml| parse_config(yaml).ok());
        let mut watched = HashMap::<_, BTreeSet<String>>::new();
        for lane in issues
            .iter()
            .filter(|issue| issue.state.eq_ignore_ascii_case("open"))
            .filter_map(|issue| valid_foreman_block(&issue.body)?.lane)
            .filter(|lane| requires_comparison(&lane.base, head))
        {
            watched
                .entry(lane.base.clone())
                .or_default()
                .extend(lane_text_paths(&lane, config.as_ref()));
        }
        stream::iter(watched)
            .for_each_concurrent(FETCH_CONCURRENCY, |(base, paths)| {
                let (cache, github) = (&cache, &github);
                async move {
                    if let Err(error) = self
                        .base_comparisons
                        .hydrate_base(cache, github, &base, paths)
                        .await
                    {
                        warn!(repo, base, head, %error, "lane base comparison unavailable");
                    }
                }
            })
            .await;
        Ok(())
    }

    pub(crate) async fn hydrate_lane_base_comparison(
        &self,
        repo: &str,
        head: &str,
        lane: &ForemanLane,
        config: &ForemanConfig,
    ) -> ForemandResult<Option<BaseComparison>> {
        if !requires_comparison(&lane.base, head) {
            return Ok(None);
        }
        let Some((cache, github)) = self.comparison_context(repo, Some(head)).await? else {
            return Ok(None);
        };
        self.base_comparisons
            .hydrate_base(
                &cache,
                &github,
                &lane.base,
                lane_text_paths(lane, Some(config)).into_iter().collect(),
            )
            .await?;
        Ok(cache
            .entries()
            .get(&lane.base)
            .map(|entry| entry.comparison.clone()))
    }
}

fn lane_text_paths(lane: &ForemanLane, config: Option<&ForemanConfig>) -> Vec<String> {
    let entries = lane
        .touches
        .iter()
        .chain(lane.reads.iter().flatten())
        .map(String::as_str);
    symbol_paths(entries, config)
}

fn comparison_head_sha(sha: &str) -> Option<String> {
    validate_commit_sha(sha).filter(|sha| !is_zero_sha(sha))
}

fn requires_comparison(base: &str, head: &str) -> bool {
    (7..=40).contains(&base.len())
        && base.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !base_names_commit(base, head)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::BaseComparisonCache;

    #[tokio::test]
    async fn concurrent_head_install_rechecks_the_current_head_and_retries() {
        let repo = "acme/app";
        let older = "a".repeat(40);
        let head = "b".repeat(40);
        for head_still_current in [true, false] {
            let cache = BaseComparisonCache::default();
            let first_check = Cell::new(true);
            let selected = cache
                .for_head(repo, &head, || async {
                    if first_check.replace(false) {
                        assert!(cache.advance(repo, &older, None).is_some());
                        return Ok(true);
                    }
                    Ok(head_still_current)
                })
                .await
                .unwrap();
            let expected = head_still_current.then_some(head.as_str());
            assert_eq!(
                selected.as_ref().map(|cache| cache.head_sha.as_str()),
                expected
            );
            assert_eq!(
                cache.repo(repo).unwrap().head_sha,
                expected.unwrap_or(&older)
            );
        }
    }
}
