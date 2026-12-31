//! Founder-only reads of what the daemons recorded about their work.
//!
//! Every connection pins the UID of its peer, and every request limits the response to the largest
//! frame that this client accepts. What a daemon returns is data, and is made inert before display.

use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::PathBuf;

use foreman_ipc::cli::CliError;
use foreman_ipc::peer::{
    SidecarPeerUidError, parse_expected_uid_value, resolve_sidecar_expected_peer_uid,
};
use foreman_ipc::{IpcError, SyncRpcConfig, SyncUnixRpcClient, current_euid, non_empty_os_path};
use foreman_protocol::observability::{
    AssessmentSummary, CaptureStatus, ClosureFollowupSummary, ClosureReviewSummary,
    ERR_PAGE_TOO_SMALL, GenerationSummary, ListAssessmentsResult, ListClosureFollowupsResult,
    ListClosureReviewsResult, ListGenerationsResult, ListJobsResult, ListRefineAttemptsResult,
    MAX_GENERATIONS_PAGE, MAX_SIDECAR_PAGE, RefineAttemptSummary, ReviewJobSummary, TranscriptMode,
    TranscriptPage, TranscriptStatus,
};
use foreman_protocol::redact::{MAX_ENCODED_RECORD_BYTES, neutralize_controls};
use foreman_protocol::{EXIT_USAGE_OR_ERROR, RepoSlug, SocketEndpoint, StatusParams};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::RpcOptions;
use crate::local_inspect::checkout_repo;
use crate::rpc_client::{RpcClientError, resolve_socket_path};

/// Largest response that is asked for and accepted. A page is held in memory whole.
const MAX_PAGE_BYTES: usize = 1024 * 1024;

/// Most records that a sidecar returns in one page.
pub(crate) const MAX_PAGE_LINES: u32 = 2_000;

/// Most bytes of records in one page. Any stored record fits.
const TRANSCRIPT_PAGE_BYTES: usize = 2 * MAX_ENCODED_RECORD_BYTES;

/// Rows of a listing in one page. An export holds a page of each of its listings.
pub(crate) const MAX_PAGE_ROWS: u32 = 100;

const _: () = assert!(MAX_PAGE_ROWS <= MAX_GENERATIONS_PAGE && MAX_PAGE_ROWS <= MAX_SIDECAR_PAGE);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    Foremand,
    Reviewerd,
    Qad,
}

struct SidecarSpec {
    endpoint: SocketEndpoint,
    socket_env: &'static str,
    uid_env: &'static str,
    transcript_op: &'static str,
    transcript_id: &'static str,
}

impl Service {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Foremand => "foremand",
            Self::Reviewerd => "reviewerd",
            Self::Qad => "qad",
        }
    }

    const fn sidecar(self) -> Option<SidecarSpec> {
        match self {
            Self::Foremand => None,
            Self::Reviewerd => Some(SidecarSpec {
                endpoint: SocketEndpoint::Reviewer,
                socket_env: "PAIR_REVIEWER_SOCKET",
                uid_env: "PAIR_REVIEWER_UID",
                transcript_op: "reviewer.transcript",
                transcript_id: "job_id",
            }),
            Self::Qad => Some(SidecarSpec {
                endpoint: SocketEndpoint::QaFounder,
                socket_env: "PAIR_QA_FOUNDER_SOCKET",
                uid_env: "PAIR_QA_UID",
                transcript_op: "qa.transcript",
                transcript_id: "assessment_id",
            }),
        }
    }
}

#[derive(Debug)]
enum Reason {
    /// No socket path is known.
    Socket(String),
    /// The UID that the daemon must have is not known.
    Uid(SidecarPeerUidError, &'static str),
    Ipc(IpcError),
}

/// Why a daemon's records could not be read.
#[derive(Debug)]
pub(crate) struct HistoryError {
    service: Service,
    reason: Reason,
}

impl HistoryError {
    pub(crate) fn malformed(service: Service, message: impl Into<String>) -> Self {
        let error = IpcError::MalformedResponse(message.into());
        Self {
            service,
            reason: Reason::Ipc(error),
        }
    }

    pub(crate) fn service(&self) -> Service {
        self.service
    }

    /// The code of a refusal by the daemon itself.
    pub(crate) fn remote_code(&self) -> Option<&str> {
        match &self.reason {
            Reason::Ipc(IpcError::Remote { code, .. }) => Some(code),
            _ => None,
        }
    }

    /// Whether the daemon is not installed or not running.
    pub(crate) fn is_unavailable(&self) -> bool {
        match &self.reason {
            Reason::Uid(error, _) => matches!(error, SidecarPeerUidError::UserNotFound { .. }),
            Reason::Ipc(error) => nobody_listens(error),
            Reason::Socket(_) => false,
        }
    }

    /// Whether it is not certain which account the daemon must have, or it has another one.
    pub(crate) fn is_untrusted(&self) -> bool {
        match &self.reason {
            Reason::Socket(_) | Reason::Uid(..) => !self.is_unavailable(),
            Reason::Ipc(error) => matches!(error, IpcError::PeerUidMismatch { .. }),
        }
    }

    /// Whether the daemon gave no answer at all.
    pub(crate) fn is_silence(&self) -> bool {
        !matches!(
            self.reason,
            Reason::Ipc(IpcError::Remote { .. } | IpcError::MalformedResponse(_))
        )
    }
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match &self.reason {
            Reason::Socket(reason) => reason.clone(),
            Reason::Uid(error @ SidecarPeerUidError::InvalidEnv(_), _) => error.to_string(),
            Reason::Uid(error, variable) => format!("{error}; set {variable}"),
            Reason::Ipc(error) => error.to_string(),
        };
        write!(f, "{}: {}", self.service.name(), inert_text(&reason))?;
        if self.remote_code() == Some(ERR_PAGE_TOO_SMALL) {
            write!(
                f,
                "; one item is larger than the {MAX_PAGE_BYTES}-byte response limit of this client, so run `foreman upgrade` to match the CLI and the daemon"
            )?;
        }
        Ok(())
    }
}

impl From<HistoryError> for CliError {
    fn from(error: HistoryError) -> Self {
        let code = error
            .remote_code()
            .map(|code| inert_text(code).into_owned());
        Self::runtime_coded(error.to_string(), code, EXIT_USAGE_OR_ERROR)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HistoryClient {
    service: Service,
    socket: PathBuf,
    config: SyncRpcConfig,
}

impl HistoryClient {
    pub(crate) fn new(rpc: RpcOptions<'_>, service: Service) -> Result<Self, HistoryError> {
        let endpoint = match service.sidecar() {
            None => resolve_socket_path(rpc.socket)
                .map(|socket| (socket, current_euid()))
                .map_err(|error| Reason::Socket(error.to_string())),
            Some(spec) => sidecar_endpoint(
                &spec,
                std::env::var_os(spec.socket_env).as_deref(),
                std::env::var_os(spec.uid_env).as_deref(),
            ),
        };
        let (socket, uid) = endpoint.map_err(|reason| HistoryError { service, reason })?;
        Ok(Self {
            service,
            socket,
            config: SyncRpcConfig {
                read_timeout: Some(rpc.default_timeout()),
                write_timeout: Some(rpc.default_timeout()),
                max_frame_bytes: MAX_PAGE_BYTES,
                expected_peer_uid: Some(uid),
            },
        })
    }

    pub(crate) fn service(&self) -> Service {
        self.service
    }

    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        op: &str,
        params: &impl Serialize,
    ) -> Result<T, HistoryError> {
        let answer = || -> Result<T, IpcError> {
            let mut params = serde_json::to_value(params)?;
            params["max_response_bytes"] = self.config.max_frame_bytes.into();
            let mut client = SyncUnixRpcClient::connect(&self.socket, self.config)?;
            serde_json::from_value(client.call(op, params)?)
                .map_err(|error| IpcError::MalformedResponse(error.to_string()))
        };
        answer().map_err(|error| HistoryError {
            service: self.service,
            reason: Reason::Ipc(error),
        })
    }

    fn malformed(&self, message: &str) -> HistoryError {
        HistoryError::malformed(self.service, message)
    }

    fn transcript_page(
        &self,
        id: Uuid,
        (mode, cursor): (TranscriptMode, Option<&str>),
        max_lines: u32,
    ) -> Result<TranscriptPage, HistoryError> {
        let spec = self
            .service
            .sidecar()
            .ok_or_else(|| self.malformed("this daemon keeps no transcripts"))?;
        let params = json!({
            (spec.transcript_id): id,
            "mode": mode,
            "cursor": cursor,
            "max_lines": max_lines,
            "max_bytes": TRANSCRIPT_PAGE_BYTES,
        });
        self.call(spec.transcript_op, &params)
    }

    /// Reads the newest records, at most `max_lines`. Fewer can also mean that they fill a page.
    pub(crate) fn transcript_tail(
        &self,
        id: Uuid,
        max_lines: u32,
    ) -> Result<TranscriptPage, HistoryError> {
        self.transcript_page(id, (TranscriptMode::Tail, None), max_lines)
    }

    /// Visits the pages of a transcript from `cursor`, or from its start, with the cursor of each.
    pub(crate) fn read_transcript<E: From<HistoryError>>(
        &self,
        id: Uuid,
        mut cursor: Option<String>,
        mut visit: impl FnMut(Option<&str>, &[String]) -> Result<(), E>,
    ) -> Result<TranscriptEnd, E> {
        loop {
            let mode = match cursor {
                Some(_) => TranscriptMode::After,
                None => TranscriptMode::Head,
            };
            let page = self.transcript_page(id, (mode, cursor.as_deref()), MAX_PAGE_LINES)?;
            if matches!(page.status, TranscriptStatus::Ok | TranscriptStatus::Eof) {
                visit(cursor.as_deref(), &page.lines)?;
            }
            if page.status != TranscriptStatus::Ok {
                return Ok(TranscriptEnd {
                    status: page.status,
                    capture_status: page.capture_status,
                });
            }
            if page.lines.is_empty() || page.next_cursor.is_none() || page.next_cursor == cursor {
                return Err(self.malformed("a transcript page does not advance").into());
            }
            cursor = page.next_cursor;
        }
    }
}

fn sidecar_endpoint(
    spec: &SidecarSpec,
    socket: Option<&OsStr>,
    uid: Option<&OsStr>,
) -> Result<(PathBuf, u32), Reason> {
    let unknown_uid = |error| Reason::Uid(error, spec.uid_env);
    let uid = parse_expected_uid_value(uid, spec.uid_env).map_err(unknown_uid)?;
    let socket = non_empty_os_path(socket)
        .or_else(|| spec.endpoint.default_system_path().map(PathBuf::from))
        .ok_or_else(|| Reason::Socket(format!("no socket path; set {}", spec.socket_env)))?;
    let uid =
        resolve_sidecar_expected_peer_uid(&socket, spec.endpoint, uid).map_err(unknown_uid)?;
    Ok((socket, uid))
}

/// Why a traversal of a transcript ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptEnd {
    pub(crate) status: TranscriptStatus,
    pub(crate) capture_status: CaptureStatus,
}

/// Position of a row in its newest-first listing.
type Key<'a> = (i64, &'a str, (u64, u64));

/// A row of one of the newest-first listings.
pub(crate) trait Row: DeserializeOwned {
    const SERVICE: Service;
    const OP: &'static str;
    type Page: DeserializeOwned;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>);
    fn key(&self) -> Key<'_>;
    fn repo(&self) -> &str;
}

impl Row for GenerationSummary {
    const SERVICE: Service = Service::Foremand;
    const OP: &'static str = "observability.list_generations";
    type Page = ListGenerationsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.generations, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        (
            self.started_at_ms,
            &self.attempt_id,
            (self.generation.into(), 0),
        )
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

impl Row for RefineAttemptSummary {
    const SERVICE: Service = Service::Foremand;
    const OP: &'static str = "observability.list_refine_attempts";
    type Page = ListRefineAttemptsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.attempts, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        (self.started_at_ms, &self.attempt_id, (0, 0))
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

impl Row for ClosureReviewSummary {
    const SERVICE: Service = Service::Foremand;
    const OP: &'static str = "observability.list_closure_reviews";
    type Page = ListClosureReviewsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.reviews, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        (self.created_at_ms, &self.review_id, (0, 0))
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

impl Row for ClosureFollowupSummary {
    const SERVICE: Service = Service::Foremand;
    const OP: &'static str = "observability.list_closure_followups";
    type Page = ListClosureFollowupsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.followups, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        let issues = (self.source_issue, self.followup_issue);
        (self.created_at_ms, &self.repo, issues)
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

impl Row for ReviewJobSummary {
    const SERVICE: Service = Service::Reviewerd;
    const OP: &'static str = "reviewer.list_jobs";
    type Page = ListJobsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.jobs, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        (self.order_ts_ms, &self.job_id, (0, 0))
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

impl Row for AssessmentSummary {
    const SERVICE: Service = Service::Qad;
    const OP: &'static str = "qa.list_assessments";
    type Page = ListAssessmentsResult;

    fn split(page: Self::Page) -> (Vec<Self>, Option<String>) {
        (page.assessments, page.next_cursor)
    }

    fn key(&self) -> Key<'_> {
        (self.started_at_ms, &self.assessment_id, (0, 0))
    }

    fn repo(&self) -> &str {
        &self.repo
    }
}

/// A newest-first listing of which one page is held at a time.
pub(crate) struct Listing<R> {
    client: HistoryClient,
    params: Value,
    rows: VecDeque<R>,
    more: bool,
    last: Option<(i64, String, (u64, u64))>,
}

impl<R: Row> Listing<R> {
    /// Reads the first page of the rows that `filter` selects.
    pub(crate) fn open(rpc: RpcOptions<'_>, filter: &impl Serialize) -> Result<Self, HistoryError> {
        let params = serde_json::to_value(filter)
            .map_err(|error| HistoryError::malformed(R::SERVICE, error.to_string()))?;
        let mut listing = Self {
            client: HistoryClient::new(rpc, R::SERVICE)?,
            params,
            rows: VecDeque::new(),
            more: true,
            last: None,
        };
        listing.fill()?;
        Ok(listing)
    }

    pub(crate) fn client(&self) -> &HistoryClient {
        &self.client
    }

    fn fill(&mut self) -> Result<(), HistoryError> {
        if !self.rows.is_empty() || !self.more {
            return Ok(());
        }
        let (rows, cursor) = R::split(self.client.call(R::OP, &self.params)?);
        let follows = match (&self.last, rows.first()) {
            (Some((at, id, part)), Some(first)) => first.key() < (*at, id.as_str(), *part),
            _ => true,
        };
        if !follows || !rows.is_sorted_by(|a, b| a.key() >= b.key()) {
            return Err(self.client.malformed("a listing is not newest first"));
        }
        self.more = cursor.is_some();
        match rows.last() {
            Some(last) => {
                let (at, id, part) = last.key();
                self.last = Some((at, id.to_owned(), part));
            }
            None if self.more => {
                return Err(self.client.malformed("a listing page does not advance"));
            }
            None => {}
        }
        self.params["cursor"] = cursor.into();
        self.rows = rows.into();
        Ok(())
    }

    pub(crate) fn peek(&mut self) -> Result<Option<&R>, HistoryError> {
        self.fill()?;
        Ok(self.rows.front())
    }

    pub(crate) fn next(&mut self) -> Result<Option<R>, HistoryError> {
        self.fill()?;
        Ok(self.rows.pop_front())
    }
}

pub(crate) fn parse_repo(repo: &str) -> Result<String, CliError> {
    RepoSlug::parse(repo)
        .map(|slug| slug.canonical_key())
        .map_err(|error| CliError::usage(format!("invalid --repo: {error}")))
}

/// Names the explicit repository, or the current checkout's if `foremand` manages it or cannot be
/// asked.
pub(crate) fn wanted_repo(
    rpc: RpcOptions<'_>,
    explicit: Option<&str>,
) -> Result<Option<String>, CliError> {
    if let Some(repo) = explicit {
        return parse_repo(repo).map(Some);
    }
    let Some(repo) = checkout_repo()? else {
        return Ok(None);
    };
    let status = match rpc.call_unary_raw("status", &StatusParams { repo: None }) {
        Ok(status) => status,
        Err(error) if is_absent(&error) => return Ok(Some(repo.to_ascii_lowercase())),
        Err(error) => return Err(CliError::runtime(error.to_string())),
    };
    let managed = status["repos"].as_array().is_some_and(|repos| {
        repos
            .iter()
            .filter_map(|row| row["repo"].as_str())
            .any(|managed| managed.eq_ignore_ascii_case(&repo))
    });
    Ok(managed.then(|| repo.to_ascii_lowercase()))
}

/// Whether nobody listens on the socket.
pub(crate) fn is_absent(error: &RpcClientError) -> bool {
    matches!(error, RpcClientError::Ipc(error) if nobody_listens(error))
}

fn nobody_listens(error: &IpcError) -> bool {
    matches!(
        error,
        IpcError::Connect { source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
    )
}

pub(crate) fn several_repos(repos: BTreeSet<String>) -> CliError {
    let candidates: Vec<_> = repos.into_iter().collect();
    CliError::usage(format!(
        "several repositories match; pass --repo with one of: {}",
        inert_text(&candidates.join(", "))
    ))
}

/// Finds the newest row that `filter` selects. Without a `repo`, all rows must share one.
pub(crate) fn newest<R: Row>(
    rpc: RpcOptions<'_>,
    filter: &impl Serialize,
    repo: Option<String>,
    one_repo: bool,
) -> Result<Option<R>, CliError> {
    let mut filter = serde_json::to_value(filter)
        .map_err(|error| CliError::runtime(format!("cannot encode the request: {error}")))?;
    let known = repo.is_some() || one_repo;
    filter["limit"] = if known { 1 } else { MAX_PAGE_ROWS }.into();
    if let Some(repo) = repo {
        filter["repo"] = repo.into();
    }
    let mut listing = Listing::<R>::open(rpc, &filter)?;
    let newest = listing.next()?;
    if known {
        return Ok(newest);
    }
    let mut repos: BTreeSet<_> = newest.iter().map(|row| row.repo().to_owned()).collect();
    while let Some(row) = listing.next()? {
        if !repos.contains(row.repo()) {
            repos.insert(row.repo().to_owned());
        }
    }
    if repos.len() > 1 {
        return Err(several_repos(repos));
    }
    Ok(newest)
}

/// Accepts only an ID that names exactly one record and one file.
pub(crate) fn canonical_id(id: &str) -> Option<Uuid> {
    foreman_ipc::transcript::canonical_transcript_id(id)
}

pub(crate) fn inert_text(text: &str) -> Cow<'_, str> {
    neutralize_controls(text)
}

/// Makes every text in `value` inert, names included.
pub(crate) fn inert(value: Value) -> Value {
    match value {
        Value::String(text) => match neutralize_controls(&text) {
            Cow::Borrowed(_) => Value::String(text),
            Cow::Owned(shown) => Value::String(shown),
        },
        Value::Array(items) => items.into_iter().map(inert).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(name, value)| (neutralize_controls(&name).into_owned(), inert(value)))
            .collect::<Map<_, _>>()
            .into(),
        other => other,
    }
}

pub(crate) fn inert_row(row: &impl Serialize) -> Result<Value, CliError> {
    serde_json::to_value(row)
        .map(inert)
        .map_err(|error| CliError::runtime(format!("cannot encode a record: {error}")))
}

/// Parses a stored record. A line that is not a JSON object becomes the text of one.
pub(crate) fn parse_record(line: &str) -> Value {
    serde_json::from_str(line)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "text": line }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_daemon_that_is_not_there_is_unavailable() {
        let user = || "sidecar".to_owned();
        let connect = |kind: io::ErrorKind| {
            Reason::Ipc(IpcError::Connect {
                path: PathBuf::new(),
                source: kind.into(),
            })
        };
        let uid = |error| Reason::Uid(error, "SIDECAR_UID");
        let remote = IpcError::Remote {
            code: ERR_PAGE_TOO_SMALL.to_owned(),
            message: String::new(),
            retry_at: None,
        };
        let mismatch = IpcError::PeerUidMismatch {
            expected: 1,
            actual: 2,
        };
        for (reason, unavailable, untrusted) in [
            (connect(io::ErrorKind::NotFound), true, false),
            (connect(io::ErrorKind::ConnectionRefused), true, false),
            (connect(io::ErrorKind::PermissionDenied), false, false),
            (
                uid(SidecarPeerUidError::UserNotFound { user: user() }),
                true,
                false,
            ),
            (uid(SidecarPeerUidError::InvalidEnv(user())), false, true),
            (
                uid(SidecarPeerUidError::RootServiceUser { user: user() }),
                false,
                true,
            ),
            (Reason::Socket(user()), false, true),
            (Reason::Ipc(mismatch), false, true),
            (Reason::Ipc(remote), false, false),
            (
                Reason::Ipc(IpcError::MalformedResponse(user())),
                false,
                false,
            ),
            (Reason::Ipc(IpcError::UnexpectedEof), false, false),
        ] {
            let error = HistoryError {
                service: Service::Reviewerd,
                reason,
            };
            assert_eq!(
                (error.is_unavailable(), error.is_untrusted()),
                (unavailable, untrusted),
                "{error}"
            );
        }
    }
}
