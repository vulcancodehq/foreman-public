mod mirror_sync;
mod seed;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use foreman_git::path_guard::ensure_dir_root;
use foreman_git::{
    BaseTreeManager, DEFAULT_RETAINED_BASE_TREES, GitError, ManifestEnvSalt, MirrorManager,
    ProvisionOptions, ReclaimedWorkspace, RepoSlug, WorkspaceReaper, WorkspaceReaperConfig,
    compute_dependency_manifest_hash, provision_workspace, provision_workspace_cancel_safe_with,
    validate_commit_sha,
};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::config::DiagConfig;
use seed::SeedCache;

#[derive(Debug, Error)]
pub enum DiagWorkspaceError {
    #[error("git workspace error: {0}")]
    Git(#[from] GitError),
    #[error("commit {1} not found in local bare mirror for {0}")]
    CommitNotInMirror(String, String),
    #[error("invalid workspace job_id {0:?}")]
    InvalidJobId(String),
    #[error("cannot reclaim a shared diagnostic workspace")]
    SharedWorkspace,
}

type CommitKey = (String, String);
type ActiveMap = Arc<StdMutex<HashMap<CommitKey, Weak<WorkspaceInner>>>>;
type BuiltWs = (ReclaimedWorkspace, Option<String>, bool);

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceMode {
    SharedReplay,
    IsolatedDiagnostic,
    ConfiguredPrCheck,
}

struct WorkspaceInner {
    active: Option<(CommitKey, ActiveMap)>,
    workspace: ReclaimedWorkspace,
    dep_manifest_hash: Option<String>,
    seed_reused: bool,
}

impl Drop for WorkspaceInner {
    fn drop(&mut self) {
        if let Some((key, map)) = &self.active {
            let mut g = map.lock().unwrap_or_else(|p| p.into_inner());
            if g.get(key).is_some_and(|w| w.strong_count() == 0) {
                g.remove(key);
            }
        }
    }
}

#[derive(Clone)]
pub struct WorkspaceLease(Arc<WorkspaceInner>);

impl WorkspaceLease {
    pub fn path(&self) -> &Path {
        self.0.workspace.path()
    }
    pub fn dep_manifest_hash(&self) -> Option<&str> {
        self.0.dep_manifest_hash.as_deref()
    }
    pub fn seed_reused(&self) -> bool {
        self.0.seed_reused
    }

    pub(crate) fn reclaim(self) -> Result<(), DiagWorkspaceError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| DiagWorkspaceError::SharedWorkspace)?;
        Ok(inner.workspace.try_reclaim()?)
    }
}

pub struct DiagWorkspaceManager {
    mirrors: MirrorManager,
    bases: BaseTreeManager,
    reaper: Arc<WorkspaceReaper>,
    workspaces_root: PathBuf,
    seeds: Arc<SeedCache>,
    node_salt: String,
    active: ActiveMap,
    locks: StdMutex<HashMap<CommitKey, Weak<AsyncMutex<()>>>>,
}

fn validate_job_id(job_id: &str) -> Result<(), DiagWorkspaceError> {
    foreman_protocol::validate_id(job_id)
        .then_some(())
        .ok_or_else(|| DiagWorkspaceError::InvalidJobId(job_id.to_owned()))
}

impl DiagWorkspaceManager {
    pub fn start(cfg: &DiagConfig) -> Result<Self, DiagWorkspaceError> {
        let mirror_root = ensure_dir_root(&cfg.mirror_root)?;
        let base_root = ensure_dir_root(&cfg.base_trees_root)?;
        let seed_root = ensure_dir_root(&cfg.seed_cache_root)?;
        let reaper = WorkspaceReaper::start(WorkspaceReaperConfig::new(
            &cfg.workspaces_root,
            &cfg.trash_root,
        ))?;
        let workspaces_root = reaper.workspaces_root().to_path_buf();
        Ok(Self {
            mirrors: MirrorManager::new(mirror_root).with_trusted_read_owner(cfg.founder_uid),
            bases: BaseTreeManager::new(base_root),
            reaper: Arc::new(reaper),
            workspaces_root,
            seeds: Arc::new(SeedCache::new(seed_root)),
            node_salt: cfg.node_version_salt.clone(),
            active: Arc::new(StdMutex::new(HashMap::new())),
            locks: StdMutex::new(HashMap::new()),
        })
    }

    pub fn mirrors(&self) -> &MirrorManager {
        &self.mirrors
    }
    pub fn reaper(&self) -> &Arc<WorkspaceReaper> {
        &self.reaper
    }
    pub fn seed_cache_root(&self) -> &Path {
        &self.seeds.root
    }
    pub fn workspaces_root(&self) -> &Path {
        &self.workspaces_root
    }

    /// Reclaims any pre-existing orphaned job directories under `workspaces_root` on startup
    /// before serving requests, delegating deletion to `WorkspaceReaper`.
    pub async fn sweep_orphaned_workspaces(&self) -> usize {
        self.reaper.sweep_workspaces_root().await
    }

    /// Removes each repository's old base trees, except those that a job still has to clone. A
    /// failure is only logged: the next maintenance cycle tries again.
    pub async fn prune_base_trees(&self) {
        let pruned = self.bases.prune_all_repos(DEFAULT_RETAINED_BASE_TREES);
        if let Err(error) = pruned.await {
            tracing::warn!(%error, "old diagnostic base trees were not all removed");
        }
    }

    /// Consumes the manager and shuts down `WorkspaceReaper` cleanly when no other
    /// `Arc<WorkspaceReaper>` references remain (falling back to `drain()` otherwise).
    pub async fn shutdown(self) {
        WorkspaceReaper::shutdown_or_drain(self.reaper).await;
    }

    fn upgrade_active(&self, key: &CommitKey) -> Option<WorkspaceLease> {
        let mut g = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let found = g.get(key).and_then(Weak::upgrade).map(WorkspaceLease);
        if found.is_none() {
            g.remove(key);
        }
        found
    }

    fn acquire_commit_lock(&self, key: &CommitKey) -> Arc<AsyncMutex<()>> {
        let mut g = self.locks.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = g.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        g.retain(|_, w| w.strong_count() > 0);
        let fresh = Arc::new(AsyncMutex::new(()));
        g.insert(key.clone(), Arc::downgrade(&fresh));
        fresh
    }

    /// Acquires a shared **read-only** commit-scoped APFS CoW checkout reusable across concurrent
    /// `diag.replay` tabs for the same `(repo, commit_sha)`.
    pub async fn acquire_commit_workspace(
        &self,
        slug: &RepoSlug,
        commit_sha: &str,
    ) -> Result<WorkspaceLease, DiagWorkspaceError> {
        let sha = validate_commit_sha(commit_sha)?;
        let key = (slug.canonical_key(), sha.clone());
        if let Some(l) = self.upgrade_active(&key) {
            return Ok(l);
        }
        let lock = self.acquire_commit_lock(&key);
        let _guard = lock.lock().await;
        if let Some(l) = self.upgrade_active(&key) {
            return Ok(l);
        }
        let built = self
            .provision_raw(
                slug,
                &sha,
                &format!("commit-{sha}-{}", Uuid::new_v4()),
                WorkspaceMode::SharedReplay,
            )
            .await?;
        let inner = self.wrap(Some(key.clone()), built);
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, Arc::downgrade(&inner));
        Ok(WorkspaceLease(inner))
    }

    /// Provisions a writable isolated per-job CoW checkout for `diag.pr_check`.
    pub async fn provision_isolated_workspace(
        &self,
        slug: &RepoSlug,
        commit_sha: &str,
        job_id: &str,
    ) -> Result<WorkspaceLease, DiagWorkspaceError> {
        self.provision_job_workspace(slug, commit_sha, job_id, WorkspaceMode::IsolatedDiagnostic)
            .await
    }

    pub(crate) async fn provision_configured_workspace(
        &self,
        slug: &RepoSlug,
        commit_sha: &str,
        job_id: &str,
    ) -> Result<WorkspaceLease, DiagWorkspaceError> {
        self.provision_job_workspace(slug, commit_sha, job_id, WorkspaceMode::ConfiguredPrCheck)
            .await
    }

    async fn provision_job_workspace(
        &self,
        slug: &RepoSlug,
        commit_sha: &str,
        job_id: &str,
        mode: WorkspaceMode,
    ) -> Result<WorkspaceLease, DiagWorkspaceError> {
        validate_job_id(job_id)?;
        let sha = validate_commit_sha(commit_sha)?;
        let built = self
            .provision_raw(
                slug,
                &sha,
                &format!("job-{job_id}-{}", Uuid::new_v4()),
                mode,
            )
            .await?;
        Ok(WorkspaceLease(self.wrap(None, built)))
    }

    fn wrap(
        &self,
        key: Option<CommitKey>,
        (workspace, dep_manifest_hash, seed_reused): BuiltWs,
    ) -> Arc<WorkspaceInner> {
        let active = key.map(|k| (k, Arc::clone(&self.active)));
        Arc::new(WorkspaceInner {
            active,
            workspace,
            dep_manifest_hash,
            seed_reused,
        })
    }

    async fn provision_raw(
        &self,
        slug: &RepoSlug,
        sha: &str,
        label: &str,
        mode: WorkspaceMode,
    ) -> Result<BuiltWs, DiagWorkspaceError> {
        if !self.mirrors.has_commit(slug, sha).await? {
            return Err(DiagWorkspaceError::CommitNotInMirror(
                slug.canonical().as_str().into(),
                sha.into(),
            ));
        }
        let pin = self.bases.pin_base_tree(slug, sha)?;
        let base_tree = self
            .bases
            .ensure_base_tree_from_mirror(&self.mirrors, slug, sha)
            .await?;
        let c = slug.canonical();
        let dest = self
            .workspaces_root
            .join(c.owner())
            .join(c.name())
            .join(label);
        let make_writable = mode != WorkspaceMode::SharedReplay;
        let opts = ProvisionOptions::new(&self.workspaces_root).with_make_writable(make_writable);
        let (ws_root, seeds, salt) = (
            self.workspaces_root.clone(),
            Arc::clone(&self.seeds),
            self.node_salt.clone(),
        );
        provision_workspace_cancel_safe_with(
            base_tree,
            dest,
            opts,
            Arc::clone(&self.reaper),
            move |guard| {
                let _pin = pin;
                match mode {
                    WorkspaceMode::ConfiguredPrCheck => Ok((guard, None, false)),
                    _ => attach_seed(guard, &ws_root, &seeds, &salt, make_writable),
                }
            },
        )
        .await
    }
}

fn attach_seed(
    guard: ReclaimedWorkspace,
    ws_root: &Path,
    seeds: &SeedCache,
    salt: &str,
    make_writable: bool,
) -> Result<BuiltWs, DiagWorkspaceError> {
    let ws = guard.path();
    let hash = match compute_dependency_manifest_hash(ws, &ManifestEnvSalt::current_platform(salt))
    {
        Ok(h) => Some(h.sha256),
        Err(GitError::LockfileNotFound { .. }) => None,
        Err(e) => {
            tracing::warn!(workspace = %ws.display(), error = %e, "manifest hash failed");
            None
        }
    };
    let reused = hash
        .as_deref()
        .and_then(|hash| seeds.resolve(hash))
        .is_some_and(|seed| clone_seed(&seed, ws, ws_root, make_writable));
    Ok((guard, hash, reused))
}

fn clone_seed(source: &Path, workspace: &Path, workspaces_root: &Path, writable: bool) -> bool {
    let destination = workspace.join("node_modules");
    if fs::symlink_metadata(&destination).is_ok() {
        return false;
    }
    let _mode = if writable {
        None
    } else {
        RestorePermissions::enable_write(workspace)
    };
    let options = ProvisionOptions::new(workspaces_root).with_make_writable(false);
    match provision_workspace(source, &destination, &options) {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(
                seed = %source.display(), dest = %destination.display(), %error,
                "failed to attach offline node_modules seed"
            );
            false
        }
    }
}

struct RestorePermissions<'a> {
    path: &'a Path,
    original: fs::Permissions,
}

impl<'a> RestorePermissions<'a> {
    fn enable_write(path: &'a Path) -> Option<Self> {
        let original = fs::symlink_metadata(path).ok()?.permissions();
        let writable = fs::Permissions::from_mode(original.mode() | 0o200);
        fs::set_permissions(path, writable).ok()?;
        Some(Self { path, original })
    }
}

impl Drop for RestorePermissions<'_> {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.path, self.original.clone());
    }
}

#[cfg(test)]
mod tests {
    use foreman_test_support::{HANG_GUARD, TestGitRepo, test_uid_role_map, wait_until_async};

    use super::*;

    /// With its only blocking thread held, a runtime queues a clone but cannot start it.
    #[test]
    fn a_base_stays_while_a_cancelled_provision_still_has_to_clone_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let repo = TestGitRepo::empty();
            let sha = repo.commit_file("a.txt", b"a", "first");
            repo.push_ref("main");
            let root = repo.root().join("state");
            let socket = root.join("diag.sock");
            let config = DiagConfig::for_testing(&root, socket, test_uid_role_map());
            let manager = DiagWorkspaceManager::start(&config).unwrap();
            let slug = RepoSlug::parse("acme/app").unwrap();
            let mirror = manager.mirrors.ensure_mirror(&slug, repo.origin_url());
            mirror.await.unwrap();
            let provision = |job| manager.provision_isolated_workspace(&slug, &sha, job);
            drop(provision("warm").await.unwrap());

            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            let idle = Arc::strong_count(&manager.reaper);
            let queued = wait_until_async(HANG_GUARD, async || {
                (Arc::strong_count(&manager.reaper) > idle).then_some(())
            });
            tokio::select! {
                biased;
                _ = provision("cancelled") => panic!("the clone ran on a held thread"),
                queued = queued => queued.unwrap(),
            }
            tokio::select! {
                biased;
                pruned = manager.bases.prune_all_repos(0) => assert_eq!(pruned.unwrap(), 0),
                () = std::future::ready(()) => panic!("pruning tried to remove a base in use"),
            }

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(manager.bases.prune_all_repos(0).await.unwrap(), 1);
            manager.shutdown().await;
        });
    }
}
