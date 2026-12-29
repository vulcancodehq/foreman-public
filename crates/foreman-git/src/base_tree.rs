//! Atomic, cancellation-safe, read-only clean base tree materialization directly
//! from raw bare-mirror Git objects (zero `checkout-index`, zero `.gitattributes`
//! filters, zero hooks).

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg, renameat};
use nix::sys::stat::{Mode, fchmod, fstat};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, oneshot};
use tracing::warn;
use uuid::Uuid;

use crate::cow::{ProvisionOptions, provision_workspace};
use crate::error::{GitError, GitResult};
use crate::mirror::{
    GitChild, MirrorManager, MirrorRead, ensure_success, git_command_error,
    is_missing_object_stderr, run_git_async, run_git_cancellable,
};
use crate::path_guard::{
    child_stat_nofollow, ensure_symlink_free_dir, io_errno, make_tree_children_readonly,
    open_child_dir, open_pinned_dir, open_single_link_file, openat_dir_nofollow, os_str_to_cstring,
    read_dir_names_at, remove_entry_cstr_in_dir_fd, rename_entry_at, unlink_entry_in_dir_fd,
};
use crate::slug::{RepoSlug, validate_commit_sha};

const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;
const BASES_DIR: &str = "bases";
const SNAPSHOT_SUFFIX: &str = ".git";
const RECORD_SUFFIX: &str = ".git.digest";
const SNAPSHOT_STAGING_PREFIX: &str = ".git-staging-";
/// Names what maintenance removes, so that a launch's snapshot build never deletes a base tree.
const RETIRED_PREFIX: &str = ".retired-";
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);
const RETAINED_SNAPSHOTS: usize = 4;
/// Base trees that routine pruning keeps per repository, pinned ones included. The spares serve
/// launches still finishing on a superseded commit and seed the next snapshot's packs.
pub const DEFAULT_RETAINED_BASE_TREES: usize = 3;
const MAX_SEED_PACKS: usize = 16;
const MAX_SEED_TIPS: usize = 256;
const PACK_DIR: &str = "objects/pack";
const SNAPSHOT_FILES: [&CStr; 4] = [c"HEAD", c"config", c"index", c"packed-refs"];

type BaseTreeLockMap = HashMap<(String, String), Arc<AsyncMutex<()>>>;
type StagingHook = Box<dyn FnOnce(&Path) + Send>;

#[derive(Default)]
struct StagingHooks {
    on_created: Option<StagingHook>,
    before_rename: Option<StagingHook>,
}

/// A sealed base tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseTree {
    pub path: PathBuf,
    /// Whether an earlier build was reused, including one that this call waited for.
    pub cache_hit: bool,
}

/// Materializes immutable, read-only clean base trees under
/// `<root>/bases/<owner>/<repo>/<sha>/`.
///
/// Trees are built directly from raw Git tree and blob objects (`git ls-tree -r -z`
/// and `git cat-file --batch`) under an isolated Git config environment so repository
/// `.gitattributes` smudge/process filters and hooks can never execute.
///
/// Builds run inside a spawned task holding the per-`(repo, sha)` mutex
/// until all child processes are reaped and any temporary `.staging-*` tree is either
/// published or removed, preventing leaked staging directories on caller cancellation.
#[derive(Debug)]
pub struct BaseTreeManager {
    root: PathBuf,
    locks: Arc<StdMutex<BaseTreeLockMap>>,
    pins: Arc<BaseTreePins>,
}

/// Keeps the [`BaseTreeManager`] that returned it from removing one commit's base tree and Git
/// snapshot, until this pin and all its clones are dropped.
#[derive(Debug, Clone)]
pub struct BaseTreePin {
    _held: Arc<()>,
}

#[derive(Debug, Default)]
struct BaseTreePins(StdMutex<HashMap<(String, String), Weak<()>>>);

impl BaseTreePins {
    fn pin(&self, key: (String, String)) -> BaseTreePin {
        let mut pins = self.0.lock().unwrap_or_else(|p| p.into_inner());
        pins.retain(|_, held| held.strong_count() > 0);
        let held = pins.get(&key).and_then(Weak::upgrade).unwrap_or_default();
        pins.insert(key, Arc::downgrade(&held));
        BaseTreePin { _held: held }
    }

    fn holds(&self, key: &(String, String)) -> bool {
        let pins = self.0.lock().unwrap_or_else(|p| p.into_inner());
        pins.get(key).is_some_and(|held| held.strong_count() > 0)
    }

    fn commits_of(&self, repo: &str) -> Vec<String> {
        let pins = self.0.lock().unwrap_or_else(|p| p.into_inner());
        pins.iter()
            .filter(|((pinned, _), held)| pinned == repo && held.strong_count() > 0)
            .map(|((_, sha), _)| sha.clone())
            .collect()
    }
}

struct BaseTreeLock {
    lock: Option<Arc<AsyncMutex<()>>>,
    locks: Arc<StdMutex<BaseTreeLockMap>>,
    key: (String, String),
}

impl BaseTreeLock {
    async fn acquire(&self) -> MutexGuard<'_, ()> {
        self.lock
            .as_deref()
            .unwrap_or_else(|| unreachable!())
            .lock()
            .await
    }
}

impl Drop for BaseTreeLock {
    fn drop(&mut self) {
        let mut guard = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lock.take();
        if guard
            .get(&self.key)
            .is_some_and(|arc| Arc::strong_count(arc) == 1)
        {
            guard.remove(&self.key);
        }
    }
}

impl BaseTreeManager {
    /// Creates a base tree manager rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            locks: Arc::new(StdMutex::new(HashMap::new())),
            pins: Arc::default(),
        }
    }

    /// Returns the configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns `<root>/bases`, the directory holding every base tree.
    pub fn bases_dir(&self) -> PathBuf {
        self.root.join(BASES_DIR)
    }

    /// Returns the canonical base tree path `<root>/bases/<owner>/<repo>/<sha>`.
    pub fn base_tree_path(&self, slug: &RepoSlug, sha: &str) -> GitResult<PathBuf> {
        let canonical = slug.canonical();
        let sha_lower = validate_commit_sha(sha)?;
        Ok(self
            .root
            .join(BASES_DIR)
            .join(canonical.owner())
            .join(canonical.name())
            .join(sha_lower))
    }

    fn build_lock(&self, slug: &RepoSlug, sha_lower: &str) -> BaseTreeLock {
        let key = (slug.canonical_key(), sha_lower.to_string());
        let mut guard = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lock = guard.entry(key.clone()).or_default().clone();
        BaseTreeLock {
            lock: Some(lock),
            locks: Arc::clone(&self.locks),
            key,
        }
    }

    /// Pins the base tree at `sha`, whether or not it exists yet. A caller that reads the tree
    /// after building it takes the pin before the build and drops it after the last read.
    pub fn pin_base_tree(&self, slug: &RepoSlug, sha: &str) -> GitResult<BaseTreePin> {
        let sha = validate_commit_sha(sha)?;
        Ok(self.pins.pin((slug.canonical_key(), sha)))
    }

    /// Pins the base tree at `sha` and returns its path, or `None` if there is none. Waits for a
    /// build or removal of that tree to finish, and creates no directories.
    pub async fn pin_existing_base_tree(
        &self,
        slug: &RepoSlug,
        sha: &str,
    ) -> GitResult<Option<(PathBuf, BaseTreePin)>> {
        let sha = validate_commit_sha(sha)?;
        let pin = self.pin_base_tree(slug, &sha)?;
        let lock = self.build_lock(slug, &sha);
        let _guard = lock.acquire().await;
        let Some(dir) = existing_repo_bases_dir(&self.root, slug)? else {
            return Ok(None);
        };
        Ok(check_existing_target(&dir.join(sha))?.map(|path| (path, pin)))
    }

    /// Ensures a read-only clean base tree for `(slug, sha)` exists, building it
    /// atomically from raw objects in `mirror_path` if absent.
    ///
    /// Concurrent callers for the same `(slug, sha)` serialize cleanly and reuse
    /// the published tree idempotently. Dropping/cancelling the future still cleans
    /// up any in-progress `.staging-*` directory before releasing the lock.
    pub async fn ensure_base_tree(
        &self,
        mirror_path: &Path,
        slug: &RepoSlug,
        sha: &str,
    ) -> GitResult<PathBuf> {
        let base = self.refresh_base_tree(mirror_path, slug, sha).await?;
        Ok(base.path)
    }

    /// Does the work of [`Self::ensure_base_tree`] and also reports whether it reused the tree.
    pub async fn refresh_base_tree(
        &self,
        mirror_path: &Path,
        slug: &RepoSlug,
        sha: &str,
    ) -> GitResult<BaseTree> {
        let mirror = MirrorRead::owned(mirror_path, slug)?;
        self.ensure_base_tree_with_hook(mirror, slug, sha, StagingHooks::default())
            .await
    }

    /// Builds a base tree using the mirror manager's read-only ownership policy.
    pub async fn ensure_base_tree_from_mirror(
        &self,
        mirrors: &MirrorManager,
        slug: &RepoSlug,
        sha: &str,
    ) -> GitResult<PathBuf> {
        let mirror = mirrors.read_mirror(slug)?;
        self.ensure_base_tree_with_hook(mirror, slug, sha, StagingHooks::default())
            .await
            .map(|base| base.path)
    }

    async fn ensure_base_tree_with_hook(
        &self,
        mirror: MirrorRead,
        slug: &RepoSlug,
        sha: &str,
        hooks: StagingHooks,
    ) -> GitResult<BaseTree> {
        let sha_lower = validate_commit_sha(sha)?;

        let lock = self.build_lock(slug, &sha_lower);
        let root = self.root.clone();
        let canonical = slug.canonical();

        let (_cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _guard = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    return Err(cancelled_err());
                }
                guard = lock.acquire() => guard,
            };

            let repo_bases_dir =
                ensure_symlink_free_dir(&root, &[BASES_DIR, canonical.owner(), canonical.name()])?;
            let repo_bases_fd = open_pinned_dir(&repo_bases_dir)?;
            let target = repo_bases_dir.join(&sha_lower);

            if let Some(path) = check_existing_target(&target)? {
                return Ok(BaseTree {
                    path,
                    cache_hit: true,
                });
            }

            let entries = list_tree_entries(&mirror, &sha_lower, &mut cancel_rx).await?;

            let nonce = Uuid::new_v4();
            let staging_name_str = format!(".staging-{sha_lower}-{nonce}");
            let staging = repo_bases_dir.join(&staging_name_str);
            let staging_cstr = os_str_to_cstring(OsStr::new(&staging_name_str), &staging)?;
            let target_cstr = os_str_to_cstring(OsStr::new(&sha_lower), &target)?;

            fs::create_dir(&staging).map_err(|source| GitError::io_path(&staging, source))?;

            let staging_guard = StagingGuard {
                parent_fd: repo_bases_fd,
                parent_path: repo_bases_dir,
                staging_cstr,
                armed: true,
            };
            let staging_guard = if entries.is_empty() {
                staging_guard
            } else {
                build_staging_tree(
                    &mirror,
                    entries,
                    staging_guard,
                    hooks.on_created,
                    &mut cancel_rx,
                )
                .await?
            };

            let cache_hit =
                staging_guard.publish(&staging, &target, &target_cstr, hooks.before_rename)?;
            Ok(BaseTree {
                path: target,
                cache_hit,
            })
        });

        handle
            .await
            .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    /// Removes the base tree at `sha`, its Git snapshot and its digest record, or whichever of them
    /// an interrupted removal left. A link or another type of entry under one of these names stays.
    /// A pinned commit stays too. Returns whether a base tree or snapshot was removed.
    pub async fn remove_base_tree(&self, slug: &RepoSlug, sha: &str) -> GitResult<bool> {
        let sha = validate_commit_sha(sha)?;
        self.remove_stale(slug, Stale::Base(sha)).await
    }

    async fn remove_stale(&self, slug: &RepoSlug, stale: Stale) -> GitResult<bool> {
        let lock = self.build_lock(slug, stale.sha());
        let root = self.root.clone();
        let slug = slug.clone();
        let pins = Arc::clone(&self.pins);
        tokio::spawn(async move {
            let _guard = lock.acquire().await;
            if pins.holds(&lock.key) {
                return Ok(false);
            }
            let Some(repo_bases_dir) = existing_repo_bases_dir(&root, &slug)? else {
                return Ok(false);
            };
            let repo = SnapshotRepo::lock(repo_bases_dir).await?;
            tokio::task::spawn_blocking(move || repo.remove_stale(&stale))
                .await
                .map_err(|err| GitError::TaskJoin(err.to_string()))?
        })
        .await
        .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    /// Removes the oldest base trees of `slug` beyond `max_retained`, every Git snapshot without a
    /// base tree, and what an interrupted build or removal left. Returns how many commits it
    /// removed.
    ///
    /// Pinned commits and those in `keep_shas` count towards `max_retained` but are never removed,
    /// even beyond it. An entry that cannot be removed does not stop the others; the first failure
    /// is returned.
    pub async fn prune_base_trees(
        &self,
        slug: &RepoSlug,
        keep_shas: &[&str],
        max_retained: usize,
    ) -> GitResult<usize> {
        let mut pinned = keep_shas
            .iter()
            .map(|sha| validate_commit_sha(sha))
            .collect::<GitResult<HashSet<_>>>()?;
        pinned.extend(self.pins.commits_of(&slug.canonical_key()));
        let Some(dir) = existing_repo_bases_dir(&self.root, slug)? else {
            return Ok(0);
        };
        let mut removed = 0;
        let mut failure = None;
        keep_first(&mut failure, sweep_leftovers(&dir).await);
        for stale in find_stale(&dir, &pinned, max_retained)? {
            let existed = keep_first(&mut failure, self.remove_stale(slug, stale).await);
            removed += usize::from(existed == Some(true));
        }
        failure.map_or(Ok(removed), Err)
    }

    /// Runs [`Self::prune_base_trees`] for every repository under [`Self::bases_dir`], with only
    /// the pinned commits kept beyond `max_retained`. Returns how many commits it removed.
    ///
    /// Skips links and names that are not a canonical repository slug. A repository that cannot be
    /// pruned does not stop the others; the first failure is returned.
    pub async fn prune_all_repos(&self, max_retained: usize) -> GitResult<usize> {
        let mut removed = 0;
        let mut failure = None;
        for slug in find_repos(&self.bases_dir(), &mut failure)? {
            let pruned = self.prune_base_trees(&slug, &[], max_retained).await;
            removed += keep_first(&mut failure, pruned).unwrap_or_default();
        }
        failure.map_or(Ok(removed), Err)
    }
}

fn keep_first<T>(failure: &mut Option<GitError>, result: GitResult<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(err) => {
            failure.get_or_insert(err);
            None
        }
    }
}

fn find_repos(bases: &Path, failure: &mut Option<GitError>) -> GitResult<Vec<RepoSlug>> {
    match fs::symlink_metadata(bases) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        _ => {}
    }
    let dir = open_pinned_dir(bases)?;
    let mut found = Vec::new();
    for owner in child_dirs(&dir, bases)? {
        let path = bases.join(&owner);
        let repos = os_str_to_cstring(OsStr::new(&owner), &path)
            .and_then(|name| openat_dir_nofollow(&dir, &name, &path))
            .and_then(|dir| child_dirs(&dir, &path));
        let repos = keep_first(failure, repos).unwrap_or_default();
        found.extend(repos.iter().filter_map(|name| {
            let slug = RepoSlug::new(&owner, name).ok()?;
            (slug == slug.canonical()).then_some(slug)
        }));
    }
    Ok(found)
}

/// Returns the names of the directories in `dir`, without links and names that are not UTF-8.
fn child_dirs(dir: &OwnedFd, path: &Path) -> GitResult<Vec<String>> {
    let mut names = read_dir_names_at(dir, path)?;
    names.retain(|name| {
        child_stat_nofollow(dir, name).is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR)
    });
    Ok(names
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .collect())
}

/// Locks the repository only if there is something to sweep, so that routine pruning does not wait
/// for a snapshot build.
async fn sweep_leftovers(repo_bases_dir: &Path) -> GitResult<()> {
    if Leftovers::find(&open_pinned_dir(repo_bases_dir)?, repo_bases_dir)?.is_empty() {
        return Ok(());
    }
    let repo = SnapshotRepo::lock(repo_bases_dir.to_path_buf()).await?;
    tokio::task::spawn_blocking(move || repo.sweep_unlocked())
        .await
        .map_err(|err| GitError::TaskJoin(err.to_string()))?
}

/// What an interrupted build or removal left in a repository's directory.
#[derive(Default)]
struct Leftovers {
    /// The commit of each digest record without a snapshot.
    records: Vec<String>,
    staging: Vec<String>,
    retired: Vec<String>,
}

impl Leftovers {
    fn find(dir: &OwnedFd, path: &Path) -> GitResult<Self> {
        let names = read_dir_names_at(dir, path)?;
        let mut found = Self::default();
        for name in &names {
            let Ok(text) = name.to_str() else { continue };
            if let Some(sha) = canonical_sha(text, RECORD_SUFFIX) {
                let snapshot = format!("{sha}{SNAPSHOT_SUFFIX}");
                if !names
                    .iter()
                    .any(|name| name.as_bytes() == snapshot.as_bytes())
                {
                    found.records.push(sha.to_owned());
                }
            } else if is_unique_name(text, SNAPSHOT_STAGING_PREFIX) {
                found.staging.push(text.to_owned());
            } else if is_unique_name(text, RETIRED_PREFIX) {
                found.retired.push(text.to_owned());
            }
        }
        Ok(found)
    }

    fn is_empty(&self) -> bool {
        self.records.is_empty() && self.staging.is_empty() && self.retired.is_empty()
    }
}

/// What pruning found to remove at a commit.
enum Stale {
    Base(String),
    /// Counts only while the commit has no base tree: a build may publish one after the scan.
    OrphanSnapshot(String),
}

impl Stale {
    fn sha(&self) -> &str {
        match self {
            Self::Base(sha) | Self::OrphanSnapshot(sha) => sha,
        }
    }
}

fn existing_repo_bases_dir(root: &Path, slug: &RepoSlug) -> GitResult<Option<PathBuf>> {
    let slug = slug.canonical();
    let components = [BASES_DIR, slug.owner(), slug.name()];
    let dir = root.join(components.iter().collect::<PathBuf>());
    match fs::symlink_metadata(&dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        _ => ensure_symlink_free_dir(root, &components).map(Some),
    }
}

fn find_stale(
    repo_bases_dir: &Path,
    pinned: &HashSet<String>,
    max_retained: usize,
) -> GitResult<Vec<Stale>> {
    let dir = open_pinned_dir(repo_bases_dir)?;
    let mut trees = newest_dirs_first(&dir, repo_bases_dir, "")?;
    let mut orphans = newest_dirs_first(&dir, repo_bases_dir, SNAPSHOT_SUFFIX)?;
    orphans.retain(|sha| !pinned.contains(sha) && !trees.contains(sha));
    let existing = trees.len();
    trees.retain(|sha| !pinned.contains(sha));
    let spares = max_retained.saturating_sub(existing - trees.len());
    let excess = trees.into_iter().skip(spares).map(Stale::Base);
    Ok(orphans
        .into_iter()
        .map(Stale::OrphanSnapshot)
        .chain(excess)
        .collect())
}

/// Returns the commit of each directory named `<sha><suffix>` in `dir`, newest directory first.
fn newest_dirs_first(dir: &OwnedFd, path: &Path, suffix: &str) -> GitResult<Vec<String>> {
    let mut found = Vec::new();
    for name in read_dir_names_at(dir, path)? {
        let sha = name
            .to_str()
            .ok()
            .and_then(|name| canonical_sha(name, suffix));
        if let Some(sha) = sha
            && let Ok(st) = child_stat_nofollow(dir, &name)
            && st.st_mode & libc::S_IFMT == libc::S_IFDIR
        {
            found.push(((st.st_mtime, st.st_mtime_nsec), sha.to_owned()));
        }
    }
    found.sort_unstable_by(|a, b| b.cmp(a));
    Ok(found.into_iter().map(|(_, sha)| sha).collect())
}

/// Returns the path of the Git snapshot paired with `base_tree`: its sibling `<sha>.git`.
pub fn git_snapshot_path(base_tree: &Path) -> GitResult<PathBuf> {
    let mut name = base_tree
        .file_name()
        .ok_or_else(|| GitError::InvalidBaseTree {
            path: base_tree.to_path_buf(),
        })?
        .to_os_string();
    name.push(SNAPSHOT_SUFFIX);
    Ok(base_tree.with_file_name(name))
}

/// A checked Git snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSnapshot {
    pub digest: String,
    /// Whether an earlier build was reused.
    pub cache_hit: bool,
}

/// Ensures that the read-only Git directory paired with `base_tree` has a detached `HEAD` and a
/// matching index at `sha`, and the mirror's current branches as `refs/remotes/origin/*`.
///
/// A snapshot is reused only while its digest equals the one recorded beside it when it was built
/// and its refs equal the mirror's. A new one takes only the packs of the newest unchanged
/// snapshot of the same repository, so only missing objects are fetched. Its config names neither
/// the mirror nor a remote. Returns the [`git_snapshot_digest`] of the checked snapshot.
pub async fn ensure_git_snapshot(
    base_tree: &Path,
    mirror_path: &Path,
    sha: &str,
) -> GitResult<String> {
    let snapshot = refresh_git_snapshot(base_tree, mirror_path, sha).await?;
    Ok(snapshot.digest)
}

/// Does the work of [`ensure_git_snapshot`] and also reports whether it reused the snapshot.
pub async fn refresh_git_snapshot(
    base_tree: &Path,
    mirror_path: &Path,
    sha: &str,
) -> GitResult<GitSnapshot> {
    let sha = validate_commit_sha(sha)?;
    let target = git_snapshot_path(base_tree)?;
    tokio::time::timeout(
        SNAPSHOT_TIMEOUT,
        refresh_snapshot(&target, mirror_path, &sha),
    )
    .await
    .map_err(|_| {
        let expired = io::Error::new(ErrorKind::TimedOut, "Git snapshot build timed out");
        GitError::io_path(&target, expired)
    })?
}

/// Clones `snapshot` to the new, caller-owned `destination` directly inside `workspace`, which
/// must be on the same device. The caller compares the [`git_snapshot_digest`] of the clone with
/// the one [`ensure_git_snapshot`] returned, and removes a partial `destination`.
pub fn clone_git_snapshot(
    snapshot: &Path,
    workspace: &OwnedFd,
    destination: &Path,
    options: &ProvisionOptions,
) -> GitResult<()> {
    let source = open_pinned_dir(snapshot)?;
    let device = |fd: &OwnedFd, path: &Path| {
        fstat(fd)
            .map(|st| st.st_dev)
            .map_err(|err| io_errno(path, err))
    };
    if device(&source, snapshot)? != device(workspace, destination)? {
        return Err(io_errno(snapshot, Errno::EXDEV));
    }
    let _in_use = Flock::lock(source, FlockArg::LockSharedNonblock)
        .map_err(|(_, err)| io_errno(snapshot, err))?;
    provision_workspace(snapshot, destination, options)?;
    Ok(())
}

/// Returns the SHA-256 digest of the snapshot in the pinned Git directory `dir`.
///
/// Fails on any entry outside the exact layout that [`ensure_git_snapshot`] creates, so links,
/// loose refs and Git control files are refused. Pack files count by name and size only. `path`
/// is used only in errors.
pub fn git_snapshot_digest(dir: &OwnedFd, path: &Path) -> GitResult<String> {
    refuse_unlisted(dir, path, &[c"objects", c"refs"], &SNAPSHOT_FILES)?;
    let mut digest = Sha256::new();
    for name in SNAPSHOT_FILES {
        let contents = read_snapshot_file(dir, path, name)?;
        digest.update(name.to_bytes_with_nul());
        digest.update((contents.len() as u64).to_le_bytes());
        digest.update(contents);
    }
    refuse_loose_refs(
        &openat_dir_nofollow(dir, c"refs", path)?,
        &path.join("refs"),
    )?;

    let objects_path = path.join("objects");
    let objects = openat_dir_nofollow(dir, c"objects", &objects_path)?;
    refuse_unlisted(&objects, &objects_path, &[c"info", c"pack"], &[])?;
    let info_path = objects_path.join("info");
    let info = openat_dir_nofollow(&objects, c"info", &info_path)?;
    refuse_unlisted(&info, &info_path, &[], &[])?;

    let pack_path = objects_path.join("pack");
    let pack = openat_dir_nofollow(&objects, c"pack", &pack_path)?;
    let mut names = read_dir_names_at(&pack, &pack_path)?;
    names.sort_unstable();
    for name in &names {
        if !is_paired_pack_file(name, &names) {
            return Err(invalid_snapshot(
                &child_path(&pack_path, name),
                "unexpected entry",
            ));
        }
        let (_, st) = open_single_link_file(&pack, name)
            .map_err(|err| io_errno(&child_path(&pack_path, name), err))?;
        digest.update(name.to_bytes_with_nul());
        digest.update(st.st_size.to_le_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn is_paired_pack_file(name: &CStr, sorted_names: &[CString]) -> bool {
    let Some((stem, "pack" | "idx" | "rev")) =
        name.to_str().ok().and_then(|name| name.split_once('.'))
    else {
        return false;
    };
    let listed = |extension: &str| {
        let sibling = format!("{stem}.{extension}");
        sorted_names
            .binary_search_by(|name| name.as_bytes().cmp(sibling.as_bytes()))
            .is_ok()
    };
    stem.strip_prefix("pack-")
        .is_some_and(|id| validate_commit_sha(id).is_ok_and(|valid| valid == id))
        && listed("pack")
        && listed("idx")
}

/// Removes `name`, unless a reader still holds it or another caller is removing it. Returns whether
/// it is gone; a later sweep takes what is left.
fn reap(dir: &OwnedFd, path: &Path, name: &CStr) -> GitResult<bool> {
    let _unused = match open_child_dir(dir, OsStr::from_bytes(name.to_bytes())) {
        Ok(child) => match Flock::lock(child, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => Some(lock),
            Err((_, Errno::EWOULDBLOCK)) => return Ok(false),
            Err((_, err)) => return Err(io_errno(&child_path(path, name), err)),
        },
        Err(_) => None,
    };
    remove_entry_cstr_in_dir_fd(dir, path, name)?;
    Ok(true)
}

struct SnapshotRepo {
    dir: Flock<OwnedFd>,
    path: PathBuf,
}

impl SnapshotRepo {
    async fn lock(path: PathBuf) -> GitResult<Self> {
        let dir = open_pinned_dir(&path)?;
        tokio::task::spawn_blocking(move || match Flock::lock(dir, FlockArg::LockExclusive) {
            Ok(dir) => Ok(Self { dir, path }),
            Err((_, err)) => Err(io_errno(&path, err)),
        })
        .await
        .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    /// Removes what an interrupted build left: staging entries and records without a snapshot.
    /// Leaves what maintenance retired, because launches wait for this. Other names, and a directory
    /// in place of a record, are not this code's to delete.
    fn sweep(&self) -> GitResult<()> {
        let found = Leftovers::find(&self.dir, &self.path)?;
        for sha in &found.records {
            self.unlink_record(sha)?;
        }
        for name in &found.staging {
            reap(&self.dir, &self.path, &self.child_name(name)?)?;
        }
        Ok(())
    }

    /// Does the work of [`Self::sweep`] for maintenance: also deletes what was retired, leaves links
    /// and other entries of an unexpected type, and goes on after a failure.
    fn sweep_unlocked(self) -> GitResult<()> {
        let found = Leftovers::find(&self.dir, &self.path)?;
        let mut failure = None;
        for sha in &found.records {
            let record = self.entry_type(&format!("{sha}{RECORD_SUFFIX}"));
            if keep_first(&mut failure, record) == Some(Some(libc::S_IFREG)) {
                keep_first(&mut failure, self.unlink_record(sha));
            }
        }
        let mut names = Vec::new();
        for name in found.staging.iter().chain(&found.retired) {
            let kind = keep_first(&mut failure, self.entry_type(name)).flatten();
            if matches!(kind, Some(libc::S_IFDIR | libc::S_IFREG)) {
                names.push(self.child_name(name)?);
            }
        }
        keep_first(&mut failure, self.unlock_and_delete(&names));
        failure.map_or(Ok(()), Err)
    }

    /// Unlocks the repository first, so that a large tree does not hold up a snapshot build.
    fn unlock_and_delete(self, names: &[CString]) -> GitResult<()> {
        let Self { dir, path } = self;
        let unlocked = dir.unlock().map_err(|(_, err)| io_errno(&path, err))?;
        let mut failure = None;
        for name in names {
            if keep_first(&mut failure, reap(&unlocked, &path, name)) == Some(false) {
                let entry = child_path(&path, name);
                warn!(entry = %entry.display(), "still in use; the next prune deletes it");
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn child_name(&self, name: &str) -> GitResult<CString> {
        os_str_to_cstring(OsStr::new(name), &self.path.join(name))
    }

    /// Returns the `S_IFMT` type of the entry `name`, without following a link.
    fn entry_type(&self, name: &str) -> GitResult<Option<libc::mode_t>> {
        let path = self.path.join(name);
        let name = self.child_name(name)?;
        match child_stat_nofollow(&*self.dir, &name) {
            Ok(st) => Ok(Some(st.st_mode & libc::S_IFMT)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(io_errno(&path, err)),
        }
    }

    fn record_is_directory(&self, sha: &str) -> GitResult<bool> {
        let record = self.entry_type(&format!("{sha}{RECORD_SUFFIX}"))?;
        Ok(record == Some(libc::S_IFDIR))
    }

    fn unlink_record(&self, sha: &str) -> GitResult<()> {
        if self.record_is_directory(sha)? {
            return Ok(());
        }
        let record = record_name(sha, &self.path)?;
        let record = OsStr::from_bytes(record.as_bytes());
        unlink_entry_in_dir_fd(&*self.dir, &self.path, record)
    }

    fn write_record(&self, sha: &str, digest: &str) -> GitResult<()> {
        let (staging, staging_cstr) = unique_name(&self.path, SNAPSHOT_STAGING_PREFIX)?;
        let record = record_name(sha, &self.path)?;
        fs::write(&staging, digest).map_err(|err| GitError::io_path(&staging, err))?;
        renameat(
            &*self.dir,
            staging_cstr.as_c_str(),
            &*self.dir,
            record.as_c_str(),
        )
        .map_err(|err| io_errno(&child_path(&self.path, &record), err))
    }

    /// Pins the snapshot at `sha` and returns its digest, if it is still what was built for `sha`.
    fn open_unchanged(&self, sha: &str) -> GitResult<(OwnedFd, String)> {
        let snapshot = self.snapshot_path(sha);
        let dir = open_pinned_dir(&snapshot)?;
        let digest = git_snapshot_digest(&dir, &snapshot)?;
        let record = record_name(sha, &self.path)?;
        if read_snapshot_file(&self.dir, &self.path, &record)? != digest.as_bytes() {
            return Err(invalid_snapshot(&snapshot, "changed since it was built"));
        }
        check_head(&dir, &snapshot, sha)?;
        Ok((dir, digest))
    }

    fn snapshot_path(&self, sha: &str) -> PathBuf {
        self.path.join(format!("{sha}{SNAPSHOT_SUFFIX}"))
    }

    /// Removes the snapshot at `sha` and its record, or any file or link in their place.
    fn retire(&self, sha: &str) -> GitResult<()> {
        self.unlink_record(sha)?;
        let snapshot = format!("{sha}{SNAPSHOT_SUFFIX}");
        if let Some(retired) = self.move_aside(&snapshot, SNAPSHOT_STAGING_PREFIX)? {
            reap(&self.dir, &self.path, &retired)?;
        }
        Ok(())
    }

    /// Removes what [`BaseTreeManager::remove_base_tree`] documents.
    fn remove_stale(self, stale: &Stale) -> GitResult<bool> {
        let sha = stale.sha();
        let has_tree = self.entry_type(sha)? == Some(libc::S_IFDIR);
        if has_tree && matches!(stale, Stale::OrphanSnapshot(_)) {
            return Ok(false);
        }
        let mut retired = Vec::new();
        if has_tree {
            retired.extend(self.move_aside(sha, RETIRED_PREFIX)?);
        }
        if self.entry_type(&format!("{sha}{RECORD_SUFFIX}"))? == Some(libc::S_IFREG) {
            self.unlink_record(sha)?;
        }
        let snapshot = format!("{sha}{SNAPSHOT_SUFFIX}");
        if self.entry_type(&snapshot)? == Some(libc::S_IFDIR) {
            retired.extend(self.move_aside(&snapshot, RETIRED_PREFIX)?);
        }
        self.unlock_and_delete(&retired)?;
        Ok(!retired.is_empty())
    }

    /// Renames the entry `name`, if it exists, to the returned name for [`reap`], so that neither
    /// a lane nor a restart after a crash finds a partly removed one. A failed rename leaves the
    /// mode of the entry as it was.
    fn move_aside(&self, name: &str, prefix: &str) -> GitResult<Option<CString>> {
        let path = self.path.join(name);
        let name = self.child_name(name)?;
        let (_, retired) = unique_name(&self.path, prefix)?;
        match rename_entry_at(&self.dir, &name, &self.dir, &retired) {
            Ok(()) => Ok(Some(retired)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(io_errno(&path, err)),
        }
    }

    /// Returns the commit of each snapshot, newest snapshot first.
    fn newest_first(&self) -> GitResult<Vec<String>> {
        newest_dirs_first(&self.dir, &self.path, SNAPSHOT_SUFFIX)
    }

    fn find_seed(&self) -> GitResult<Option<PackSeed>> {
        for sha in self.newest_first()? {
            if let Ok((dir, _)) = self.open_unchanged(&sha)
                && let Ok(seed) = PackSeed::open(&dir, &self.snapshot_path(&sha), &sha)
                && seed.pack_count <= MAX_SEED_PACKS
            {
                return Ok(Some(seed));
            }
        }
        Ok(None)
    }

    async fn build(
        &self,
        seed: Option<&PackSeed>,
        mirror: &str,
        (sha, heads): (&str, &[u8]),
    ) -> GitResult<(StagingGuard, PathBuf, String)> {
        let (staging, staging_cstr) = unique_name(&self.path, SNAPSHOT_STAGING_PREFIX)?;
        let parent_fd = self
            .dir
            .try_clone()
            .map_err(|err| GitError::io_path(&self.path, err))?;
        let guard = StagingGuard {
            parent_fd,
            parent_path: self.path.clone(),
            staging_cstr,
            armed: true,
        };
        fs::create_dir(&staging).map_err(|err| GitError::io_path(&staging, err))?;
        snapshot_git(&staging, &["init", "--quiet", "--bare", "--template="]).await?;
        let config = snapshot_config(&open_pinned_dir(&staging)?, &staging)?;
        let config_path = staging.join("config");
        fs::write(&config_path, config).map_err(|err| GitError::io_path(&config_path, err))?;
        if let Some(seed) = seed {
            let packs = staging.join(PACK_DIR);
            fs::remove_dir(&packs).map_err(|err| GitError::io_path(&packs, err))?;
            provision_workspace(&seed.packs, &packs, &ProvisionOptions::new(&self.path))?;
        }
        let mut fetch = vec![
            "-c",
            "protocol.file.allow=always",
            "-c",
            "fetch.unpackLimit=1",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "core.logAllRefUpdates=false",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
        ];
        let mut heads_fetch = fetch.clone();
        heads_fetch.extend(seed.iter().flat_map(|seed| &seed.tips).map(String::as_str));
        heads_fetch.extend(["--", mirror, "+refs/heads/*:refs/remotes/origin/*"]);
        snapshot_git(&staging, &heads_fetch).await?;
        let commit = format!("{sha}^{{commit}}");
        let probe = run_git_async(&staging, &["cat-file", "-e", &commit]).await?;
        if !probe.status.success() {
            fetch.extend(["--", mirror, sha]);
            snapshot_git(&staging, &fetch).await?;
        }
        let detach = [
            "-c",
            "core.logAllRefUpdates=false",
            "update-ref",
            "--no-deref",
            "HEAD",
            sha,
        ];
        snapshot_git(&staging, &detach).await?;
        snapshot_git(&staging, &["read-tree", sha]).await?;
        snapshot_git(&staging, &["pack-refs", "--all"]).await?;
        let digest = check_current(&staging, sha, heads).await?;
        make_tree_children_readonly(&staging)?;
        Ok((guard, staging, digest))
    }
}

async fn refresh_snapshot(target: &Path, mirror_path: &Path, sha: &str) -> GitResult<GitSnapshot> {
    let invalid = || GitError::InvalidBaseTree {
        path: target.to_path_buf(),
    };
    let (parent, name) = target
        .parent()
        .zip(target.file_name())
        .ok_or_else(invalid)?;
    let name = os_str_to_cstring(name, target)?;
    let mirror = mirror_path
        .to_str()
        .filter(|path| path.starts_with('/'))
        .ok_or_else(invalid)?;

    let repo = SnapshotRepo::lock(parent.to_path_buf()).await?;
    if target != repo.snapshot_path(sha) {
        return Err(invalid());
    }
    repo.sweep()?;
    let heads = [
        "for-each-ref",
        "--format=%(objectname) refs/remotes/origin/%(refname:lstrip=2)",
        "refs/heads",
    ];
    let heads = snapshot_git(mirror_path, &heads).await?;
    if let Ok((dir, digest)) = repo.open_unchanged(sha)
        && check_packed_refs(&dir, target, &heads).is_ok()
    {
        return Ok(GitSnapshot {
            digest,
            cache_hit: true,
        });
    }
    if repo.record_is_directory(sha)? {
        return Err(invalid_snapshot(target, "its digest record is a directory"));
    }

    let seeded = match repo.find_seed()? {
        Some(seed) => repo.build(Some(&seed), mirror, (sha, &heads)).await.ok(),
        None => None,
    };
    let (guard, staging, digest) = match seeded {
        Some(built) => built,
        None => repo.build(None, mirror, (sha, &heads)).await?,
    };
    repo.retire(sha)?;
    repo.write_record(sha, &digest)?;
    guard.publish(&staging, target, &name, None)?;

    let others = repo
        .newest_first()?
        .into_iter()
        .filter(|other| other != sha);
    for old in others.skip(RETAINED_SNAPSHOTS - 1) {
        repo.retire(&old)?;
    }
    Ok(GitSnapshot {
        digest,
        cache_hit: false,
    })
}

/// The packs of an unchanged snapshot, and the commits that a fetch need not transfer again.
struct PackSeed {
    packs: PathBuf,
    pack_count: usize,
    tips: Vec<String>,
}

impl PackSeed {
    fn open(dir: &OwnedFd, snapshot: &Path, sha: &str) -> GitResult<Self> {
        let packs = snapshot.join(PACK_DIR);
        let objects = openat_dir_nofollow(dir, c"objects", snapshot)?;
        let names = read_dir_names_at(openat_dir_nofollow(&objects, c"pack", &packs)?, &packs)?;
        let refs = read_snapshot_file(dir, snapshot, c"packed-refs")?;
        let refs = String::from_utf8_lossy(&refs);
        let branches = refs
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, name)| name.starts_with("refs/remotes/origin/"))
            .map(|(oid, _)| oid);
        Ok(Self {
            packs,
            pack_count: names
                .iter()
                .filter(|name| name.as_bytes().ends_with(b".pack"))
                .count(),
            tips: std::iter::once(sha)
                .chain(branches)
                .take(MAX_SEED_TIPS)
                .map(|oid| format!("--negotiation-tip={oid}"))
                .collect(),
        })
    }
}

fn canonical_sha<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    name.strip_suffix(suffix)
        .filter(|sha| validate_commit_sha(sha).is_ok_and(|valid| valid == *sha))
}

fn is_unique_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id))
}

fn record_name(sha: &str, parent: &Path) -> GitResult<CString> {
    os_str_to_cstring(OsStr::new(&format!("{sha}{RECORD_SUFFIX}")), parent)
}

fn unique_name(parent: &Path, prefix: &str) -> GitResult<(PathBuf, CString)> {
    let name = format!("{prefix}{}", Uuid::new_v4());
    let path = parent.join(&name);
    let name = os_str_to_cstring(OsStr::new(&name), &path)?;
    Ok((path, name))
}

async fn check_refs(snapshot: &Path, heads: &[u8]) -> GitResult<()> {
    let refs = ["for-each-ref", "--format=%(objectname) %(refname)"];
    if snapshot_git(snapshot, &refs).await? != heads {
        return Err(invalid_snapshot(snapshot, "refs differ from the mirror"));
    }
    Ok(())
}

fn parse_packed_ref_line(line: &str) -> Option<(&str, &str)> {
    let (oid, name) = line.split_once(' ')?;
    let valid_oid = validate_commit_sha(oid).ok().as_deref() == Some(oid);
    let valid_name = name.starts_with("refs/remotes/origin/")
        && !name.bytes().any(|byte| byte.is_ascii_whitespace());
    (valid_oid && valid_name).then_some((oid, name))
}

fn check_packed_refs(dir: &OwnedFd, path: &Path, heads: &[u8]) -> GitResult<()> {
    let raw = read_snapshot_file(dir, path, c"packed-refs")?;
    if raw.contains(&b'\r') || (!raw.is_empty() && !raw.ends_with(b"\n")) {
        return Err(invalid_snapshot(path, "malformed packed-refs line endings"));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| invalid_snapshot(path, "packed-refs is not UTF-8"))?;
    let mut actual = Vec::with_capacity(heads.len());
    for (index, line) in text.lines().enumerate() {
        if index == 0 && line.starts_with("# pack-refs with:") {
            continue;
        }
        let Some((oid, name)) = parse_packed_ref_line(line) else {
            return Err(invalid_snapshot(path, "unexpected packed-refs entry"));
        };
        actual.extend_from_slice(oid.as_bytes());
        actual.push(b' ');
        actual.extend_from_slice(name.as_bytes());
        actual.push(b'\n');
    }
    if actual.as_slice() != heads {
        return Err(invalid_snapshot(path, "refs differ from the mirror"));
    }
    Ok(())
}

fn check_head(dir: &OwnedFd, path: &Path, sha: &str) -> GitResult<()> {
    if read_snapshot_file(dir, path, c"HEAD")? != format!("{sha}\n").as_bytes() {
        return Err(invalid_snapshot(path, "HEAD is not at the base commit"));
    }
    Ok(())
}

/// Checks a finished build before it is sealed, and returns its digest.
async fn check_current(staging: &Path, sha: &str, heads: &[u8]) -> GitResult<String> {
    let dir = open_pinned_dir(staging)?;
    let digest = git_snapshot_digest(&dir, staging)?;
    let expected_config = snapshot_config(&dir, staging)?;
    if read_snapshot_file(&dir, staging, c"config")? != expected_config.as_bytes() {
        return Err(invalid_snapshot(staging, "unexpected config"));
    }
    check_head(&dir, staging, sha)?;
    let index = ["diff-index", "--cached", "--quiet", "HEAD", "--"];
    tokio::try_join!(check_refs(staging, heads), snapshot_git(staging, &index))?;
    Ok(digest)
}

async fn snapshot_git(git_dir: &Path, args: &[&str]) -> GitResult<Vec<u8>> {
    let out = run_git_async(git_dir, args).await?;
    ensure_success(&out, args)?;
    Ok(out.stdout)
}

fn invalid_snapshot(path: &Path, reason: &str) -> GitError {
    let reason = format!("invalid Git snapshot: {reason}");
    GitError::io_path(path, io::Error::new(ErrorKind::InvalidData, reason))
}

/// The config that `git init` writes on this volume. `dir` must hold `HEAD`.
fn snapshot_config(dir: &OwnedFd, path: &Path) -> GitResult<String> {
    let mut config =
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n".to_owned();
    match child_stat_nofollow(dir, c"head") {
        Ok(_) => config.push_str("\tignorecase = true\n"),
        Err(Errno::ENOENT) => {}
        Err(err) => return Err(io_errno(path, err)),
    }
    if cfg!(target_os = "macos") {
        config.push_str("\tprecomposeunicode = true\n");
    }
    Ok(config)
}

fn child_path(path: &Path, name: &CStr) -> PathBuf {
    path.join(OsStr::from_bytes(name.to_bytes()))
}

fn read_snapshot_file(dir: &OwnedFd, path: &Path, name: &CStr) -> GitResult<Vec<u8>> {
    let path = child_path(path, name);
    let (file, _) = open_single_link_file(dir, name).map_err(|err| io_errno(&path, err))?;
    let mut contents = Vec::new();
    fs::File::from(file)
        .read_to_end(&mut contents)
        .map_err(|err| GitError::io_path(&path, err))?;
    Ok(contents)
}

fn refuse_unlisted(dir: &OwnedFd, path: &Path, dirs: &[&CStr], files: &[&CStr]) -> GitResult<()> {
    for name in read_dir_names_at(dir, path)? {
        if !dirs.iter().chain(files).any(|listed| **listed == *name) {
            return Err(invalid_snapshot(
                &child_path(path, &name),
                "unexpected entry",
            ));
        }
    }
    Ok(())
}

fn refuse_loose_refs(dir: &OwnedFd, path: &Path) -> GitResult<()> {
    for name in read_dir_names_at(dir, path)? {
        let child = child_path(path, &name);
        refuse_loose_refs(&openat_dir_nofollow(dir, &name, &child)?, &child)?;
    }
    Ok(())
}

struct StagingGuard {
    parent_fd: OwnedFd,
    parent_path: PathBuf,
    staging_cstr: CString,
    armed: bool,
}

impl StagingGuard {
    /// Returns whether `target` already existed and was kept instead of this build.
    fn publish(
        mut self,
        staging: &Path,
        target: &Path,
        target_name: &CStr,
        before_rename: Option<StagingHook>,
    ) -> GitResult<bool> {
        if check_existing_target(target)?.is_some() {
            return Ok(true);
        }

        let staging_fd = openat_dir_nofollow(&self.parent_fd, &self.staging_cstr, staging)?;
        if let Some(hook) = before_rename {
            hook(staging);
        }

        // macOS 15 APFS can reject renaming a read-only source directory with EACCES.
        if let Err(error) = nix::fcntl::renameat(
            &self.parent_fd,
            self.staging_cstr.as_c_str(),
            &self.parent_fd,
            target_name,
        ) {
            let existing = check_existing_target(target)?;
            return existing
                .map(|_| true)
                .ok_or_else(|| io_errno(target, error));
        }

        let seal = fchmod(&staging_fd, Mode::from_bits_truncate(0o555));
        self.armed = false;
        if let Err(error) = seal {
            let _ = remove_entry_cstr_in_dir_fd(&self.parent_fd, &self.parent_path, target_name);
            return Err(io_errno(target, error));
        }
        Ok(false)
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ =
                remove_entry_cstr_in_dir_fd(&self.parent_fd, &self.parent_path, &self.staging_cstr);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeEntryKind {
    RegularFile,
    ExecutableFile,
    Symlink,
}

#[derive(Debug, Clone)]
struct TreeEntry {
    kind: TreeEntryKind,
    oid: String,
    components: Vec<Vec<u8>>,
}

fn check_existing_target(target: &Path) -> GitResult<Option<PathBuf>> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(GitError::SymlinkNotAllowed {
                    path: target.to_path_buf(),
                });
            }
            if !meta.is_dir() {
                return Err(GitError::InvalidBaseTree {
                    path: target.to_path_buf(),
                });
            }
            Ok(Some(target.to_path_buf()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(GitError::io_path(target, source)),
    }
}

async fn list_tree_entries(
    mirror: &MirrorRead,
    sha_lower: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<Vec<TreeEntry>> {
    let args = ["ls-tree", "-r", "-z", sha_lower];
    let out = run_git_cancellable(mirror.command(&args), cancel_rx).await?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if is_missing_object_stderr(&stderr) {
            return Err(GitError::ObjectNotFound {
                object: sha_lower.to_string(),
            });
        }
        return Err(git_command_error(&args, &out));
    }

    parse_ls_tree_z(&out.stdout)
}

fn unexpected_out(command: &'static str, detail: impl Into<String>) -> GitError {
    GitError::UnexpectedGitOutput {
        command,
        detail: detail.into(),
    }
}

fn cancelled_err() -> GitError {
    GitError::TaskJoin("base tree build cancelled".to_string())
}

fn parse_ls_tree_z(stdout: &[u8]) -> GitResult<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    for record in stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            return Err(unexpected_out("ls-tree", "record missing tab separator"));
        };
        let meta_str = std::str::from_utf8(&record[..tab_pos])
            .map_err(|_| unexpected_out("ls-tree", "non-UTF-8 ls-tree metadata"))?;
        let mut fields = meta_str.split(' ');
        let mode = fields.next().unwrap_or("");
        let obj_type = fields.next().unwrap_or("");
        let oid_raw = fields.next().unwrap_or("");
        if fields.next().is_some() {
            return Err(unexpected_out(
                "ls-tree",
                format!("unexpected ls-tree metadata format: {meta_str:?}"),
            ));
        }
        let kind = match (mode, obj_type) {
            ("100644", "blob") => TreeEntryKind::RegularFile,
            ("100755", "blob") => TreeEntryKind::ExecutableFile,
            ("120000", "blob") => TreeEntryKind::Symlink,
            ("160000", "commit") => continue,
            _ => {
                return Err(unexpected_out(
                    "ls-tree",
                    format!("unsupported tree entry mode/type: {mode} {obj_type}"),
                ));
            }
        };
        let oid = validate_commit_sha(oid_raw)
            .map_err(|_| unexpected_out("ls-tree", format!("invalid blob OID {oid_raw:?}")))?;
        entries.push(TreeEntry {
            kind,
            oid,
            components: validate_tree_path_components(&record[tab_pos + 1..])?,
        });
    }
    Ok(entries)
}

fn validate_tree_path_components(path_bytes: &[u8]) -> GitResult<Vec<Vec<u8>>> {
    if path_bytes.is_empty() || path_bytes[0] == b'/' {
        return Err(unexpected_out(
            "ls-tree",
            "empty or absolute path in tree object",
        ));
    }
    let mut components = Vec::new();
    for seg in path_bytes.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." || seg == b".." || seg.contains(&0) {
            return Err(unexpected_out(
                "ls-tree",
                format!(
                    "disallowed path component in tree object: {:?}",
                    String::from_utf8_lossy(path_bytes)
                ),
            ));
        }
        if seg.eq_ignore_ascii_case(b".git") {
            return Err(unexpected_out(
                "ls-tree",
                "refusing to materialize .git entry from tree object",
            ));
        }
        components.push(seg.to_vec());
    }
    Ok(components)
}

async fn build_staging_tree(
    mirror: &MirrorRead,
    entries: Vec<TreeEntry>,
    staging_guard: StagingGuard,
    on_staging_created: Option<StagingHook>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<StagingGuard> {
    let (stdout, child_stdout) = io::pipe()?;
    let mut cmd = mirror.command(&["cat-file", "--batch"]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::from(child_stdout))
        .stderr(Stdio::piped());
    let mut git = GitChild::spawn(cmd)?;
    let stdin = git
        .child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing cat-file stdin"))?;
    let stderr = git
        .child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing cat-file stderr"))?;

    let entries = Arc::new(entries);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let blocking_entries = Arc::clone(&entries);
    let blocking_cancel = Arc::clone(&cancel_flag);
    let mut build_handle = Some(tokio::task::spawn_blocking(move || {
        let guard = staging_guard;
        let staging = guard
            .parent_path
            .join(OsStr::from_bytes(guard.staging_cstr.to_bytes()));
        if let Some(hook) = on_staging_created {
            hook(&staging);
        }
        let mut reader = BufReader::new(stdout);
        materialize_raw_objects(&staging, &blocking_entries, &mut reader, &blocking_cancel)?;
        drop(reader);
        if blocking_cancel.load(Ordering::SeqCst) {
            return Err(cancelled_err());
        }
        make_tree_children_readonly(&staging)?;
        Ok(guard)
    }));

    let write_oids = write_cat_file_oids(stdin, entries);
    let read_stderr = read_cat_file_stderr(stderr);
    let finish = async {
        let build = async {
            let handle = build_handle.as_mut().ok_or_else(cancelled_err)?;
            let result = handle.await;
            build_handle.take();
            result.map_err(|err| GitError::TaskJoin(err.to_string()))?
        };
        let pipes = async { Ok::<_, GitError>(tokio::try_join!(write_oids, read_stderr)?) };
        let (guard, ((), stderr)) = tokio::try_join!(build, pipes)?;
        let status = git.child.wait().await?;
        if !status.success() {
            return Err(git_command_error(
                &["cat-file", "--batch"],
                &Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                },
            ));
        }
        Ok(guard)
    };
    let result = tokio::select! {
        biased;
        _ = cancel_rx => Err(cancelled_err()),
        result = finish => result,
    };
    if result.is_err() {
        cancel_flag.store(true, Ordering::SeqCst);
        let _ = git.kill_and_reap().await;
        if let Some(build_handle) = build_handle {
            let _ = build_handle.await;
        }
    }
    result
}

async fn write_cat_file_oids(
    stdin: tokio::process::ChildStdin,
    entries: Arc<Vec<TreeEntry>>,
) -> io::Result<()> {
    let mut stdin = tokio::io::BufWriter::new(stdin);
    for entry in entries.iter() {
        stdin.write_all(entry.oid.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
    }
    stdin.flush().await
}

async fn read_cat_file_stderr(mut stderr: tokio::process::ChildStderr) -> io::Result<Vec<u8>> {
    const MAX_STDERR_BYTES: u64 = 1024 * 1024;
    let mut buf = Vec::new();
    (&mut stderr)
        .take(MAX_STDERR_BYTES)
        .read_to_end(&mut buf)
        .await?;
    tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
    Ok(buf)
}

fn parse_blob_size(header: &str) -> GitResult<u64> {
    let header_trimmed = header.trim_end_matches(['\r', '\n']);
    let parts: Vec<&str> = header_trimmed.split(' ').collect();
    if parts.len() != 3 || parts[1] != "blob" {
        return Err(unexpected_out(
            "cat-file --batch",
            format!("unexpected batch header {header_trimmed:?}"),
        ));
    }
    parts[2].parse().map_err(|_| {
        unexpected_out(
            "cat-file --batch",
            format!("invalid blob size in header {header_trimmed:?}"),
        )
    })
}

fn materialize_raw_objects<R: BufRead>(
    staging: &Path,
    entries: &[TreeEntry],
    reader: &mut R,
    cancel_flag: &AtomicBool,
) -> GitResult<()> {
    let mut header = String::new();
    for entry in entries {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(cancelled_err());
        }
        header.clear();
        if reader.read_line(&mut header).map_err(GitError::Io)? == 0 {
            return Err(unexpected_out(
                "cat-file --batch",
                format!("unexpected EOF waiting for blob {}", entry.oid),
            ));
        }
        let size = parse_blob_size(&header)?;

        let dst_path = ensure_staging_parent_dirs(staging, &entry.components)?;
        match entry.kind {
            TreeEntryKind::RegularFile | TreeEntryKind::ExecutableFile => {
                let mode = if entry.kind == TreeEntryKind::ExecutableFile {
                    0o755
                } else {
                    0o644
                };
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&dst_path)
                    .map_err(|s| GitError::io_path(&dst_path, s))?;
                let copied = std::io::copy(&mut reader.by_ref().take(size), &mut file)
                    .map_err(|s| GitError::io_path(&dst_path, s))?;
                if copied != size {
                    return Err(unexpected_out(
                        "cat-file --batch",
                        format!(
                            "short blob read for {}: expected {size}, got {copied}",
                            entry.oid
                        ),
                    ));
                }
            }
            TreeEntryKind::Symlink => {
                if size > MAX_SYMLINK_TARGET_BYTES {
                    return Err(unexpected_out(
                        "cat-file --batch",
                        format!(
                            "symlink target {} exceeds {MAX_SYMLINK_TARGET_BYTES} bytes",
                            entry.oid
                        ),
                    ));
                }
                let mut target_bytes = Vec::with_capacity(size as usize);
                reader
                    .by_ref()
                    .take(size)
                    .read_to_end(&mut target_bytes)
                    .map_err(GitError::Io)?;
                if target_bytes.len() as u64 != size {
                    return Err(unexpected_out(
                        "cat-file --batch",
                        format!("short symlink read for {}", entry.oid),
                    ));
                }
                symlink(OsStr::from_bytes(&target_bytes), &dst_path)
                    .map_err(|s| GitError::io_path(&dst_path, s))?;
            }
        }

        let mut trailer = [0u8; 1];
        reader.read_exact(&mut trailer).map_err(GitError::Io)?;
        if trailer[0] != b'\n' {
            return Err(unexpected_out(
                "cat-file --batch",
                format!("expected LF trailer after blob {}", entry.oid),
            ));
        }
    }
    Ok(())
}

fn ensure_staging_parent_dirs(staging: &Path, components: &[Vec<u8>]) -> GitResult<PathBuf> {
    let mut cur = staging.to_path_buf();
    for dir_bytes in &components[..components.len() - 1] {
        cur.push(OsStr::from_bytes(dir_bytes));
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(GitError::SymlinkNotAllowed { path: cur });
                }
                if !meta.is_dir() {
                    return Err(GitError::io_path(
                        cur,
                        std::io::Error::new(
                            ErrorKind::NotADirectory,
                            "tree entry parent collides with non-directory",
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|source| GitError::io_path(&cur, source))?;
            }
            Err(source) => return Err(GitError::io_path(cur, source)),
        }
    }
    cur.push(OsStr::from_bytes(&components[components.len() - 1]));
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::MirrorManager;
    use crate::path_guard::make_dir_fd_writable;
    use foreman_test_support::TestGitRepo;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn base_tree_root_stays_writable_until_rename() {
        let fixture = TestGitRepo::empty();
        fixture.git(&["commit", "--allow-empty", "-m", "empty tree"]);
        let empty_sha = fixture.git(&["rev-parse", "HEAD"]);
        fixture.write_file("src/lib.rs", b"payload\n");
        fixture.write_exec_file("src/run", b"#!/bin/sh\n");
        let populated_sha = fixture.commit_all("populated tree");
        fixture.push_ref("main");

        let storage = TempDir::new().unwrap();
        let mirrors = MirrorManager::new(storage.path());
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("vulcancodehq/base-modes").unwrap();
        let mirror_path = mirrors
            .ensure_mirror(&slug, fixture.origin_url())
            .await
            .unwrap();

        let cases: [(_, &[(&str, u32)]); 2] = [
            (empty_sha, &[]),
            (
                populated_sha,
                &[("src", 0o555), ("src/lib.rs", 0o444), ("src/run", 0o555)],
            ),
        ];
        for (sha, descendants) in cases {
            let (observed, observation) = oneshot::channel();
            let published = bases
                .ensure_base_tree_with_hook(
                    MirrorRead::owned(&mirror_path, &slug).unwrap(),
                    &slug,
                    &sha,
                    StagingHooks {
                        before_rename: Some(Box::new(move |staging| {
                            assert_ne!(
                                mode(staging) & 0o200,
                                0,
                                "staging root lacks owner write permission"
                            );
                            for &(path, expected) in descendants {
                                assert_eq!(mode(&staging.join(path)), expected, "{path}");
                            }
                            observed.send(()).unwrap();
                        })),
                        ..StagingHooks::default()
                    },
                )
                .await
                .unwrap()
                .path;
            observation.await.unwrap();
            assert_eq!(mode(&published), 0o555);
            for &(path, expected) in descendants {
                assert_eq!(mode(&published.join(path)), expected, "{path}");
            }
            fs::set_permissions(&published, fs::Permissions::from_mode(0o755)).unwrap();
            let reused = bases.ensure_base_tree(&mirror_path, &slug, &sha).await;
            assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
            assert_eq!(reused.unwrap(), published);
        }
    }

    async fn poll_once<F: Future + Unpin>(future: &mut F) -> std::task::Poll<F::Output> {
        std::future::poll_fn(|cx| std::task::Poll::Ready(std::pin::Pin::new(&mut *future).poll(cx)))
            .await
    }

    fn sha(digit: char) -> String {
        digit.to_string().repeat(40)
    }

    fn plant_sealed_dir(dir: &Path, name: &str, age: u64) {
        let path = dir.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), b"payload").unwrap();
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 - age);
        fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        make_tree_children_readonly(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    #[tokio::test]
    async fn pruning_keeps_pinned_and_newest_bases_and_touches_nothing_else() {
        let slug = RepoSlug::parse("Acme/App").unwrap();
        let cases: [(&str, usize, &str, usize); 9] = [
            ("", 0, "", 7),
            ("", 1, "1", 6),
            ("", 3, "123", 4),
            ("", 4, "1235", 3),
            ("", 9, "12345", 2),
            ("4", 0, "4", 6),
            ("4", 3, "124", 4),
            ("345", 1, "345", 4),
            ("9", 3, "123", 4),
        ];
        for (pinned, max_retained, kept, removed) in cases {
            let storage = TempDir::new().unwrap();
            let bases = BaseTreeManager::new(storage.path());
            let dir = storage.path().join("bases/acme/app");
            fs::create_dir_all(&dir).unwrap();
            for (tree, age) in [('1', 1), ('2', 2), ('3', 3), ('4', 4), ('5', 4)] {
                plant_sealed_dir(&dir, &sha(tree), age);
                fs::write(dir.join(format!("{}.git.digest", sha(tree))), b"d").unwrap();
            }
            for snapshot in ['1', '2', '3', '4', '6', '7'] {
                plant_sealed_dir(&dir, &format!("{}.git", sha(snapshot)), 0);
            }
            for orphan in ['6', '8'] {
                fs::write(dir.join(format!("{}.git.digest", sha(orphan))), b"d").unwrap();
            }
            let staging = || format!(".git-staging-{}", Uuid::new_v4());
            plant_sealed_dir(&dir, &staging(), 0);
            plant_sealed_dir(&dir, &format!(".retired-{}", Uuid::new_v4()), 0);
            fs::write(dir.join(staging()), b"d").unwrap();

            let outside = TempDir::new().unwrap();
            fs::write(outside.path().join("file"), b"outside").unwrap();
            let untouched = [
                sha('a'),
                format!("{}.git", sha('b')),
                format!("{}.git", sha('5')),
                format!("{}.git.digest", sha('7')),
                staging(),
                sha('6'),
                "a".repeat(39),
                format!(".staging-{}-{}", sha('1'), Uuid::new_v4()),
                "notes".to_owned(),
            ];
            for link in &untouched[..5] {
                symlink(outside.path(), dir.join(link)).unwrap();
            }
            fs::write(dir.join(&untouched[5]), b"file").unwrap();
            for name in &untouched[6..] {
                plant_sealed_dir(&dir, name, 9);
            }

            let pins: Vec<String> = pinned.chars().map(sha).collect();
            let pins: Vec<&str> = pins.iter().map(String::as_str).collect();
            let case = format!("pinned {pinned:?}, max_retained {max_retained}");
            let pruned = bases.prune_base_trees(&slug, &pins, max_retained).await;
            assert_eq!(pruned.unwrap(), removed, "{case}");
            let mut expected = untouched.to_vec();
            for tree in kept.chars().map(sha) {
                expected.extend([format!("{tree}.git"), format!("{tree}.git.digest"), tree]);
            }
            expected.sort_unstable();
            expected.dedup();
            assert_eq!(entries(&dir), expected, "{case}");
            assert_eq!(entries(outside.path()), ["file"], "{case}");
            make_dir_fd_writable(open_pinned_dir(&dir).unwrap(), &dir).unwrap();
        }
    }

    #[tokio::test]
    async fn pruning_refuses_bad_input_and_creates_no_directories() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        assert_eq!(bases.prune_base_trees(&slug, &[], 0).await.unwrap(), 0);
        assert_eq!(bases.prune_all_repos(0).await.unwrap(), 0);
        let absent = bases.pin_existing_base_tree(&slug, &sha('1')).await;
        assert!(absent.unwrap().is_none());
        assert!(!bases.remove_base_tree(&slug, &sha('1')).await.unwrap());
        assert!(entries(storage.path()).is_empty());

        let outside = TempDir::new().unwrap();
        plant_sealed_dir(outside.path(), &sha('1'), 1);
        fs::create_dir_all(storage.path().join("bases/acme")).unwrap();
        symlink(outside.path(), storage.path().join("bases/acme/app")).unwrap();
        let linked = bases.prune_base_trees(&slug, &[], 0).await;
        assert!(matches!(linked, Err(GitError::SymlinkNotAllowed { .. })));
        let invalid = bases.prune_base_trees(&slug, &["main"], 0).await;
        assert!(matches!(invalid, Err(GitError::InvalidSha { .. })));
        assert_eq!(entries(outside.path()), [sha('1')]);
        make_dir_fd_writable(open_pinned_dir(outside.path()).unwrap(), outside.path()).unwrap();
    }

    #[tokio::test]
    async fn an_orphaned_snapshot_whose_base_is_built_during_a_prune_is_kept() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let dir = storage.path().join("bases/acme/app");
        fs::create_dir_all(&dir).unwrap();
        for orphan in ['1', '2'] {
            plant_sealed_dir(&dir, &format!("{}.git", sha(orphan)), 0);
        }
        let build = bases.build_lock(&slug, &sha('1'));
        let building = build.acquire().await;
        let mut prune = Box::pin(bases.prune_base_trees(&slug, &[], 3));
        while entries(&dir).len() == 2 {
            assert!(poll_once(&mut prune).await.is_pending());
            tokio::task::yield_now().await;
        }
        assert!(poll_once(&mut prune).await.is_pending());
        plant_sealed_dir(&dir, &sha('1'), 0);
        drop(building);
        assert_eq!(prune.await.unwrap(), 1);
        assert_eq!(entries(&dir), [sha('1'), format!("{}.git", sha('1'))]);
        assert!(bases.remove_base_tree(&slug, &sha('1')).await.unwrap());
        assert!(entries(&dir).is_empty());
    }

    #[tokio::test]
    async fn a_retired_base_is_unsealed_only_after_its_rename() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let dir = storage.path().join("bases/acme/app");
        fs::create_dir_all(&dir).unwrap();
        for tree in ['1', '2'] {
            plant_sealed_dir(&dir, &sha(tree), 0);
        }
        let repo = SnapshotRepo::lock(dir.clone()).await.unwrap();
        let retired = repo.move_aside(&sha('1'), RETIRED_PREFIX).unwrap().unwrap();
        assert_eq!(mode(&child_path(&dir, &retired)) & 0o555, 0o555);
        assert!(reap(&repo.dir, &dir, &retired).unwrap());
        drop(repo);
        assert_eq!(entries(&dir), [sha('2')]);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let refused = bases.remove_base_tree(&slug, &sha('2')).await;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if refused.is_err() {
            assert_eq!(mode(&dir.join(sha('2'))), 0o555);
            assert!(bases.remove_base_tree(&slug, &sha('2')).await.unwrap());
        }
        assert!(entries(&dir).is_empty());
    }

    struct WarningCount(Arc<AtomicUsize>);

    impl tracing::Subscriber for WarningCount {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn a_base_retired_under_a_reader_is_logged_and_deleted_only_by_maintenance() {
        let warnings = Arc::new(AtomicUsize::new(0));
        let _logging = tracing::subscriber::set_default(WarningCount(Arc::clone(&warnings)));
        let storage = TempDir::new().unwrap();
        let dir = storage.path().join("app");
        fs::create_dir(&dir).unwrap();
        plant_sealed_dir(&dir, &sha('1'), 0);
        let repo = async || SnapshotRepo::lock(dir.clone()).await.unwrap();
        let tree = open_pinned_dir(&dir.join(sha('1'))).unwrap();
        let reader = Flock::lock(tree, FlockArg::LockShared).unwrap();

        let stale = Stale::Base(sha('1'));
        assert!(repo().await.remove_stale(&stale).unwrap());
        assert_eq!(warnings.load(Ordering::SeqCst), 1);
        repo().await.sweep_unlocked().unwrap();
        assert_eq!(warnings.load(Ordering::SeqCst), 2);

        drop(reader);
        repo().await.sweep().unwrap();
        assert_eq!(entries(&dir).len(), 1, "a snapshot build deleted the base");
        repo().await.sweep_unlocked().unwrap();
        assert!(entries(&dir).is_empty());
        assert_eq!(warnings.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn removal_stays_in_the_locked_directory_when_its_path_is_replaced() {
        let storage = TempDir::new().unwrap();
        let dir = storage.path().join("app");
        let locked = storage.path().join("old");
        let names = ["", SNAPSHOT_SUFFIX, RECORD_SUFFIX].map(|suffix| sha('1') + suffix);
        let plant = || {
            fs::create_dir(&dir).unwrap();
            plant_sealed_dir(&dir, &names[0], 0);
            plant_sealed_dir(&dir, &names[1], 0);
            fs::write(dir.join(&names[2]), b"d").unwrap();
        };
        plant();
        let repo = SnapshotRepo::lock(dir.clone()).await.unwrap();
        fs::rename(&dir, &locked).unwrap();
        plant();

        let removed = repo.remove_stale(&Stale::Base(sha('1')));
        let left = (entries(&dir), entries(&locked));
        for root in [&dir, &locked] {
            make_dir_fd_writable(open_pinned_dir(root).unwrap(), root).unwrap();
        }
        assert_eq!(left, (names.to_vec(), Vec::new()));
        assert!(removed.unwrap());
    }

    #[tokio::test]
    async fn removal_finishes_what_an_interrupted_one_left_and_waits_for_a_build() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let dir = storage.path().join("bases/acme/app");
        fs::create_dir_all(&dir).unwrap();
        plant_sealed_dir(&dir, &format!("{}.git", sha('1')), 0);
        fs::write(dir.join(format!("{}.git.digest", sha('1'))), b"d").unwrap();
        assert!(bases.remove_base_tree(&slug, &sha('1')).await.unwrap());
        assert!(entries(&dir).is_empty());
        assert!(!bases.remove_base_tree(&slug, &sha('1')).await.unwrap());

        plant_sealed_dir(&dir, &sha('2'), 0);
        let build = bases.build_lock(&slug, &sha('2'));
        let building = build.acquire().await;
        let mut prune = Box::pin(bases.prune_base_trees(&slug, &[], 0));
        for _ in 0..32 {
            assert!(poll_once(&mut prune).await.is_pending());
            tokio::task::yield_now().await;
        }
        assert_eq!(entries(&dir), [sha('2')]);
        drop(building);
        assert_eq!(prune.await.unwrap(), 1);
        assert!(entries(&dir).is_empty());
    }

    #[tokio::test]
    async fn a_pinned_base_stays_until_its_last_pin_is_dropped() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let dir = storage.path().join("bases/acme/app");
        fs::create_dir_all(&dir).unwrap();
        for (tree, age) in [('1', 1), ('2', 2), ('3', 3)] {
            plant_sealed_dir(&dir, &sha(tree), age);
        }
        plant_sealed_dir(&dir, &format!("{}.git", sha('4')), 0);

        let mixed_case = RepoSlug::parse("Acme/App").unwrap();
        let first = bases.pin_base_tree(&mixed_case, &sha('3')).unwrap();
        let second = bases.pin_base_tree(&slug, &sha('3')).unwrap();
        let snapshot = bases.pin_base_tree(&slug, &sha('4')).unwrap();
        assert_eq!(bases.prune_base_trees(&slug, &[], 2).await.unwrap(), 1);
        let kept = [sha('1'), sha('3'), format!("{}.git", sha('4'))];
        assert_eq!(entries(&dir), kept);

        let clone = first.clone();
        drop((first, second, snapshot));
        assert!(!bases.remove_base_tree(&slug, &sha('3')).await.unwrap());
        assert_eq!(bases.prune_all_repos(0).await.unwrap(), 2);
        assert_eq!(entries(&dir), [sha('3')]);
        drop(clone);
        assert_eq!(bases.prune_all_repos(0).await.unwrap(), 1);
        assert!(entries(&dir).is_empty());
    }

    #[tokio::test]
    async fn a_pin_taken_during_a_prune_and_a_removal_during_a_pin_are_both_seen() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let dir = storage.path().join("bases/acme/app");
        fs::create_dir_all(&dir).unwrap();
        plant_sealed_dir(&dir, &sha('1'), 0);

        let build = bases.build_lock(&slug, &sha('1'));
        let building = build.acquire().await;
        let mut prune = Box::pin(bases.prune_base_trees(&slug, &[], 0));
        assert!(poll_once(&mut prune).await.is_pending());
        let pin = bases.pin_base_tree(&slug, &sha('1')).unwrap();
        drop(building);
        assert_eq!(prune.await.unwrap(), 0);
        assert_eq!(entries(&dir), [sha('1')]);
        drop(pin);

        let existing = bases.pin_existing_base_tree(&slug, &sha('1')).await;
        let (path, pin) = existing.unwrap().unwrap();
        assert_eq!(path.file_name().unwrap(), sha('1').as_str());
        assert_eq!(bases.prune_base_trees(&slug, &[], 0).await.unwrap(), 0);
        drop(pin);

        let removing = build.acquire().await;
        let sha = sha('1');
        let mut late = Box::pin(bases.pin_existing_base_tree(&slug, &sha));
        assert!(poll_once(&mut late).await.is_pending());
        let repo = SnapshotRepo::lock(dir.clone()).await.unwrap();
        assert!(repo.remove_stale(&Stale::Base(sha.clone())).unwrap());
        drop(removing);
        assert!(late.await.unwrap().is_none());
        assert!(entries(&dir).is_empty());
    }

    #[tokio::test]
    async fn pruning_every_repository_skips_foreign_entries_and_outlives_a_failure() {
        let storage = TempDir::new().unwrap();
        let bases = BaseTreeManager::new(storage.path());
        let root = storage.path().join("bases");
        let repos = ["acme/app", "acme/broken", "other/app", "acme/bad name"];
        for repo in repos {
            fs::create_dir_all(root.join(repo)).unwrap();
            for tree in ['1', '2'] {
                plant_sealed_dir(&root.join(repo), &sha(tree), 0);
            }
        }
        let outside = TempDir::new().unwrap();
        fs::create_dir(outside.path().join("app")).unwrap();
        plant_sealed_dir(&outside.path().join("app"), &sha('1'), 0);
        symlink(outside.path(), root.join("linked")).unwrap();
        symlink(outside.path().join("app"), root.join("acme/linked")).unwrap();
        fs::write(root.join("notes"), b"file").unwrap();
        let broken = root.join("acme/broken");
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o000)).unwrap();

        let unreadable = fs::read_dir(&broken).is_err();
        let pruned = bases.prune_all_repos(1).await;
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(pruned.is_err(), unreadable);
        let left = |repo: &str| entries(&root.join(repo)).len();
        assert_eq!(["acme/app", "other/app"].map(left), [1, 1]);
        assert_eq!(
            bases.prune_all_repos(0).await.unwrap() + usize::from(!unreadable),
            4
        );
        assert_eq!(repos.map(left), [0, 0, 0, 2]);
        assert_eq!(entries(&outside.path().join("app")), [sha('1')]);
        for dir in [&root.join("acme/bad name"), &outside.path().join("app")] {
            make_dir_fd_writable(open_pinned_dir(dir).unwrap(), dir).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_overtaken_by_another_manager_reports_that_it_reused_the_tree() {
        let fixture = TestGitRepo::empty();
        let sha = fixture.commit_file("file", b"payload\n", "init");
        fixture.push_ref("main");
        let slug = RepoSlug::parse("vulcancodehq/two-managers").unwrap();

        for before_rename in [false, true] {
            let storage = TempDir::new().unwrap();
            let mirror = MirrorManager::new(storage.path())
                .ensure_mirror(&slug, fixture.origin_url())
                .await
                .unwrap();
            let [slow, fast] = [(); 2].map(|()| BaseTreeManager::new(storage.path()));
            let (entered, building) = oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let hook: StagingHook = Box::new(move |_| {
                entered.send(()).unwrap();
                released.recv().unwrap();
            });
            let mut hooks = StagingHooks::default();
            if before_rename {
                hooks.before_rename = Some(hook);
            } else {
                hooks.on_created = Some(hook);
            }
            let read = MirrorRead::owned(&mirror, &slug).unwrap();
            let overtake = async {
                building.await.unwrap();
                let published = fast.refresh_base_tree(&mirror, &slug, &sha).await.unwrap();
                let inode = fs::metadata(&published.path).unwrap().ino();
                release.send(()).unwrap();
                (published, inode)
            };
            let (overtaken, (published, inode)) = tokio::join!(
                slow.ensure_base_tree_with_hook(read, &slug, &sha, hooks),
                overtake
            );
            let overtaken = overtaken.unwrap();
            let hits = (published.cache_hit, overtaken.cache_hit);
            assert_eq!(hits, (false, true), "before_rename: {before_rename}");
            assert_eq!(fs::metadata(&overtaken.path).unwrap().ino(), inode);
            assert!(fast.remove_base_tree(&slug, &sha).await.unwrap());
        }
    }

    #[tokio::test]
    async fn ensure_base_tree_cancelled_mid_build_cleans_staging_and_allows_retry() {
        let fixture = TestGitRepo::empty();
        fixture.write_file("hello.txt", b"clean payload\n");
        let sha = fixture.commit_all("init");
        fixture.push_ref("main");

        let storage = TempDir::new().expect("storage tempdir");
        let mirrors = MirrorManager::new(storage.path());
        let bases = Arc::new(BaseTreeManager::new(storage.path()));
        let slug = RepoSlug::parse("vulcancodehq/cancel-base").unwrap();
        let mirror_path = mirrors
            .ensure_mirror(&slug, fixture.origin_url())
            .await
            .unwrap();

        let entered_staging = Arc::new(Barrier::new(2));
        let release_hook = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_staging);
        let release_clone = Arc::clone(&release_hook);

        let bases1 = Arc::clone(&bases);
        let mirror1 = mirror_path.clone();
        let slug1 = slug.clone();
        let sha1 = sha.clone();

        let task = tokio::spawn(async move {
            let hook: StagingHook = Box::new(move |_staging_dir| {
                entered_clone.wait();
                release_clone.wait();
            });
            bases1
                .ensure_base_tree_with_hook(
                    MirrorRead::owned(&mirror1, &slug1)?,
                    &slug1,
                    &sha1,
                    StagingHooks {
                        on_created: Some(hook),
                        ..StagingHooks::default()
                    },
                )
                .await
        });

        tokio::task::spawn_blocking(move || entered_staging.wait())
            .await
            .unwrap();

        task.abort();
        let _ = task.await;
        tokio::task::spawn_blocking(move || release_hook.wait())
            .await
            .unwrap();

        let published = bases
            .ensure_base_tree(&mirror_path, &slug, &sha)
            .await
            .expect("retry succeeds cleanly");

        let repo_bases_dir = published.parent().unwrap();
        let entries: Vec<String> = fs::read_dir(repo_bases_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![sha.clone()]);
        assert_eq!(
            fs::read(published.join("hello.txt")).unwrap(),
            b"clean payload\n"
        );

        assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
    }

    #[test]
    fn packed_refs_comparison_validates_in_process_and_rejects_drift() {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let heads =
            format!("{sha_a} refs/remotes/origin/main\n{sha_b} refs/remotes/origin/topic\n");
        let header = "# pack-refs with: peeled fully-peeled sorted \n";

        for (case, content, expected_heads, should_pass) in [
            (
                "matching packed-refs with header",
                format!("{header}{heads}").into_bytes(),
                heads.as_bytes(),
                true,
            ),
            (
                "empty repo with header only",
                header.as_bytes().to_vec(),
                b"".as_slice(),
                true,
            ),
            (
                "mismatched ref oid",
                format!(
                    "{header}{sha_b} refs/remotes/origin/main\n{sha_b} refs/remotes/origin/topic\n"
                )
                .into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "extra replace ref",
                format!("{header}{heads}{sha_a} refs/replace/{sha_b}\n").into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "peeled tag line rejected",
                format!("{header}{heads}^{sha_a}\n").into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "unexpected comment line rejected",
                format!("{header}# extra comment\n{heads}").into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "unsorted refs rejected",
                format!(
                    "{header}{sha_b} refs/remotes/origin/topic\n{sha_a} refs/remotes/origin/main\n"
                )
                .into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "uppercase sha rejected",
                format!(
                    "{header}{} refs/remotes/origin/main\n{sha_b} refs/remotes/origin/topic\n",
                    "A".repeat(40)
                )
                .into_bytes(),
                heads.as_bytes(),
                false,
            ),
            (
                "non-utf8 rejected",
                vec![0xff, 0xfe, b'\n'],
                heads.as_bytes(),
                false,
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            fs::write(tmp.path().join("packed-refs"), content).unwrap();
            let dir = open_pinned_dir(tmp.path()).unwrap();
            let result = check_packed_refs(&dir, tmp.path(), expected_heads);
            assert_eq!(result.is_ok(), should_pass, "{case}: {result:?}");
        }
    }
}
