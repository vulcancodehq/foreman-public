use std::io;
use std::path::PathBuf;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::SocketEndpoint;
use foreman_protocol::diag::{SyncMirrorParams, SyncMirrorResponse};
use foreman_store::RepoRecord;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::OnceCell;

use crate::error::{ForemandError, ForemandResult};
use crate::lifecycle::LaneLifecycle;

const MIRROR_SYNC_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) struct DiagnosticSidecar {
    path: PathBuf,
    pool: OnceCell<UnixRpcPool>,
}

impl DiagnosticSidecar {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            pool: OnceCell::new(),
        }
    }

    pub(super) async fn pool(&self) -> ForemandResult<&UnixRpcPool> {
        self.pool
            .get_or_try_init(|| async {
                let uid = resolve_sidecar_expected_peer_uid(&self.path, SocketEndpoint::Diag, None)
                    .map_err(io::Error::other)?;
                Ok(UnixRpcPool::new(
                    self.path.clone(),
                    UnixRpcPoolConfig {
                        max_idle: 2,
                        timeout: Duration::from_secs(5),
                        expected_peer_uid: Some(uid),
                        ..Default::default()
                    },
                ))
            })
            .await
    }
}

#[derive(Deserialize)]
struct DiagnosticPing {
    mirror_root: PathBuf,
}

pub(super) async fn handoff_mirror(
    lifecycle: &LaneLifecycle,
    record: &RepoRecord,
    commits: &[&str],
    pool: &UnixRpcPool,
) -> ForemandResult<()> {
    let slug = RepoSlug::parse(&record.repo)?;
    let mut missing = Vec::new();
    for &sha in commits {
        if !lifecycle
            .has_mirror_commit(&slug, sha)
            .await
            .unwrap_or(false)
        {
            missing.push(sha);
        }
    }
    if !missing.is_empty() {
        let remote = format!("https://github.com/{}.git", slug.as_str());
        lifecycle
            .ensure_and_fetch_mirror(&slug, record.checkout_path.as_deref().or(Some(&remote)))
            .await?;
        for sha in missing {
            if !lifecycle.has_mirror_commit(&slug, sha).await? {
                return Err(ForemandError::NotFound {
                    entity: "commit in mirror",
                    key: sha.into(),
                });
            }
        }
    }
    let ping: DiagnosticPing = pool
        .call_typed_idempotent("diag.ping", json!({}))
        .await
        .map_err(io::Error::other)?;
    if !ping.mirror_root.is_absolute() {
        return Err(io::Error::other("diagnostic daemon returned an invalid mirror root").into());
    }
    let peer_uid = pool
        .config()
        .expected_peer_uid
        .ok_or_else(|| io::Error::other("diagnostic socket has no authenticated peer UID"))?;
    let source = lifecycle.diagnostic_mirror_root(peer_uid).await?;
    if ping.mirror_root == source {
        return Ok(());
    }
    let source_mirror_root = source
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("founder mirror root is not UTF-8"))?;
    for &sha in commits {
        let response: SyncMirrorResponse = pool
            .call_typed_with_timeout(
                "diag.sync_mirror",
                serde_json::to_value(SyncMirrorParams {
                    repo: slug.as_str().into(),
                    commit_sha: sha.into(),
                    source_mirror_root: source_mirror_root.clone(),
                })?,
                MIRROR_SYNC_TIMEOUT,
            )
            .await
            .map_err(io::Error::other)?;
        if response.synced == response.already_present {
            return Err(io::Error::other(format!(
                "diagnostic daemon did not confirm commit {sha}"
            ))
            .into());
        }
    }
    Ok(())
}
