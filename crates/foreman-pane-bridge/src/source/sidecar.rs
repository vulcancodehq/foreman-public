//! Founder-only reads from the sockets of `foreman-reviewerd` and `foreman-qad`.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use foreman_ipc::peer::{
    SidecarPeerUidError, parse_expected_uid_value, resolve_sidecar_expected_peer_uid,
};
use foreman_ipc::{IpcError, SyncRpcConfig, SyncUnixRpcClient, non_empty_os_path};
use foreman_protocol::observability::{
    CaptureStatus, TranscriptMode, TranscriptPage, TranscriptStatus,
};
use foreman_protocol::redact::MAX_ENCODED_RECORD_BYTES;
use foreman_protocol::{ERR_NOT_FOUND, SocketEndpoint};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{SourceError, records};
use crate::model::{SidecarKind, SidecarRow, SidecarSnapshot, SidecarTranscript};
use crate::text::clean;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response that is asked for and accepted.
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_ROWS: u32 = 100;
const MAX_LINES: u32 = 2_000;
/// Any stored record fits.
const PAGE_BYTES: usize = 2 * MAX_ENCODED_RECORD_BYTES;

struct Spec {
    name: &'static str,
    endpoint: SocketEndpoint,
    uid_env: &'static str,
    list: &'static str,
    rows: &'static str,
    parse: fn(&Value) -> Option<SidecarRow>,
    transcript: &'static str,
    id: &'static str,
}

impl Spec {
    fn failure(&self, error: &CallError) -> SourceError {
        let reason = clean(&error.to_string(), 300);
        SourceError::Sidecar(format!("{}: {reason}", self.name))
    }
}

const REVIEWER: Spec = Spec {
    name: "foreman-reviewerd",
    endpoint: SocketEndpoint::Reviewer,
    uid_env: "PAIR_REVIEWER_UID",
    list: "reviewer.list_jobs",
    rows: "jobs",
    parse: records::review,
    transcript: "reviewer.transcript",
    id: "job_id",
};

const QA: Spec = Spec {
    name: "foreman-qad",
    endpoint: SocketEndpoint::QaFounder,
    uid_env: "PAIR_QA_UID",
    list: "qa.list_assessments",
    rows: "assessments",
    parse: records::assessment,
    transcript: "qa.transcript",
    id: "assessment_id",
};

#[derive(Debug, thiserror::Error)]
enum CallError {
    #[error("no socket path is known")]
    NoSocket,
    #[error("{0}")]
    Uid(#[from] SidecarPeerUidError),
    #[error("{0}")]
    Ipc(#[from] IpcError),
    #[error("the answer has an unknown form")]
    Invalid,
}

impl CallError {
    /// Whether the sidecar is not installed or does not run.
    fn is_absent(&self) -> bool {
        match self {
            Self::Uid(SidecarPeerUidError::UserNotFound { .. }) => true,
            Self::Ipc(IpcError::Connect { source, .. }) => matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ),
            _ => false,
        }
    }

    fn is_unknown_id(&self) -> bool {
        matches!(self, Self::Ipc(IpcError::Remote { code, .. }) if code == ERR_NOT_FOUND)
    }
}

/// Values that replace the installed socket of a sidecar and the account that must serve it.
#[derive(Debug, Clone, Default)]
pub struct SidecarEndpoint {
    pub socket: Option<OsString>,
    pub uid: Option<OsString>,
}

#[derive(Debug, Clone, Default)]
pub struct SidecarSockets {
    pub reviewer: SidecarEndpoint,
    pub qa: SidecarEndpoint,
}

impl SidecarSockets {
    /// Reads the variables that `foreman logs` reads.
    pub fn from_env() -> Self {
        let endpoint = |socket, uid| SidecarEndpoint {
            socket: env::var_os(socket),
            uid: env::var_os(uid),
        };
        Self {
            reviewer: endpoint("PAIR_REVIEWER_SOCKET", REVIEWER.uid_env),
            qa: endpoint("PAIR_QA_FOUNDER_SOCKET", QA.uid_env),
        }
    }

    pub(super) fn list(&self, repo: Option<&str>) -> SidecarSnapshot {
        let mut snapshot = SidecarSnapshot::default();
        for (endpoint, spec) in [(&self.reviewer, &REVIEWER), (&self.qa, &QA)] {
            match endpoint.list(spec, repo) {
                Ok(rows) => snapshot.rows.extend(rows),
                Err(error) if error.is_absent() => {}
                Err(error) => {
                    let reason = clean(&error.to_string(), 300);
                    snapshot.failures.push(format!("{}: {reason}", spec.name));
                }
            }
        }
        snapshot
    }

    pub(super) fn transcript(
        &self,
        kind: SidecarKind,
        id: Uuid,
        cursor: Option<&str>,
    ) -> Result<SidecarTranscript, SourceError> {
        let (endpoint, spec) = match kind {
            SidecarKind::Review => (&self.reviewer, &REVIEWER),
            SidecarKind::Qa => (&self.qa, &QA),
        };
        let page = match endpoint.page(spec, id, cursor) {
            Ok(page) => page,
            Err(error) if error.is_unknown_id() => TranscriptPage {
                status: TranscriptStatus::Unavailable,
                capture_status: CaptureStatus::Unavailable,
                lines: Vec::new(),
                has_more: false,
                next_cursor: None,
            },
            Err(error) if error.is_absent() => return Err(SourceError::Absent),
            Err(error) => return Err(spec.failure(&error)),
        };
        let lines = page.lines.iter();
        let transcript = SidecarTranscript {
            status: page.status,
            capture_status: Some(page.capture_status),
            records: lines
                .map(|line| records::sidecar_lines(line.as_bytes()))
                .collect(),
            next_cursor: page.next_cursor,
            full_snapshot: false,
        };
        if transcript.advances_from(cursor) {
            Ok(transcript)
        } else {
            Err(spec.failure(&CallError::Invalid))
        }
    }
}

impl SidecarEndpoint {
    /// Connects only to a server that runs as the expected account.
    fn call(&self, spec: &Spec, op: &str, mut params: Value) -> Result<Value, CallError> {
        let uid = parse_expected_uid_value(self.uid.as_deref(), spec.uid_env)?;
        let socket = non_empty_os_path(self.socket.as_deref())
            .or_else(|| spec.endpoint.default_system_path().map(PathBuf::from))
            .ok_or(CallError::NoSocket)?;
        let uid = resolve_sidecar_expected_peer_uid(&socket, spec.endpoint, uid)?;
        let config = SyncRpcConfig {
            read_timeout: Some(TIMEOUT),
            write_timeout: Some(TIMEOUT),
            max_frame_bytes: MAX_FRAME_BYTES,
            expected_peer_uid: Some(uid),
        };
        params["max_response_bytes"] = MAX_FRAME_BYTES.into();
        Ok(SyncUnixRpcClient::connect(&socket, config)?.call(op, params)?)
    }

    fn list(&self, spec: &Spec, repo: Option<&str>) -> Result<Vec<SidecarRow>, CallError> {
        let mut params = json!({"limit": MAX_ROWS});
        if let Some(repo) = repo {
            params["repo"] = repo.to_ascii_lowercase().into();
        }
        let answer = self.call(spec, spec.list, params)?;
        let rows = answer.get(spec.rows).and_then(Value::as_array);
        let rows = rows.ok_or(CallError::Invalid)?.iter();
        Ok(rows.filter_map(spec.parse).collect())
    }

    fn page(
        &self,
        spec: &Spec,
        id: Uuid,
        cursor: Option<&str>,
    ) -> Result<TranscriptPage, CallError> {
        let mode = match cursor {
            Some(_) => TranscriptMode::After,
            None => TranscriptMode::Head,
        };
        let params = json!({
            (spec.id): id,
            "mode": mode,
            "cursor": cursor,
            "max_lines": MAX_LINES,
            "max_bytes": PAGE_BYTES,
        });
        let answer = self.call(spec, spec.transcript, params)?;
        serde_json::from_value(answer).map_err(|_| CallError::Invalid)
    }
}
