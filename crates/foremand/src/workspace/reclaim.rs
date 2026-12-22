use std::collections::HashSet;
use std::ffi::{CStr, OsStr};
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use foreman_git::path_guard::{open_pinned_dir, read_dir_names_at, remove_entry_cstr_in_dir_fd};
use foreman_git::{GitError, WorkspaceReaper, WorkspaceReaperConfig};
use foreman_protocol::LaneAccount;
use nix::fcntl::AtFlags;
use nix::sys::stat;
use nix::unistd;
use tokio::sync::{RwLock, mpsc, oneshot, watch};
use tracing::warn;

use crate::config::LaneIdentityPolicy;
use crate::error::{ForemandError, ForemandResult};

use super::deleter::RestrictedWorkspaceDeleter;
use super::paths::{
    account_dir, grant_uid, io_path, is_lane_tmp_name, normalize_lexical, open_pinned_subpath,
    strip_from_roots, validate_restricted_target_user, ws_err,
};
use super::private_files::{
    LaneResultFile, LaneResultFileError, read_lane_result, validate_safe_lane_filename,
};
use super::staging::STAGE_DIR_NAME;

#[derive(Clone)]
struct LaneUser {
    account: LaneAccount,
    name: String,
    uid: Option<u32>,
}

/// An entry a lane user moved into its own account's stage directory.
struct StagedEntry {
    user: String,
    path: PathBuf,
}

struct RestrictedTrashHandler {
    generation: String,
    users: Vec<LaneUser>,
    founder_euid: u32,
    workspaces_root: PathBuf,
    deleter: Arc<dyn RestrictedWorkspaceDeleter>,
}

impl RestrictedTrashHandler {
    /// Deletes what a crash left in each existing account's stage directory. The founder cannot
    /// look inside a per-account root, so the lane user is asked once per account.
    fn sweep_stages(&self) {
        for lane in &self.users {
            let account_root = self.workspaces_root.join(account_dir(lane.account));
            if !fs::symlink_metadata(&account_root).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let (user, stage) = (&lane.name, account_root.join(STAGE_DIR_NAME));
            if let Err(err) = self
                .deleter
                .sweep_stage_excluding(user, &stage, &self.generation)
            {
                warn!(user = %user, path = %stage.display(), error = %err, "failed to sweep lane stage");
            }
        }
    }

    fn sweep_orphans(&self, trash_fd: &OwnedFd, trash_root: &Path) {
        self.sweep_stages();
        let names = match read_dir_names_at(trash_fd, trash_root) {
            Ok(n) => n,
            Err(err) => {
                warn!(path = %trash_root.display(), error = %err, "failed to sweep orphaned trash");
                return;
            }
        };
        for name in names {
            self.reap_orphan(trash_fd, trash_root, &name);
        }
    }

    fn reap_orphan(&self, trash_fd: &OwnedFd, trash_root: &Path, name: &CStr) {
        let path = trash_root.join(OsStr::from_bytes(name.to_bytes()));
        let Some(uid) = orphan_owner(trash_fd, name, &path) else {
            return;
        };
        match self.users.iter().find(|lane| lane.uid == Some(uid)) {
            Some(lane) => {
                let user = &lane.name;
                let _ = self.deleter.delete_trash_entry(user, trash_root, &path)
                    .inspect_err(|err| warn!(%user, path = %path.display(), error = %err, "orphan reap failed"));
            }
            None if uid == self.founder_euid => {
                let _ = remove_entry_cstr_in_dir_fd(trash_fd, trash_root, name);
            }
            None => {
                warn!(uid, path = %path.display(), "skipping orphaned trash entry with unknown uid")
            }
        }
    }
}

fn orphan_owner(trash_fd: &OwnedFd, name: &CStr, path: &Path) -> Option<u32> {
    let stat = stat::fstatat(trash_fd, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .inspect_err(|err| warn!(path = %path.display(), error = %err, "failed to stat orphaned trash entry"))
        .ok()?;
    if (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK {
        warn!(path = %path.display(), "skipping symlink in trash_root during orphan sweep");
        return None;
    }
    Some(stat.st_uid)
}

enum RestrictedMessage {
    Remove(StagedEntry),
    Drain(oneshot::Sender<()>),
}

#[derive(Clone)]
struct RestrictedQueue {
    authority: Arc<RestrictedTrashHandler>,
    tx: mpsc::Sender<RestrictedMessage>,
    swept: watch::Receiver<bool>,
}

impl RestrictedQueue {
    async fn reserve(&self) -> Result<mpsc::OwnedPermit<RestrictedMessage>, GitError> {
        let mut swept = self.swept.clone();
        swept
            .wait_for(|done| *done)
            .await
            .map_err(|_| GitError::ReaperClosed)?;
        self.tx.clone().try_reserve_owned().map_err(|e| match e {
            mpsc::error::TrySendError::Full(tx) => GitError::ReaperQueueFull {
                capacity: tx.max_capacity(),
            },
            mpsc::error::TrySendError::Closed(_) => GitError::ReaperClosed,
        })
    }
}

async fn restricted_worker(
    authority: Arc<RestrictedTrashHandler>,
    fd: OwnedFd,
    trash: PathBuf,
    mut rx: mpsc::Receiver<RestrictedMessage>,
    ready: watch::Sender<bool>,
) {
    let startup = authority.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || startup.sweep_orphans(&fd, &trash)).await {
        warn!(error = %e, "restricted startup sweep failed");
    }
    ready.send_replace(true);
    while let Some(msg) = rx.recv().await {
        match msg {
            RestrictedMessage::Drain(done) => {
                let _ = done.send(());
            }
            RestrictedMessage::Remove(entry) => reap_staged(authority.deleter.clone(), entry).await,
        }
    }
}

async fn reap_staged(
    deleter: Arc<dyn RestrictedWorkspaceDeleter>,
    StagedEntry { user, path }: StagedEntry,
) {
    let task = tokio::task::spawn_blocking(move || {
        if let Err(err) = deleter.delete_staged(&user, &[&path]) {
            warn!(%user, path = %path.display(), error = %err, "restricted reap failed");
        }
    });
    if let Err(e) = task.await {
        warn!(error = %e, "restricted reap task failed");
    }
}

enum ReclaimBackend {
    Direct(WorkspaceReaper),
    Restricted(RestrictedQueue, tokio::task::JoinHandle<()>),
}

/// O(1) workspace reclaim with deletion on a background worker. A founder-owned workspace is
/// renamed into `trash_root`. Under `restricted_users` the founder cannot see inside a lane's
/// `0700` account root, so the lane user moves its own workspace into the account's stage
/// directory and later deletes it there; the founder never resolves a path below that root.
pub struct WorkspaceReclaimManager {
    workspaces_root: PathBuf,
    raw_workspaces_root: PathBuf,
    backend: RwLock<Option<ReclaimBackend>>,
}

impl WorkspaceReclaimManager {
    pub fn start(
        workspaces_root: &Path,
        trash_root: &Path,
        policy: &LaneIdentityPolicy,
        deleter: Arc<dyn RestrictedWorkspaceDeleter>,
    ) -> ForemandResult<Self> {
        let allow_unverified_users = deleter.skip_os_user_lookup();
        let raw_ws = normalize_lexical(workspaces_root);
        let cfg = WorkspaceReaperConfig::new(workspaces_root, trash_root);
        let (canonical_ws, backend) = match policy {
            LaneIdentityPolicy::RestrictedUsers {
                primary_user,
                routed_user,
                ..
            } => {
                let euid = unistd::geteuid().as_raw();
                let mut users = Vec::new();
                for (account, name) in [
                    (LaneAccount::Primary, primary_user),
                    (LaneAccount::Routed, routed_user),
                ] {
                    validate_restricted_target_user(name)?;
                    let uid = grant_uid(
                        name,
                        allow_unverified_users || account == LaneAccount::Routed,
                        deleter.resolve_user_uid(name),
                    )?;
                    if uid.is_none() && !allow_unverified_users {
                        continue;
                    }
                    users.push(LaneUser {
                        account,
                        name: name.clone(),
                        uid,
                    });
                }
                let (root, trash) = cfg.validated_roots()?;
                let fd = open_pinned_dir(&trash)?;
                let authority = Arc::new(RestrictedTrashHandler {
                    generation: format!("g-{}-", uuid::Uuid::new_v4()),
                    users,
                    founder_euid: euid,
                    workspaces_root: root.clone(),
                    deleter,
                });
                let (tx, rx) = mpsc::channel(cfg.queue_capacity);
                let (ready, swept) = watch::channel(false);
                let worker =
                    tokio::spawn(restricted_worker(authority.clone(), fd, trash, rx, ready));
                (
                    root,
                    ReclaimBackend::Restricted(
                        RestrictedQueue {
                            authority,
                            tx,
                            swept,
                        },
                        worker,
                    ),
                )
            }
            _ => {
                let r = WorkspaceReaper::start(cfg)?;
                (r.workspaces_root().to_path_buf(), ReclaimBackend::Direct(r))
            }
        };
        Ok(Self {
            workspaces_root: canonical_ws,
            raw_workspaces_root: raw_ws,
            backend: RwLock::new(Some(backend)),
        })
    }

    pub fn workspaces_root(&self) -> &Path {
        &self.workspaces_root
    }

    pub async fn reclaim(&self, ws: &Path, account: LaneAccount) -> ForemandResult<bool> {
        let rel = self.rel_in_root(ws)?;
        let canon_ws = self.workspaces_root.join(rel);
        let guard = self.backend.read().await;
        match guard.as_ref() {
            None => Ok(false),
            Some(ReclaimBackend::Direct(r)) => {
                match tokio::fs::symlink_metadata(&canon_ws).await {
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(ws_err(format!("symlink {}", canon_ws.display())));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(io_path(&canon_ws, e)),
                }
                r.reclaim_async(&canon_ws).await?;
                Ok(true)
            }
            Some(ReclaimBackend::Restricted(queue, _)) => {
                let root = self.restricted_entry_root(rel, account)?;
                let queue = queue.clone();
                drop(guard);
                self.stage_in_account(queue, root, account, move |d, user, st, dest| {
                    d.stage_workspace(user, st, &canon_ws, dest)
                        .map(|staged| staged.then_some(()))
                })
                .await
                .map(|staged| staged.is_some())
            }
        }
    }

    pub async fn reclaim_and_read_file(
        &self,
        ws: &Path,
        account: LaneAccount,
        filename: &str,
    ) -> ForemandResult<LaneResultFile> {
        validate_safe_lane_filename(filename)?;
        let rel = self.rel_in_root(ws)?;
        let filename = filename.to_owned();
        let guard = self.backend.read().await;
        match guard.as_ref() {
            None => return Ok(LaneResultFile::Absent),
            Some(ReclaimBackend::Restricted(queue, _)) => {
                let root = self.restricted_entry_root(rel, account)?;
                let queue = queue.clone();
                drop(guard);
                let path = self.workspaces_root.join(rel);
                return Ok(self
                    .stage_in_account(queue, root, account, move |d, user, stage, dest| {
                        d.stage_workspace_and_read_file(user, stage, dest, (&path, &filename))
                    })
                    .await?
                    .unwrap_or_default());
            }
            Some(ReclaimBackend::Direct(_)) => drop(guard),
        }
        let (root, rel) = (self.workspaces_root.clone(), rel.to_owned());
        let result = tokio::task::spawn_blocking(move || {
            read_lane_result(open_pinned_subpath(&root, &rel), &filename)
        })
        .await
        .unwrap_or(LaneResultFile::Invalid(LaneResultFileError::Unreadable));
        if let Err(err) = self.reclaim(ws, account).await {
            warn!(path = %ws.display(), error = %err, "failed to reclaim workspace");
        }
        Ok(result)
    }

    /// Under `restricted_users`, reclaims every entry beside `ws` whose name starts with
    /// `prefix`, except those named in `keep`, with one lane command. `None` in other modes, where
    /// the founder lists the directory itself.
    pub async fn reclaim_restricted_siblings(
        &self,
        ws: &Path,
        account: LaneAccount,
        prefix: &str,
        keep: Vec<String>,
    ) -> Option<ForemandResult<bool>> {
        self.reclaim_restricted_matching(Some(ws), account, prefix, keep)
            .await
    }

    pub(crate) async fn reclaim_restricted_lane_tmpdirs(
        &self,
        account: LaneAccount,
        prefix: &str,
        keep: Vec<String>,
    ) -> Option<ForemandResult<bool>> {
        self.reclaim_restricted_matching(None, account, prefix, keep)
            .await
    }

    async fn reclaim_restricted_matching(
        &self,
        ws: Option<&Path>,
        account: LaneAccount,
        prefix: &str,
        keep: Vec<String>,
    ) -> Option<ForemandResult<bool>> {
        let guard = self.backend.read().await;
        let Some(ReclaimBackend::Restricted(queue, _)) = guard.as_ref() else {
            return None;
        };
        let queue = queue.clone();
        drop(guard);
        let (root, dir) = if let Some(ws) = ws {
            let paths = self.rel_in_root(ws).and_then(|rel| {
                let root = Self::restricted_account_root(&self.workspaces_root, rel, account)?;
                let parent = rel
                    .parent()
                    .ok_or_else(|| ws_err("workspace has no parent"))?;
                Ok((root, self.workspaces_root.join(parent)))
            });
            match paths {
                Ok(paths) => paths,
                Err(err) => return Some(Err(err)),
            }
        } else {
            let root = self.workspaces_root.join(account_dir(account));
            (root.clone(), root)
        };
        let prefix = prefix.to_owned();
        Some(
            self.stage_in_account(queue, root, account, move |d, user, st, dest| {
                let keep: Vec<&str> = keep.iter().map(String::as_str).collect();
                d.stage_matching(user, st, dest, (&dir, &prefix, &keep))
                    .map(|staged| staged.then_some(()))
            })
            .await
            .map(|staged| staged.is_some()),
        )
    }

    fn rel_in_root<'a>(&self, ws: &'a Path) -> ForemandResult<&'a Path> {
        strip_from_roots(ws, &self.workspaces_root, Some(&self.raw_workspaces_root)).ok_or_else(
            || {
                ws_err(format!(
                    "workspace {} is outside workspaces_root {}",
                    ws.display(),
                    self.workspaces_root.display()
                ))
            },
        )
    }

    /// Runs `stage` as `account`'s lane user to move entries to a fresh name in the account's
    /// stage directory, and queues that name for deletion.
    async fn stage_in_account<T, F>(
        &self,
        queue: RestrictedQueue,
        account_root: PathBuf,
        account: LaneAccount,
        stage: F,
    ) -> ForemandResult<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce(&dyn RestrictedWorkspaceDeleter, &str, &Path, &Path) -> ForemandResult<Option<T>>
            + Send
            + 'static,
    {
        let lane = queue
            .authority
            .users
            .iter()
            .find(|lane| lane.account == account)
            .ok_or_else(|| ForemandError::LaneIdentity {
                reason: format!("{} lane user was absent at startup", account.as_str()),
            })?;
        match tokio::fs::symlink_metadata(&account_root).await {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(ws_err(format!(
                    "per-account workspace root {} is not a directory",
                    account_root.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_path(&account_root, e)),
        }
        let permit = queue.reserve().await?;
        let name = format!("{}{}", queue.authority.generation, uuid::Uuid::new_v4());
        let stage_dir = account_root.join(STAGE_DIR_NAME);
        let dest = stage_dir.join(&name);
        let user = lane.name.clone();
        let deleter = queue.authority.deleter.clone();
        tokio::task::spawn_blocking(move || {
            let res = stage(deleter.as_ref(), &user, &stage_dir, &dest);
            // Queue even partial moves on ordinary exit, independently of caller
            // cancellation. A timed-out helper may still be moving entries. Leave
            // its container for the next run's orphan sweep.
            let timed_out =
                matches!(&res, Err(ForemandError::Io(e)) if e.kind()==io::ErrorKind::TimedOut);
            if !matches!(res, Ok(None)) && !timed_out {
                permit.send(RestrictedMessage::Remove(StagedEntry { user, path: dest }));
            }
            res
        })
        .await
        .map_err(|e| ws_err(format!("reclaim task failed: {e}")))?
    }

    fn restricted_entry_root(&self, rel: &Path, account: LaneAccount) -> ForemandResult<PathBuf> {
        let name = account_dir(account);
        if rel
            .strip_prefix(name)
            .is_ok_and(|leaf| is_lane_tmp_name(leaf.as_os_str()))
        {
            return Ok(self.workspaces_root.join(name));
        }
        Self::restricted_account_root(&self.workspaces_root, rel, account)
    }

    /// The per-account root holding `rel`. Only a workspace-level entry,
    /// `<account>/<owner>/<repo>/<name>`, in `account`'s own partition is accepted, never one in
    /// its stage directory.
    pub(super) fn restricted_account_root(
        root: &Path,
        rel: &Path,
        account: LaneAccount,
    ) -> ForemandResult<PathBuf> {
        let acc = account_dir(account);
        let comps: Vec<Component<'_>> = rel.components().collect();
        if comps.first() != Some(&Component::Normal(OsStr::new(acc))) {
            return Err(ws_err(format!(
                "workspace {} is outside the {acc} account root",
                rel.display()
            )));
        }
        if comps.len() != 4
            || matches!(comps[1], Component::Normal(s) if s.to_str().is_some_and(|n| n.eq_ignore_ascii_case(STAGE_DIR_NAME)))
        {
            return Err(ws_err(format!(
                "refusing non-workspace path {} in the {acc} account root",
                rel.display()
            )));
        }
        Ok(root.join(acc))
    }

    /// Probe per account, splitting large histories by their maximum echoed byte count.
    pub async fn existing_workspaces(
        &self,
        workspaces: &[(PathBuf, LaneAccount)],
    ) -> HashSet<PathBuf> {
        let guard = self.backend.read().await;
        let Some(ReclaimBackend::Restricted(queue, _)) = guard.as_ref() else {
            return workspaces
                .iter()
                .filter(|(ws, _)| ws.exists())
                .map(|(ws, _)| ws.clone())
                .collect();
        };
        let authority = queue.authority.clone();
        drop(guard);
        let mut found = HashSet::new();
        for lane in &authority.users {
            let account = lane.account;
            let asked: Vec<(PathBuf, PathBuf)> = workspaces
                .iter()
                .filter(|(_, acc)| *acc == account)
                .filter_map(|(ws, _)| {
                    let rel = strip_from_roots(
                        ws,
                        &self.workspaces_root,
                        Some(&self.raw_workspaces_root),
                    )?;
                    Self::restricted_account_root(&self.workspaces_root, rel, account).ok()?;
                    Some((self.workspaces_root.join(rel), ws.clone()))
                })
                .collect();
            if asked.is_empty() {
                continue;
            }
            let canon = asked.iter().map(|(path, _)| path.clone()).collect();
            let present =
                probe_lane_paths(authority.deleter.clone(), lane.name.clone(), canon).await;
            found.extend(
                asked
                    .into_iter()
                    .filter(|(path, _)| present.contains(path))
                    .map(|(_, ws)| ws),
            );
        }
        found
    }

    pub async fn drain(&self) -> ForemandResult<()> {
        let guard = self.backend.read().await;
        match guard.as_ref() {
            None => Ok(()),
            Some(ReclaimBackend::Direct(r)) => Ok(r.drain().await?),
            Some(ReclaimBackend::Restricted(queue, _)) => {
                let tx = queue.tx.clone();
                drop(guard);
                let (done, wait) = oneshot::channel();
                tx.send(RestrictedMessage::Drain(done))
                    .await
                    .map_err(|_| GitError::ReaperClosed)?;
                wait.await.map_err(|_| GitError::ReaperClosed)?;
                Ok(())
            }
        }
    }

    pub async fn shutdown(&self) -> ForemandResult<()> {
        let backend = self.backend.write().await.take();
        match backend {
            None => Ok(()),
            Some(ReclaimBackend::Direct(r)) => Ok(r.shutdown().await?),
            Some(ReclaimBackend::Restricted(queue, worker)) => {
                drop(queue);
                worker
                    .await
                    .map_err(|e| ForemandError::TaskJoin(e.to_string()))
            }
        }
    }
}

async fn probe_lane_paths(
    deleter: Arc<dyn RestrictedWorkspaceDeleter>,
    user: String,
    paths: Vec<PathBuf>,
) -> HashSet<PathBuf> {
    let probe = tokio::task::spawn_blocking(move || {
        let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
        deleter.existing_paths(&user, &refs)
    });
    let Ok(result) = probe
        .await
        .inspect_err(|err| warn!(error = %err, "restricted workspace check task failed"))
    else {
        return HashSet::new();
    };
    result
        .inspect_err(|err| warn!(error = %err, "failed to check restricted workspaces"))
        .unwrap_or_default()
        .into_iter()
        .collect()
}
