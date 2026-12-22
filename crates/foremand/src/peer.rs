//! Kernel peer-credential authentication, founder/lane peer policies, clock abstraction,
//! and exclusive-lock symlink-safe Unix socket binding backed by `foreman_ipc`.

use std::path::Path;

pub use foreman_ipc::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, SystemClock,
};
use foreman_ipc::{IpcError, SocketCleanupGuard, bind_unix_socket, current_euid};
use tokio::net::UnixListener;

use crate::error::{ForemandError, ForemandResult};

/// Fail-closed authorization policy requiring `peer_uid == expected_uid` (`<founder>` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FounderPeerPolicy {
    expected_uid: u32,
}

impl FounderPeerPolicy {
    pub fn current_euid() -> Self {
        Self {
            expected_uid: current_euid(),
        }
    }

    pub const fn for_uid(expected_uid: u32) -> Self {
        Self { expected_uid }
    }

    pub const fn expected_uid(self) -> u32 {
        self.expected_uid
    }

    pub const fn is_allowed(self, creds: PeerCredentials) -> bool {
        creds.uid == self.expected_uid
    }
}

/// Fail-closed peer policy for `foremand-lane.sock`: allows only configured lane UIDs plus `<founder>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanePeerPolicy {
    founder_uid: u32,
    allowed_lane_uids: Vec<u32>,
}

impl LanePeerPolicy {
    pub fn new(founder_uid: u32, allowed_lane_uids: Vec<u32>) -> Self {
        Self {
            founder_uid,
            allowed_lane_uids,
        }
    }

    pub const fn founder_uid(&self) -> u32 {
        self.founder_uid
    }

    pub fn is_allowed(&self, creds: PeerCredentials) -> bool {
        creds.uid == self.founder_uid || self.allowed_lane_uids.contains(&creds.uid)
    }
}

/// Bound Unix listener paired with its pinned exclusive `flock` + inode-verified cleanup guard.
pub struct BoundUnixListener {
    pub listener: UnixListener,
    _cleanup: SocketCleanupGuard,
}

impl BoundUnixListener {
    pub(crate) fn into_parts(self) -> (UnixListener, SocketCleanupGuard) {
        (self.listener, self._cleanup)
    }
}

fn map_bind_err(err: IpcError) -> ForemandError {
    match err {
        IpcError::SocketInUse { path } => ForemandError::SocketInUse { path },
        IpcError::UnsafePath { path, reason } => ForemandError::InvalidConfig {
            reason: format!("{}: {reason}", path.display()),
        },
        IpcError::SunPathTooLong { path, len, max } => ForemandError::InvalidConfig {
            reason: format!("socket path {} is {len} bytes (max {max})", path.display()),
        },
        IpcError::IoPath { path, source } => ForemandError::IoPath { path, source },
        other => ForemandError::InvalidConfig {
            reason: other.to_string(),
        },
    }
}

/// Acquires an exclusive non-blocking `flock`, enforces `0o700` on parent (rejecting symlinks),
/// removes stale `S_IFSOCK` targets, binds a non-blocking `UnixListener`, and enforces `0o600`.
pub fn bind_founder_unix_listener(socket_path: &Path) -> ForemandResult<BoundUnixListener> {
    let bound = bind_unix_socket(socket_path, 0o600, None, Some(0o700)).map_err(map_bind_err)?;
    let (listener, cleanup) = bound.into_tokio_listener().map_err(map_bind_err)?;
    Ok(BoundUnixListener {
        listener,
        _cleanup: cleanup,
    })
}

/// Binds the dedicated capability-authenticated lane socket (`0o666` inside a `0o755` trusted dir).
pub fn bind_lane_unix_listener(socket_path: &Path) -> ForemandResult<BoundUnixListener> {
    let bound = bind_unix_socket(socket_path, 0o666, None, Some(0o755)).map_err(map_bind_err)?;
    let (listener, cleanup) = bound.into_tokio_listener().map_err(map_bind_err)?;
    Ok(BoundUnixListener {
        listener,
        _cleanup: cleanup,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn founder_policy_and_safe_socket_bind() {
        let p = FounderPeerPolicy::for_uid(501);
        assert!(p.is_allowed(PeerCredentials {
            uid: 501,
            gid: 20,
            pid: Some(1)
        }));
        assert!(!p.is_allowed(PeerCredentials {
            uid: 502,
            gid: 20,
            pid: Some(1)
        }));
        assert!(!p.is_allowed(PeerCredentials {
            uid: 0,
            gid: 0,
            pid: Some(1)
        }));

        let dir = TempDir::new().unwrap();
        let (sdir, sock) = (
            dir.path().join("state"),
            dir.path().join("state/foremand.sock"),
        );
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let bound = bind_founder_unix_listener(&sock).unwrap();
        assert_eq!((mode(&sdir), mode(&sock)), (0o700, 0o600));
        assert!(matches!(
            bind_founder_unix_listener(&sock),
            Err(ForemandError::SocketInUse { .. })
        ));
        drop(bound);
        assert!(!sock.exists(), "SocketCleanupGuard unlinks socket on drop");
        drop(bind_founder_unix_listener(&sock).unwrap());

        fs::write(&sock, b"keep").unwrap();
        assert!(bind_founder_unix_listener(&sock).is_err() && fs::read(&sock).unwrap() == b"keep");
        fs::remove_file(&sock).unwrap();

        let victim = dir.path().join("victim");
        fs::write(&victim, b"ok").unwrap();
        symlink(&victim, &sock).unwrap();
        assert!(bind_founder_unix_listener(&sock).is_err());

        let (real, sym) = (dir.path().join("real"), dir.path().join("sym"));
        fs::create_dir(&real).unwrap();
        symlink(&real, &sym).unwrap();
        assert!(bind_founder_unix_listener(&sym.join("foremand.sock")).is_err());
    }
}
