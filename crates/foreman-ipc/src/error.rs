//! Unified error type for Foreman Unix-domain socket IPC.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use foreman_protocol::{ProtocolError, RpcError};
use thiserror::Error;
use uuid::Uuid;

/// Errors returned by Foreman IPC peer, privilege, socket, client, pool, and server primitives.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("peer UID mismatch: expected {expected}, got {actual}")]
    PeerUidMismatch { expected: u32, actual: u32 },
    #[error("target user {0:?} not found")]
    UserNotFound(String),
    #[error("failed to look up user {user:?}: {source}")]
    UserLookup {
        user: String,
        #[source]
        source: nix::errno::Errno,
    },
    #[error("refusing to drop privileges to root (uid 0)")]
    RootTargetForbidden,
    #[error(
        "process must run as root or as the target user (euid {euid}, target uid {target_uid})"
    )]
    NotRoot { euid: u32, target_uid: u32 },
    #[error(
        "privilege drop verification failed: expected {expected_uid}:{expected_gid}, got {actual:?}"
    )]
    PrivilegeDropVerification {
        expected_uid: u32,
        expected_gid: u32,
        actual: (u32, u32, u32, u32),
    },
    #[error("privilege drop verification failed: process could still re-acquire uid/gid 0")]
    PrivilegeEscalationStillPossible,
    #[error("unsafe path {path}: {reason}")]
    UnsafePath { path: PathBuf, reason: &'static str },
    #[error("Unix socket path {path} is {len} bytes (max {max} bytes)")]
    SunPathTooLong {
        path: PathBuf,
        len: usize,
        max: usize,
    },
    #[error("Unix socket {path} is already in use by another process")]
    SocketInUse { path: PathBuf },
    #[error("syscall {op} failed: {source}")]
    Syscall {
        op: &'static str,
        #[source]
        source: nix::errno::Errno,
    },
    #[error("I/O error at {path}: {source}")]
    IoPath {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to connect to Unix socket {path}: {source}")]
    Connect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("IPC I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("protocol framing error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("RPC connection is poisoned after a prior error")]
    Poisoned,
    #[error("peer closed connection unexpectedly")]
    UnexpectedEof,
    #[error("RPC timed out after {0:?}")]
    Timeout(Duration),
    #[error("unsupported protocol version {got}, expected {expected}")]
    UnsupportedVersion { got: u32, expected: u32 },
    #[error("mismatched RPC response id: expected {expected}, got {actual}")]
    MismatchedId { expected: Uuid, actual: Uuid },
    #[error("unexpected streaming response for unary RPC")]
    UnexpectedStream,
    #[error("unexpected non-streaming response for streaming RPC")]
    UnexpectedNonStream,
    #[error("{}", format_remote(.code, .message, *.retry_at))]
    Remote {
        code: String,
        message: String,
        retry_at: Option<i64>,
    },
    #[error("malformed response: {0}")]
    MalformedResponse(String),
}

fn format_remote(code: &str, message: &str, retry_at: Option<i64>) -> String {
    match retry_at {
        Some(ts) => format!("remote RPC error ({code}, retry_at={ts}): {message}"),
        None => format!("remote RPC error ({code}): {message}"),
    }
}

impl From<serde_json::Error> for IpcError {
    fn from(err: serde_json::Error) -> Self {
        Self::Protocol(ProtocolError::Json(err))
    }
}

impl From<std::str::Utf8Error> for IpcError {
    fn from(err: std::str::Utf8Error) -> Self {
        Self::Protocol(ProtocolError::InvalidUtf8(err))
    }
}

impl IpcError {
    /// Converts a protocol [`RpcError`] into [`IpcError::Remote`].
    pub fn from_rpc_error(err: RpcError) -> Self {
        Self::Remote {
            code: err.code,
            message: err.message,
            retry_at: err.retry_at,
        }
    }

    /// Returns `true` if this error represents an elapsed timeout or non-blocking deadline.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
            || matches!(
                self,
                Self::Io(e) | Self::Connect { source: e, .. } | Self::Protocol(ProtocolError::Io(e))
                    if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
            )
    }
}
