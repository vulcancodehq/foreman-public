//! Isolated temporary bare-origin + working-tree Git repository builder for tests.

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use url::Url;

use crate::fixture;

/// Runs `git` with isolated environment (no ambient git overrides, no system/global config,
/// no GPG signing, no terminal prompt) and returns trimmed stdout.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Foreman Test")
        .env("GIT_AUTHOR_EMAIL", "test@foreman.local")
        .env("GIT_COMMITTER_NAME", "Foreman Test")
        .env("GIT_COMMITTER_EMAIL", "test@foreman.local");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        cmd.env_remove(key);
    }
    let out = fixture(
        cmd.args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .output(),
        "spawn git",
    );
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Self-cleaning bare origin + working checkout for local git tests.
pub struct TestGitRepo {
    tmp: TempDir,
    pub bare_dir: PathBuf,
    pub work_dir: PathBuf,
    pub git_base_url: Url,
}

impl TestGitRepo {
    /// Creates an empty bare `origin.git` and an initialized `work/` checkout on `main`.
    pub fn empty() -> Self {
        let tmp = fixture(TempDir::new(), "create git tempdir");
        let bare_dir = tmp.path().join("origin.git");
        Self::init_at(tmp, bare_dir)
    }

    /// Creates a bare `<tmp>/<owner>/<name>.git` and `work/` checkout so `git_base_url`
    /// resolves `<owner>/<name>.git` directly.
    pub fn named(owner: &str, name: &str) -> Self {
        let tmp = fixture(TempDir::new(), "create git tempdir");
        let bare_dir = tmp.path().join(owner).join(format!("{name}.git"));
        Self::init_at(tmp, bare_dir)
    }

    fn init_at(tmp: TempDir, bare_dir: PathBuf) -> Self {
        let work_dir = tmp.path().join("work");
        fixture(fs::create_dir_all(&bare_dir), "create bare dir");
        fixture(fs::create_dir_all(&work_dir), "create work dir");
        git(&bare_dir, &["init", "--bare", "-b", "main"]);
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@foreman.local"],
            &["config", "user.name", "Foreman Test"],
            &["config", "commit.gpgsign", "false"],
            &[
                "remote",
                "add",
                "origin",
                fixture(
                    bare_dir.to_str().ok_or(&bare_dir),
                    "git origin must be UTF-8",
                ),
            ],
        ] {
            git(&work_dir, args);
        }
        let git_base_url = fixture(
            Url::from_directory_path(tmp.path()).map_err(|()| tmp.path()),
            "create git file URL",
        );
        Self {
            tmp,
            bare_dir,
            work_dir,
            git_base_url,
        }
    }

    /// Creates a named repo with an initial `main` commit and a pushed feature branch commit,
    /// returning `(repo, initial_base_sha, pr_head_sha)`.
    pub fn with_pr_branch(
        owner: &str,
        name: &str,
        branch: &str,
        initial_files: &[(&str, &[u8])],
        pr_files: &[(&str, &[u8])],
    ) -> (Self, String, String) {
        let repo = Self::named(owner, name);
        for (rel, data) in initial_files {
            repo.write_file(rel, data);
        }
        let base_sha = repo.commit_all("initial");
        repo.push_ref("main");
        repo.checkout_new_branch(branch, None);
        for (rel, data) in pr_files {
            repo.write_file(rel, data);
        }
        let pr_head_sha = repo.commit_all("pr change");
        repo.push_ref(branch);
        (repo, base_sha, pr_head_sha)
    }

    pub fn root(&self) -> &Path {
        self.tmp.path()
    }

    pub fn origin_url(&self) -> &str {
        fixture(
            self.bare_dir.to_str().ok_or(&self.bare_dir),
            "git origin must be UTF-8",
        )
    }

    pub fn base_url_str(&self) -> String {
        self.git_base_url.as_str().trim_end_matches('/').to_owned()
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.work_dir, args)
    }

    pub fn write_file(&self, rel: &str, content: &[u8]) {
        let path = self.work_dir.join(rel);
        if let Some(parent) = path.parent() {
            fixture(fs::create_dir_all(parent), "create parent dirs");
        }
        fixture(fs::write(&path, content), "write file");
    }

    pub fn write_exec_file(&self, rel: &str, content: &[u8]) {
        self.write_file(rel, content);
        fixture(
            fs::set_permissions(self.work_dir.join(rel), Permissions::from_mode(0o755)),
            "chmod 755",
        );
    }

    pub fn add_symlink(&self, rel: &str, target: &str) {
        let path = self.work_dir.join(rel);
        if let Some(parent) = path.parent() {
            fixture(fs::create_dir_all(parent), "create parent dirs");
        }
        fixture(symlink(target, &path), "create symlink");
    }

    pub fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn commit_file(&self, rel: &str, content: &[u8], message: &str) -> String {
        self.write_file(rel, content);
        self.commit_all(message)
    }

    pub fn push_ref(&self, refspec: &str) {
        self.git(&["push", "origin", refspec]);
    }

    pub fn checkout(&self, name: &str) {
        self.git(&["checkout", name]);
    }

    pub fn checkout_new_branch(&self, name: &str, start_point: Option<&str>) {
        match start_point {
            Some(sp) => self.git(&["checkout", "-b", name, sp]),
            None => self.git(&["checkout", "-b", name]),
        };
    }

    pub fn commit_on_branch(&self, branch: &str, rel: &str, content: &[u8], msg: &str) -> String {
        self.checkout(branch);
        let sha = self.commit_file(rel, content, msg);
        self.push_ref(branch);
        sha
    }

    pub fn fast_forward(&self, target_branch: &str, from_branch: &str) -> String {
        self.checkout(target_branch);
        self.git(&["merge", "--ff-only", from_branch]);
        let sha = self.git(&["rev-parse", "HEAD"]);
        self.push_ref(target_branch);
        sha
    }
}
