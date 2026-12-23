//! Kernel peer-credential authentication and UID lookup over Unix domain sockets.

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Component, Path, PathBuf};

use foreman_protocol::{PeerRole, RUN_DIR, SocketEndpoint};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use nix::sys::socket::{getsockopt, sockopt};
use nix::unistd::{Gid, Uid, User};
use thiserror::Error;

use crate::error::IpcError;

/// Errors returned when resolving the required kernel peer UID for a sidecar Unix socket.
#[derive(Debug, Error)]
pub enum SidecarPeerUidError {
    #[error("{0} must be a numeric UID")]
    InvalidEnv(String),
    #[error("failed to resolve current directory for relative socket path {path}: {source}")]
    CurrentDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("too many levels of symbolic links resolving socket path {path}")]
    SymlinkLoop { path: PathBuf },
    #[error("service account {user:?} not found")]
    UserNotFound { user: String },
    #[error("service account {user:?} must not have uid 0")]
    RootServiceUser { user: String },
    #[error(transparent)]
    Ipc(#[from] IpcError),
}

/// Parses an optional numeric peer UID from an environment variable, failing closed on empty
/// or non-numeric values.
pub fn parse_expected_uid_value(
    raw: Option<&OsStr>,
    env_name: &str,
) -> Result<Option<u32>, SidecarPeerUidError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Some(trimmed) = raw.to_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(SidecarPeerUidError::InvalidEnv(env_name.to_owned()));
    };
    trimmed
        .parse::<u32>()
        .map(Some)
        .map_err(|_| SidecarPeerUidError::InvalidEnv(env_name.to_owned()))
}

fn matches_system_run_root(candidate: &Path, canonical_run_dir: Option<&Path>) -> bool {
    candidate.starts_with(RUN_DIR)
        || candidate.starts_with("/private/var/run/foreman")
        || candidate.starts_with("/run/foreman")
        || canonical_run_dir.is_some_and(|root| candidate.starts_with(root))
}

enum PathStep {
    Parent,
    Normal(OsString),
}

fn path_steps(path: &Path) -> Vec<PathStep> {
    path.components()
        .filter_map(|c| match c {
            Component::ParentDir => Some(PathStep::Parent),
            Component::Normal(seg) => Some(PathStep::Normal(seg.to_os_string())),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => None,
        })
        .collect()
}

fn resolve_path_symlinks(abs: &Path) -> Result<PathBuf, SidecarPeerUidError> {
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut resolved = PathBuf::from("/");
    let mut pending = VecDeque::from(path_steps(abs));
    let mut hops = 0usize;
    while let Some(step) = pending.pop_front() {
        match step {
            PathStep::Parent => {
                resolved.pop();
            }
            PathStep::Normal(seg) => {
                let next = resolved.join(&seg);
                if let Ok(target) = std::fs::read_link(&next) {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(SidecarPeerUidError::SymlinkLoop {
                            path: abs.to_path_buf(),
                        });
                    }
                    if target.is_absolute() {
                        resolved = PathBuf::from("/");
                    }
                    for s in path_steps(&target).into_iter().rev() {
                        pending.push_front(s);
                    }
                } else {
                    resolved = next;
                }
            }
        }
    }
    Ok(resolved)
}

/// Returns `true` when `path` (lexically or after resolving symlinks component-by-component)
/// resides under the system sidecar runtime directory (`/var/run/foreman`).
///
/// Fails closed if `path` is relative and `std::env::current_dir()` cannot be determined, or if
/// symlink resolution exceeds the hop limit.
pub fn is_system_run_path(path: &Path) -> Result<bool, SidecarPeerUidError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| SidecarPeerUidError::CurrentDir {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };
    let lexical = crate::config::normalize_lexical(&abs);
    let resolved = resolve_path_symlinks(&abs)?;
    let canonical_run_dir = std::fs::canonicalize(RUN_DIR).ok();
    Ok(
        matches_system_run_root(&lexical, canonical_run_dir.as_deref())
            || matches_system_run_root(&resolved, canonical_run_dir.as_deref()),
    )
}

/// Resolves the required kernel peer UID for `endpoint` at `socket_path` with injectable `euid`
/// and passwd lookup (never returning `None`).
pub fn resolve_sidecar_expected_peer_uid_with(
    socket_path: &Path,
    endpoint: SocketEndpoint,
    env_uid: Option<u32>,
    euid: u32,
    lookup_user: &dyn Fn(&str) -> Result<Option<u32>, IpcError>,
) -> Result<u32, SidecarPeerUidError> {
    Ok(resolve_configured_sidecar_expected_peer_uid_with(
        socket_path,
        endpoint,
        env_uid,
        lookup_user,
    )?
    .unwrap_or(euid))
}

/// Uses the configured UID or the sidecar's service UID for sockets in the system runtime directory.
/// Custom sockets without a configured UID return `None`.
pub fn resolve_configured_sidecar_expected_peer_uid(
    socket_path: &Path,
    endpoint: SocketEndpoint,
    configured_uid: Option<u32>,
) -> Result<Option<u32>, SidecarPeerUidError> {
    resolve_configured_sidecar_expected_peer_uid_with(
        socket_path,
        endpoint,
        configured_uid,
        &resolve_user_uid,
    )
}

fn resolve_configured_sidecar_expected_peer_uid_with(
    socket_path: &Path,
    endpoint: SocketEndpoint,
    configured_uid: Option<u32>,
    lookup_user: &dyn Fn(&str) -> Result<Option<u32>, IpcError>,
) -> Result<Option<u32>, SidecarPeerUidError> {
    if configured_uid.is_some() {
        return Ok(configured_uid);
    }
    let Some(service_user) = endpoint.service_user() else {
        return Ok(None);
    };
    if !is_system_run_path(socket_path)? {
        return Ok(None);
    }
    match lookup_user(service_user)? {
        Some(0) => Err(SidecarPeerUidError::RootServiceUser {
            user: service_user.to_owned(),
        }),
        Some(uid) => Ok(Some(uid)),
        None => Err(SidecarPeerUidError::UserNotFound {
            user: service_user.to_owned(),
        }),
    }
}

/// Production helper resolving the required kernel peer UID for `endpoint` at `socket_path`.
pub fn resolve_sidecar_expected_peer_uid(
    socket_path: &Path,
    endpoint: SocketEndpoint,
    env_uid: Option<u32>,
) -> Result<u32, SidecarPeerUidError> {
    resolve_sidecar_expected_peer_uid_with(
        socket_path,
        endpoint,
        env_uid,
        current_euid(),
        &resolve_user_uid,
    )
}

/// Errors produced when building a [`UidRoleMap`] or resolving OS accounts.
#[derive(Debug, Error)]
pub enum PeerMapError {
    #[error("uid {uid} is already assigned to role {existing}, cannot also assign {attempted}")]
    DuplicateUid {
        uid: u32,
        existing: PeerRole,
        attempted: PeerRole,
    },
    #[error("OS user {username:?} not found")]
    UserNotFound { username: String },
    #[error("failed to look up OS user {username:?}: {source}")]
    LookupFailed {
        username: String,
        #[source]
        source: IpcError,
    },
}

/// Fail-closed map from OS UIDs to canonical [`PeerRole`] identities.
///
/// Any UID absent from the map resolves to `None` and is hard-refused.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UidRoleMap {
    by_uid: HashMap<u32, PeerRole>,
}

impl UidRoleMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Associates `uid` with `role`, failing closed if `uid` is already bound to a different role.
    pub fn insert(&mut self, uid: u32, role: PeerRole) -> Result<(), PeerMapError> {
        if let Some(&existing) = self.by_uid.get(&uid)
            && existing != role
        {
            return Err(PeerMapError::DuplicateUid {
                uid,
                existing,
                attempted: role,
            });
        }
        self.by_uid.insert(uid, role);
        Ok(())
    }

    /// Resolves `uid` to its configured [`PeerRole`], or `None` if unmapped.
    pub fn resolve(&self, uid: u32) -> Option<PeerRole> {
        self.by_uid.get(&uid).copied()
    }
}

/// Resolves an OS username to its numeric UID via [`resolve_user_uid`].
pub fn resolve_username_uid(username: &str) -> Result<u32, PeerMapError> {
    match resolve_user_uid(username) {
        Ok(Some(uid)) => Ok(uid),
        Ok(None) => Err(PeerMapError::UserNotFound {
            username: username.to_owned(),
        }),
        Err(source) => Err(PeerMapError::LookupFailed {
            username: username.to_owned(),
            source,
        }),
    }
}

/// Builds a [`UidRoleMap`] by resolving each present `(Option<username>, PeerRole)` pair.
pub fn build_uid_role_map<'a>(
    entries: impl IntoIterator<Item = (Option<&'a str>, PeerRole)>,
) -> Result<UidRoleMap, PeerMapError> {
    let mut map = UidRoleMap::new();
    for (username, role) in entries {
        if let Some(name) = username {
            map.insert(resolve_username_uid(name)?, role)?;
        }
    }
    Ok(map)
}

/// Kernel-authenticated credentials of a connected Unix domain socket peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<i32>,
}

/// Returns the calling process's effective user ID.
pub fn current_euid() -> u32 {
    Uid::effective().as_raw()
}

/// Returns the calling process's real user ID.
pub fn current_uid() -> u32 {
    Uid::current().as_raw()
}

/// Returns the calling process's effective group ID.
pub fn current_egid() -> u32 {
    Gid::effective().as_raw()
}

/// Returns the calling process's real group ID.
pub fn current_gid() -> u32 {
    Gid::current().as_raw()
}

/// Looks up the numeric UID for `username`, returning `Ok(None)` if not found.
pub fn resolve_user_uid(username: &str) -> Result<Option<u32>, IpcError> {
    if username.is_empty() || username.contains('\0') {
        return Ok(None);
    }
    let user = User::from_name(username).map_err(|source| IpcError::UserLookup {
        user: username.to_owned(),
        source,
    })?;
    Ok(user.map(|u| u.uid.as_raw()))
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_credentials_fd(fd: &impl AsFd) -> Result<PeerCredentials, IpcError> {
    let (uid, gid) = nix::unistd::getpeereid(fd).map_err(io::Error::from)?;
    #[cfg(target_os = "macos")]
    let pid = getsockopt(fd, sockopt::LocalPeerPid).ok();
    #[cfg(not(target_os = "macos"))]
    let pid = None;
    Ok(PeerCredentials {
        uid: uid.as_raw(),
        gid: gid.as_raw(),
        pid,
    })
}

#[cfg(target_os = "linux")]
fn peer_credentials_fd(fd: &impl AsFd) -> Result<PeerCredentials, IpcError> {
    let cred = getsockopt(fd, sockopt::PeerCredentials).map_err(io::Error::from)?;
    if cred.uid() == u32::MAX || cred.gid() == u32::MAX {
        return Err(io::Error::from(nix::errno::Errno::ENOTCONN).into());
    }
    Ok(PeerCredentials {
        uid: cred.uid(),
        gid: cred.gid(),
        pid: Some(cred.pid()),
    })
}

fn verify_peer_uid_fd(fd: &impl AsFd, expected: u32) -> Result<PeerCredentials, IpcError> {
    let creds = peer_credentials_fd(fd)?;
    if creds.uid != expected {
        return Err(IpcError::PeerUidMismatch {
            expected,
            actual: creds.uid,
        });
    }
    Ok(creds)
}

/// Reads kernel peer credentials from a synchronous [`std::os::unix::net::UnixStream`].
pub fn peer_credentials_std(stream: &StdUnixStream) -> Result<PeerCredentials, IpcError> {
    peer_credentials_fd(stream)
}

/// Reads kernel peer credentials from a synchronous Unix stream and verifies `uid == expected_uid`.
pub fn verify_peer_uid_std(
    stream: &StdUnixStream,
    expected_uid: u32,
) -> Result<PeerCredentials, IpcError> {
    verify_peer_uid_fd(stream, expected_uid)
}

/// Reads kernel peer credentials from an async Tokio Unix stream.
#[cfg(feature = "async-server")]
pub fn peer_credentials(stream: &tokio::net::UnixStream) -> Result<PeerCredentials, IpcError> {
    peer_credentials_fd(stream)
}

/// Reads kernel peer credentials from an async Tokio Unix stream and verifies `uid == expected_uid`.
#[cfg(feature = "async-server")]
pub fn verify_peer_uid(
    stream: &tokio::net::UnixStream,
    expected_uid: u32,
) -> Result<PeerCredentials, IpcError> {
    verify_peer_uid_fd(stream, expected_uid)
}

/// Pluggable peer credential authenticator for Unix RPC servers (defaults to OS kernel credentials).
#[cfg(feature = "async-server")]
pub trait PeerAuthenticator: Send + Sync {
    /// Extracts credentials for an accepted Unix stream.
    fn authenticate(&self, stream: &tokio::net::UnixStream) -> Result<PeerCredentials, IpcError>;
}

/// Default OS kernel peer authenticator (`getpeereid` + `LOCAL_PEERPID` on macOS, `SO_PEERCRED` on Linux).
#[cfg(feature = "async-server")]
#[derive(Debug, Default, Clone, Copy)]
pub struct OsPeerAuthenticator;

#[cfg(feature = "async-server")]
impl PeerAuthenticator for OsPeerAuthenticator {
    fn authenticate(&self, stream: &tokio::net::UnixStream) -> Result<PeerCredentials, IpcError> {
        peer_credentials(stream)
    }
}

/// Injectable Unix-epoch clock trait shared by Foreman daemons for deterministic expiry and
/// timestamp evaluation without sleeps.
#[cfg(feature = "async-server")]
pub trait Clock: Send + Sync {
    fn now_unix(&self) -> i64;

    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(self.now_unix(), 0).unwrap_or(chrono::DateTime::UNIX_EPOCH)
    }
}

/// Wall-clock implementation backed by [`chrono::Utc::now`].
#[cfg(feature = "async-server")]
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

#[cfg(feature = "async-server")]
impl Clock for SystemClock {
    fn now_unix(&self) -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn sidecar_expected_peer_uid_handles_system_symlinks_overrides_and_fail_closed() {
        use SocketEndpoint::{Broker, Diag, Foremand, QaFounder, QaLane, Relay, Reviewer};

        assert_eq!(parse_expected_uid_value(None, "PAIR_QA_UID").unwrap(), None);
        assert_eq!(
            parse_expected_uid_value(Some(OsStr::new(" 1000 ")), "PAIR_QA_UID").unwrap(),
            Some(1000)
        );
        for bad in ["", "   ", "-1", "abc"] {
            assert!(matches!(
                parse_expected_uid_value(Some(OsStr::new(bad)), "PAIR_QA_UID"),
                Err(SidecarPeerUidError::InvalidEnv(ref k)) if k == "PAIR_QA_UID"
            ));
        }

        let lookup = |u: &str| match u {
            "foreman-broker" => Ok(Some(600)),
            "foreman-reviewer" => Ok(Some(601)),
            "vulcan-qa" => Ok(Some(602)),
            "foreman-relay" => Ok(Some(603)),
            "foreman-diagnostic" => Ok(Some(604)),
            _ => Ok(None),
        };
        for (ep, path, env_uid, want) in [
            (
                Broker,
                "/var/run/foreman/broker/broker.sock",
                None,
                Some(600),
            ),
            (
                Reviewer,
                "/var/run/foreman/sub/../reviewer/reviewer.sock",
                None,
                Some(601),
            ),
            (QaLane, "/var/run/foreman/qa/qa-lane.sock", None, Some(602)),
            (
                QaFounder,
                "/private/var/run/foreman/qa/qa-founder.sock",
                None,
                Some(602),
            ),
            (Relay, "/run/foreman/relay/relay.sock", None, Some(603)),
            (Broker, "/var/run/foreman/broker.sock", None, Some(600)),
            (Diag, "/var/run/foreman/diag/diag.sock", None, Some(604)),
            (
                Reviewer,
                "/var/run/foreman/reviewer/reviewer.sock",
                Some(777),
                Some(777),
            ),
            (Relay, "/tmp/custom/relay.sock", None, None),
            (QaLane, "/tmp/custom/qa.sock", Some(888), Some(888)),
            (Foremand, "/var/run/foreman/foremand-lane.sock", None, None),
        ] {
            let path = Path::new(path);
            assert_eq!(
                resolve_configured_sidecar_expected_peer_uid_with(path, ep, env_uid, &lookup)
                    .unwrap(),
                want,
                "{ep:?} {path:?}"
            );
            assert_eq!(
                resolve_sidecar_expected_peer_uid_with(path, ep, env_uid, 501, &lookup).unwrap(),
                want.unwrap_or(501),
                "{ep:?} {path:?}"
            );
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let sym_sock = tmp.path().join("alias.sock");
        symlink("/var/run/foreman/broker/broker.sock", &sym_sock).unwrap();
        let sym_hop = tmp.path().join("hop.sock");
        symlink(&sym_sock, &sym_hop).unwrap();
        let sym_run = tmp.path().join("run_link");
        symlink("/run/foreman", &sym_run).unwrap();
        let sym_sub = tmp.path().join("sub_link");
        symlink("/private/var/run/foreman/nonexistent_sub", &sym_sub).unwrap();
        for p in [
            sym_sock,
            sym_hop,
            sym_run.join("broker/broker.sock"),
            sym_sub.join("../broker/broker.sock"),
        ] {
            assert!(is_system_run_path(&p).unwrap(), "{}", p.display());
            assert_eq!(
                resolve_sidecar_expected_peer_uid_with(&p, Broker, None, 501, &lookup).unwrap(),
                600
            );
        }

        let loop_a = tmp.path().join("loop_a");
        let loop_b = tmp.path().join("loop_b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        assert!(matches!(
            resolve_sidecar_expected_peer_uid_with(&loop_a, Broker, None, 501, &lookup),
            Err(SidecarPeerUidError::SymlinkLoop { .. })
        ));

        let sys = Path::new("/var/run/foreman/s.sock");
        for ep in [Broker, Relay, Reviewer, QaLane, QaFounder, Diag] {
            assert!(matches!(
                resolve_sidecar_expected_peer_uid_with(sys, ep, None, 501, &|_| Ok(None)),
                Err(SidecarPeerUidError::UserNotFound { .. })
            ));
            assert!(matches!(
                resolve_sidecar_expected_peer_uid_with(sys, ep, None, 501, &|_| Ok(Some(0))),
                Err(SidecarPeerUidError::RootServiceUser { .. })
            ));
            assert!(matches!(
                resolve_sidecar_expected_peer_uid_with(sys, ep, None, 501, &|_| {
                    Err(IpcError::Io(io::Error::other("passwd err")))
                }),
                Err(SidecarPeerUidError::Ipc(_))
            ));
        }
    }
}
