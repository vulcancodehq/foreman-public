use std::ffi::{OsStr, OsString};
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use foreman_ipc::cli::{CliError, is_broken_pipe};
pub use foreman_ipc::current_euid;
use foreman_ipc::peer::{
    SidecarPeerUidError, parse_expected_uid_value, resolve_sidecar_expected_peer_uid,
};
use foreman_ipc::{
    IpcError, SyncRpcConfig, SyncUnixRpcClient, non_empty_os_path, resolve_foreman_state_dir_from,
};
use foreman_protocol::{
    EXIT_USAGE_OR_ERROR, FOREMAN_DAEMON_UID_ENV, FOREMAN_LANE_CAP_ENV, FOREMAND_LANE_SOCKET_PATH,
    FOREMAND_SOCKET_FILENAME, MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES, QA_FOUNDER_SOCKET,
    QA_LANE_SOCKET, RELAY_SOCKET, REVIEWER_SOCKET, SocketEndpoint,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use thiserror::Error;

pub const PAIR_REVIEWER_UID_ENV: &str = "PAIR_REVIEWER_UID";
pub const PAIR_QA_UID_ENV: &str = "PAIR_QA_UID";
pub const PAIR_RELAY_UID_ENV: &str = "PAIR_RELAY_UID";

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    Reviewer,
    QaLane,
    QaFounder,
    Foremand,
    Relay,
}

impl SocketKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reviewer => "reviewer",
            Self::QaLane => "qa-lane",
            Self::QaFounder => "qa-founder",
            Self::Foremand => "foremand",
            Self::Relay => "relay",
        }
    }

    pub const fn uid_env(self) -> &'static str {
        match self {
            Self::Reviewer => PAIR_REVIEWER_UID_ENV,
            Self::QaLane | Self::QaFounder => PAIR_QA_UID_ENV,
            Self::Foremand => FOREMAN_DAEMON_UID_ENV,
            Self::Relay => PAIR_RELAY_UID_ENV,
        }
    }

    pub const fn max_frame_bytes(self) -> usize {
        match self {
            Self::QaLane | Self::QaFounder => MAX_ARTIFACT_FRAME_BYTES,
            Self::Reviewer | Self::Foremand | Self::Relay => MAX_CONTROL_FRAME_BYTES,
        }
    }

    pub const fn endpoint(self) -> SocketEndpoint {
        match self {
            Self::Reviewer => SocketEndpoint::Reviewer,
            Self::QaLane => SocketEndpoint::QaLane,
            Self::QaFounder => SocketEndpoint::QaFounder,
            Self::Foremand => SocketEndpoint::Foremand,
            Self::Relay => SocketEndpoint::Relay,
        }
    }
}

pub(crate) fn trim_secret(raw: String) -> Option<SecretString> {
    let secret = SecretString::from(raw);
    let trimmed = secret.expose_secret().trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == secret.expose_secret().len() {
        Some(secret)
    } else {
        Some(SecretString::from(trimmed.to_owned()))
    }
}

pub(crate) fn lane_capability() -> Option<SecretString> {
    trim_secret(std::env::var(FOREMAN_LANE_CAP_ENV).ok()?)
}

pub(crate) fn attach_capability(
    mut params: Map<String, Value>,
    capability: Option<SecretString>,
) -> (Value, Option<SecretString>) {
    if let Some(capability) = capability {
        params
            .entry("capability")
            .or_insert_with(|| json!(capability.expose_secret()));
    }
    let sent = params.get("capability").and_then(Value::as_str);
    let sent = sent.map(SecretString::from);
    (Value::Object(params), sent)
}

/// Scrubs occurrences of `secret` from `text` before rendering CLI error messages.
pub fn scrub_secret(secret: &SecretString, text: &str) -> String {
    let needle = secret.expose_secret();
    if needle.is_empty() {
        return text.to_owned();
    }
    text.replace(needle, "[REDACTED]")
}

pub(crate) fn scrub_opt(secret: Option<&SecretString>, text: &str) -> String {
    match secret {
        Some(s) => scrub_secret(s, text),
        None => text.to_owned(),
    }
}

fn env_expected_uid(name: &str, value: Option<&OsStr>) -> Result<Option<u32>, RpcClientError> {
    parse_expected_uid_value(value, name)
        .map_err(|_| RpcClientError::InvalidPeerUidEnv(name.to_owned()))
}

fn resolve_socket_path(
    kind: SocketKind,
    explicit: Option<&Path>,
    has_lane_cap: bool,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, RpcClientError> {
    if let Some(path) = explicit.and_then(|p| non_empty_os_path(Some(p.as_os_str()))) {
        return Ok(path);
    }
    let (primary, fallback, default_path) = match kind {
        SocketKind::Reviewer => ("PAIR_REVIEWER_SOCKET", None, REVIEWER_SOCKET),
        SocketKind::QaLane => (
            "PAIR_QA_LANE_SOCKET",
            Some("PAIR_QA_SOCKET"),
            QA_LANE_SOCKET,
        ),
        SocketKind::QaFounder => ("PAIR_QA_FOUNDER_SOCKET", None, QA_FOUNDER_SOCKET),
        SocketKind::Relay => ("FOREMAN_RELAY_SOCKET", None, RELAY_SOCKET),
        SocketKind::Foremand => (
            "FOREMAN_SOCKET",
            Some("FOREMAN_DAEMON_SOCKET"),
            FOREMAND_LANE_SOCKET_PATH,
        ),
    };
    if let Some(path) = non_empty_os_path(env(primary).as_deref())
        .or_else(|| non_empty_os_path(fallback.and_then(&env).as_deref()))
    {
        return Ok(path);
    }
    if kind != SocketKind::Foremand || has_lane_cap {
        return Ok(PathBuf::from(default_path));
    }
    resolve_foreman_state_dir_from(env("XDG_STATE_HOME").as_deref(), env("HOME").as_deref())
        .map(|state| state.join("control").join(FOREMAND_SOCKET_FILENAME))
        .ok_or(RpcClientError::MissingSocketPath)
}

fn foremand_peer_uid(
    env_uid: Option<u32>,
    has_lane_cap: bool,
    euid: impl FnOnce() -> u32,
) -> Result<u32, RpcClientError> {
    match (env_uid, has_lane_cap) {
        (Some(uid), _) => Ok(uid),
        (None, false) => Ok(euid()),
        (None, true) => Err(RpcClientError::MissingDaemonUid),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamControl {
    Continue,
    Stop,
}

#[derive(Debug, Error)]
pub enum RpcClientError {
    #[error(
        "unable to resolve foremand socket path: pass --foremand-socket, set FOREMAN_SOCKET, or set an absolute XDG_STATE_HOME/HOME"
    )]
    MissingSocketPath,
    #[error("{FOREMAN_DAEMON_UID_ENV} must be set when authenticating with {FOREMAN_LANE_CAP_ENV}")]
    MissingDaemonUid,
    #[error("invalid numeric peer UID in environment variable {0}")]
    InvalidPeerUidEnv(String),
    #[error("{reason}; set {env_var}")]
    SidecarPeerUid {
        reason: String,
        env_var: &'static str,
    },
    #[error("output sink I/O error: {0}")]
    StreamSink(#[source] io::Error),
    #[error("{}", format_daemon_error(.code, .message, *.retry_at))]
    Daemon {
        code: String,
        message: String,
        retry_at: Option<i64>,
    },
    #[error("{0}")]
    Ipc(IpcError),
}

fn format_daemon_error(code: &str, message: &str, retry_at: Option<i64>) -> String {
    match retry_at {
        Some(ts) => format!("daemon error ({code}, retry_at={ts}): {message}"),
        None => format!("daemon error ({code}): {message}"),
    }
}

impl From<IpcError> for RpcClientError {
    fn from(err: IpcError) -> Self {
        match err {
            IpcError::Remote {
                code,
                message,
                retry_at,
            } => Self::Daemon {
                code,
                message,
                retry_at,
            },
            other => Self::Ipc(other),
        }
    }
}

impl RpcClientError {
    pub fn is_sink_broken_pipe(&self) -> bool {
        matches!(self, Self::StreamSink(err) if is_broken_pipe(err))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Ipc(err) if err.is_timeout())
    }
}

/// Maps an [`RpcClientError`] from `kind` into a redacted [`CliError`].
pub fn map_rpc_error(
    kind: SocketKind,
    err: RpcClientError,
    secret: Option<&SecretString>,
) -> CliError {
    match err {
        RpcClientError::Daemon { code, message, .. } => CliError::runtime_coded(
            scrub_opt(
                secret,
                &format!("{} error ({code}): {message}", kind.label()),
            ),
            Some(scrub_opt(secret, &code)),
            EXIT_USAGE_OR_ERROR,
        ),
        other => CliError::runtime(scrub_opt(secret, &other.to_string())),
    }
}

/// Resolves socket path + expected peer UID and connects a synchronous [`RpcClient`].
pub fn connect_daemon(
    kind: SocketKind,
    explicit_socket: Option<&Path>,
    read_timeout: Option<Duration>,
    write_timeout: Duration,
    has_lane_cap: bool,
) -> Result<RpcClient, RpcClientError> {
    let path = resolve_socket_path(kind, explicit_socket, has_lane_cap, |name| {
        std::env::var_os(name)
    })?;
    let env_uid = env_expected_uid(kind.uid_env(), std::env::var_os(kind.uid_env()).as_deref())?;
    let expected_uid = match kind {
        SocketKind::Foremand => foremand_peer_uid(env_uid, has_lane_cap, current_euid)?,
        SocketKind::Reviewer | SocketKind::QaLane | SocketKind::QaFounder | SocketKind::Relay => {
            resolve_sidecar_expected_peer_uid(&path, kind.endpoint(), env_uid).map_err(|err| {
                match err {
                    SidecarPeerUidError::Ipc(ipc) => RpcClientError::Ipc(ipc),
                    other => RpcClientError::SidecarPeerUid {
                        reason: other.to_string(),
                        env_var: kind.uid_env(),
                    },
                }
            })?
        }
    };
    RpcClient::connect_with_max_frame_bytes(
        &path,
        read_timeout,
        Some(write_timeout),
        expected_uid,
        kind.max_frame_bytes(),
    )
}

pub struct RpcClient {
    inner: SyncUnixRpcClient,
}

impl RpcClient {
    #[cfg(test)]
    pub fn connect(
        socket_path: &Path,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
        expected_peer_uid: u32,
    ) -> Result<Self, RpcClientError> {
        Self::connect_with_max_frame_bytes(
            socket_path,
            read_timeout,
            write_timeout,
            expected_peer_uid,
            MAX_CONTROL_FRAME_BYTES,
        )
    }

    pub fn connect_with_max_frame_bytes(
        socket_path: &Path,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
        expected_peer_uid: u32,
        max_frame_bytes: usize,
    ) -> Result<Self, RpcClientError> {
        let cfg = SyncRpcConfig {
            read_timeout,
            write_timeout,
            max_frame_bytes,
            expected_peer_uid: Some(expected_peer_uid),
        };
        let inner = SyncUnixRpcClient::connect(socket_path, cfg)?;
        Ok(Self { inner })
    }

    pub fn call(&mut self, op: &str, params: Value) -> Result<Value, RpcClientError> {
        Ok(self.inner.call(op, params)?)
    }

    pub fn call_stream_until<F>(
        &mut self,
        op: &str,
        params: Value,
        read_deadline: Option<Instant>,
        mut on_chunk: F,
    ) -> Result<Option<Value>, RpcClientError>
    where
        F: FnMut(Value) -> io::Result<StreamControl>,
    {
        enum StopReason {
            CallerStop,
            SinkErr(io::Error),
        }
        match self
            .inner
            .subscribe_until(op, params, read_deadline, |chunk| match on_chunk(chunk) {
                Ok(StreamControl::Continue) => ControlFlow::Continue(()),
                Ok(StreamControl::Stop) => ControlFlow::Break(StopReason::CallerStop),
                Err(err) => ControlFlow::Break(StopReason::SinkErr(err)),
            })? {
            ControlFlow::Continue(done) => Ok(Some(done)),
            ControlFlow::Break(StopReason::CallerStop) => Ok(None),
            ControlFlow::Break(StopReason::SinkErr(err)) => Err(RpcClientError::StreamSink(err)),
        }
    }
}

#[cfg(test)]
mod tests;
