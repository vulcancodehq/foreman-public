//! Synchronous Unix-domain socket JSON-RPC client for `foreman` CLI,
//! delegating transport, `poll(2)` deadlines, peer UID verification, and
//! length-prefixed JSON framing to `foreman_ipc::sync_client`.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_ipc::cli::MAX_RPC_TIMEOUT_MS;
use foreman_ipc::{
    IpcError, SyncRpcConfig, SyncUnixRpcClient, current_euid, non_empty_os_path,
    resolve_foreman_state_dir_from,
};
use foreman_protocol::{
    FOREMAN_DAEMON_UID_ENV, FOREMAN_LANE_CAP_ENV, FOREMAND_LANE_SOCKET_PATH,
    FOREMAND_SOCKET_FILENAME, MAX_CONTROL_FRAME_BYTES,
};
use serde_json::Value;
use thiserror::Error;

/// Primary environment variable overriding the default `foremand` Unix socket path.
pub const FOREMAN_SOCKET_ENV: &str = "FOREMAN_SOCKET";

/// Legacy alias environment variable overriding the default `foremand` Unix socket path.
pub const FOREMAN_DAEMON_SOCKET_ENV: &str = "FOREMAN_DAEMON_SOCKET";

/// Default unary RPC read/write timeout.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn launch_rpc_timeout(explicit: Option<Duration>, issues: usize) -> Duration {
    explicit.unwrap_or_else(|| {
        let additional = issues.saturating_sub(1) as u64;
        let millis = 480_000_u64.saturating_add(additional.saturating_mul(30_000));
        Duration::from_millis(millis.min(MAX_RPC_TIMEOUT_MS))
    })
}

/// Resolves the `foremand` Unix socket path in precedence order:
/// 1. Explicit `--socket <PATH>` CLI flag.
/// 2. `FOREMAN_SOCKET` environment variable.
/// 3. `FOREMAN_DAEMON_SOCKET` environment variable.
/// 4. Absolute `$XDG_STATE_HOME/foreman/control/foremand.sock` (relative values ignored per XDG spec).
/// 5. Absolute `$HOME/.local/state/foreman/control/foremand.sock`.
pub fn resolve_socket_path(explicit: Option<&Path>) -> Result<PathBuf, RpcClientError> {
    let foreman_socket = std::env::var_os(FOREMAN_SOCKET_ENV);
    let legacy_socket = std::env::var_os(FOREMAN_DAEMON_SOCKET_ENV);
    let xdg_state_home = std::env::var_os("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    resolve_socket_path_with(
        explicit,
        foreman_socket.as_deref(),
        legacy_socket.as_deref(),
        xdg_state_home.as_deref(),
        home.as_deref(),
    )
}

fn resolve_socket_path_with(
    explicit: Option<&Path>,
    foreman_socket: Option<&OsStr>,
    legacy_socket: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, RpcClientError> {
    if let Some(path) = explicit
        .and_then(|p| non_empty_os_path(Some(p.as_os_str())))
        .or_else(|| non_empty_os_path(foreman_socket))
        .or_else(|| non_empty_os_path(legacy_socket))
    {
        return Ok(path);
    }
    resolve_foreman_state_dir_from(xdg_state_home, home)
        .map(|state| state.join("control").join(FOREMAND_SOCKET_FILENAME))
        .ok_or(RpcClientError::MissingSocketPath)
}

/// Resolved Unix socket endpoint, mandatory peer UID, and optional lane capability
/// for `foreman exec` slot RPC calls.
#[derive(Clone, PartialEq, Eq)]
pub struct ExecAuthContext {
    pub socket_path: PathBuf,
    pub expected_peer_uid: u32,
    pub capability: Option<String>,
}

impl fmt::Debug for ExecAuthContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ExecAuthContext")
            .field("socket_path", &self.socket_path)
            .field("expected_peer_uid", &self.expected_peer_uid)
            .field("capability", &capability)
            .finish()
    }
}

/// Resolves socket path and mandatory peer UID for `foreman exec`:
/// - When `FOREMAN_LANE_CAP` is present: connects to `--socket` / `FOREMAN_SOCKET` /
///   `FOREMAN_DAEMON_SOCKET` / `FOREMAND_LANE_SOCKET_PATH` and FAILS CLOSED unless
///   `FOREMAN_DAEMON_UID` is set and parses as a valid `u32`.
/// - Otherwise (founder mode): connects to founder socket with `expected_peer_uid = current_euid()`.
pub fn resolve_exec_auth(explicit: Option<&Path>) -> Result<ExecAuthContext, RpcClientError> {
    let lane_cap = std::env::var_os(FOREMAN_LANE_CAP_ENV);
    let daemon_uid = std::env::var_os(FOREMAN_DAEMON_UID_ENV);
    let foreman_socket = std::env::var_os(FOREMAN_SOCKET_ENV);
    let legacy_socket = std::env::var_os(FOREMAN_DAEMON_SOCKET_ENV);
    let xdg_state_home = std::env::var_os("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    resolve_exec_auth_with(ExecAuthInputs {
        explicit,
        lane_cap: lane_cap.as_deref(),
        daemon_uid: daemon_uid.as_deref(),
        foreman_socket: foreman_socket.as_deref(),
        legacy_socket: legacy_socket.as_deref(),
        xdg_state_home: xdg_state_home.as_deref(),
        home: home.as_deref(),
        euid: current_euid(),
    })
}

#[derive(Default)]
struct ExecAuthInputs<'a> {
    explicit: Option<&'a Path>,
    lane_cap: Option<&'a OsStr>,
    daemon_uid: Option<&'a OsStr>,
    foreman_socket: Option<&'a OsStr>,
    legacy_socket: Option<&'a OsStr>,
    xdg_state_home: Option<&'a OsStr>,
    home: Option<&'a OsStr>,
    euid: u32,
}

fn resolve_exec_auth_with(input: ExecAuthInputs<'_>) -> Result<ExecAuthContext, RpcClientError> {
    let ExecAuthInputs {
        explicit,
        lane_cap,
        daemon_uid,
        foreman_socket,
        legacy_socket,
        xdg_state_home,
        home,
        euid,
    } = input;
    if let Some(raw_cap) = lane_cap {
        let cap = raw_cap
            .to_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(RpcClientError::InvalidLaneCapability)?
            .to_owned();
        let uid_str = daemon_uid
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(RpcClientError::MissingDaemonUid)?;
        let expected_peer_uid = uid_str
            .parse::<u32>()
            .map_err(|_| RpcClientError::InvalidDaemonUid)?;
        let socket_path = explicit
            .and_then(|p| non_empty_os_path(Some(p.as_os_str())))
            .or_else(|| non_empty_os_path(foreman_socket))
            .or_else(|| non_empty_os_path(legacy_socket))
            .unwrap_or_else(|| PathBuf::from(FOREMAND_LANE_SOCKET_PATH));
        return Ok(ExecAuthContext {
            socket_path,
            expected_peer_uid,
            capability: Some(cap),
        });
    }

    let socket_path = resolve_socket_path_with(
        explicit,
        foreman_socket,
        legacy_socket,
        xdg_state_home,
        home,
    )?;
    Ok(ExecAuthContext {
        socket_path,
        expected_peer_uid: euid,
        capability: None,
    })
}

/// Errors returned by the synchronous Unix-socket RPC client.
#[derive(Debug, Error)]
pub enum RpcClientError {
    #[error(
        "unable to resolve foremand socket path: pass --socket, set FOREMAN_SOCKET, or configure an absolute XDG_STATE_HOME or HOME"
    )]
    MissingSocketPath,

    #[error("{FOREMAN_LANE_CAP_ENV} must be a non-empty UTF-8 capability token")]
    InvalidLaneCapability,

    #[error("{FOREMAN_DAEMON_UID_ENV} must be set when authenticating with {FOREMAN_LANE_CAP_ENV}")]
    MissingDaemonUid,

    #[error("{FOREMAN_DAEMON_UID_ENV} must be a valid unsigned 32-bit UID")]
    InvalidDaemonUid,

    #[error("output sink I/O error: {0}")]
    StreamSink(#[source] io::Error),

    #[error("{0}")]
    Ipc(#[from] IpcError),
}

impl RpcClientError {
    /// Returns `true` strictly when the streaming output callback failed with `BrokenPipe`.
    /// Never matches socket-side `EPIPE` errors.
    pub fn is_sink_broken_pipe(&self) -> bool {
        matches!(self, Self::StreamSink(err) if err.kind() == io::ErrorKind::BrokenPipe)
    }
}

/// Synchronous client connected to `foremand`'s Unix domain socket.
pub struct RpcClient {
    inner: SyncUnixRpcClient,
}

impl RpcClient {
    /// Connects to `socket_path`, verifies the peer UID matches the current effective UID,
    /// and configures explicit read/write timeouts.
    pub fn connect(
        socket_path: &Path,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Result<Self, RpcClientError> {
        Self::connect_with_uid(socket_path, current_euid(), read_timeout, write_timeout)
    }

    /// Connects to `socket_path`, verifies the peer UID strictly matches `expected_peer_uid`,
    /// and configures explicit read/write timeouts.
    pub fn connect_with_uid(
        socket_path: &Path,
        expected_peer_uid: u32,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Result<Self, RpcClientError> {
        let cfg = SyncRpcConfig {
            read_timeout,
            write_timeout,
            max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            expected_peer_uid: Some(expected_peer_uid),
        };
        let inner = SyncUnixRpcClient::connect(socket_path, cfg)?;
        Ok(Self { inner })
    }

    /// Sends a unary RPC request under an overall wall-clock deadline and returns the JSON result.
    pub fn call(&mut self, op: &str, params: Value) -> Result<Value, RpcClientError> {
        Ok(self.inner.call(op, params)?)
    }

    /// Sends a streaming RPC request under a write deadline, invoking `on_chunk` for each
    /// `StreamChunk` frame and returning the terminal `StreamDone` payload.
    pub fn call_stream<F>(
        &mut self,
        op: &str,
        params: Value,
        mut on_chunk: F,
    ) -> Result<Value, RpcClientError>
    where
        F: FnMut(Value) -> io::Result<()>,
    {
        match self
            .inner
            .subscribe_until(op, params, None, |chunk| match on_chunk(chunk) {
                Ok(()) => ControlFlow::Continue(()),
                Err(err) => ControlFlow::Break(err),
            })? {
            ControlFlow::Continue(done) => Ok(done),
            ControlFlow::Break(err) => Err(RpcClientError::StreamSink(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::net::UnixListener;

    use foreman_ipc::read_frame_sync;
    use foreman_protocol::RpcError;

    use super::*;

    #[test]
    fn launch_timeout_scales_with_the_batch_and_respects_the_override() {
        for (explicit, issues, millis) in [
            (None, 1, 480_000),
            (None, 4, 570_000),
            (None, usize::MAX, MAX_RPC_TIMEOUT_MS),
            (Some(Duration::from_millis(12)), 4, 12),
        ] {
            assert_eq!(
                launch_rpc_timeout(explicit, issues),
                Duration::from_millis(millis)
            );
        }
    }

    #[test]
    fn socket_path_resolution_enforces_precedence_xdg_absolute_and_fail_closed() {
        let os = OsStr::new;
        assert_eq!(
            resolve_socket_path_with(
                Some(Path::new("/tmp/explicit.sock")),
                Some(os("/tmp/foreman.sock")),
                Some(os("/tmp/legacy.sock")),
                Some(os("/xdg")),
                Some(os("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/tmp/explicit.sock")
        );
        assert_eq!(
            resolve_socket_path_with(
                None,
                Some(os(" /tmp/foreman.sock ")),
                Some(os("/tmp/legacy.sock")),
                Some(os("/xdg")),
                Some(os("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/tmp/foreman.sock")
        );
        assert_eq!(
            resolve_socket_path_with(
                None,
                Some(os("   ")),
                Some(os("/tmp/legacy.sock")),
                Some(os("/xdg")),
                Some(os("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/tmp/legacy.sock")
        );
        assert_eq!(
            resolve_socket_path_with(None, None, None, Some(os("/xdg")), Some(os("/home/user")))
                .unwrap(),
            PathBuf::from("/xdg/foreman/control/foremand.sock")
        );
        // Relative XDG_STATE_HOME must be ignored per XDG Base Directory spec.
        assert_eq!(
            resolve_socket_path_with(
                None,
                None,
                None,
                Some(os("relative/xdg")),
                Some(os("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/home/user/.local/state/foreman/control/foremand.sock")
        );
        assert!(matches!(
            resolve_socket_path_with(None, None, None, Some(os("rel")), Some(os("rel_home"))),
            Err(RpcClientError::MissingSocketPath)
        ));
        assert!(matches!(
            resolve_socket_path_with(None, None, None, None, None),
            Err(RpcClientError::MissingSocketPath)
        ));
    }

    #[test]
    fn connect_verifies_peer_uid_and_poisons_after_transport_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let sock = dir.path().join("client.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let _ = read_frame_sync(&mut s1, MAX_CONTROL_FRAME_BYTES);
            drop(s1);
            let (_s2, _) = listener.accept().unwrap();
        });

        let mut unary = RpcClient::connect(
            &sock,
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(7)),
        )
        .unwrap();
        assert!(matches!(
            unary.call("ping", serde_json::json!({})),
            Err(RpcClientError::Ipc(IpcError::UnexpectedEof))
        ));
        assert!(matches!(
            unary.call("ping", serde_json::json!({})),
            Err(RpcClientError::Ipc(IpcError::Poisoned))
        ));

        let _streaming = RpcClient::connect(&sock, None, Some(Duration::from_secs(7))).unwrap();
        srv.join().unwrap();
    }

    #[test]
    fn sink_broken_pipe_is_distinct_from_socket_broken_pipe() {
        let sink_epipe =
            RpcClientError::StreamSink(io::Error::new(io::ErrorKind::BrokenPipe, "stdout"));
        assert!(sink_epipe.is_sink_broken_pipe());

        let sock_epipe = RpcClientError::Ipc(IpcError::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "socket",
        )));
        assert!(!sock_epipe.is_sink_broken_pipe());

        let daemon_err = RpcClientError::Ipc(IpcError::from_rpc_error(RpcError::with_retry_at(
            "rate_limited",
            "try later",
            1_800_000_000,
        )));
        assert!(daemon_err.to_string().contains("rate_limited"));
        assert!(daemon_err.to_string().contains("1800000000"));
        assert!(!daemon_err.is_sink_broken_pipe());
    }

    #[test]
    fn exec_auth_enforces_fail_closed_daemon_uid_for_lane_cap() {
        const CAPABILITY: &str = "fixture-exec-capability";
        let lane = |daemon_uid| ExecAuthInputs {
            lane_cap: Some(OsStr::new(CAPABILITY)),
            daemon_uid,
            euid: 502,
            ..ExecAuthInputs::default()
        };
        assert!(matches!(
            resolve_exec_auth_with(lane(None)),
            Err(RpcClientError::MissingDaemonUid)
        ));
        assert!(matches!(
            resolve_exec_auth_with(lane(Some(OsStr::new("not-a-uid")))),
            Err(RpcClientError::InvalidDaemonUid)
        ));
        let lane = resolve_exec_auth_with(lane(Some(OsStr::new("501")))).unwrap();
        assert_eq!(lane.socket_path, PathBuf::from(FOREMAND_LANE_SOCKET_PATH));
        assert_eq!(lane.expected_peer_uid, 501);
        assert_eq!(lane.capability.as_deref(), Some(CAPABILITY));
        let debug = format!("{lane:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(CAPABILITY));

        let founder = resolve_exec_auth_with(ExecAuthInputs {
            explicit: Some(Path::new("/tmp/f.sock")),
            euid: 501,
            ..ExecAuthInputs::default()
        })
        .unwrap();
        assert_eq!(founder.socket_path, PathBuf::from("/tmp/f.sock"));
        assert_eq!(founder.expected_peer_uid, 501);
        assert_eq!(founder.capability, None);
    }
}
