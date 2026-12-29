//! Per-job isolated APFS CoW / Linux reflink workspaces and strictly bounded read-only
//! bare-mirror diffing.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_git::{
    BaseTreeManager, CloneStrategy, DEFAULT_RETAINED_BASE_TREES, DiffTreeOptions, GitError,
    GitHttpAuth, MirrorManager, ProvisionOptions, ReclaimedWorkspace, RepoSlug, WorkspaceReaper,
    WorkspaceReaperConfig, provision_workspace_cancel_safe_with, redact_url_credentials,
    validate_commit_sha,
};
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome, run_isolated_subprocess,
};
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;
use tokio::process::Command;
use url::Url;

pub const DEFAULT_MAX_DIFF_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_NUMSTAT_BYTES: usize = 128 * 1024;
const MAX_TRACKED_FILE_OUTPUT_BYTES: usize = 1024 * 1024;
/// Changed files that keep a PR from being docs-only: agent instructions and skills, which are
/// product behavior here, and anything that is not documentation.
const NOT_DOCS: [&[&str]; 2] = [
    &[
        ":(glob,icase)**/skills/**",
        ":(glob,icase)**/commands/**",
        ":(glob,icase)**/agents/**",
        ":(glob,icase)**/prompts/**",
        ":(glob,icase)**/skill.md",
        ":(glob,icase)**/agents.md",
        ":(glob,icase)**/claude.md",
    ],
    &[
        ":(exclude,glob,icase)**/*.md",
        ":(exclude,glob,icase)**/*.mdx",
        ":(exclude,glob,icase)**/*.rst",
        ":(exclude,glob,icase)**/license",
        ":(exclude,glob,icase)**/license.txt",
        ":(exclude,glob,icase)**/copying",
        ":(exclude,glob,icase)**/copying.txt",
        ":(exclude,glob,icase)**/notice",
        ":(exclude,glob,icase)**/notice.txt",
    ],
];
pub const DEFAULT_GIT_DIFF_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("git workspace error: {0}")]
    Git(#[from] GitError),
    #[error("no common merge-base between base {base_sha} and head {head_sha}")]
    UnrelatedHistories { base_sha: String, head_sha: String },
    #[error("diff command timed out after {0:?}")]
    DiffTimeout(Duration),
    #[error("diff I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSummary {
    pub numstat: String,
    pub patch: String,
    pub truncated: bool,
}

/// The files that a PR changes. A rename counts as both its old and its new path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPaths {
    pub paths: Vec<String>,
    /// Whether `paths` misses files, because the list was cut or a path is not UTF-8.
    pub truncated: bool,
}

pub(crate) struct TrackedFiles {
    pub paths: Vec<String>,
    pub truncated: bool,
}

impl TrackedFiles {
    fn from_git_output(stdout: &[u8], mut truncated: bool) -> Self {
        let mut paths = Vec::new();
        for record in stdout.split_inclusive(|&byte| byte == 0) {
            if let Some(path) = record
                .strip_suffix(&[0])
                .and_then(|path| str::from_utf8(path).ok())
            {
                paths.push(path.to_owned());
            } else {
                truncated = true;
            }
        }
        paths.sort_unstable();
        Self { paths, truncated }
    }
}

/// RAII handle to a per-job CoW workspace; reclaims via `WorkspaceReaper` in O(1) on drop.
pub struct ProvisionedJobWorkspace {
    pub path: PathBuf,
    pub mirror_path: PathBuf,
    pub head_sha: String,
    pub base_sha: String,
    pub merge_base_sha: String,
    pub clone_strategy: CloneStrategy,
    guard: ReclaimedWorkspace,
}

impl ProvisionedJobWorkspace {
    pub fn reclaim(&mut self) {
        self.guard.reclaim();
    }
}

pub struct ReviewerWorkspaceManager {
    mirrors: MirrorManager,
    bases: BaseTreeManager,
    reaper: Arc<WorkspaceReaper>,
    workspaces_root: PathBuf,
    git_base_url: Url,
}

impl ReviewerWorkspaceManager {
    pub fn start(state_dir: &Path, git_base_url: Url) -> Result<Self, WorkspaceError> {
        let canonical_state = foreman_git::path_guard::ensure_dir_root(state_dir)?;
        let workspaces_root = canonical_state.join("workspaces");
        let trash_root = canonical_state.join("trash");
        let reaper =
            WorkspaceReaper::start(WorkspaceReaperConfig::new(&workspaces_root, &trash_root))?;
        let canonical_workspaces = reaper.workspaces_root().to_path_buf();
        Ok(Self {
            mirrors: MirrorManager::new(&canonical_state),
            bases: BaseTreeManager::new(&canonical_state),
            reaper: Arc::new(reaper),
            workspaces_root: canonical_workspaces,
            git_base_url,
        })
    }

    pub fn reaper(&self) -> &Arc<WorkspaceReaper> {
        &self.reaper
    }

    pub fn workspaces_root(&self) -> &Path {
        &self.workspaces_root
    }

    /// Reclaims any pre-existing orphaned job directories under `workspaces_root` on startup
    /// before serving requests, delegating deletion to `WorkspaceReaper`.
    pub async fn sweep_orphaned_job_dirs(&self) -> usize {
        self.reaper.sweep_workspaces_root().await
    }

    /// Removes each repository's old base trees, except those that a job still has to clone. A
    /// failure is only logged: the next maintenance cycle tries again.
    pub async fn prune_base_trees(&self) {
        let pruned = self.bases.prune_all_repos(DEFAULT_RETAINED_BASE_TREES);
        if let Err(error) = pruned.await {
            tracing::warn!(%error, "old reviewer base trees were not all removed");
        }
    }

    /// Consumes the manager and shuts down the background `WorkspaceReaper` cleanly when no
    /// other `Arc<WorkspaceReaper>` references remain (falling back to `drain()` otherwise).
    pub async fn shutdown(self) {
        WorkspaceReaper::shutdown_or_drain(self.reaper).await;
    }

    pub fn mirror_path(&self, slug: &RepoSlug) -> PathBuf {
        self.mirrors.mirror_path(slug)
    }

    pub fn remote_url_for(&self, slug: &RepoSlug) -> String {
        let c = slug.canonical();
        if self.git_base_url.scheme() == "file" {
            let base_path = self
                .git_base_url
                .to_file_path()
                .unwrap_or_else(|()| PathBuf::from(self.git_base_url.path()));
            return base_path
                .join(c.owner())
                .join(format!("{}.git", c.name()))
                .to_string_lossy()
                .into_owned();
        }
        format!(
            "{}/{}/{}.git",
            self.git_base_url.as_str().trim_end_matches('/'),
            c.owner(),
            c.name()
        )
    }

    fn http_auth(&self, token: Option<&SecretString>) -> Option<GitHttpAuth> {
        match (self.git_base_url.scheme(), token) {
            ("http" | "https", Some(tok)) => {
                Some(GitHttpAuth::basic("x-access-token", tok.expose_secret()))
            }
            _ => None,
        }
    }

    /// Cancel-safe per-job CoW workspace provisioning: if the async caller is dropped while
    /// `spawn_blocking` is cloning, the blocking task detects the dropped receiver and
    /// immediately reclaims the provisioned workspace via `WorkspaceReaper`.
    pub async fn prepare_job_workspace(
        &self,
        (slug, pr_number): (&RepoSlug, u64),
        (head_sha, base_sha): (&str, &str),
        token: Option<&SecretString>,
        job_id: &str,
    ) -> Result<ProvisionedJobWorkspace, WorkspaceError> {
        let head = validate_commit_sha(head_sha)?;
        let base = validate_commit_sha(base_sha)?;
        let auth = self.http_auth(token);
        let mirror_path = self
            .mirrors
            .ensure_mirror_with_auth(slug, &self.remote_url_for(slug), auth.as_ref())
            .await?;

        self.ensure_commit_or_pr_ref(slug, pr_number, &base, auth.as_ref())
            .await?;
        self.ensure_commit_or_pr_ref(slug, pr_number, &head, auth.as_ref())
            .await?;

        let merge_base_sha = self
            .mirrors
            .merge_base(slug, &base, &head)
            .await?
            .ok_or_else(|| WorkspaceError::UnrelatedHistories {
                base_sha: base.clone(),
                head_sha: head.clone(),
            })?;

        let pin = self.bases.pin_base_tree(slug, &head)?;
        let base_tree = self
            .bases
            .ensure_base_tree(&mirror_path, slug, &head)
            .await?;
        let c = slug.canonical();
        let ws_dest = self
            .workspaces_root
            .join(c.owner())
            .join(c.name())
            .join(job_id);
        let opts = ProvisionOptions::new(&self.workspaces_root).with_make_writable(true);
        let reaper = Arc::clone(&self.reaper);
        let guard =
            provision_workspace_cancel_safe_with(base_tree, ws_dest, opts, reaper, move |guard| {
                let _pin = pin;
                Ok::<_, GitError>(guard)
            })
            .await?;

        Ok(ProvisionedJobWorkspace {
            path: guard.path().to_path_buf(),
            mirror_path,
            head_sha: head,
            base_sha: base,
            merge_base_sha,
            clone_strategy: guard.strategy().clone(),
            guard,
        })
    }

    pub async fn ensure_commit_in_mirror(
        &self,
        slug: &RepoSlug,
        pr_number: u64,
        sha: &str,
        token: Option<&SecretString>,
    ) -> Result<PathBuf, WorkspaceError> {
        let normalized = validate_commit_sha(sha)?;
        let auth = self.http_auth(token);
        let mirror_path = self
            .mirrors
            .ensure_mirror_with_auth(slug, &self.remote_url_for(slug), auth.as_ref())
            .await?;
        self.ensure_commit_or_pr_ref(slug, pr_number, &normalized, auth.as_ref())
            .await?;
        Ok(mirror_path)
    }

    async fn ensure_commit_or_pr_ref(
        &self,
        slug: &RepoSlug,
        pr_number: u64,
        sha: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<(), WorkspaceError> {
        if self.mirrors.has_commit(slug, sha).await? {
            return Ok(());
        }
        match self.mirrors.ensure_commit_with_auth(slug, sha, auth).await {
            Ok(_) => Ok(()),
            Err(GitError::ObjectNotFound { .. }) => {
                let refspec =
                    format!("+refs/pull/{pr_number}/head:refs/foreman/pr/{pr_number}/head");
                self.mirrors
                    .fetch_refspec_with_auth(slug, &refspec, auth)
                    .await?;
                if self.mirrors.has_commit(slug, sha).await? {
                    Ok(())
                } else {
                    Err(WorkspaceError::Git(GitError::ObjectNotFound {
                        object: sha.to_owned(),
                    }))
                }
            }
            Err(err) => Err(WorkspaceError::Git(err)),
        }
    }

    /// Whether `head` adds commits on top of `ancestor`.
    pub async fn extends(
        &self,
        slug: &RepoSlug,
        ancestor: &str,
        head: &str,
    ) -> Result<bool, WorkspaceError> {
        let base = self.mirrors.merge_base(slug, ancestor, head).await?;
        Ok(ancestor != head && base.as_deref() == Some(ancestor))
    }

    /// Whether two commits or trees hold the same files.
    pub async fn same_files(
        &self,
        mirror_path: &Path,
        before: &str,
        after: &str,
    ) -> Result<bool, WorkspaceError> {
        let (changed, cut) = MirrorManager::diff_tree(
            mirror_path,
            before,
            after,
            DiffTreeOptions {
                extra_args: &["-r", "--no-commit-id", "--name-only"],
                pathspecs: &[],
                max_stdout_bytes: 1,
                timeout: DEFAULT_GIT_DIFF_TIMEOUT,
            },
        )
        .await?;
        Ok(changed.is_empty() && !cut)
    }

    /// Additions plus deletions from `merge_base_sha` to `head_sha`, counted as GitHub counts a PR's
    /// changes: a renamed file adds only its edited lines, and no file list limits the total.
    pub async fn changed_lines(
        &self,
        mirror_path: &Path,
        merge_base_sha: &str,
        head_sha: &str,
    ) -> Result<u64, WorkspaceError> {
        let (stat, _) = MirrorManager::diff_tree(
            mirror_path,
            merge_base_sha,
            head_sha,
            DiffTreeOptions {
                extra_args: &["-r", "-M", "--no-commit-id", "--shortstat"],
                pathspecs: &[],
                max_stdout_bytes: 4_096,
                timeout: DEFAULT_GIT_DIFF_TIMEOUT,
            },
        )
        .await?;
        // ` 3 files changed, 10 insertions(+), 1 deletion(-)`, without the parts that are zero.
        Ok(String::from_utf8_lossy(&stat)
            .split(',')
            .filter(|part| part.contains("insertion") || part.contains("deletion"))
            .filter_map(|part| part.split_whitespace().next()?.parse::<u64>().ok())
            .sum())
    }

    /// Whether every file that changes from `merge_base_sha` to `head_sha` is documentation. Git tests
    /// each path against [`NOT_DOCS`] and stops at the first that matches, so the answer does not
    /// depend on how many files change.
    pub async fn docs_only(
        &self,
        mirror_path: &Path,
        merge_base_sha: &str,
        head_sha: &str,
    ) -> Result<bool, WorkspaceError> {
        let changes = async |pathspecs: &[&str]| {
            MirrorManager::diff_tree(
                mirror_path,
                merge_base_sha,
                head_sha,
                DiffTreeOptions {
                    extra_args: &["-r", "--name-only"],
                    pathspecs,
                    max_stdout_bytes: 0,
                    timeout: DEFAULT_GIT_DIFF_TIMEOUT,
                },
            )
            .await
            .map(|(_, printed)| printed)
        };
        let [instructions, not_docs] = NOT_DOCS;
        Ok(changes(&[]).await? && !changes(instructions).await? && !changes(not_docs).await?)
    }

    pub async fn changed_paths(
        &self,
        mirror_path: &Path,
        base_sha: &str,
        head_sha: &str,
    ) -> Result<ChangedPaths, WorkspaceError> {
        let (stdout, truncated) = MirrorManager::diff_tree(
            mirror_path,
            base_sha,
            head_sha,
            DiffTreeOptions {
                extra_args: &["-r", "-z", "--no-renames", "--name-only"],
                pathspecs: &[],
                max_stdout_bytes: MAX_TRACKED_FILE_OUTPUT_BYTES,
                timeout: DEFAULT_GIT_DIFF_TIMEOUT,
            },
        )
        .await?;
        let TrackedFiles { paths, truncated } = TrackedFiles::from_git_output(&stdout, truncated);
        Ok(ChangedPaths { paths, truncated })
    }

    pub async fn compute_diff_summary(
        &self,
        mirror_path: &Path,
        (merge_base_sha, head_sha): (&str, &str),
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<DiffSummary, WorkspaceError> {
        let map_err = |err: GitError| match err {
            GitError::Io(e) if e.kind() == ErrorKind::TimedOut => {
                WorkspaceError::DiffTimeout(timeout)
            }
            GitError::Io(e) => WorkspaceError::Io(e),
            other => WorkspaceError::Git(other),
        };
        let (numstat_bytes, numstat_trunc) = MirrorManager::diff_tree(
            mirror_path,
            merge_base_sha,
            head_sha,
            DiffTreeOptions {
                extra_args: &["-r", "--no-commit-id", "--numstat"],
                pathspecs: &[],
                max_stdout_bytes: DEFAULT_MAX_NUMSTAT_BYTES,
                timeout,
            },
        )
        .await
        .map_err(map_err)?;
        let (patch_bytes, patch_trunc) = MirrorManager::diff_tree(
            mirror_path,
            merge_base_sha,
            head_sha,
            DiffTreeOptions {
                extra_args: &["-r", "-p", "--no-commit-id", "--no-color"],
                pathspecs: &[],
                max_stdout_bytes: max_bytes,
                timeout,
            },
        )
        .await
        .map_err(map_err)?;
        Ok(DiffSummary {
            numstat: String::from_utf8_lossy(&numstat_bytes).into_owned(),
            patch: String::from_utf8_lossy(&patch_bytes).into_owned(),
            truncated: numstat_trunc || patch_trunc,
        })
    }

    pub(crate) async fn list_tracked_files(
        &self,
        mirror_path: &Path,
        head_sha: &str,
    ) -> Result<TrackedFiles, WorkspaceError> {
        let head = validate_commit_sha(head_sha)?;
        let args = ["ls-tree", "-r", "-z", "--name-only", &head, "--"];
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .arg("--no-pager")
            .args(["-c", "core.hooksPath=/dev/null"])
            .arg("--git-dir")
            .arg(mirror_path)
            .args(args);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let options = IsolatedSubprocessOptions {
            stdin_bytes: None,
            max_stdout_bytes: MAX_TRACKED_FILE_OUTPUT_BYTES,
            max_stderr_bytes: 4096,
            timeout: DEFAULT_GIT_DIFF_TIMEOUT,
            cancel_grace: Duration::ZERO,
            drain_policy: OutputDrainPolicy::UntilDeadline,
        };
        let outcome = run_isolated_subprocess(command, options, None)
            .await
            .map_err(GitError::from)?;
        match outcome {
            SubprocessOutcome::Exited {
                status,
                stdout,
                stdout_truncated,
                ..
            } if status.success() => Ok(TrackedFiles::from_git_output(&stdout, stdout_truncated)),
            SubprocessOutcome::Exited { status, stderr, .. } => Err(GitError::GitCommand {
                program: "git ls-tree".into(),
                args: args.map(str::to_owned).into(),
                exit_code: status.code(),
                stderr: redact_url_credentials(String::from_utf8_lossy(&stderr).trim()),
            }
            .into()),
            SubprocessOutcome::TimedOut { .. } => Err(GitError::Io(io::Error::new(
                ErrorKind::TimedOut,
                format!("git ls-tree timed out after {DEFAULT_GIT_DIFF_TIMEOUT:?}"),
            ))
            .into()),
            SubprocessOutcome::Cancelled(reason) => {
                Err(GitError::Io(io::Error::new(ErrorKind::Interrupted, reason)).into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use foreman_test_support::git::TestGitRepo;
    use foreman_test_support::{HANG_GUARD, wait_until_async};

    use super::*;

    #[tokio::test]
    async fn tracked_files_come_from_the_requested_commit() {
        let (repo, base, _) = TestGitRepo::with_pr_branch(
            "acme",
            "app",
            "next",
            &[
                ("z.txt", b"z"),
                ("src/目录 with spaces/example\nfile.ts", b"src"),
            ],
            &[("a-only-on-next.txt", b"next")],
        );
        let manager =
            ReviewerWorkspaceManager::start(&repo.root().join("state"), repo.git_base_url.clone())
                .unwrap();
        let files = manager
            .list_tracked_files(&repo.bare_dir, &base)
            .await
            .unwrap();
        assert_eq!(
            files.paths,
            ["src/目录 with spaces/example\nfile.ts", "z.txt"]
        );
        assert!(!files.truncated);
        assert!(matches!(
            manager.list_tracked_files(&repo.bare_dir, "HEAD").await,
            Err(WorkspaceError::Git(GitError::InvalidSha { .. }))
        ));
        let _ = manager.shutdown().await;
    }

    /// With its only blocking thread held, a runtime queues a clone but cannot start it.
    #[test]
    fn a_base_stays_while_a_cancelled_provision_still_has_to_clone_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let files: &[(&str, &[u8])] = &[("a.txt", b"a")];
            let (repo, base, head) =
                TestGitRepo::with_pr_branch("acme", "app", "next", files, &[("b.txt", b"b")]);
            let state = repo.root().join("state");
            let manager =
                ReviewerWorkspaceManager::start(&state, repo.git_base_url.clone()).unwrap();
            let slug = RepoSlug::parse("acme/app").unwrap();
            let provision =
                |job| manager.prepare_job_workspace((&slug, 1), (&head, &base), None, job);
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

    #[tokio::test]
    async fn changed_paths_keep_the_old_path_of_a_rename_and_report_a_cut_list() {
        let (repo, base, head) = TestGitRepo::with_pr_branch(
            "acme",
            "app",
            "next",
            &[("contract/a.md", b"same\n")],
            &[("src/目录/b\nc.rs", b"new\n")],
        );
        repo.checkout("next");
        repo.git(&["mv", "contract/a.md", "moved.md"]);
        let renamed = repo.commit_all("rename");
        let blob = repo.git(&["rev-parse", &format!("{renamed}:moved.md")]);
        for batch in 0..4 {
            let entries: Vec<_> = (0..100)
                .map(|file| format!("100644,{blob},{}/{batch}-{file}", "d".repeat(3000)))
                .collect();
            let mut args = vec!["update-index", "--add"];
            for entry in &entries {
                args.extend(["--cacheinfo", entry]);
            }
            repo.git(&args);
        }
        repo.git(&["commit", "-m", "many"]);
        let many = repo.git(&["rev-parse", "HEAD"]);
        repo.push_ref("next");

        let manager =
            ReviewerWorkspaceManager::start(&repo.root().join("state"), repo.git_base_url.clone())
                .unwrap();
        let changed = async |from: &str, to: &str| {
            let changed = manager.changed_paths(&repo.bare_dir, from, to).await;
            changed.map(|changed| (changed.paths, changed.truncated))
        };
        assert_eq!(
            changed(&base, &renamed).await.unwrap(),
            (
                vec![
                    "contract/a.md".to_owned(),
                    "moved.md".to_owned(),
                    "src/目录/b\nc.rs".to_owned()
                ],
                false
            )
        );
        assert_eq!(changed(&head, &head).await.unwrap(), (vec![], false));
        assert!(changed(&base, &many).await.unwrap().1);
        assert!(changed(&base, "HEAD").await.is_err());
        let _ = manager.shutdown().await;
    }

    #[test]
    fn tracked_files_keep_only_complete_utf8_paths() {
        let bytes = b"b/file\0a/file\0bad/\xff\0cut/fi";
        let files = TrackedFiles::from_git_output(bytes, true);
        assert_eq!(files.paths, ["a/file", "b/file"]);
        assert!(files.truncated);
    }
}
