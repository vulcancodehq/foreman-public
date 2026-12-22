use std::os::unix::fs::MetadataExt;

use super::*;

const LOCAL_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

impl MirrorManager {
    /// Imports a commit from an authenticated, read-only local bare repository.
    /// The caller must validate ownership and containment of the source path.
    pub async fn import_local_commit(
        &self,
        slug: &RepoSlug,
        sha: &str,
        source: &Path,
    ) -> GitResult<bool> {
        let sha = validate_commit_sha(sha)?;
        let root = self.root.clone();
        let repo = slug.canonical();
        let source = source.to_owned();
        self.with_repo_lock(slug, move |mut cancel| async move {
            let owner = ensure_symlink_free_dir(&root, &[MIRRORS_DIR, repo.owner()])?;
            let target = mirror_path_under(&root, &repo);
            let existing = mirror_metadata(&target)?.is_some();
            if existing {
                let meta = fs::symlink_metadata(&target)?;
                if !meta.is_dir()
                    || meta.uid() != nix::unistd::geteuid().as_raw()
                    || meta.mode() & 0o022 != 0
                {
                    return Err(GitError::DestinationExists { path: target });
                }
                require_bare(&target, None, &mut cancel).await?;
                if local_has_commit(&target, &sha, &mut cancel).await? {
                    return Ok(false);
                }
            }
            let config = local_source_config(&root, &source, &mut cancel).await?;
            require_bare(&source, Some(config.path()), &mut cancel).await?;
            if !existing {
                let staging = owner.join(format!(".mirror-{}", Uuid::new_v4()));
                let args = ["init", "--quiet", "--bare", "--template="];
                let mut cmd = local_git();
                cmd.args(args).arg(&staging);
                let initialized = local_output(cmd, &mut cancel, &args).await.and_then(|_| {
                    fs::rename(&staging, &target).map_err(|error| GitError::io_path(&target, error))
                });
                if initialized.is_err() {
                    remove_staging_async(staging).await;
                }
                initialized?;
            }
            let args = [
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--",
            ];
            let mut fetch = local_git();
            fetch
                .env("GIT_CONFIG_GLOBAL", config.path())
                .arg("--git-dir")
                .arg(&target)
                .args(args)
                .arg(&source)
                .arg(&sha);
            local_output(fetch, &mut cancel, &args).await?;
            if !local_has_commit(&target, &sha, &mut cancel).await? {
                return Err(GitError::ObjectNotFound { object: sha });
            }
            Ok(true)
        })
        .await
    }
}

async fn local_source_config(
    root: &Path,
    source: &Path,
    cancel: &mut oneshot::Receiver<()>,
) -> GitResult<EphemeralGitConfig> {
    let config = EphemeralGitConfig::write(root, ".local-fetch", "git", "")?;
    let args = ["config", "--file"];
    let mut cmd = local_git();
    cmd.args(args)
        .arg(config.path())
        .arg("safe.directory")
        .arg(source);
    // The local upload-pack child can discard command-line config but inherits GIT_CONFIG_GLOBAL.
    local_output(cmd, cancel, &args).await?;
    Ok(config)
}

fn local_git() -> TokioCommand {
    let mut cmd = scrubbed_git_std_cmd();
    cmd.current_dir("/")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.file.allow=always",
            "-c",
            "transfer.fsckObjects=true",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "gc.auto=0",
        ]);
    TokioCommand::from(cmd)
}

async fn require_bare(
    path: &Path,
    config: Option<&Path>,
    cancel: &mut oneshot::Receiver<()>,
) -> GitResult<()> {
    let args = ["rev-parse", "--is-bare-repository"];
    let out = local_output(bare_probe(path, config, &args), cancel, &args).await?;
    if out.stdout != b"true\n" {
        return Err(GitError::UnexpectedGitOutput {
            command: "rev-parse --is-bare-repository",
            detail: format!("expected a bare repository at {}", path.display()),
        });
    }
    Ok(())
}

fn bare_probe(path: &Path, config: Option<&Path>, args: &[&str]) -> TokioCommand {
    let mut cmd = local_git();
    if let Some(config) = config {
        cmd.env("GIT_CONFIG_GLOBAL", config);
    }
    cmd.arg("--git-dir").arg(path).args(args);
    cmd
}

async fn local_has_commit(
    path: &Path,
    sha: &str,
    cancel: &mut oneshot::Receiver<()>,
) -> GitResult<bool> {
    let mut cmd = local_git();
    cmd.arg("--git-dir")
        .arg(path)
        .args(["cat-file", "-t", "--", sha]);
    let (out, _) = run_git_with_limits(
        cmd,
        cancel,
        LOCAL_FETCH_TIMEOUT,
        (64, Overflow::Reject("git stdout")),
        (64 * 1024, Overflow::Reject("git stderr")),
    )
    .await?;
    Ok(out.status.success() && out.stdout == b"commit\n")
}

async fn local_output(
    cmd: TokioCommand,
    cancel: &mut oneshot::Receiver<()>,
    args: &[&str],
) -> GitResult<Output> {
    let (out, _) = run_git_with_limits(
        cmd,
        cancel,
        LOCAL_FETCH_TIMEOUT,
        (64 * 1024, Overflow::Reject("git stdout")),
        (64 * 1024, Overflow::Reject("git stderr")),
    )
    .await?;
    ensure_success(&out, args)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bare_probes_scope_global_config_to_the_validated_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().canonicalize().unwrap().join("source mirror.git");
        let mut init = local_git();
        init.args(["init", "--quiet", "--bare", "--template="])
            .arg(&source);
        assert!(init.status().await.unwrap().success());
        let (_send, mut cancel) = oneshot::channel();
        let config = local_source_config(dir.path(), &source, &mut cancel)
            .await
            .unwrap();
        let args = ["config", "--global", "--get-all", "safe.directory"];
        for (scope, current) in [(Some(config.path()), Some(source.as_path())), (None, None)] {
            let mut probe = bare_probe(&source, scope, &args);
            let out = probe.output().await.unwrap();
            if let Some(path) = current {
                assert!(out.status.success());
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout).trim_end(),
                    path.to_str().unwrap()
                );
            } else {
                assert_eq!(out.status.code(), Some(1));
                assert!(out.stdout.is_empty());
            }
            require_bare(&source, scope, &mut cancel).await.unwrap();
        }
    }
}
