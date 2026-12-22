//! O(1) `renameat`-and-reap asynchronous workspace garbage collector and cancel-safe RAII workspace provisioning.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

use crate::cow::{CloneStrategy, ProvisionOptions, provision_workspace};
use crate::error::{GitError, GitResult, ReaperConfigError};
use crate::path_guard::{
    ensure_dir_root, open_pinned_dir, remove_entry_in_dir_fd, rename_contained_to_dir,
    sweep_directory_entries_fd,
};

pub const DEFAULT_REAPER_QUEUE_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceReaperConfig {
    pub workspaces_root: PathBuf,
    pub trash_root: PathBuf,
    pub queue_capacity: usize,
}

impl WorkspaceReaperConfig {
    pub fn new(workspaces_root: impl Into<PathBuf>, trash_root: impl Into<PathBuf>) -> Self {
        Self {
            workspaces_root: workspaces_root.into(),
            trash_root: trash_root.into(),
            queue_capacity: DEFAULT_REAPER_QUEUE_CAPACITY,
        }
    }

    pub fn with_queue_capacity(mut self, queue_capacity: usize) -> Self {
        self.queue_capacity = queue_capacity;
        self
    }

    /// Check the same root invariants for direct GC and the restricted legacy trash sweep.
    pub fn validated_roots(&self) -> GitResult<(PathBuf, PathBuf)> {
        let cfg_err = |reason| GitError::InvalidReaperConfig { reason };
        if self.queue_capacity == 0 {
            return Err(cfg_err(ReaperConfigError::ZeroQueueCapacity));
        }
        let workspaces_root = ensure_dir_root(&self.workspaces_root)?;
        let trash_root = ensure_dir_root(&self.trash_root)?;
        if workspaces_root == trash_root {
            return Err(cfg_err(ReaperConfigError::SameWorkspacesAndTrashRoot));
        }
        if workspaces_root.starts_with(&trash_root) || trash_root.starts_with(&workspaces_root) {
            return Err(cfg_err(
                ReaperConfigError::OverlappingWorkspacesAndTrashRoot,
            ));
        }
        let ws_dev = fs::symlink_metadata(&workspaces_root)
            .map_err(|s| GitError::io_path(&workspaces_root, s))?
            .dev();
        let trash_dev = fs::symlink_metadata(&trash_root)
            .map_err(|s| GitError::io_path(&trash_root, s))?
            .dev();
        if ws_dev != trash_dev {
            return Err(cfg_err(ReaperConfigError::CrossDeviceTrashRoot));
        }

        Ok((workspaces_root, trash_root))
    }
}

enum ReaperMessage {
    Remove(OsString),
    Drain(oneshot::Sender<()>),
}

/// Atomically moves retired workspaces into a pinned same-filesystem trash dir via `renameat(2)`
/// in O(1) and deletes them asynchronously on a bounded background worker using pinned descriptors.
pub struct WorkspaceReaper {
    workspaces_root: PathBuf,
    trash_root: PathBuf,
    trash_root_fd: Arc<OwnedFd>,
    queue_capacity: usize,
    tx: mpsc::Sender<ReaperMessage>,
    worker: JoinHandle<()>,
}

impl fmt::Debug for WorkspaceReaper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceReaper")
            .field("workspaces_root", &self.workspaces_root)
            .field("trash_root", &self.trash_root)
            .field("queue_capacity", &self.queue_capacity)
            .finish_non_exhaustive()
    }
}

impl WorkspaceReaper {
    /// Reclaims pre-existing direct entries under `workspaces_root` on startup.
    pub async fn sweep_workspaces_root(self: &Arc<Self>) -> usize {
        let root = self.workspaces_root.clone();
        let reaper = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let Ok(entries) = fs::read_dir(&root) else {
                return 0;
            };
            let mut swept = 0usize;
            for entry in entries.flatten() {
                let path = entry.path();
                match reaper.reclaim(&path) {
                    Ok(_) => swept += 1,
                    Err(err) => {
                        warn!(path = %path.display(), error = %err, "failed to reclaim orphaned workspace entry");
                    }
                }
            }
            swept
        })
        .await
        .unwrap_or(0)
    }

    pub fn start(config: WorkspaceReaperConfig) -> GitResult<Self> {
        let (workspaces_root, trash_root) = config.validated_roots()?;
        let trash_root_fd = Arc::new(open_pinned_dir(&trash_root)?);
        let (tx, rx) = mpsc::channel(config.queue_capacity);
        let worker = tokio::spawn(reaper_worker_loop(
            trash_root.clone(),
            trash_root_fd.clone(),
            rx,
        ));
        Ok(Self {
            workspaces_root,
            trash_root,
            trash_root_fd,
            queue_capacity: config.queue_capacity,
            tx,
            worker,
        })
    }

    pub fn workspaces_root(&self) -> &Path {
        &self.workspaces_root
    }

    pub fn trash_root(&self) -> &Path {
        &self.trash_root
    }

    fn map_reserve_err<T>(&self, err: mpsc::error::TrySendError<T>) -> GitError {
        match err {
            mpsc::error::TrySendError::Full(_) => GitError::ReaperQueueFull {
                capacity: self.queue_capacity,
            },
            mpsc::error::TrySendError::Closed(_) => GitError::ReaperClosed,
        }
    }

    pub fn reclaim(&self, workspace_path: &Path) -> GitResult<PathBuf> {
        let permit = self.tx.try_reserve().map_err(|e| self.map_reserve_err(e))?;
        let entry_name = OsString::from(Uuid::new_v4().to_string());
        let trash_target = rename_contained_to_dir(
            &self.workspaces_root,
            workspace_path,
            &self.trash_root_fd,
            &self.trash_root,
            &entry_name,
        )?;
        permit.send(ReaperMessage::Remove(entry_name));
        Ok(trash_target)
    }

    pub async fn reclaim_async(&self, workspace_path: &Path) -> GitResult<PathBuf> {
        let permit = self
            .tx
            .clone()
            .try_reserve_owned()
            .map_err(|e| self.map_reserve_err(e))?;
        let entry_name = OsString::from(Uuid::new_v4().to_string());
        let (ws_root, ws_path, trash_fd, trash_root) = (
            self.workspaces_root.clone(),
            workspace_path.to_path_buf(),
            Arc::clone(&self.trash_root_fd),
            self.trash_root.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let trash_target =
                rename_contained_to_dir(&ws_root, &ws_path, &trash_fd, &trash_root, &entry_name)?;
            // Queue inside the blocking task even if the caller is cancelled.
            permit.send(ReaperMessage::Remove(entry_name));
            Ok(trash_target)
        })
        .await
        .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    pub async fn drain(&self) -> GitResult<()> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ReaperMessage::Drain(done_tx))
            .await
            .map_err(|_| GitError::ReaperClosed)?;
        done_rx.await.map_err(|_| GitError::ReaperClosed)
    }

    pub async fn shutdown(self) -> GitResult<()> {
        drop(self.tx);
        self.worker
            .await
            .map_err(|err| GitError::TaskJoin(err.to_string()))
    }

    /// Shuts down `reaper` if this is the last `Arc` reference, otherwise drains pending work.
    pub async fn shutdown_or_drain(reaper: Arc<Self>) {
        match Arc::try_unwrap(reaper) {
            Ok(owned) => {
                let _ = owned.shutdown().await;
            }
            Err(shared) => {
                let _ = shared.drain().await;
            }
        }
    }
}

async fn reaper_worker_loop(
    trash_root: PathBuf,
    trash_root_fd: Arc<OwnedFd>,
    mut rx: mpsc::Receiver<ReaperMessage>,
) {
    sweep_orphan_trash(trash_root.clone(), Arc::clone(&trash_root_fd)).await;

    while let Some(msg) = rx.recv().await {
        match msg {
            ReaperMessage::Remove(entry_name) => {
                reap_workspace(&trash_root, &trash_root_fd, entry_name).await;
            }
            ReaperMessage::Drain(done) => {
                let _ = done.send(());
            }
        }
    }
}

async fn sweep_orphan_trash(root: PathBuf, fd: Arc<OwnedFd>) {
    let result = tokio::task::spawn_blocking(move || sweep_directory_entries_fd(&fd, &root)).await;
    let failures = match result {
        Ok(Ok(failures)) => failures,
        Ok(Err(err)) => return report_sweep_failure(&err, "orphan trash sweep failed"),
        Err(err) => return report_sweep_failure(&err, "orphan trash sweep task failed"),
    };
    for (path, err) in failures {
        warn!(path = %path.display(), error = %err, "failed to remove orphan trash entry");
    }
}

fn report_sweep_failure(error: &dyn fmt::Display, message: &str) {
    warn!(%error, "{message}");
}

async fn reap_workspace(trash_root: &Path, trash_root_fd: &Arc<OwnedFd>, entry_name: OsString) {
    let display_path = trash_root.join(&entry_name);
    let (root, fd) = (trash_root.to_owned(), Arc::clone(trash_root_fd));
    let result =
        tokio::task::spawn_blocking(move || remove_entry_in_dir_fd(&fd, &root, &entry_name)).await;
    let (error, message): (&dyn fmt::Display, _) = match &result {
        Ok(Ok(())) => return,
        Ok(Err(err)) => (err, "failed to reap trash workspace"),
        Err(err) => (err, "reaper deletion task panicked"),
    };
    warn!(path = %display_path.display(), %error, "{message}");
}

/// Cancel-safe RAII workspace handle reclaiming via [`WorkspaceReaper::reclaim`] on drop.
#[derive(Debug)]
pub struct ReclaimedWorkspace {
    path: PathBuf,
    reclaimed: bool,
    strategy: CloneStrategy,
    reaper: Arc<WorkspaceReaper>,
}

impl ReclaimedWorkspace {
    pub fn new(path: PathBuf, strategy: CloneStrategy, reaper: Arc<WorkspaceReaper>) -> Self {
        Self {
            path,
            reclaimed: false,
            strategy,
            reaper,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn strategy(&self) -> &CloneStrategy {
        &self.strategy
    }

    pub fn reclaim(&mut self) {
        if let Err(err) = self.try_reclaim() {
            warn!(path = %self.path.display(), error = %err, "failed to reap workspace");
        }
    }

    pub fn try_reclaim(&mut self) -> GitResult<()> {
        if !self.reclaimed {
            self.reaper.reclaim(&self.path)?;
            self.reclaimed = true;
        }
        Ok(())
    }
}

impl Drop for ReclaimedWorkspace {
    fn drop(&mut self) {
        self.reclaim();
    }
}

/// Cancel-safe async [`provision_workspace`] wrapper returning a [`ReclaimedWorkspace`] guard.
pub async fn provision_workspace_cancel_safe(
    base_tree: PathBuf,
    destination: PathBuf,
    options: ProvisionOptions,
    reaper: Arc<WorkspaceReaper>,
) -> GitResult<ReclaimedWorkspace> {
    provision_workspace_cancel_safe_with(base_tree, destination, options, reaper, Ok).await
}

/// Cancel-safe async provisioning running `post_provision` with [`ReclaimedWorkspace`] armed.
pub async fn provision_workspace_cancel_safe_with<T, E, F>(
    base_tree: PathBuf,
    destination: PathBuf,
    options: ProvisionOptions,
    reaper: Arc<WorkspaceReaper>,
    post_provision: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<GitError> + Send + 'static,
    F: FnOnce(ReclaimedWorkspace) -> Result<T, E> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let res = provision_workspace(&base_tree, &destination, &options)
            .map_err(E::from)
            .and_then(|p| {
                post_provision(ReclaimedWorkspace::new(p.destination, p.strategy, reaper))
            });
        let _ = tx.send(res);
    });
    rx.await.map_err(|_| {
        E::from(GitError::TaskJoin(
            "workspace provision task dropped".into(),
        ))
    })?
}
