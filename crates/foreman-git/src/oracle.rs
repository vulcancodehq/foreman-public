//! Parallel `git merge-tree --write-tree` conflict oracle operating directly on
//! bare mirrors with zero worktree checkout and zero index mutation.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use foreman_protocol::MergeableLocal;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Handle};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::error::{GitError, GitResult};
use crate::mirror::{
    git_command_error, is_missing_object_stderr, merge_base_in_mirror, run_git_async,
};
use crate::slug::validate_commit_sha;

/// A pull request candidate evaluated against a target base commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictCandidate {
    pub pr_number: u64,
    pub head_sha: String,
}

impl ConflictCandidate {
    /// Creates a candidate for `pr_number` at `head_sha`.
    pub fn new(pr_number: u64, head_sha: impl Into<String>) -> Self {
        Self {
            pr_number,
            head_sha: head_sha.into(),
        }
    }
}

/// Deterministic result of evaluating a PR candidate against `base_sha`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictCheck {
    pub pr_number: u64,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: Option<String>,
    pub mergeable: MergeableLocal,
    pub tree_oid: Option<String>,
    pub conflicting_files: Vec<String>,
}

/// Evaluates mergeability of one or many PR head commits against a base commit
/// directly on a bare git mirror using `git merge-tree --write-tree`.
#[derive(Debug, Clone)]
pub struct ConflictOracle {
    concurrency: usize,
    permits: Arc<Semaphore>,
}

impl Default for ConflictOracle {
    fn default() -> Self {
        static DEFAULT: LazyLock<ConflictOracle> = LazyLock::new(|| {
            let concurrency = std::thread::available_parallelism().map_or(1, |n| n.get());
            ConflictOracle::bounded(concurrency)
        });
        DEFAULT.clone()
    }
}

impl ConflictOracle {
    /// Creates an oracle sharing a process-wide batch limit sized to available parallelism.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an oracle with its own limit on concurrent batch checks, shared by its clones.
    pub fn with_concurrency(concurrency: usize) -> GitResult<Self> {
        Ok(Self::bounded(concurrency.clamp(1, Semaphore::MAX_PERMITS)))
    }

    fn bounded(concurrency: usize) -> Self {
        Self {
            concurrency,
            permits: Arc::new(Semaphore::new(concurrency)),
        }
    }

    /// Evaluates a single candidate commit against `base_sha` on `mirror_path`.
    pub fn check_one(
        &self,
        mirror_path: &Path,
        base_sha: &str,
        candidate: &ConflictCandidate,
    ) -> GitResult<ConflictCheck> {
        let base = validate_commit_sha(base_sha)?;
        run_oracle(Self::check_candidate(mirror_path, &base, candidate))
    }

    async fn check_candidate(
        mirror_path: &Path,
        base: &str,
        candidate: &ConflictCandidate,
    ) -> GitResult<ConflictCheck> {
        let head = validate_commit_sha(&candidate.head_sha)?;
        let merge_base_sha = merge_base_in_mirror(mirror_path, base, &head).await?;
        let Some(merge_base) = merge_base_sha else {
            return Ok(ConflictCheck {
                pr_number: candidate.pr_number,
                base_sha: base.to_owned(),
                head_sha: head,
                merge_base_sha: None,
                mergeable: MergeableLocal::Unknown,
                tree_oid: None,
                conflicting_files: Vec::new(),
            });
        };

        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            "--",
            base,
            &head,
        ];
        let out = run_git_async(mirror_path, &args).await?;
        let parsed = parse_merge_tree_output(&args, &out, base, &head)?;
        Ok(ConflictCheck {
            pr_number: candidate.pr_number,
            base_sha: base.to_owned(),
            head_sha: head,
            merge_base_sha: Some(merge_base),
            mergeable: parsed.mergeable,
            tree_oid: Some(parsed.tree_oid),
            conflicting_files: parsed.conflicting_files,
        })
    }

    /// Evaluates a batch of candidates in parallel against `base_sha`, returning
    /// results deterministically sorted by `pr_number` (then `head_sha`).
    pub fn check_batch(
        &self,
        mirror_path: &Path,
        base_sha: &str,
        candidates: &[ConflictCandidate],
    ) -> GitResult<Vec<ConflictCheck>> {
        let base = validate_commit_sha(base_sha)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        run_oracle(self.check_batch_async(mirror_path, base, candidates))
    }

    async fn check_batch_async(
        &self,
        mirror_path: &Path,
        base: String,
        candidates: &[ConflictCandidate],
    ) -> GitResult<Vec<ConflictCheck>> {
        let mirror = Arc::new(mirror_path.to_path_buf());
        let base = Arc::new(base);
        let spawn = |tasks: &mut JoinSet<_>, (index, candidate): (usize, &ConflictCandidate)| {
            let (mirror, base, permits, candidate) = (
                Arc::clone(&mirror),
                Arc::clone(&base),
                Arc::clone(&self.permits),
                candidate.clone(),
            );
            tasks.spawn(async move {
                let result = async {
                    let _permit = permits
                        .acquire()
                        .await
                        .map_err(|err| GitError::TaskJoin(err.to_string()))?;
                    Self::check_candidate(&mirror, &base, &candidate).await
                }
                .await;
                (index, result)
            });
        };

        let mut tasks = JoinSet::new();
        let mut pending = candidates.iter().enumerate();
        for candidate in pending.by_ref().take(self.concurrency) {
            spawn(&mut tasks, candidate);
        }
        let mut completed = Vec::with_capacity(candidates.len());
        let mut failed = false;
        while let Some(joined) = tasks.join_next().await {
            let (index, result) = joined.map_err(|err| GitError::TaskJoin(err.to_string()))?;
            failed |= result.is_err();
            completed.push((index, result));
            if !failed && let Some(candidate) = pending.next() {
                spawn(&mut tasks, candidate);
            }
        }
        completed.sort_unstable_by_key(|(index, _)| *index);
        let mut results = completed
            .into_iter()
            .map(|(_, result)| result)
            .collect::<GitResult<Vec<_>>>()?;
        results.sort_by(|a, b| {
            a.pr_number
                .cmp(&b.pr_number)
                .then_with(|| a.head_sha.cmp(&b.head_sha))
        });
        Ok(results)
    }

    /// Checks whether `head_sha` merges cleanly with `base_sha` and shares the
    /// exact `expected_merge_base` (`merge_base(base, head) == expected_merge_base && merge_tree == Clean`).
    pub fn is_clean_disjoint_merge(
        &self,
        mirror_path: &Path,
        base_sha: &str,
        head_sha: &str,
        expected_merge_base: &str,
    ) -> GitResult<bool> {
        let base = validate_commit_sha(base_sha)?;
        let head = validate_commit_sha(head_sha)?;
        let expected = validate_commit_sha(expected_merge_base)?;
        let check = self.check_one(mirror_path, &base, &ConflictCandidate::new(0, head))?;
        Ok(check.merge_base_sha.as_deref() == Some(expected.as_str())
            && check.mergeable == MergeableLocal::Clean)
    }
}

fn run_oracle<T: Send>(future: impl Future<Output = GitResult<T>> + Send) -> GitResult<T> {
    let run = || {
        Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(future)
    };
    if Handle::try_current().is_ok() {
        return std::thread::scope(|threads| {
            std::thread::Builder::new()
                .spawn_scoped(threads, run)?
                .join()
                .map_err(|_| GitError::TaskJoin("conflict oracle thread panicked".into()))?
        });
    }
    run()
}

#[derive(Debug)]
struct ParsedMergeTree {
    mergeable: MergeableLocal,
    tree_oid: String,
    conflicting_files: Vec<String>,
}

fn parse_merge_tree_output(
    args: &[&str],
    out: &std::process::Output,
    base: &str,
    head: &str,
) -> GitResult<ParsedMergeTree> {
    let code = out.status.code();
    match code {
        Some(0) | Some(1) => parse_merge_tree_z_stdout(code == Some(0), &out.stdout),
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

fn parse_merge_tree_z_stdout(is_clean: bool, stdout: &[u8]) -> GitResult<ParsedMergeTree> {
    let mut parts = stdout.split(|&b| b == 0);
    let first = parts.next().ok_or_else(|| GitError::UnexpectedGitOutput {
        command: "merge-tree",
        detail: "empty stdout".to_string(),
    })?;
    let raw_oid = std::str::from_utf8(first)
        .map_err(|_| GitError::UnexpectedGitOutput {
            command: "merge-tree",
            detail: "tree OID is not valid UTF-8".to_string(),
        })?
        .trim();
    let tree_oid = validate_commit_sha(raw_oid).map_err(|_| GitError::UnexpectedGitOutput {
        command: "merge-tree",
        detail: format!("expected 40-hex tree OID, got {raw_oid:?}"),
    })?;

    if is_clean {
        return Ok(ParsedMergeTree {
            mergeable: MergeableLocal::Clean,
            tree_oid,
            conflicting_files: Vec::new(),
        });
    }

    let mut conflicting_files = Vec::new();
    for entry in parts {
        if entry.is_empty() {
            break;
        }
        conflicting_files.push(String::from_utf8_lossy(entry).into_owned());
    }
    conflicting_files.sort();
    conflicting_files.dedup();

    Ok(ParsedMergeTree {
        mergeable: MergeableLocal::Conflicting,
        tree_oid,
        conflicting_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_z_output_with_special_filenames_and_dedupes() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(oid.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(b"dir/file \"quoted\" name.txt");
        bytes.push(0);
        bytes.extend_from_slice(b"line\nbreak.txt");
        bytes.push(0);
        bytes.extend_from_slice(b"dir/file \"quoted\" name.txt");
        bytes.push(0);
        bytes.push(0);
        bytes.extend_from_slice(b"ignored trailing message");

        let parsed = parse_merge_tree_z_stdout(false, &bytes).expect("parse conflict output");
        assert_eq!(parsed.mergeable, MergeableLocal::Conflicting);
        assert_eq!(parsed.tree_oid, oid);
        assert_eq!(
            parsed.conflicting_files,
            vec![
                "dir/file \"quoted\" name.txt".to_string(),
                "line\nbreak.txt".to_string(),
            ]
        );
    }

    #[test]
    fn rejects_invalid_tree_oid() {
        let err = parse_merge_tree_z_stdout(true, b"not-a-sha\0").unwrap_err();
        assert!(matches!(
            err,
            GitError::UnexpectedGitOutput {
                command: "merge-tree",
                ..
            }
        ));
    }
}
