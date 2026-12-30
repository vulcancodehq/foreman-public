//! Sidecar Unix-socket reachability probing (`broker`, `relay`, `reviewer`, `qa-lane`,
//! `qa-founder`, `diag`) and conversion helpers between `foreman-store` sidecar rows and
//! `foreman-contract` snapshot types.

use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_contract::health::{ReleaseSource, WatchCheck, WatchCommit};
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_protocol::{
    BROKER_SOCKET, DIAG_SOCKET, QA_FOUNDER_SOCKET, QA_LANE_SOCKET, RELAY_SOCKET, REVIEWER_SOCKET,
    SocketEndpoint,
};
pub use foreman_protocol::{SidecarHealthState, SidecarProbe};
use foreman_store::RepoRecord;
pub use foreman_store::{
    MAX_CHECKS_PER_COMMIT, MAX_MAIN_HEALTH_COMMITS, PrAttentionTimestamp, StoredCommitCheck,
    StoredMainHealthCommit, StoredPrFiles,
};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

pub const DEFAULT_SIDECAR_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarEndpoints {
    pub broker: PathBuf,
    pub relay: PathBuf,
    pub reviewer: PathBuf,
    pub qa_lane: PathBuf,
    pub qa_founder: PathBuf,
    pub diag: PathBuf,
}

impl Default for SidecarEndpoints {
    fn default() -> Self {
        Self {
            broker: PathBuf::from(BROKER_SOCKET),
            relay: PathBuf::from(RELAY_SOCKET),
            reviewer: PathBuf::from(REVIEWER_SOCKET),
            qa_lane: PathBuf::from(QA_LANE_SOCKET),
            qa_founder: PathBuf::from(QA_FOUNDER_SOCKET),
            diag: PathBuf::from(DIAG_SOCKET),
        }
    }
}

impl SidecarEndpoints {
    pub fn with_broker(broker_socket: impl Into<PathBuf>) -> Self {
        Self {
            broker: broker_socket.into(),
            ..Self::default()
        }
    }

    /// Places every sidecar socket directly inside `dir`.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            broker: SocketEndpoint::Broker.path_in(dir),
            relay: SocketEndpoint::Relay.path_in(dir),
            reviewer: SocketEndpoint::Reviewer.path_in(dir),
            qa_lane: SocketEndpoint::QaLane.path_in(dir),
            qa_founder: SocketEndpoint::QaFounder.path_in(dir),
            diag: SocketEndpoint::Diag.path_in(dir),
        }
    }
}

/// Probes whether a sidecar Unix socket exists and accepts connections (socket-accept liveness;
/// RPC-level health is queried separately via `BrokerClient::ping` where applicable).
pub async fn probe_sidecar_socket(name: &str, path: &Path, timeout: Duration) -> SidecarProbe {
    let state = match tokio::fs::symlink_metadata(path).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound => SidecarHealthState::Missing,
        Err(e) => SidecarHealthState::Unreachable {
            reason: e.to_string(),
        },
        Ok(m) if !m.file_type().is_socket() => SidecarHealthState::Unreachable {
            reason: "not a Unix domain socket".to_owned(),
        },
        Ok(_) => match tokio::time::timeout(timeout, UnixStream::connect(path)).await {
            Ok(Ok(_)) => SidecarHealthState::Reachable,
            Ok(Err(e)) => SidecarHealthState::Unreachable {
                reason: e.to_string(),
            },
            Err(_) => SidecarHealthState::Unreachable {
                reason: "connect timed out".to_owned(),
            },
        },
    };
    SidecarProbe {
        name: name.to_owned(),
        socket_path: path.to_path_buf(),
        state,
    }
}

/// Probes every sidecar, and the two Visual QA sockets only with `visual_qa`.
pub async fn probe_all_sidecars(
    ep: &SidecarEndpoints,
    timeout: Duration,
    visual_qa: bool,
) -> Vec<SidecarProbe> {
    let qa = async {
        if !visual_qa {
            return Vec::new();
        }
        let (lane, founder) = tokio::join!(
            probe_sidecar_socket("qa-lane", &ep.qa_lane, timeout),
            probe_sidecar_socket("qa-founder", &ep.qa_founder, timeout),
        );
        vec![lane, founder]
    };
    let (broker, relay, reviewer, qa, diag) = tokio::join!(
        probe_sidecar_socket("broker", &ep.broker, timeout),
        probe_sidecar_socket("relay", &ep.relay, timeout),
        probe_sidecar_socket("reviewer", &ep.reviewer, timeout),
        qa,
        probe_sidecar_socket("diag", &ep.diag, timeout),
    );
    let mut probes = vec![broker, relay, reviewer];
    probes.extend(qa);
    probes.push(diag);
    probes
}

/// The release source that a sync detected, with the commit and configuration it was read from.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredReleaseSource {
    pub(crate) commit: String,
    pub(crate) config_sha: Option<String>,
    pub(crate) source: ReleaseSource,
}

impl StoredReleaseSource {
    pub(crate) fn read(repo: &RepoRecord) -> Option<Self> {
        serde_json::from_str(repo.release_source_json.as_deref()?).ok()
    }
}

/// Ignores a source detected under another configuration, whose health checks it may contain.
pub(crate) fn detected_release_source(repo: &RepoRecord) -> Option<ReleaseSource> {
    StoredReleaseSource::read(repo)
        .filter(|stored| stored.config_sha == repo.config_sha)
        .map(|stored| stored.source)
}

pub(crate) fn main_commits_from_stored(commits: Vec<StoredMainHealthCommit>) -> Vec<MainCommit> {
    commits
        .into_iter()
        .map(|c| MainCommit {
            oid: c.oid,
            checks: c
                .checks
                .into_iter()
                .map(|chk| SnapshotCheck {
                    name: chk.name,
                    state: chk.state,
                    issuer: chk.issuer,
                    run: chk.run,
                    job: chk.job,
                    url: chk.url,
                })
                .collect(),
        })
        .collect()
}

pub(crate) fn watch_commits(commits: Vec<MainCommit>) -> Vec<WatchCommit> {
    commits
        .into_iter()
        .map(|c| WatchCommit {
            oid: c.oid,
            checks: c
                .checks
                .into_iter()
                .map(|ck| WatchCheck {
                    app_id: None,
                    name: ck.name,
                    state: ck.state,
                    issuer: ck.issuer,
                    run: ck.run,
                    job: ck.job,
                    url: ck.url,
                })
                .collect(),
            pr: None,
        })
        .collect()
}

pub(crate) fn main_commits_to_stored(commits: Vec<MainCommit>) -> Vec<StoredMainHealthCommit> {
    commits
        .into_iter()
        .map(|c| StoredMainHealthCommit {
            oid: c.oid,
            checks: c
                .checks
                .into_iter()
                .map(|chk| StoredCommitCheck {
                    name: chk.name,
                    state: chk.state,
                    issuer: chk.issuer,
                    run: chk.run,
                    job: chk.job,
                    url: chk.url,
                })
                .collect(),
        })
        .collect()
}
