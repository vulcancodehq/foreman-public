use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::is_trusted_ancestor_meta;
use foreman_protocol::diag::{SyncMirrorParams, SyncMirrorResponse};
use foreman_protocol::{RpcError, is_zero_sha, validate_commit_sha};

use super::{DiagWorkspaceManager, MirrorManager, RepoSlug};
use crate::rpc::{ERR_INVALID_PARAMS, ERR_WORKSPACE_ERROR};

impl DiagWorkspaceManager {
    pub(crate) async fn sync_mirror(
        &self,
        params: SyncMirrorParams,
        founder_uid: u32,
        diag_home: &Path,
    ) -> Result<SyncMirrorResponse, RpcError> {
        let slug = RepoSlug::parse(&params.repo)
            .map_err(|error| RpcError::new(ERR_INVALID_PARAMS, error.to_string()))?;
        let sha = validate_commit_sha(&params.commit_sha)
            .filter(|sha| !is_zero_sha(sha))
            .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "invalid nonzero commit SHA"))?;
        let root = Path::new(&params.source_mirror_root);
        if !root.is_absolute()
            || params.source_mirror_root.contains('\0')
            || root
                .components()
                .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
        {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "invalid absolute source mirror root",
            ));
        }
        let root: PathBuf = root.components().collect();
        let source = MirrorManager::new(&root).mirror_path(&slug);
        validate_source(&root, &source, founder_uid)?;
        let home = fs::canonicalize(diag_home).unwrap_or_else(|_| diag_home.to_owned());
        if [home.as_path(), self.workspaces_root(), self.mirrors.root()]
            .iter()
            .any(|private| source.starts_with(private) || root.starts_with(private))
        {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "source overlaps a diagnostic root",
            ));
        }
        let synced = self
            .mirrors
            .import_local_commit(&slug, &sha, &source)
            .await
            .map_err(|error| RpcError::new(ERR_WORKSPACE_ERROR, error.to_string()))?;
        Ok(SyncMirrorResponse {
            synced,
            already_present: !synced,
        })
    }
}

fn validate_source(root: &Path, source: &Path, uid: u32) -> Result<(), RpcError> {
    let invalid = |path: &Path| {
        RpcError::new(
            ERR_INVALID_PARAMS,
            format!("untrusted source mirror directory {}", path.display()),
        )
    };
    let mut path = PathBuf::new();
    for part in source.components() {
        path.push(part);
        let meta = fs::symlink_metadata(&path).map_err(|_| invalid(&path))?;
        let trusted = if path.starts_with(root) {
            meta.uid() == uid && meta.mode() & 0o022 == 0
        } else {
            is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), Some(uid))
        };
        if !meta.is_dir() || !trusted {
            return Err(invalid(&path));
        }
    }
    for (name, dir) in [
        ("HEAD", false),
        ("config", false),
        ("objects", true),
        ("refs", true),
    ] {
        let path = source.join(name);
        let meta = fs::symlink_metadata(&path).map_err(|_| invalid(&path))?;
        if (dir && !meta.is_dir())
            || (!dir && !meta.is_file())
            || meta.uid() != uid
            || meta.mode() & 0o022 != 0
        {
            return Err(invalid(&path));
        }
    }
    Ok(())
}
