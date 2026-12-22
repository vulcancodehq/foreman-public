use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;

use foreman_protocol::fs::is_trusted_ancestor_meta;

use super::*;

pub(crate) enum MirrorRead {
    Owned(PathBuf),
    Trusted(PathBuf),
}

impl MirrorManager {
    pub(crate) fn read_mirror(&self, slug: &RepoSlug) -> GitResult<MirrorRead> {
        MirrorRead::under(
            self.root(),
            self.require_existing_mirror(slug)?,
            nix::unistd::geteuid().as_raw(),
            self.trusted_owner_uid,
        )
    }
}

impl MirrorRead {
    pub(crate) fn owned(path: &Path, slug: &RepoSlug) -> GitResult<Self> {
        require_existing_mirror_path(path, slug)?;
        Self::under(path, path.to_owned(), nix::unistd::geteuid().as_raw(), None)
    }

    fn under(root: &Path, path: PathBuf, uid: u32, trusted_owner: Option<u32>) -> GitResult<Self> {
        let owner = fs::symlink_metadata(&path)
            .map_err(|error| GitError::io_path(&path, error))?
            .uid();
        if owner == uid {
            return Ok(Self::Owned(path));
        }
        if trusted_owner != Some(owner) {
            return Err(untrusted(&path));
        }
        validate_external_mirror(root, &path, owner)?;
        Ok(Self::Trusted(path))
    }

    pub(crate) fn command(&self, args: &[&str]) -> TokioCommand {
        match self {
            Self::Owned(path) => build_git_cmd(path, args),
            Self::Trusted(path) => {
                let mut safe_directory = OsString::from("safe.directory=");
                safe_directory.push(path);
                let mut cmd = scrubbed_git_std_cmd();
                cmd.current_dir("/")
                    .env("GIT_ALLOW_PROTOCOL", "")
                    .env("GIT_NO_LAZY_FETCH", "1")
                    .args(["-c", "core.fsmonitor=false", "-c"])
                    .arg(safe_directory)
                    .arg("--git-dir")
                    .arg(path)
                    .args(args);
                TokioCommand::from(cmd)
            }
        }
    }

    pub(crate) async fn has_commit(&self, sha: &str) -> GitResult<bool> {
        check_commit_type(self.command(&["cat-file", "-t", "--", sha])).await
    }
}

fn validate_external_mirror(root: &Path, path: &Path, uid: u32) -> GitResult<()> {
    if !path.is_absolute() || !path.starts_with(root) {
        return Err(untrusted(path));
    }
    let mut verified = PathBuf::new();
    for component in path.components() {
        verified.push(component);
        if verified.starts_with(root) {
            validate_entry(&verified, uid, true)?;
        } else if !mirror_metadata(&verified)?.is_some_and(|meta| {
            meta.is_dir()
                && is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), Some(uid))
        }) {
            return Err(untrusted(&verified));
        }
    }
    if fs::canonicalize(path).map_err(|error| GitError::io_path(path, error))? != path {
        return Err(untrusted(path));
    }
    for (name, dir) in [
        ("HEAD", false),
        ("config", false),
        ("objects", true),
        ("refs", true),
    ] {
        validate_entry(&path.join(name), uid, dir)?;
    }
    Ok(())
}

fn validate_entry(path: &Path, uid: u32, dir: bool) -> GitResult<()> {
    if !mirror_metadata(path)?.is_some_and(|meta| {
        meta.uid() == uid
            && meta.mode() & 0o022 == 0
            && if dir { meta.is_dir() } else { meta.is_file() }
    }) {
        return Err(untrusted(path));
    }
    Ok(())
}

fn untrusted(path: &Path) -> GitError {
    GitError::io_path(
        path,
        io::Error::new(
            ErrorKind::PermissionDenied,
            "untrusted mirror ownership or path",
        ),
    )
}

#[cfg(test)]
mod tests {
    use foreman_test_support::TestGitRepo;

    use super::*;

    #[tokio::test]
    async fn read_only_config_accepts_only_the_validated_founder_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = TestGitRepo::empty();
        let slug = RepoSlug::parse("acme/shared").unwrap();
        let mirror = MirrorManager::new(&root)
            .ensure_mirror(&slug, git.origin_url())
            .await
            .unwrap();
        let founder = fs::metadata(&mirror).unwrap().uid();
        let diagnostic = founder.wrapping_add(1);

        for (euid, trusted_uid, expected) in
            [(founder, None, false), (diagnostic, Some(founder), true)]
        {
            let reader = MirrorRead::under(&root, mirror.clone(), euid, trusted_uid).unwrap();
            let mut cmd = reader.command(&["config", "--get-all", "safe.directory"]);
            let out = cmd.output().await.unwrap();
            assert_eq!(out.status.success(), expected);
            if expected {
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout).trim_end(),
                    mirror.to_str().unwrap()
                );
            } else {
                assert!(out.stdout.is_empty());
            }
        }
        assert!(MirrorRead::under(&root, mirror.clone(), diagnostic, None).is_err());
        assert!(MirrorRead::under(&root, mirror.clone(), diagnostic, Some(diagnostic)).is_err());

        let owner_dir = mirror.parent().unwrap();
        let original = fs::metadata(owner_dir).unwrap().permissions();
        fs::set_permissions(owner_dir, Permissions::from_mode(0o775)).unwrap();
        let writable = MirrorRead::under(&root, mirror.clone(), diagnostic, Some(founder));
        fs::set_permissions(owner_dir, original).unwrap();
        assert!(writable.is_err());

        let alias = mirror.with_file_name("alias.git");
        std::os::unix::fs::symlink(&mirror, &alias).unwrap();
        assert!(MirrorRead::under(&root, alias, diagnostic, Some(founder)).is_err());
        let config = mirror.join("config");
        let original = mirror.join("config-original");
        fs::rename(&config, &original).unwrap();
        std::os::unix::fs::symlink(&original, &config).unwrap();
        assert!(matches!(
            MirrorRead::under(&root, mirror, diagnostic, Some(founder)),
            Err(GitError::SymlinkNotAllowed { path }) if path == config
        ));
    }
}
