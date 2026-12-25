//! Bare git mirror manager with cancellation-safe per-repository async serialization
//! and transient `0600` HTTP authentication config handling.

mod local;
mod read;
pub(crate) use read::MirrorRead;

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions, Permissions};
use std::future::{Future, pending};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use uuid::Uuid;

const DEFAULT_GIT_CMD_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_GIT_STDOUT_CAP_BYTES: usize = 16 * 1024 * 1024;
const ARCHIVE_TAR_STDOUT_CAP_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_GIT_STDERR_CAP_BYTES: usize = 4 * 1024 * 1024;
const DIFF_TREE_STDERR_CAP_BYTES: usize = 64 * 1024;
const MIRRORS_DIR: &str = "mirrors";

use crate::ProvisionOptions;
use crate::error::{GitError, GitResult, RefValidationError};
use crate::path_guard::{
    ensure_symlink_free_dir, open_pinned_dir, open_single_link_file, remove_tree_force,
};
use crate::reap::{ReclaimedWorkspace, WorkspaceReaper, provision_workspace_cancel_safe};
use crate::slug::{
    RepoSlug, redact_url_credentials, validate_commit_sha, validate_git_ref, validate_remote_url,
    validate_repo_path,
};

/// Transient HTTP authentication material passed to Git via a private `0600`
/// temporary config file (`GIT_CONFIG_GLOBAL`) rather than process `argv` or
/// persisted `.git/config`.
#[derive(Clone, PartialEq, Eq)]
pub enum GitHttpAuth {
    /// HTTP Basic authentication (`Authorization: Basic <base64(username:password)>`).
    Basic { username: String, password: String },
}

impl GitHttpAuth {
    /// Creates HTTP Basic credentials (for example GitHub `x-access-token` + token).
    pub fn basic(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self::Basic {
            username: username.into(),
            password: password.into(),
        }
    }
}

impl fmt::Debug for GitHttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
        }
    }
}

/// A private Git configuration that is unlinked when the operation ends.
struct EphemeralGitConfig {
    path: PathBuf,
}

impl EphemeralGitConfig {
    fn for_http_auth(root: &Path, auth: &GitHttpAuth, scope_url: &str) -> GitResult<Self> {
        let header_value = format_auth_header(auth)?;
        let origin =
            extract_http_origin(scope_url).ok_or_else(|| GitError::UnexpectedGitOutput {
                command: "HTTP authentication",
                detail: "missing or invalid HTTP origin".into(),
            })?;
        let section = format!("[http \"{origin}\"]");
        let contents = format!("{section}\n\textraHeader = {header_value}\n");

        Self::write(root, ".auth", ".git-auth", &contents)
    }

    fn write(root: &Path, directory: &str, prefix: &str, contents: &str) -> GitResult<Self> {
        let directory = ensure_symlink_free_dir(root, &[directory])?;
        fs::set_permissions(&directory, Permissions::from_mode(0o700))
            .map_err(|source| GitError::io_path(&directory, source))?;
        let path = directory.join(format!("{prefix}-{}.conf", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|source| GitError::io_path(&path, source))?;
        if let Err(source) = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.flush())
        {
            let _ = fs::remove_file(&path);
            return Err(GitError::io_path(path, source));
        }

        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for EphemeralGitConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn format_auth_header(auth: &GitHttpAuth) -> GitResult<String> {
    match auth {
        GitHttpAuth::Basic { username, password } => {
            if username
                .chars()
                .any(|c| matches!(c, '\0' | '\r' | '\n' | ':'))
                || password.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
            {
                return Err(GitError::InvalidRemoteUrl {
                    input: "[REDACTED]".to_string(),
                    reason: RefValidationError::ForbiddenCharacter,
                });
            }
            let encoded = base64_encode(format!("{username}:{password}").as_bytes());
            Ok(format!("Authorization: Basic {encoded}"))
        }
    }
}

fn extract_http_origin(url: &str) -> Option<String> {
    validate_remote_url(url).ok()?;
    let sep = url.find("://")?;
    let scheme = &url[..sep];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = &url[sep + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('"') || authority.contains('\\') {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

fn base64_encode(input: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(input)
}

#[derive(Debug, Clone, Copy)]
pub struct DiffTreeOptions<'a> {
    /// Trusted Git options controlling the diff format.
    pub extra_args: &'a [&'a str],
    pub pathspecs: &'a [&'a str],
    pub max_stdout_bytes: usize,
    pub timeout: Duration,
}

/// Manages bare git mirrors under `<root>/mirrors/<owner>/<repo>.git`.
///
/// Mutating operations (`ensure_mirror`, `fetch`, `fetch_refspec`, and the fetch
/// path of `ensure_commit`) serialize per canonical repository slug via
/// `Arc<tokio::sync::Mutex<()>>` held inside a spawned task that always kills and
/// reaps any child `git` process before releasing the lock, even if the caller's
/// future is cancelled mid-flight.
#[derive(Debug)]
pub struct MirrorManager {
    root: PathBuf,
    trusted_owner_uid: Option<u32>,
    locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl MirrorManager {
    /// Creates a mirror manager rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            trusted_owner_uid: None,
            locks: StdMutex::new(HashMap::new()),
        }
    }

    /// Permits read-only access to mirrors owned by the configured founder.
    pub fn with_trusted_read_owner(mut self, uid: Option<u32>) -> Self {
        self.trusted_owner_uid = uid;
        self
    }

    /// Returns the configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns `<root>/mirrors`, the directory holding every bare mirror.
    pub fn mirrors_dir(&self) -> PathBuf {
        self.root.join(MIRRORS_DIR)
    }

    /// Returns the canonical bare mirror path `<root>/mirrors/<owner>/<repo>.git`.
    pub fn mirror_path(&self, slug: &RepoSlug) -> PathBuf {
        mirror_path_under(&self.root, slug)
    }

    fn repo_lock(&self, slug: &RepoSlug) -> Arc<AsyncMutex<()>> {
        let key = slug.canonical_key();
        let mut guard = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Executes `op` while holding the repository's `OwnedMutexGuard` inside a
    /// spawned task. If the caller drops this future, `cancel_rx` triggers so `op`
    /// kills and awaits any in-flight subprocess before dropping the mutex guard.
    async fn with_repo_lock<T, F, Fut>(&self, slug: &RepoSlug, op: F) -> GitResult<T>
    where
        T: Send + 'static,
        F: FnOnce(oneshot::Receiver<()>) -> Fut + Send + 'static,
        Fut: Future<Output = GitResult<T>> + Send,
    {
        let lock = self.repo_lock(slug);
        let (_cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _guard = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    return Err(GitError::TaskJoin("mirror operation cancelled".to_string()));
                }
                guard = lock.lock_owned() => guard,
            };
            op(cancel_rx).await
        });

        handle
            .await
            .map_err(|err| GitError::TaskJoin(err.to_string()))?
    }

    fn require_existing_mirror(&self, slug: &RepoSlug) -> GitResult<PathBuf> {
        require_existing_mirror_under(&self.root, slug)
    }

    /// Reads the stored origin URL from the managed bare mirror's local config.
    pub async fn origin_url(&self, slug: &RepoSlug) -> GitResult<String> {
        let mirror = self.require_existing_mirror(slug)?;
        let args = [
            "config",
            "--file",
            "-",
            "--no-includes",
            "--get",
            "remote.origin.url",
        ];
        let path = mirror.join("config");
        let (config, _) = open_single_link_file(open_pinned_dir(&mirror)?, c"config").map_err(
            |err| match err {
                nix::errno::Errno::ELOOP => GitError::SymlinkNotAllowed { path: path.clone() },
                _ => GitError::io_path(&path, err.into()),
            },
        )?;
        let mut cmd = build_git_cmd(&mirror, &args);
        cmd.stdin(Stdio::from(config));
        let out = run_git(cmd, pending::<()>(), DEFAULT_GIT_STDOUT_CAP_BYTES).await?;
        ensure_success(&out, &args)?;
        let url = std::str::from_utf8(&out.stdout)
            .ok()
            .and_then(|value| value.strip_suffix('\n'))
            .ok_or_else(|| GitError::UnexpectedGitOutput {
                command: "config --get remote.origin.url",
                detail: "expected a UTF-8 URL terminated by LF".into(),
            })?;
        validate_remote_url(url)?;
        Ok(url.into())
    }

    /// Provisions a disposable copy of a managed bare mirror while serializing with fetches.
    /// The returned guard reclaims the copy through the workspace reaper.
    pub async fn provision_bare_mirror(
        &self,
        slug: &RepoSlug,
        destination: PathBuf,
        options: ProvisionOptions,
        reaper: Arc<WorkspaceReaper>,
    ) -> GitResult<ReclaimedWorkspace> {
        let root = self.root.clone();
        let slug_owned = slug.clone();
        self.with_repo_lock(slug, move |_| async move {
            let mirror = require_existing_mirror_under(&root, &slug_owned)?;
            provision_workspace_cancel_safe(mirror, destination, options, reaper).await
        })
        .await
    }

    /// Ensures a bare mirror exists for `slug` pointing at `remote_url` without
    /// embedded URL credentials.
    pub async fn ensure_mirror(&self, slug: &RepoSlug, remote_url: &str) -> GitResult<PathBuf> {
        self.ensure_mirror_with_auth(slug, remote_url, None).await
    }

    /// Ensures a bare mirror exists for `slug` pointing at `remote_url`, optionally
    /// supplying transient HTTP credentials via a `0600` temporary config file.
    pub async fn ensure_mirror_with_auth(
        &self,
        slug: &RepoSlug,
        remote_url: &str,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<PathBuf> {
        validate_remote_url(remote_url)?;
        let root = self.root.clone();
        let slug_owned = slug.clone();
        let remote_owned = remote_url.to_string();
        let auth_owned = auth.cloned();

        self.with_repo_lock(slug, move |mut cancel_rx| async move {
            let canonical = slug_owned.canonical();
            let owner_dir = ensure_symlink_free_dir(&root, &[MIRRORS_DIR, canonical.owner()])?;
            let target = owner_dir.join(format!("{}.git", canonical.name()));

            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(GitError::SymlinkNotAllowed { path: target });
                    }
                    if meta.is_dir() && target.join("HEAD").is_file() {
                        update_origin_url(&target, &remote_owned, &mut cancel_rx).await?;
                        return Ok(target);
                    }
                    return Err(GitError::io_path(
                        target,
                        std::io::Error::new(
                            ErrorKind::AlreadyExists,
                            "mirror target exists but is not a valid bare repository",
                        ),
                    ));
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(source) => return Err(GitError::io_path(target, source)),
            }

            let auth_cfg = match auth_owned.as_ref() {
                Some(creds) => Some(EphemeralGitConfig::for_http_auth(
                    &root,
                    creds,
                    &remote_owned,
                )?),
                None => None,
            };

            let staging =
                owner_dir.join(format!(".{}.git.tmp-{}", canonical.name(), Uuid::new_v4()));
            let staging_str = staging.to_string_lossy().into_owned();
            let clone_args = [
                "-c",
                "protocol.file.allow=always",
                "clone",
                "--mirror",
                "--",
                &remote_owned,
                &staging_str,
            ];
            let mut cmd = build_git_cmd_no_dir(&clone_args);
            if let Some(cfg) = auth_cfg.as_ref() {
                cmd.env("GIT_CONFIG_GLOBAL", cfg.path());
            }
            let output = run_git_cancellable(cmd, &mut cancel_rx).await;
            drop(auth_cfg);

            match output {
                Ok(out) if out.status.success() => {}
                Ok(out) => {
                    remove_staging_async(staging).await;
                    return Err(authenticated_git_error(
                        &clone_args,
                        &out,
                        auth_owned.as_ref(),
                    ));
                }
                Err(err) => {
                    remove_staging_async(staging).await;
                    return Err(err);
                }
            }

            if let Err(source) = fs::rename(&staging, &target) {
                remove_staging_async(staging).await;
                return Err(GitError::io_path(target, source));
            }

            Ok(target)
        })
        .await
    }

    /// Performs an incremental `git fetch --prune origin` under the per-repo lock.
    pub async fn fetch(&self, slug: &RepoSlug) -> GitResult<()> {
        self.fetch_with_auth(slug, None).await
    }

    /// Performs an incremental `git fetch --prune origin` under the per-repo lock,
    /// optionally using transient HTTP authentication via a `0600` temporary config.
    pub async fn fetch_with_auth(
        &self,
        slug: &RepoSlug,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<()> {
        self.fetch_from_with_auth(slug, None, auth).await
    }

    /// Pin authenticated fetches to the provider-approved URL under the repository lock.
    pub async fn fetch_from_with_auth(
        &self,
        slug: &RepoSlug,
        approved_url: Option<&str>,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<()> {
        let root = self.root.clone();
        let slug_owned = slug.clone();
        let approved_url = approved_url.map(str::to_owned);
        let auth_owned = auth.cloned();
        self.with_repo_lock(slug, move |mut cancel_rx| async move {
            let mirror = require_existing_mirror_under(&root, &slug_owned)?;
            fetch_locked(
                &root,
                &mirror,
                approved_url.as_deref(),
                auth_owned.as_ref(),
                &mut cancel_rx,
            )
            .await
        })
        .await
    }

    /// Fetches a specific validated refspec under the per-repo lock.
    pub async fn fetch_refspec(&self, slug: &RepoSlug, refspec: &str) -> GitResult<()> {
        self.fetch_refspec_with_auth(slug, refspec, None).await
    }

    /// Fetches a specific validated refspec under the per-repo lock, optionally
    /// using transient HTTP authentication via a `0600` temporary config.
    pub async fn fetch_refspec_with_auth(
        &self,
        slug: &RepoSlug,
        refspec: &str,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<()> {
        validate_git_ref(refspec)?;
        let root = self.root.clone();
        let slug_owned = slug.clone();
        let refspec_owned = refspec.to_string();
        let auth_owned = auth.cloned();

        self.with_repo_lock(slug, move |mut cancel_rx| async move {
            let mirror = require_existing_mirror_under(&root, &slug_owned)?;
            let args = ["fetch", "origin", "--", &refspec_owned];
            run_authed_fetch(
                &root,
                &mirror,
                auth_owned.as_ref().map(|credentials| FetchAuth {
                    credentials,
                    approved_url: None,
                }),
                &args,
                &mut cancel_rx,
            )
            .await
        })
        .await
    }

    /// Resolves `ref_name` to a validated 40-character lowercase commit SHA.
    pub async fn resolve_ref(&self, slug: &RepoSlug, ref_name: &str) -> GitResult<String> {
        validate_git_ref(ref_name)?;
        let mirror = self.require_existing_mirror(slug)?;

        let peeled = format!("{ref_name}^{{commit}}");
        let args = ["rev-parse", "--verify", "--end-of-options", &peeled];
        let out = run_git_async(&mirror, &args).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if is_missing_object_stderr(&stderr) {
                return Err(GitError::ObjectNotFound {
                    object: ref_name.to_string(),
                });
            }
            return Err(git_command_error(&args, &out));
        }

        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        validate_commit_sha(&raw).map_err(|_| GitError::UnexpectedGitOutput {
            command: "rev-parse",
            detail: format!("expected 40-hex commit SHA, got {raw:?}"),
        })
    }

    /// Computes the merge base between two commit SHAs.
    ///
    /// Returns `Ok(None)` cleanly when the commits have unrelated histories.
    pub async fn merge_base(
        &self,
        slug: &RepoSlug,
        base_sha: &str,
        head_sha: &str,
    ) -> GitResult<Option<String>> {
        let base = validate_commit_sha(base_sha)?;
        let head = validate_commit_sha(head_sha)?;
        merge_base_in_mirror(&self.require_existing_mirror(slug)?, &base, &head).await
    }

    /// Returns `true` if `sha` exists as a commit object in the bare mirror.
    pub async fn has_commit(&self, slug: &RepoSlug, sha: &str) -> GitResult<bool> {
        let normalized = validate_commit_sha(sha)?;
        self.read_mirror(slug)?.has_commit(&normalized).await
    }

    /// Ensures `sha` exists as a commit object in the bare mirror.
    pub async fn ensure_commit(&self, slug: &RepoSlug, sha: &str) -> GitResult<String> {
        self.ensure_commit_with_auth(slug, sha, None).await
    }

    /// Ensures `sha` exists as a commit object in the bare mirror, fetching with
    /// optional transient HTTP authentication if missing locally.
    pub async fn ensure_commit_with_auth(
        &self,
        slug: &RepoSlug,
        sha: &str,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<String> {
        self.ensure_commit_from_with_auth(slug, sha, None, auth)
            .await
    }

    /// Pin authenticated fetches to the provider-approved URL under the repository lock.
    pub async fn ensure_commit_from_with_auth(
        &self,
        slug: &RepoSlug,
        sha: &str,
        approved_url: Option<&str>,
        auth: Option<&GitHttpAuth>,
    ) -> GitResult<String> {
        let normalized = validate_commit_sha(sha)?;
        let mirror = self.require_existing_mirror(slug)?;

        if has_commit_in_mirror(&mirror, &normalized).await? {
            return Ok(normalized);
        }

        let root = self.root.clone();
        let slug_owned = slug.clone();
        let approved_url = approved_url.map(str::to_owned);
        let auth_owned = auth.cloned();
        self.with_repo_lock(slug, move |mut cancel_rx| async move {
            let mirror = require_existing_mirror_under(&root, &slug_owned)?;
            if has_commit_in_mirror(&mirror, &normalized).await? {
                return Ok(normalized);
            }

            fetch_locked(
                &root,
                &mirror,
                approved_url.as_deref(),
                auth_owned.as_ref(),
                &mut cancel_rx,
            )
            .await?;
            if has_commit_in_mirror(&mirror, &normalized).await? {
                return Ok(normalized);
            }

            Err(GitError::ObjectNotFound { object: normalized })
        })
        .await
    }

    /// Reads a blob at `commit_sha:repo_path` directly from the bare mirror,
    /// enforcing a strict `max_bytes` cap. A symlink entry yields its stored link
    /// text without traversing it.
    pub async fn cat_file(
        &self,
        slug: &RepoSlug,
        commit_sha: &str,
        repo_path: &str,
        max_bytes: u64,
    ) -> GitResult<Vec<u8>> {
        let sha = validate_commit_sha(commit_sha)?;
        validate_repo_path(repo_path)?;
        let mirror = self.read_mirror(slug)?;

        let spec = format!("{sha}:{repo_path}");
        let size_args = ["cat-file", "-s", "--", &spec];
        let size_out = run_git(
            mirror.command(&size_args),
            pending::<()>(),
            DEFAULT_GIT_STDOUT_CAP_BYTES,
        )
        .await?;
        if !size_out.status.success() {
            let stderr = String::from_utf8_lossy(&size_out.stderr).trim().to_string();
            if is_missing_object_stderr(&stderr) {
                return Err(GitError::ObjectNotFound { object: spec });
            }
            return Err(git_command_error(&size_args, &size_out));
        }

        let size_str = String::from_utf8_lossy(&size_out.stdout).trim().to_string();
        let actual_bytes: u64 = size_str
            .parse()
            .map_err(|_| GitError::UnexpectedGitOutput {
                command: "cat-file -s",
                detail: format!("expected integer byte size, got {size_str:?}"),
            })?;
        if actual_bytes > max_bytes {
            return Err(GitError::BlobTooLarge {
                object: spec,
                max_bytes,
                actual_bytes,
            });
        }

        let blob_args = ["cat-file", "blob", "--", &spec];
        let stdout_cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let blob_out = run_git(mirror.command(&blob_args), pending::<()>(), stdout_cap).await?;
        if !blob_out.status.success() {
            let stderr = String::from_utf8_lossy(&blob_out.stderr).trim().to_string();
            if is_missing_object_stderr(&stderr) {
                return Err(GitError::ObjectNotFound { object: spec });
            }
            return Err(git_command_error(&blob_args, &blob_out));
        }

        Ok(blob_out.stdout)
    }

    /// Produces a tar archive of `commit_sha`'s tree directly from the bare mirror
    /// without mutating refs or creating a worktree.
    pub async fn archive_tar(&self, slug: &RepoSlug, commit_sha: &str) -> GitResult<Vec<u8>> {
        let sha = validate_commit_sha(commit_sha)?;
        let mirror = self.read_mirror(slug)?;

        if !mirror.has_commit(&sha).await? {
            return Err(GitError::ObjectNotFound { object: sha });
        }

        let args = ["archive", "--format=tar", &sha];
        let out = run_git(
            mirror.command(&args),
            pending::<()>(),
            ARCHIVE_TAR_STDOUT_CAP_BYTES,
        )
        .await?;
        ensure_success(&out, &args)?;
        Ok(out.stdout)
    }

    /// Runs a bounded, read-only diff with external diff drivers and text conversion disabled.
    /// Returns the stdout prefix and whether more bytes were available.
    pub async fn diff_tree(
        mirror_path: &Path,
        base_sha: &str,
        head_sha: &str,
        options: DiffTreeOptions<'_>,
    ) -> GitResult<(Vec<u8>, bool)> {
        let base = validate_commit_sha(base_sha)?;
        let head = validate_commit_sha(head_sha)?;
        let mut cmd = scrubbed_git_std_cmd();
        cmd.arg("--git-dir")
            .arg(mirror_path)
            .arg("diff-tree")
            .args(options.extra_args)
            .args(["--no-ext-diff", "--no-textconv"])
            .args([base.as_str(), head.as_str(), "--"])
            .args(options.pathspecs);

        let (out, truncated) = run_git_with_limits(
            TokioCommand::from(cmd),
            pending::<()>(),
            options.timeout,
            (options.max_stdout_bytes, Overflow::Truncate),
            (DIFF_TREE_STDERR_CAP_BYTES, Overflow::Drain),
        )
        .await?;
        if !truncated && !out.status.success() {
            return Err(GitError::Io(io::Error::other(format!(
                "git diff failed (status {:?}): {}",
                out.status.code(),
                redact_url_credentials(String::from_utf8_lossy(&out.stderr).trim())
            ))));
        }
        Ok((out.stdout, truncated))
    }
}

fn mirror_path_under(root: &Path, slug: &RepoSlug) -> PathBuf {
    let canonical = slug.canonical();
    root.join(MIRRORS_DIR)
        .join(canonical.owner())
        .join(format!("{}.git", canonical.name()))
}

pub(crate) fn require_existing_mirror_path(path: &Path, slug: &RepoSlug) -> GitResult<()> {
    if !mirror_metadata(path)?.is_some_and(|meta| meta.is_dir())
        || !mirror_metadata(&path.join("HEAD"))?.is_some_and(|meta| meta.is_file())
    {
        return Err(GitError::MirrorNotFound {
            slug: slug.clone(),
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn mirror_metadata(path: &Path) -> GitResult<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(GitError::SymlinkNotAllowed {
            path: path.to_path_buf(),
        }),
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(GitError::io_path(path, source)),
    }
}

fn require_existing_mirror_under(root: &Path, slug: &RepoSlug) -> GitResult<PathBuf> {
    let path = mirror_path_under(root, slug);
    let mirrors = root.join(MIRRORS_DIR);
    let owner = mirrors.join(slug.canonical().owner());
    for dir in [root, mirrors.as_path(), owner.as_path()] {
        if !mirror_metadata(dir)?.is_some_and(|meta| meta.is_dir()) {
            return Err(GitError::MirrorNotFound {
                slug: slug.clone(),
                path,
            });
        }
    }
    require_existing_mirror_path(&path, slug)?;
    Ok(path)
}

async fn update_origin_url(
    target: &Path,
    remote_url: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<()> {
    let current = run_git_cancellable(
        build_git_cmd(target, &["config", "--get", "remote.origin.url"]),
        cancel_rx,
    )
    .await?;
    let current_url = String::from_utf8_lossy(&current.stdout).trim().to_string();
    if !current.status.success() || current_url != remote_url {
        let set_args = ["remote", "set-url", "origin", "--", remote_url];
        let set = run_git_cancellable(build_git_cmd(target, &set_args), cancel_rx).await?;
        ensure_success(&set, &set_args)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct FetchAuth<'a> {
    credentials: &'a GitHttpAuth,
    approved_url: Option<&'a str>,
}

async fn build_mirror_auth_config(
    root: &Path,
    mirror: &Path,
    FetchAuth {
        credentials,
        approved_url,
    }: FetchAuth<'_>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<EphemeralGitConfig> {
    // Git applies url.*.insteadOf rewrites before connecting to a remote.
    let args: &[&str] = if approved_url.is_some() {
        &["remote", "get-url", "origin"]
    } else {
        &["config", "--get", "remote.origin.url"]
    };
    let out = run_git_cancellable(build_git_cmd(mirror, args), cancel_rx).await?;
    let actual = std::str::from_utf8(&out.stdout)
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .filter(|url| out.status.success() && approved_url.is_none_or(|approved| *url == approved))
        .ok_or_else(|| GitError::UnexpectedGitOutput {
            command: "remote get-url origin",
            detail: "fetch URL does not match the authorized mirror URL".into(),
        })?;
    EphemeralGitConfig::for_http_auth(root, credentials, actual)
}

async fn remove_staging_async(staging: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || remove_tree_force(&staging)).await;
}

async fn run_authed_fetch(
    root: &Path,
    mirror: &Path,
    auth: Option<FetchAuth<'_>>,
    args: &[&str],
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<()> {
    let auth_cfg = match auth {
        Some(auth) => Some(build_mirror_auth_config(root, mirror, auth, cancel_rx).await?),
        None => None,
    };
    let mut cmd = build_git_cmd_with_file_protocol(mirror, args);
    if let Some(cfg) = auth_cfg.as_ref() {
        cmd.env("GIT_CONFIG_GLOBAL", cfg.path());
    }
    let out = run_git_cancellable(cmd, cancel_rx).await?;
    drop(auth_cfg);
    if !out.status.success() {
        return Err(authenticated_git_error(
            args,
            &out,
            auth.map(|auth| auth.credentials),
        ));
    }
    Ok(())
}

async fn fetch_locked(
    root: &Path,
    mirror: &Path,
    approved_url: Option<&str>,
    auth: Option<&GitHttpAuth>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<()> {
    run_authed_fetch(
        root,
        mirror,
        auth.map(|credentials| FetchAuth {
            credentials,
            approved_url,
        }),
        &["fetch", "--prune", "origin"],
        cancel_rx,
    )
    .await
}

async fn has_commit_in_mirror(mirror: &Path, sha: &str) -> GitResult<bool> {
    check_commit_type(build_git_cmd(mirror, &["cat-file", "-t", "--", sha])).await
}

async fn check_commit_type(cmd: TokioCommand) -> GitResult<bool> {
    let out = run_git(cmd, pending::<()>(), DEFAULT_GIT_STDOUT_CAP_BYTES).await?;
    if !out.status.success() {
        return Ok(false);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim() == "commit")
}

pub(crate) async fn merge_base_in_mirror(
    mirror_path: &Path,
    base_sha: &str,
    head_sha: &str,
) -> GitResult<Option<String>> {
    let args = ["merge-base", "--", base_sha, head_sha];
    let out = run_git_async(mirror_path, &args).await?;
    parse_merge_base_output(&args, &out, base_sha, head_sha)
}

fn parse_merge_base_output(
    args: &[&str],
    out: &Output,
    base: &str,
    head: &str,
) -> GitResult<Option<String>> {
    match out.status.code() {
        Some(0) => {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let sha = validate_commit_sha(&raw).map_err(|_| GitError::UnexpectedGitOutput {
                command: "merge-base",
                detail: format!("expected 40-hex merge base SHA, got {raw:?}"),
            })?;
            Ok(Some(sha))
        }
        Some(1) => Ok(None),
        _ => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if is_missing_object_stderr(&stderr) {
                let missing = if stderr.contains(head) { head } else { base };
                return Err(GitError::ObjectNotFound {
                    object: missing.to_string(),
                });
            }
            Err(git_command_error(args, out))
        }
    }
}

pub(crate) fn is_missing_object_stderr(stderr: &str) -> bool {
    stderr.contains("Not a valid")
        || stderr.contains("not a valid")
        || stderr.contains("not a tree object")
        || stderr.contains("invalid object name")
        || stderr.contains("failed to unpack tree object")
        || stderr.contains("Needed a single revision")
        || stderr.contains("does not exist")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("unknown revision")
}

/// Applies strict environment isolation so inherited system/global/env git config,
/// replacement objects (`refs/replace/*`), checkout filters, or hooks cannot affect
/// git object reads or execute repository code.
pub(crate) fn apply_isolated_git_env(cmd: &mut StdCommand) {
    cmd.env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .arg("-c")
        .arg("core.hooksPath=/dev/null");
}

pub(crate) fn isolated_git_std_cmd() -> StdCommand {
    let mut cmd = StdCommand::new("git");
    cmd.stdin(Stdio::null());
    apply_isolated_git_env(&mut cmd);
    cmd
}

fn scrubbed_git_std_cmd() -> StdCommand {
    let mut cmd = StdCommand::new("git");
    cmd.stdin(Stdio::null()).env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    apply_isolated_git_env(&mut cmd);
    cmd
}

fn build_git_cmd_no_dir(args: &[&str]) -> TokioCommand {
    let mut cmd = isolated_git_std_cmd();
    cmd.args(args);
    TokioCommand::from(cmd)
}

pub(crate) fn build_git_cmd(mirror: &Path, args: &[&str]) -> TokioCommand {
    let mut cmd = isolated_git_std_cmd();
    cmd.arg("--git-dir").arg(mirror).args(args);
    TokioCommand::from(cmd)
}

fn build_git_cmd_with_file_protocol(mirror: &Path, args: &[&str]) -> TokioCommand {
    let mut cmd = isolated_git_std_cmd();
    cmd.arg("-c")
        .arg("protocol.file.allow=always")
        .arg("--git-dir")
        .arg(mirror)
        .args(args);
    TokioCommand::from(cmd)
}

pub(crate) async fn run_git_async(mirror: &Path, args: &[&str]) -> GitResult<Output> {
    run_git(
        build_git_cmd(mirror, args),
        pending::<()>(),
        DEFAULT_GIT_STDOUT_CAP_BYTES,
    )
    .await
}

pub(crate) struct GitChild {
    pub(crate) child: Child,
}

impl GitChild {
    pub(crate) fn spawn(mut cmd: TokioCommand) -> GitResult<Self> {
        cmd.process_group(0).kill_on_drop(true);
        Ok(Self {
            child: cmd.spawn()?,
        })
    }

    fn kill_group(&mut self) {
        if let Some(pid) = self.child.id()
            && let Ok(pgid) = i32::try_from(pid)
            && pgid > 1
            && killpg(Pid::from_raw(pgid), Signal::SIGKILL).is_err()
        {
            let _ = self.child.start_kill();
        }
    }

    pub(crate) async fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        self.kill_group();
        self.child.wait().await
    }
}

impl Drop for GitChild {
    fn drop(&mut self) {
        self.kill_group();
    }
}

#[derive(Clone, Copy)]
enum Overflow {
    Reject(&'static str),
    Truncate,
    Drain,
}

enum CaptureError {
    Failed(GitError),
    Truncated(Vec<u8>),
}

impl From<io::Error> for CaptureError {
    fn from(err: io::Error) -> Self {
        Self::Failed(GitError::Io(err))
    }
}

async fn capture_pipe(
    mut pipe: impl AsyncRead + Unpin,
    (max_bytes, overflow): (usize, Overflow),
) -> Result<Vec<u8>, CaptureError> {
    let mut buf = Vec::new();
    (&mut pipe)
        .take(max_bytes as u64)
        .read_to_end(&mut buf)
        .await?;
    if pipe.read(&mut [0]).await? == 0 {
        return Ok(buf);
    }
    match overflow {
        Overflow::Reject(stream) => Err(CaptureError::Failed(GitError::BlobTooLarge {
            object: stream.into(),
            max_bytes: max_bytes as u64,
            actual_bytes: (max_bytes as u64).saturating_add(1),
        })),
        Overflow::Truncate => Err(CaptureError::Truncated(buf)),
        Overflow::Drain => {
            tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
            Ok(buf)
        }
    }
}

pub(crate) async fn run_git_cancellable(
    cmd: TokioCommand,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> GitResult<Output> {
    run_git(cmd, cancel_rx, DEFAULT_GIT_STDOUT_CAP_BYTES).await
}

async fn run_git(
    cmd: TokioCommand,
    cancel: impl Future,
    max_stdout_bytes: usize,
) -> GitResult<Output> {
    run_git_with_limits(
        cmd,
        cancel,
        DEFAULT_GIT_CMD_TIMEOUT,
        (max_stdout_bytes, Overflow::Reject("git stdout")),
        (DEFAULT_GIT_STDERR_CAP_BYTES, Overflow::Reject("git stderr")),
    )
    .await
    .map(|(out, _)| out)
}

async fn run_git_with_limits(
    mut cmd: TokioCommand,
    cancel: impl Future,
    timeout: Duration,
    stdout_limit: (usize, Overflow),
    stderr_limit: (usize, Overflow),
) -> GitResult<(Output, bool)> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut git = GitChild::spawn(cmd)?;
    let stdout = git
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing git stdout"))?;
    let stderr = git
        .child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing git stderr"))?;
    let finish = async {
        let (stdout, stderr) = tokio::try_join!(
            capture_pipe(stdout, stdout_limit),
            capture_pipe(stderr, stderr_limit)
        )?;
        let status = git.child.wait().await?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    };

    let stop = tokio::select! {
        biased;
        _ = cancel => CaptureError::Failed(GitError::TaskJoin("git operation cancelled".into())),
        result = tokio::time::timeout(timeout, Box::pin(finish)) => match result {
            Ok(Ok(out)) => return Ok((out, false)),
            Ok(Err(stop)) => stop,
            Err(_) => CaptureError::Failed(GitError::Io(io::Error::new(
                ErrorKind::TimedOut,
                format!("git command timed out after {timeout:?}"),
            ))),
        },
    };

    let status = git.kill_and_reap().await;
    match stop {
        CaptureError::Failed(err) => Err(err),
        CaptureError::Truncated(stdout) => Ok((
            Output {
                status: status?,
                stdout,
                stderr: Vec::new(),
            },
            true,
        )),
    }
}

pub(crate) fn ensure_success(out: &Output, args: &[&str]) -> GitResult<()> {
    if out.status.success() {
        Ok(())
    } else {
        Err(git_command_error(args, out))
    }
}

fn authenticated_git_error(args: &[&str], out: &Output, auth: Option<&GitHttpAuth>) -> GitError {
    let mut error = git_command_error(args, out);
    if let (GitError::GitCommand { stderr, .. }, Some(GitHttpAuth::Basic { username, password })) =
        (&mut error, auth)
    {
        let encoded = base64_encode(format!("{username}:{password}").as_bytes());
        for value in [encoded.as_str(), password.as_str()] {
            if !value.is_empty() && stderr.contains(value) {
                *stderr = stderr.replace(value, "[REDACTED]");
            }
        }
    }
    error
}

pub(crate) fn git_command_error(args: &[&str], out: &Output) -> GitError {
    let redacted_args = args.iter().map(|arg| redact_url_credentials(arg)).collect();
    let raw_stderr = String::from_utf8_lossy(&out.stderr);
    let redacted_stderr = redact_url_credentials(raw_stderr.trim());
    GitError::GitCommand {
        program: "git".to_string(),
        args: redacted_args,
        exit_code: out.status.code(),
        stderr: redacted_stderr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use tempfile::TempDir;

    #[test]
    fn redact_url_credentials_scrubs_punctuation_and_whitespace_userinfo() {
        let cases = [
            (
                "https://x-access-token:ghs_SECRET@github.com/org/repo.git",
                "https://[REDACTED]@github.com/org/repo.git",
            ),
            (
                "https://user:secret;value@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "https://user:a:b;c=d@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "https://user:secret value@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "https://user:secret'value@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "https://user:secret\"value@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "https://user:secret\nvalue@example.com/repo.git",
                "https://[REDACTED]@example.com/repo.git",
            ),
            (
                "fatal: unable to access 'https://user:p@ss;1@127.0.0.1:1/org/repo.git/': failed",
                "fatal: unable to access 'https://[REDACTED]@127.0.0.1:1/org/repo.git/': failed",
            ),
            (
                "https://github.com/org/repo.git/blob/main/a@b.txt",
                "https://github.com/org/repo.git/blob/main/a@b.txt",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_url_credentials(input), expected);
        }
    }

    #[test]
    fn ephemeral_http_auth_config_redacts_debug_uses_0600_mode_and_cleans_on_drop() {
        let auth = GitHttpAuth::basic("x-access-token", "ghs_super_secret_token");
        let debug = format!("{auth:?}");
        assert!(!debug.contains("ghs_super_secret_token"));
        assert!(debug.contains("[REDACTED]"));

        let tmp = TempDir::new().expect("tempdir");
        let cfg = EphemeralGitConfig::for_http_auth(
            tmp.path(),
            &auth,
            "https://github.com/vulcancodehq/foreman.git",
        )
        .expect("create ephemeral config");
        let path = cfg.path().to_path_buf();

        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let content = fs::read_to_string(&path).unwrap();
        let expected_b64 = base64_encode(b"x-access-token:ghs_super_secret_token");
        assert!(content.contains("[http \"https://github.com\"]"));
        assert!(content.contains(&format!(
            "extraHeader = Authorization: Basic {expected_b64}"
        )));

        drop(cfg);
        assert!(!path.exists());

        use std::os::unix::process::ExitStatusExt;
        let output = Output {
            status: std::process::ExitStatus::from_raw(128 << 8),
            stdout: vec![],
            stderr: format!("remote: Authorization: Basic {expected_b64} ghs_super_secret_token")
                .into_bytes(),
        };
        let err = authenticated_git_error(&["fetch", "origin"], &output, Some(&auth));
        for rendered in [err.to_string(), format!("{err:?}")] {
            assert!(!rendered.contains("ghs_super_secret_token"));
            assert!(!rendered.contains(&expected_b64));
        }
    }

    #[tokio::test]
    async fn missing_commit_never_sends_registered_credentials_to_a_stale_origin() {
        use foreman_test_support::{TestGitRepo, git};
        let tmp = TempDir::new().unwrap();
        let manager = MirrorManager::new(tmp.path());
        let slug = RepoSlug::parse("acme/app").unwrap();
        let fixture = TestGitRepo::empty();
        let mirror = manager
            .ensure_mirror(&slug, fixture.origin_url())
            .await
            .unwrap();
        let stale = "https://stale.invalid/acme/app.git";
        let registered = "https://github.com/acme/app.git";
        let missing = "a".repeat(40);
        git(&mirror, &["config", "protocol.https.allow", "never"]);
        git(&mirror, &["remote", "set-url", "origin", stale]);
        assert!(!manager.has_commit(&slug, &missing).await.unwrap());
        for password in ["initial-secret", "replacement-secret"] {
            let auth = GitHttpAuth::basic("x-access-token", password);
            let failure = manager
                .ensure_commit_from_with_auth(&slug, &missing, Some(registered), Some(&auth))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    failure,
                    GitError::UnexpectedGitOutput {
                        command: "remote get-url origin",
                        ..
                    }
                ),
                "{failure}"
            );
            assert!(!tmp.path().join(".auth").exists());
        }
        manager.ensure_mirror(&slug, registered).await.unwrap();
        assert_eq!(git(&mirror, &["remote", "get-url", "origin"]), registered);
        // Even a matching stored URL can be rewritten by local Git configuration.
        git(
            &mirror,
            &[
                "config",
                "url.https://stale.invalid/.insteadOf",
                "https://github.com/",
            ],
        );
        let auth = GitHttpAuth::basic("x-access-token", "fresh-secret");
        let failure = manager
            .fetch_from_with_auth(&slug, Some(registered), Some(&auth))
            .await
            .unwrap_err();
        assert!(matches!(
            failure,
            GitError::UnexpectedGitOutput {
                command: "remote get-url origin",
                ..
            }
        ));
        assert!(!tmp.path().join(".auth").exists());
    }

    #[tokio::test]
    async fn cancelling_locked_mirror_op_stops_helpers_holding_pipes() {
        let tmp = TempDir::new().unwrap();
        let manager = Arc::new(MirrorManager::new(tmp.path()));
        let slug = RepoSlug::parse("vulcancodehq/cancel-lock").unwrap();
        let ready_path = tmp.path().join("ready");
        nix::unistd::mkfifo(&ready_path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (gate_input, gate) = io::pipe().unwrap();

        let mut cmd = TokioCommand::new("/bin/sh");
        cmd.args([
            "-c",
            r#"
            exec 3<&0
            (printf '%s\n' "$$"; read -r line <&3; printf 'survived\n') >"$1" &
            exit 0
        "#,
            "sh",
        ])
        .arg(&ready_path)
        .stdin(Stdio::from(gate_input));
        let mgr = Arc::clone(&manager);
        let slug_for_task = slug.clone();
        let first = tokio::spawn(async move {
            mgr.with_repo_lock(&slug_for_task, move |mut cancelled| async move {
                run_git_cancellable(cmd, &mut cancelled).await
            })
            .await
        });

        let (mut ready, pid) = tokio::task::spawn_blocking(move || {
            let mut reader = BufReader::new(fs::File::open(ready_path).unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            (reader, Pid::from_raw(line.trim().parse().unwrap()))
        })
        .await
        .unwrap();

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        manager
            .with_repo_lock(&slug, move |_| async move {
                use nix::sys::wait::{WaitPidFlag, waitpid};
                assert_eq!(
                    waitpid(pid, Some(WaitPidFlag::WNOHANG)),
                    Err(nix::errno::Errno::ECHILD),
                );
                Ok(())
            })
            .await
            .unwrap();

        drop(gate);
        let mut remaining = Vec::new();
        ready.read_to_end(&mut remaining).unwrap();
        assert!(remaining.is_empty());
    }
}
