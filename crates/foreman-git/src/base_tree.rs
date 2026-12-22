//! Atomic, cancellation-safe, read-only clean base tree materialization directly
//! from raw bare-mirror Git objects (zero `checkout-index`, zero `.gitattributes`
//! filters, zero hooks).

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use nix::sys::stat::{Mode, fchmod};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, oneshot};
use uuid::Uuid;

use crate::error::{GitError, GitResult};
use crate::mirror::{
    GitChild, MirrorManager, MirrorRead, git_command_error, is_missing_object_stderr,
    run_git_cancellable,
};
use crate::path_guard::{
    ensure_symlink_free_dir, io_errno, make_tree_children_readonly, open_pinned_dir,
    openat_dir_nofollow, os_str_to_cstring, remove_entry_cstr_in_dir_fd, remove_tree_force,
};
use crate::slug::{RepoSlug, validate_commit_sha};

const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;
const BASES_DIR: &str = "bases";

type BaseTreeLockMap = HashMap<(String, String), Arc<AsyncMutex<()>>>;
type StagingHook = Box<dyn FnOnce(&Path) + Send>;

#[derive(Default)]
struct StagingHooks {
    on_created: Option<StagingHook>,
    before_rename: Option<StagingHook>,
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
    }

    async fn ensure_base_tree_with_hook(
        &self,
        mirror: MirrorRead,
        slug: &RepoSlug,
        sha: &str,
        hooks: StagingHooks,
    ) -> GitResult<PathBuf> {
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

            if let Some(existing) = check_existing_target(&target)? {
                return Ok(existing);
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

            staging_guard.publish(&staging, target, &target_cstr, hooks.before_rename)
        });

        handle
            .await
            .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    /// Removes a previously materialized read-only base tree if present.
    pub async fn remove_base_tree(&self, slug: &RepoSlug, sha: &str) -> GitResult<bool> {
        let sha_lower = validate_commit_sha(sha)?;
        let lock = self.build_lock(slug, &sha_lower);
        let root = self.root.clone();
        let canonical = slug.canonical();
        tokio::spawn(async move {
            let _guard = lock.acquire().await;
            let repo_bases_dir =
                ensure_symlink_free_dir(&root, &[BASES_DIR, canonical.owner(), canonical.name()])?;
            let target = repo_bases_dir.join(&sha_lower);

            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(GitError::SymlinkNotAllowed { path: target });
                    }
                    tokio::task::spawn_blocking(move || remove_tree_force(&target))
                        .await
                        .map_err(|err| GitError::TaskJoin(err.to_string()))??;
                    Ok(true)
                }
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
                Err(source) => Err(GitError::io_path(target, source)),
            }
        })
        .await
        .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }
}

struct StagingGuard {
    parent_fd: OwnedFd,
    parent_path: PathBuf,
    staging_cstr: CString,
    armed: bool,
}

impl StagingGuard {
    fn publish(
        mut self,
        staging: &Path,
        target: PathBuf,
        target_name: &CStr,
        before_rename: Option<StagingHook>,
    ) -> GitResult<PathBuf> {
        if let Some(existing) = check_existing_target(&target)? {
            return Ok(existing);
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
            return check_existing_target(&target)?.ok_or_else(|| io_errno(&target, error));
        }

        let seal = fchmod(&staging_fd, Mode::from_bits_truncate(0o555));
        self.armed = false;
        if let Err(error) = seal {
            let _ = remove_entry_cstr_in_dir_fd(&self.parent_fd, &self.parent_path, target_name);
            return Err(io_errno(&target, error));
        }
        Ok(target)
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
    use foreman_test_support::TestGitRepo;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Barrier;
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
                .unwrap();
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
}
