use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{IpcError, UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::diag::{SyncMirrorParams, SyncMirrorResponse};
use foreman_protocol::{ERR_SHUTTING_DOWN, ProtocolError, SocketEndpoint};
use foreman_store::RepoRecord;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::OnceCell;

use crate::error::{ERR_UNAVAILABLE, ForemandError, ForemandResult};
use crate::lifecycle::LaneLifecycle;

const MIRROR_SYNC_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sidecar {
    Qa,
    Diagnostic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultKind {
    Unreachable,
    UnknownAnswer,
}

/// Why no answer of a sidecar can be used. An error that the sidecar itself reports is not one.
#[derive(Debug)]
pub(crate) struct SidecarFault {
    sidecar: Sidecar,
    kind: FaultKind,
    cause: String,
}

impl fmt::Display for SidecarFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason(), self.cause)
    }
}

impl std::error::Error for SidecarFault {}

impl From<SidecarFault> for ForemandError {
    fn from(fault: SidecarFault) -> Self {
        io::Error::other(fault).into()
    }
}

impl SidecarFault {
    pub(super) fn new(sidecar: Sidecar, kind: FaultKind, cause: impl fmt::Display) -> Self {
        Self {
            sidecar,
            kind,
            cause: cause.to_string(),
        }
    }

    pub(super) fn of_call(sidecar: Sidecar, error: &IpcError) -> Option<Self> {
        let kind = match error {
            IpcError::Remote { code, .. }
                if matches!(code.as_str(), ERR_SHUTTING_DOWN | ERR_UNAVAILABLE) =>
            {
                FaultKind::Unreachable
            }
            IpcError::Remote { .. } => return None,
            IpcError::Protocol(ProtocolError::Io(_) | ProtocolError::TruncatedFrame { .. }) => {
                FaultKind::Unreachable
            }
            IpcError::Protocol(_)
            | IpcError::UnsupportedVersion { .. }
            | IpcError::MismatchedId { .. }
            | IpcError::UnexpectedStream
            | IpcError::UnexpectedNonStream
            | IpcError::MalformedResponse(_) => FaultKind::UnknownAnswer,
            _ => FaultKind::Unreachable,
        };
        Some(Self::new(sidecar, kind, error))
    }

    /// Like [`Self::of_call`], for a call that runs a job. A connection lost during the job is a
    /// failure of that job, and the next call shows whether the sidecar is still there.
    pub(super) fn of_job(sidecar: Sidecar, error: &IpcError) -> Option<Self> {
        let refused = matches!(
            error,
            IpcError::Connect { .. } | IpcError::PeerUidMismatch { .. }
        );
        Self::of_call(sidecar, error)
            .filter(|fault| refused || fault.kind == FaultKind::UnknownAnswer)
    }

    pub(super) fn find(error: &ForemandError) -> Option<&Self> {
        match error {
            ForemandError::Io(error) => error.get_ref()?.downcast_ref(),
            _ => None,
        }
    }

    /// Stays the same however the fault shows, so that retries hold a pull request only once.
    pub(crate) const fn reason(&self) -> &'static str {
        hold_reason(self.sidecar, self.kind)
    }
}

pub(crate) const fn hold_reason(sidecar: Sidecar, kind: FaultKind) -> &'static str {
    match (sidecar, kind) {
        (Sidecar::Qa, FaultKind::Unreachable) => "foreman-qad is unreachable",
        (Sidecar::Qa, FaultKind::UnknownAnswer) => {
            "foreman-qad answered with a state that foremand does not know"
        }
        (Sidecar::Diagnostic, FaultKind::Unreachable) => "foreman-diagd is unreachable",
        (Sidecar::Diagnostic, FaultKind::UnknownAnswer) => {
            "foreman-diagd answered with a state that foremand does not know"
        }
    }
}

pub(super) fn diagnostic_error(error: IpcError) -> ForemandError {
    SidecarFault::of_call(Sidecar::Diagnostic, &error)
        .map_or_else(|| io::Error::other(error).into(), Into::into)
}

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
                    .map_err(|error| {
                        SidecarFault::new(Sidecar::Diagnostic, FaultKind::Unreachable, error)
                    })?;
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
#[serde(rename_all = "snake_case")]
pub(super) enum PingStatus {
    Ok,
}

#[derive(Deserialize)]
struct DiagnosticPing {
    #[serde(rename = "status")]
    _status: Option<PingStatus>,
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
        .map_err(diagnostic_error)?;
    if !ping.mirror_root.is_absolute() {
        let cause = "invalid mirror root";
        return Err(SidecarFault::new(Sidecar::Diagnostic, FaultKind::UnknownAnswer, cause).into());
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
            .map_err(diagnostic_error)?;
        if response.synced == response.already_present {
            let cause = format!("diagnostic daemon did not confirm commit {sha}");
            return Err(
                SidecarFault::new(Sidecar::Diagnostic, FaultKind::UnknownAnswer, cause).into(),
            );
        }
    }
    Ok(())
}
