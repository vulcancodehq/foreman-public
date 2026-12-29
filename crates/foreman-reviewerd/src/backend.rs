//! Reviewer AI backend execution (`codex` / `claude` / `agy`) with strict read-only CLI isolation,
//! credential env allowlisting, passwd-derived `HOME`, and RAII POSIX process-group cleanup.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fs::Permissions;
use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use foreman_git::redact_url_credentials;
use foreman_harness::{CapturedOutput, FromObject, ReadonlyRequest, ReadonlyTools, driver_for};
use foreman_ipc::read_regular_file_bounded_nofollow;
use foreman_ipc::transcript::{
    CapturedOutput as Captured, CapturedStream, OutputEnd, TranscriptScope,
};
use foreman_protocol::{HarnessKind, is_sensitive_key, redact_secrets};
use foreman_runtime::session::{
    DirectPipeTransport, SessionDescriptor, SessionProcess, SessionRequest, SessionRole,
    SessionTransport,
};
use foreman_runtime::subprocess::{
    ALLOWED_AI_CREDENTIAL_ENV, FORBIDDEN_PREFIXES, IsolatedSubprocessOptions, OutputDrainPolicy,
    ScrubbedEnvBuilder, SubprocessOutcome, apply_secret_env,
    is_allowed_credential_env_key as runtime_is_allowed_cred,
    is_forbidden_env_key as runtime_is_forbidden_env,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::{ReviewerEffort, validate_backend_model_effort};
use crate::prompt::MAX_AGY_PROMPT_BYTES;
use crate::store::{
    CandidateDecision, FindingCategory, FindingDisposition, FindingResolution, FindingSeverity,
    ReviewFinding, ReviewVerdict, VerifiedCandidate,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(2);
/// Codex streams the output of every command it runs before its answer.
const MAX_BACKEND_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// `reviewer.result` returns a discussion reply twice, and its JSON frame holds 1 MiB.
const MAX_ANSWER_BYTES: usize = 256 * 1024;
const MAX_BACKEND_STDERR_BYTES: usize = 256 * 1024;
const MAX_TIMEOUT_SCAN_WINDOW_BYTES: usize = 64 * 1024;
const MAX_TIMEOUT_TAIL_BYTES: usize = 1024;
const PEM_BEGIN: &str = "-----BEGIN ";

/// Read-only git subcommands permitted inside Claude's `--allowedTools` isolation list.
const CLAUDE_READONLY_GIT_COMMANDS: &[&str] = &[
    "diff",
    "log",
    "show",
    "status",
    "blame",
    "rev-parse",
    "merge-base",
    "ls-files",
    "cat-file",
    "rev-list",
];

macro_rules! review_schema {
    ($required:literal, $properties:literal) => {
        concat!(
            r#"{"type":"object","additionalProperties":false,"required":["verdict","summary","findings","resolutions""#,
            $required,
            r#"],"properties":{"#,
            r#""verdict":{"type":"string","enum":["approve","request_changes","comment"]},"#,
            r#""summary":{"type":"string"},"#,
            r#""findings":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["severity","category","path","line","title","body","previous"],"properties":{"#,
            r#""severity":{"type":"string","enum":["blocker","high","medium","low"]},"#,
            r#""category":{"type":"string","enum":["defect","divergence"]},"#,
            r#""path":{"type":["string","null"]},"#,
            r#""line":{"type":["integer","null"],"minimum":0,"maximum":4294967295},"#,
            r#""title":{"type":"string"},"#,
            r#""body":{"type":"string"},"#,
            r#""previous":{"type":["string","null"]}"#,
            r#"}}},"#,
            r#""resolutions":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["finding","disposition","reply"],"properties":{"#,
            r#""finding":{"type":"string"},"#,
            r#""disposition":{"type":"string","enum":["resolved","withdrawn"]},"#,
            r#""reply":{"type":"string"}"#,
            r#"}}}"#,
            $properties,
            "}}",
        )
    };
}

const REVIEW_OUTPUT_JSON_SCHEMA: &str = review_schema!("", "");
const VERIFICATION_OUTPUT_JSON_SCHEMA: &str = review_schema!(
    r#","verification""#,
    r#","verification":{"type":"array","items":{"type":"object","additionalProperties":false,
       "required":["id","decision","reason","merged_into"],"properties":{
         "id":{"type":"string"},
         "decision":{"type":"string","enum":["kept","duplicate","rejected"]},
         "reason":{"type":"string"},
         "merged_into":{"type":["integer","null"],"minimum":1,"maximum":4294967295}
       }}}"#
);

const DISCUSS_OUTPUT_JSON_SCHEMA: &str = concat!(
    r#"{"type":"object","additionalProperties":false,"required":["disposition","reply"],"properties":{"#,
    r#""disposition":{"type":"string","enum":["resolved","withdrawn","maintained"]},"#,
    r#""reply":{"type":"string"}"#,
    r#"}}"#,
);

/// What a backend session is asked, which decides the JSON that it answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    Review,
    /// The candidate findings of a split review.
    Verification,
    Discussion,
}

pub struct ReviewBackendRequest {
    pub repo: String,
    pub job_id: String,
    pub kind: Question,
    pub workspace_dir: PathBuf,
    pub reviewer_home: PathBuf,
    /// Reviewer-owned directory outside the PR checkout, for per-job files.
    pub state_dir: PathBuf,
    pub prompt: String,
    pub backend: HarnessKind,
    pub model: String,
    pub effort: ReviewerEffort,
    pub backend_command: Option<PathBuf>,
    pub resume_session_id: Option<String>,
    pub credential_env: HashMap<String, SecretString>,
    pub timeout: Duration,
    /// Receives the output of the backend process, whether or not it holds an answer.
    pub transcript: TranscriptScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewBackendOutput {
    pub answer: ReviewerAnswer,
    pub session_id: Option<String>,
}

/// What the model answered to a [`Question`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewerAnswer {
    Review {
        /// What the model chose. The daemon posts the verdict that the findings call for.
        verdict: ReviewVerdict,
        summary: String,
        /// The daemon assigns their IDs.
        findings: Vec<ReviewFinding>,
        resolutions: Vec<FindingResolution>,
    },
    Verification {
        summary: String,
        findings: Vec<ReviewFinding>,
        verification: Vec<VerifiedCandidate>,
    },
    Discussion {
        disposition: FindingDisposition,
        reply: String,
    },
}

impl ReviewerAnswer {
    /// `None` for an answer that cannot have findings.
    pub(crate) fn finding_count(&self) -> Option<usize> {
        match self {
            Self::Review { findings, .. } | Self::Verification { findings, .. } => {
                Some(findings.len())
            }
            Self::Discussion { .. } => None,
        }
    }

    /// The size of its texts in JSON, where one control character takes six bytes.
    fn encoded_bytes(&self) -> usize {
        let texts: Vec<&str> = match self {
            Self::Review {
                summary,
                findings,
                resolutions,
                ..
            } => std::iter::once(summary.as_str())
                .chain(findings.iter().flat_map(finding_texts))
                .chain(
                    resolutions
                        .iter()
                        .flat_map(|r| [r.finding.as_str(), r.reply.as_str()]),
                )
                .collect(),
            Self::Verification {
                summary,
                findings,
                verification,
            } => std::iter::once(summary.as_str())
                .chain(findings.iter().flat_map(finding_texts))
                .chain(
                    verification
                        .iter()
                        .flat_map(|v| [v.id.as_str(), v.reason.as_str()]),
                )
                .collect(),
            Self::Discussion { reply, .. } => vec![reply],
        };
        serde_json::to_string(&texts).map_or(usize::MAX, |json| json.len())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredReview {
    #[serde(deserialize_with = "word")]
    verdict: ReviewVerdict,
    summary: String,
    findings: Vec<FromObject<AnsweredFinding>>,
    resolutions: Vec<FromObject<AnsweredResolution>>,
}

fn finding_texts(f: &ReviewFinding) -> [&str; 3] {
    let path = f.path.as_deref().unwrap_or_default();
    [path, f.title.as_str(), f.body.as_str()]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredVerification {
    /// The daemon sets the verdict from the findings.
    #[serde(rename = "verdict", deserialize_with = "word")]
    _verdict: ReviewVerdict,
    summary: String,
    findings: Vec<FromObject<AnsweredFinding>>,
    /// A split review is the first of its loop, so there is nothing to resolve.
    #[serde(rename = "resolutions")]
    _resolutions: Vec<FromObject<AnsweredResolution>>,
    verification: Vec<FromObject<AnsweredCandidate>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredCandidate {
    id: String,
    #[serde(deserialize_with = "word")]
    decision: CandidateDecision,
    reason: String,
    #[serde(deserialize_with = "nullable")]
    merged_into: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredResolution {
    finding: String,
    #[serde(deserialize_with = "word")]
    disposition: FindingDisposition,
    reply: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredFinding {
    #[serde(deserialize_with = "word")]
    severity: FindingSeverity,
    #[serde(deserialize_with = "word")]
    category: FindingCategory,
    #[serde(deserialize_with = "nullable")]
    path: Option<String>,
    #[serde(deserialize_with = "nullable")]
    line: Option<u32>,
    title: String,
    body: String,
    #[serde(deserialize_with = "nullable")]
    previous: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredDiscussion {
    #[serde(deserialize_with = "word")]
    disposition: FindingDisposition,
    reply: String,
}

/// Reads an enum from a JSON string. Serde's own decoder also takes `{"approve":null}`.
fn word<'de, D: Deserializer<'de>, T: FromStr<Err: std::fmt::Display>>(
    deserializer: D,
) -> Result<T, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

/// Accepts null but, unlike a plain `Option` field, not a missing key.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

impl TryFrom<AnsweredReview> for ReviewerAnswer {
    type Error = String;

    fn try_from(answer: AnsweredReview) -> Result<Self, String> {
        let resolutions: Vec<_> = answer
            .resolutions
            .into_iter()
            .map(|FromObject(r)| FindingResolution {
                finding: r.finding,
                disposition: r.disposition,
                reply: r.reply,
            })
            .collect();
        if let Some(open) = resolutions.iter().find(|r| !r.disposition.closes()) {
            return Err(format!(
                "a review cannot answer finding {:?} with {:?}",
                open.finding,
                open.disposition.as_str()
            ));
        }
        Ok(Self::Review {
            verdict: answer.verdict,
            summary: answer.summary,
            findings: answer.findings.into_iter().map(review_finding).collect(),
            resolutions,
        })
    }
}

fn review_finding(FromObject(f): FromObject<AnsweredFinding>) -> ReviewFinding {
    ReviewFinding {
        id: String::new(),
        severity: f.severity,
        category: f.category,
        path: f.path,
        line: f.line,
        title: f.title,
        body: f.body,
        previous: f.previous,
    }
}

impl TryFrom<AnsweredVerification> for ReviewerAnswer {
    type Error = String;

    fn try_from(answer: AnsweredVerification) -> Result<Self, String> {
        let verification = answer
            .verification
            .into_iter()
            .map(|FromObject(v)| VerifiedCandidate {
                id: v.id,
                decision: v.decision,
                reason: v.reason,
                merged_into: v.merged_into,
            });
        Ok(Self::Verification {
            summary: answer.summary,
            findings: answer.findings.into_iter().map(review_finding).collect(),
            verification: verification.collect(),
        })
    }
}

impl TryFrom<AnsweredDiscussion> for ReviewerAnswer {
    type Error = String;

    fn try_from(answer: AnsweredDiscussion) -> Result<Self, String> {
        let disposition = answer.disposition;
        if !disposition.closes() && disposition != FindingDisposition::Maintained {
            return Err(format!(
                "a discussion cannot end with {:?}",
                disposition.as_str()
            ));
        }
        Ok(Self::Discussion {
            disposition,
            reply: answer.reply,
        })
    }
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("backend process was cancelled")]
    Cancelled,
    #[error("backend timed out after {0:?}")]
    Timeout(Duration),
    #[error("invalid backend invocation parameter: {0}")]
    InvalidParameter(String),
    #[error("backend spawn/I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("backend exited with status {status:?}: {stderr}")]
    NonZeroExit { status: Option<i32>, stderr: String },
    #[error("failed to parse backend output JSON: {detail}")]
    InvalidOutput { detail: String },
}

impl BackendError {
    /// Describes the failure for a transcript. Details that can quote the output of the process are
    /// left out, because the scrubber may have discarded them.
    pub(crate) fn record(&self) -> Value {
        let outcome = match self {
            Self::Cancelled => "cancelled",
            Self::Timeout(_) => "timed_out",
            Self::InvalidParameter(_) => "invalid_parameter",
            Self::Io(_) => "io_error",
            Self::NonZeroExit { .. } => "nonzero_exit",
            Self::InvalidOutput { .. } => "invalid_output",
        };
        let mut record = json!({"outcome": outcome});
        match self {
            Self::NonZeroExit { status, .. } => record["exit_code"] = json!(status),
            Self::InvalidParameter(_) | Self::Io(_) => record["reason"] = json!(self.to_string()),
            Self::Cancelled | Self::Timeout(_) | Self::InvalidOutput { .. } => {}
        }
        record
    }

    pub(crate) fn redacted(mut self, known: &[&str]) -> Self {
        if let Self::NonZeroExit { stderr: detail, .. } | Self::InvalidOutput { detail } = &mut self
        {
            *detail = redact_secrets(&redact_url_credentials(detail), known);
        }
        self
    }
}

pub(crate) fn sensitive_credential_values(
    env: &HashMap<String, SecretString>,
) -> impl Iterator<Item = &SecretString> {
    env.iter()
        .filter(|(key, value)| is_sensitive_key(key) && !value.expose_secret().trim().is_empty())
        .map(|(_, value)| value)
}

pub trait ReviewBackend: Send + Sync {
    fn execute<'a>(
        &'a self,
        request: ReviewBackendRequest,
        cancel_rx: watch::Receiver<Option<String>>,
    ) -> BoxFuture<'a, Result<ReviewBackendOutput, BackendError>>;
}

pub fn is_forbidden_backend_env_key(key: &str) -> bool {
    runtime_is_forbidden_env(key, FORBIDDEN_PREFIXES)
}

pub fn is_allowed_credential_env_key(key: &str) -> bool {
    runtime_is_allowed_cred(key, ALLOWED_AI_CREDENTIAL_ENV, FORBIDDEN_PREFIXES)
}

/// Validates an opaque backend `session_id` to prevent CLI option injection and path traversal
/// (alphanumeric leading byte, no `..`, bounded length, strict `[A-Za-z0-9._:-]+` alphabet).
pub fn validate_session_id(sid: &str) -> Result<(), BackendError> {
    if !foreman_protocol::is_valid_session_id(sid) {
        return Err(BackendError::InvalidParameter(format!(
            "invalid backend session_id {sid:?}"
        )));
    }
    Ok(())
}

/// Applies the union of provider allowlists when no harness is selected.
pub fn build_scrubbed_backend_env(
    base_env: &HashMap<String, String>,
    reviewer_home: &std::path::Path,
    credential_env: &HashMap<String, SecretString>,
) -> BTreeMap<String, SecretString> {
    ScrubbedEnvBuilder::ai_backend().build(base_env, reviewer_home, credential_env)
}

/// Builds the strictly scrubbed, provider-scoped environment for a specific reviewer backend,
/// preventing cross-provider credential leakage (e.g. OpenAI/Claude keys into `agy`).
pub fn build_scrubbed_backend_env_for(
    backend: HarnessKind,
    base_env: &HashMap<String, String>,
    reviewer_home: &std::path::Path,
    credential_env: &HashMap<String, SecretString>,
) -> BTreeMap<String, SecretString> {
    driver_for(backend).build_scrubbed_env(base_env, reviewer_home, credential_env)
}

/// Returns the JSON Schema every backend must answer `kind` with. OpenAI strict mode rejects a
/// schema unless every object lists all of its properties in `required`.
pub fn review_output_json_schema(kind: Question) -> &'static str {
    match kind {
        Question::Review => REVIEW_OUTPUT_JSON_SCHEMA,
        Question::Verification => VERIFICATION_OUTPUT_JSON_SCHEMA,
        Question::Discussion => DISCUSS_OUTPUT_JSON_SCHEMA,
    }
}

pub fn build_agy_readonly_settings(
    workspace_dir: &Path,
    reviewer_home: &Path,
    credential_env: &HashMap<String, SecretString>,
) -> Result<String, BackendError> {
    foreman_harness::build_agy_readonly_settings(workspace_dir, reviewer_home, credential_env)
        .map_err(BackendError::InvalidParameter)
}

pub fn build_backend_stdin(req: &ReviewBackendRequest) -> Result<Vec<u8>, BackendError> {
    let bytes = req.prompt.len();
    if req.backend == HarnessKind::Agy && bytes > MAX_AGY_PROMPT_BYTES {
        return Err(BackendError::InvalidParameter(format!(
            "agy prompt is {bytes} bytes, above the {MAX_AGY_PROMPT_BYTES}-byte limit"
        )));
    }
    Ok(driver_for(req.backend).encode_stdin(&req.prompt))
}

/// Codex reads its schema from `schema_file`. Claude and Antigravity take it inline.
pub fn build_backend_argv(
    req: &ReviewBackendRequest,
    schema_file: &Path,
    result_file: Option<&Path>,
) -> Result<(PathBuf, Vec<String>), BackendError> {
    validate_backend_model_effort(req.backend, &req.model, req.effort)
        .map_err(BackendError::InvalidParameter)?;
    driver_for(req.backend)
        .build_readonly_invocation(&ReadonlyRequest {
            workspace_dir: &req.workspace_dir,
            home: &req.reviewer_home,
            credential_env: &req.credential_env,
            model: &req.model,
            effort: Some(req.effort.as_str()),
            command: req.backend_command.as_deref(),
            resume_session_id: req.resume_session_id.as_deref(),
            tools: ReadonlyTools::Review {
                git_commands: CLAUDE_READONLY_GIT_COMMANDS,
            },
            schema_json: review_output_json_schema(req.kind),
            schema_file,
            result_file,
        })
        .map_err(BackendError::InvalidParameter)
}

#[derive(Clone)]
pub struct OsReviewBackend {
    cancel_grace: Duration,
    session_transport: Arc<dyn SessionTransport>,
}

impl Default for OsReviewBackend {
    fn default() -> Self {
        Self::new(DEFAULT_CANCEL_GRACE)
    }
}

impl OsReviewBackend {
    pub fn new(cancel_grace: Duration) -> Self {
        Self {
            cancel_grace,
            session_transport: Arc::new(DirectPipeTransport),
        }
    }

    pub fn with_session_transport(mut self, transport: Arc<dyn SessionTransport>) -> Self {
        self.session_transport = transport;
        self
    }
}

impl ReviewBackend for OsReviewBackend {
    fn execute<'a>(
        &'a self,
        request: ReviewBackendRequest,
        mut cancel_rx: watch::Receiver<Option<String>>,
    ) -> BoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        let cancel_grace = self.cancel_grace;
        Box::pin(async move {
            if cancel_rx.borrow().is_some() {
                return Err(BackendError::Cancelled);
            }
            let mut schema_file = tempfile::Builder::new()
                .prefix("output-schema-")
                .suffix(".json")
                .tempfile_in(&request.state_dir)?;
            schema_file.write_all(review_output_json_schema(request.kind).as_bytes())?;
            let result_file = (request.backend == HarnessKind::Codex)
                .then(|| {
                    tempfile::Builder::new()
                        .prefix("output-result-")
                        .suffix(".json")
                        .permissions(Permissions::from_mode(0o600))
                        .tempfile_in(&request.state_dir)
                })
                .transpose()?;
            let result_path = result_file.as_ref().map(tempfile::NamedTempFile::path);
            let (program, args) = build_backend_argv(&request, schema_file.path(), result_path)?;
            let stdin_bytes = build_backend_stdin(&request)?;
            let ambient: HashMap<String, String> = std::env::vars().collect();
            let scrubbed_env = build_scrubbed_backend_env_for(
                request.backend,
                &ambient,
                &request.reviewer_home,
                &request.credential_env,
            );

            let mut cmd = Command::new(&program);
            cmd.args(&args).current_dir(&request.workspace_dir);
            apply_secret_env(&mut cmd, &scrubbed_env);

            let opts = IsolatedSubprocessOptions {
                stdin_bytes: Some(stdin_bytes),
                max_stdout_bytes: MAX_BACKEND_OUTPUT_BYTES,
                max_stderr_bytes: MAX_BACKEND_STDERR_BYTES,
                timeout: request.timeout,
                cancel_grace,
                drain_policy: OutputDrainPolicy::Fixed {
                    timeout: Duration::from_secs(2),
                    collect_on_timeout: true,
                },
            };
            let descriptor = SessionDescriptor {
                role: SessionRole::Reviewer,
                repo: request.repo,
                target_id: request.job_id,
                harness: Some(request.backend),
                model: Some(request.model),
                session_id: uuid::Uuid::new_v4().to_string(),
                attachable: false,
            };
            let known: Vec<_> = sensitive_credential_values(&request.credential_env)
                .map(ExposeSecret::expose_secret)
                .collect();
            let stdout = capture_review_stdout(
                (self.session_transport.as_ref(), descriptor),
                cmd,
                opts,
                Some(&mut cancel_rx),
                (&known, &request.transcript),
            )
            .await?;
            let result = result_path
                .map(|path| read_result(path, &request.transcript))
                .transpose()?;
            parse_backend_output(
                request.backend,
                request.kind,
                CapturedOutput {
                    stdout: &stdout,
                    result_file: result.as_deref(),
                },
                &known,
            )
        })
    }
}

fn read_result(path: &Path, transcript: &TranscriptScope) -> Result<Vec<u8>, BackendError> {
    let result =
        read_regular_file_bounded_nofollow(path, MAX_BACKEND_OUTPUT_BYTES).map_err(|error| {
            BackendError::InvalidOutput {
                detail: error.to_string(),
            }
        })?;
    transcript.event("structured_result", json!({"bytes": result.len()}));
    Ok(result)
}

async fn capture_review_stdout(
    (transport, descriptor): (&dyn SessionTransport, SessionDescriptor),
    cmd: Command,
    mut options: IsolatedSubprocessOptions,
    cancel: Option<&mut watch::Receiver<Option<String>>>,
    (known, transcript): (&[&str], &TranscriptScope),
) -> Result<Vec<u8>, BackendError> {
    let timeout = options.timeout;
    let has_result_file = descriptor.harness == Some(HarnessKind::Codex);
    let stdout_limit = options.max_stdout_bytes;
    let stderr_limit = options.max_stderr_bytes;
    options.max_stdout_bytes = stdout_limit.saturating_add(1);
    options.max_stderr_bytes = stderr_limit.saturating_add(1);
    let (handle, process) = transport
        .start(
            descriptor,
            SessionRequest::Subprocess {
                command: cmd,
                options,
                cancel,
                on_spawn: None,
            },
        )
        .await
        .map_err(std::io::Error::other)?;
    let SessionProcess::Subprocess(process) = process else {
        return Err(std::io::Error::other("expected a reviewer subprocess session").into());
    };
    tracing::info!(session = ?handle.descriptor, "executing reviewer session");
    let outcome = transcribe(
        transcript.clone(),
        process.await?,
        (stdout_limit, stderr_limit),
    )
    .await?;
    match outcome {
        SubprocessOutcome::Cancelled(_) => Err(BackendError::Cancelled),
        SubprocessOutcome::TimedOut { stdout, stderr } => {
            warn_review_timeout(
                &handle.descriptor,
                timeout,
                (&stdout, stdout_limit),
                (&stderr, stderr_limit),
                known,
            );
            Err(BackendError::Timeout(timeout))
        }
        SubprocessOutcome::Exited {
            status, mut stderr, ..
        } if !status.success() => {
            stderr.truncate(stderr_limit);
            Err(BackendError::NonZeroExit {
                status: status.code(),
                stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
            })
        }
        SubprocessOutcome::Exited {
            stdout,
            stdout_truncated,
            ..
        } if !has_result_file && (stdout_truncated || stdout.len() > stdout_limit) => {
            Err(BackendError::InvalidOutput {
                detail: format!("output exceeds {stdout_limit} bytes"),
            })
        }
        SubprocessOutcome::Exited { mut stdout, .. } => {
            stdout.truncate(stdout_limit);
            Ok(stdout)
        }
    }
}

/// Writes what was kept of the process output before it is parsed or dropped.
async fn transcribe(
    transcript: TranscriptScope,
    outcome: SubprocessOutcome,
    (stdout_limit, stderr_limit): (usize, usize),
) -> std::io::Result<SubprocessOutcome> {
    fn stream(bytes: &[u8], limit: usize) -> CapturedStream<'_> {
        CapturedStream {
            bytes: &bytes[..bytes.len().min(limit)],
            truncated: bytes.len() > limit,
        }
    }
    tokio::task::spawn_blocking(move || {
        let (stdout, stderr, end) = match &outcome {
            SubprocessOutcome::Exited { stdout, stderr, .. } => (stdout, stderr, OutputEnd::Exited),
            SubprocessOutcome::TimedOut { stdout, stderr } => (stdout, stderr, OutputEnd::Stopped),
            SubprocessOutcome::Cancelled(_) => return outcome,
        };
        transcript.output(Captured {
            stdout: stream(stdout, stdout_limit),
            stderr: stream(stderr, stderr_limit),
            end,
        });
        outcome
    })
    .await
    .map_err(std::io::Error::other)
}

fn warn_review_timeout(
    session: &SessionDescriptor,
    timeout: Duration,
    (stdout, stdout_limit): (&[u8], usize),
    (stderr, stderr_limit): (&[u8], usize),
    known: &[&str],
) {
    let stdout_truncated = stdout.len() > stdout_limit;
    let stderr_truncated = stderr.len() > stderr_limit;
    tracing::warn!(
        ?session,
        ?timeout,
        stdout_bytes = stdout.len(),
        stderr_bytes = stderr.len(),
        stdout_truncated,
        stderr_truncated,
        stdout_tail = timeout_tail(stdout, stdout_truncated, known),
        stderr_tail = timeout_tail(stderr, stderr_truncated, known),
        "reviewer backend timed out"
    );
}

fn timeout_tail(output: &[u8], truncated: bool, known: &[&str]) -> String {
    let output = complete_timeout_output(output, truncated, known);
    let Some(last_content) = output
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace() && !byte.is_ascii_control())
    else {
        return String::new();
    };
    let start = timeout_window_start(&output[..=last_content]);
    let end = output.len().min(start + MAX_TIMEOUT_SCAN_WINDOW_BYTES);

    let mut known = known.to_vec();
    known.sort_unstable_by_key(|secret| Reverse(secret.len()));
    let raw = redact_timeout_literals(String::from_utf8_lossy(&output[start..end]), &known);
    let decoded = decode_timeout_escapes(&raw);
    let complete_len = complete_timeout_output(decoded.as_bytes(), false, &known).len();
    let text = redact_timeout_literals(Cow::Borrowed(&decoded[..complete_len]), &known);
    let at_eof = end == output.len() && complete_len == decoded.len();
    let urls_redacted = redact_timeout_urls(&text, at_eof);
    let redacted =
        redact_timeout_text(&urls_redacted, &output[..start]).replace('\0', "[REDACTED]");

    let tail = redacted.trim_matches(|c: char| c.is_whitespace() || timeout_log_control(c));
    let start = tail.ceil_char_boundary(tail.len().saturating_sub(MAX_TIMEOUT_TAIL_BYTES));
    tail[start..].replace(timeout_log_control, " ")
}

fn complete_timeout_output<'a>(output: &'a [u8], truncated: bool, known: &[&str]) -> &'a [u8] {
    let end = output.len();
    let bounded = &output[end.saturating_sub(MAX_TIMEOUT_SCAN_WINDOW_BYTES)..];
    if output.ends_with(b"\n") || (!truncated && !may_end_with_partial_credential(bounded, known)) {
        return output;
    }
    output
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(&[], |newline| &output[..=newline])
}

fn may_end_with_partial_credential(output: &[u8], known: &[&str]) -> bool {
    known.iter().any(|secret| {
        let secret = secret.as_bytes();
        let Some(prefix) = secret.get(..4) else {
            return false;
        };
        let suffix = &output[output.len().saturating_sub(secret.len() - 1)..];
        suffix
            .windows(prefix.len())
            .enumerate()
            .any(|(index, bytes)| {
                let candidate = &suffix[index..];
                bytes == prefix && secret.starts_with(&candidate[..candidate.len().min(64)])
            })
    })
}

fn timeout_window_start(output: &[u8]) -> usize {
    let start = output.len().saturating_sub(MAX_TIMEOUT_SCAN_WINDOW_BYTES);
    if start == 0 || output[start - 1] == b'\n' {
        return start;
    }
    output[start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(output.len(), |newline| start + newline + 1)
}

fn timeout_prefix_has_open_pem(prefix: &[u8]) -> bool {
    prefix
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, &byte)| (byte == b'-').then_some(&prefix[index..]))
        .find(|suffix| suffix.starts_with(PEM_BEGIN.as_bytes()) || suffix.starts_with(b"-----END "))
        .is_some_and(|suffix| suffix.starts_with(PEM_BEGIN.as_bytes()))
}

fn redact_timeout_text(text: &str, prefix: &[u8]) -> String {
    if timeout_prefix_has_open_pem(prefix) {
        return redact_secrets(&format!("{PEM_BEGIN}{text}"), &[]);
    }
    let prefix = prefix.trim_ascii_end();
    let follows_auth_scheme = [b"Bearer".as_slice(), b"Basic"].into_iter().any(|scheme| {
        let start = prefix.len().saturating_sub(scheme.len());
        prefix[start..].eq_ignore_ascii_case(scheme)
            && prefix[..start]
                .last()
                .is_none_or(|byte| !byte.is_ascii_alphanumeric())
    });
    if follows_auth_scheme {
        let mut redacted = redact_secrets(&format!("Bearer {text}"), &[]);
        redacted.replace_range(.."Bearer ".len(), "");
        return redacted;
    }
    redact_secrets(text, &[])
}

fn redact_timeout_literals<'a>(mut text: Cow<'a, str>, known: &[&str]) -> Cow<'a, str> {
    for &secret in known {
        if !secret.is_empty() && text.contains(secret) {
            text = Cow::Owned(text.replace(secret, "\0"));
        }
    }
    text
}

fn decode_timeout_escapes(mut text: &str) -> Cow<'_, str> {
    let Some((before, mut escaped)) = text.split_once('\\') else {
        return Cow::Borrowed(text);
    };
    let mut decoded = String::with_capacity(text.len());
    decoded.push_str(before);
    loop {
        if let Some((ch, consumed)) = timeout_escape(escaped) {
            decoded.push(ch);
            text = &escaped[consumed..];
        } else {
            decoded.push('\\');
            text = escaped;
        }
        let Some((before, after)) = text.split_once('\\') else {
            decoded.push_str(text);
            return Cow::Owned(decoded);
        };
        decoded.push_str(before);
        escaped = after;
    }
}

fn timeout_escape(escaped: &str) -> Option<(char, usize)> {
    let ch = match *escaped.as_bytes().first()? {
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'b' => '\u{0008}',
        b'f' => '\u{000c}',
        byte @ (b'"' | b'/' | b'\\') => char::from(byte),
        b'u' => return timeout_unicode_escape(escaped),
        _ => return None,
    };
    Some((ch, 1))
}

fn timeout_unicode_escape(escaped: &str) -> Option<(char, usize)> {
    let parse_hex = |hex: &str| {
        if hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            u16::from_str_radix(hex, 16).ok()
        } else {
            None
        }
    };
    let first = parse_hex(escaped.get(1..5)?)?;
    if let Some(ch) = char::from_u32(u32::from(first)) {
        return Some((ch, 5));
    }
    let next = escaped.get(5..)?.strip_prefix("\\u")?;
    let second = parse_hex(next.get(..4)?)?;
    Some((char::decode_utf16([first, second]).next()?.ok()?, 11))
}

fn redact_timeout_urls(text: &str, at_eof: bool) -> String {
    let mut separators = text.match_indices("://").map(|(index, _)| index);
    let Some(mut start) = separators.next() else {
        return text.to_owned();
    };
    let mut redacted = String::with_capacity(text.len());
    redacted.push_str(&text[..start]);
    for end in separators.chain([text.len()]) {
        let rest = &text[start + "://".len()..end];
        if at_eof
            && end == text.len()
            && !rest.contains(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
        {
            redacted.push_str("://[REDACTED]");
        } else {
            redacted.push_str(&redact_url_credentials(&text[start..end]));
        }
        start = end;
    }
    redacted
}

fn timeout_log_control(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Parses the backend's answer to a prompt of `kind`. A JSON example quoted inside prose is never read
/// as the verdict.
pub fn parse_backend_output_for(
    backend: HarnessKind,
    kind: Question,
    stdout: &[u8],
) -> Result<ReviewBackendOutput, BackendError> {
    parse_backend_output(
        backend,
        kind,
        CapturedOutput {
            stdout,
            result_file: None,
        },
        &[],
    )
}

fn parse_backend_output(
    backend: HarnessKind,
    kind: Question,
    output: CapturedOutput<'_>,
    known: &[&str],
) -> Result<ReviewBackendOutput, BackendError> {
    match kind {
        Question::Review => parse_answer::<AnsweredReview>(backend, output, known),
        Question::Verification => parse_answer::<AnsweredVerification>(backend, output, known),
        Question::Discussion => parse_answer::<AnsweredDiscussion>(backend, output, known),
    }
    .map_err(|detail| BackendError::InvalidOutput { detail })
}

fn parse_answer<T>(
    backend: HarnessKind,
    output: CapturedOutput<'_>,
    known: &[&str],
) -> Result<ReviewBackendOutput, String>
where
    T: DeserializeOwned,
    ReviewerAnswer: TryFrom<T, Error = String>,
{
    let (answer, session_id) = driver_for(backend)
        .parse_structured_output_with_secrets(output, known)?
        .decode::<T>()
        .map_err(|e| e.to_string())?;
    let session_id = session_id.filter(|sid| {
        let safe = validate_session_id(sid).is_ok();
        if !safe {
            tracing::warn!(session_id = %sid, "discarded unsafe session_id from backend output");
        }
        safe
    });
    let answer: ReviewerAnswer = answer.try_into()?;
    if answer.encoded_bytes() > MAX_ANSWER_BYTES {
        return Err(format!("the answer exceeds {MAX_ANSWER_BYTES} bytes"));
    }
    Ok(ReviewBackendOutput { answer, session_id })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::Mutex;

    use foreman_runtime::{SessionExecution, SessionHandle};

    use foreman_ipc::transcript::{Transcript, TranscriptDir};
    use foreman_protocol::observability::CaptureStatus;
    use foreman_protocol::redact::SecretScrubber;

    use super::*;

    #[test]
    fn stdin_limits_prompt_bytes_only_for_agy() {
        let at_limit = "λ".repeat(64 * 1024);
        let above_limit = format!("{at_limit}a");
        for (backend, prompt, accepted) in [
            (HarnessKind::Agy, &at_limit, true),
            (HarnessKind::Agy, &above_limit, false),
            (HarnessKind::Codex, &above_limit, true),
            (HarnessKind::Claude, &above_limit, true),
        ] {
            let request = ReviewBackendRequest {
                repo: "acme/test".into(),
                job_id: "job".into(),
                kind: Question::Review,
                workspace_dir: PathBuf::new(),
                reviewer_home: PathBuf::new(),
                state_dir: PathBuf::new(),
                prompt: prompt.clone(),
                backend,
                model: String::new(),
                effort: ReviewerEffort::High,
                backend_command: None,
                resume_session_id: None,
                credential_env: HashMap::new(),
                timeout: Duration::from_secs(5),
                transcript: Default::default(),
            };
            let stdin = build_backend_stdin(&request);
            if accepted {
                assert!(!stdin.unwrap().is_empty(), "{backend:?}");
            } else {
                let Err(BackendError::InvalidParameter(message)) = stdin else {
                    panic!(
                        "expected {backend:?} to refuse a {}-byte prompt",
                        prompt.len()
                    );
                };
                assert!(message.contains(&above_limit.len().to_string()));
                assert!(message.contains(&at_limit.len().to_string()));
            }
        }
    }

    #[derive(Default)]
    struct CodexResultTransport(Mutex<Option<PathBuf>>);

    impl SessionTransport for CodexResultTransport {
        fn start<'a>(
            &'a self,
            descriptor: SessionDescriptor,
            request: SessionRequest<'a>,
        ) -> BoxFuture<'a, foreman_runtime::RuntimeResult<SessionExecution<'a>>> {
            Box::pin(async move {
                let SessionRequest::Subprocess { command, .. } = request else {
                    panic!("expected subprocess");
                };
                let mut args = command.as_std().get_args();
                assert!(args.any(|arg| arg == "--output-last-message"));
                let path = PathBuf::from(args.next().unwrap());
                assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
                fs::write(&path, br#"{"verdict":"approve","summary":"from file","findings":[],"resolutions":[]}"#)?;
                *self.0.lock().unwrap() = Some(path);
                let process = SessionProcess::Subprocess(Box::pin(async {
                    Ok(SubprocessOutcome::Exited {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: b"diagnostic logs\n".to_vec(),
                        stderr: Vec::new(),
                        stdout_truncated: false,
                        stderr_truncated: false,
                    })
                }));
                Ok((SessionHandle::new(descriptor), process))
            })
        }
    }

    #[tokio::test]
    async fn codex_uses_its_private_result_file_even_with_noisy_stdout() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path();
        let request = ReviewBackendRequest {
            repo: "acme/test".into(),
            job_id: "job".into(),
            kind: Question::Review,
            workspace_dir: path.to_owned(),
            reviewer_home: path.to_owned(),
            state_dir: path.to_owned(),
            prompt: "review".into(),
            backend: HarnessKind::Codex,
            model: "gpt-6.2-sol".into(),
            effort: ReviewerEffort::High,
            backend_command: None,
            resume_session_id: None,
            credential_env: HashMap::new(),
            timeout: Duration::from_secs(5),
            transcript: Default::default(),
        };
        let transport = Arc::new(CodexResultTransport::default());
        let backend = OsReviewBackend::default().with_session_transport(transport.clone());
        let (_cancel, rx) = watch::channel(None);
        let output = backend.execute(request, rx).await.unwrap();
        assert!(
            matches!(output.answer, ReviewerAnswer::Review { summary, .. } if summary == "from file")
        );
        assert!(!transport.0.lock().unwrap().as_ref().unwrap().exists());
    }

    struct TimedOutTransport {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    impl SessionTransport for TimedOutTransport {
        fn start<'a>(
            &'a self,
            descriptor: SessionDescriptor,
            request: SessionRequest<'a>,
        ) -> BoxFuture<'a, foreman_runtime::RuntimeResult<SessionExecution<'a>>> {
            Box::pin(async move {
                let SessionRequest::Subprocess { options, .. } = request else {
                    panic!("expected subprocess");
                };
                let capture = |bytes: &[u8], limit| match options.drain_policy {
                    OutputDrainPolicy::Fixed {
                        collect_on_timeout: true,
                        ..
                    } => bytes[..bytes.len().min(limit)].to_vec(),
                    _ => Vec::new(),
                };
                let stdout = capture(&self.stdout, options.max_stdout_bytes);
                let stderr = capture(&self.stderr, options.max_stderr_bytes);
                let process = SessionProcess::Subprocess(Box::pin(async move {
                    Ok(SubprocessOutcome::TimedOut { stdout, stderr })
                }));
                Ok((SessionHandle::new(descriptor), process))
            })
        }
    }

    #[derive(Clone, Default)]
    struct WarningLog(Arc<Mutex<Vec<WarningFields>>>);

    #[derive(Default)]
    struct WarningFields(BTreeMap<&'static str, String>);

    impl tracing::field::Visit for WarningFields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name(), value.to_owned());
        }
    }

    impl tracing::Subscriber for WarningLog {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = WarningFields::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields);
        }
    }

    #[tokio::test]
    async fn review_timeout_logs_redacted_output_and_preserves_the_error() {
        const KEY: &str = "synthetic-review-credential";
        const URL: &str = "https://user:url-secret@example.test/path";
        let stdout = format!("stdout: {KEY}\n{URL}\r\nstdout pending\n");
        let stderr_status = format!("stderr: {KEY}\n{URL}\u{2028}\x1bstderr pending\n");
        let padding = "\n".repeat(MAX_BACKEND_STDERR_BYTES - stderr_status.len() - 12);
        let stderr = format!("{padding}{stderr_status}{KEY}\n");
        let state = tempfile::tempdir().unwrap();
        let request = ReviewBackendRequest {
            repo: "acme/test".into(),
            job_id: "timeout-job".into(),
            kind: Question::Review,
            workspace_dir: state.path().to_owned(),
            reviewer_home: state.path().to_owned(),
            state_dir: state.path().to_owned(),
            prompt: "review".into(),
            backend: HarnessKind::Codex,
            model: "gpt-6.2-sol".into(),
            effort: ReviewerEffort::High,
            backend_command: None,
            resume_session_id: None,
            credential_env: HashMap::from([("OPENAI_API_KEY".into(), SecretString::from(KEY))]),
            timeout: Duration::from_secs(5),
            transcript: Default::default(),
        };
        let timeout = request.timeout;
        let transport = Arc::new(TimedOutTransport {
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        });
        let backend = OsReviewBackend::default().with_session_transport(transport);
        let (_cancel, rx) = watch::channel(None);
        let warnings = WarningLog::default();
        let _subscriber = tracing::subscriber::set_default(warnings.clone());

        let error = backend.execute(request, rx).await.unwrap_err();

        assert!(matches!(error, BackendError::Timeout(actual) if actual == timeout));
        let warnings = warnings.0.lock().unwrap();
        let [WarningFields(fields)] = warnings.as_slice() else {
            panic!("expected one timeout warning");
        };
        assert!(fields["session"].contains("timeout-job"));
        assert_eq!(fields["timeout"], format!("{timeout:?}"));
        for (stream, bytes, truncated) in [
            ("stdout", stdout.len(), false),
            ("stderr", MAX_BACKEND_STDERR_BYTES + 1, true),
        ] {
            assert_eq!(
                fields[format!("{stream}_bytes").as_str()],
                bytes.to_string()
            );
            assert_eq!(
                fields[format!("{stream}_truncated").as_str()],
                truncated.to_string()
            );
            let tail = &fields[format!("{stream}_tail").as_str()];
            assert!(tail.contains("[REDACTED]@example.test/path"));
            assert!(tail.ends_with(&format!("{stream} pending")));
            assert!(!tail.contains("synthetic-rev"));
            assert!(!tail.contains("user:"));
            assert!(!tail.contains("url-secret"));
            assert!(!tail.contains(['\n', '\r', '\u{2028}', '\x1b']));
        }
    }

    #[test]
    fn timeout_tails_redact_credentials_before_clipping() {
        const KEY: &str = "test-provider-key";
        const PUNCTUATED: &str = r#"fixture"key\part://url-user@host/path"#;
        let progress = "界".repeat(340);
        let url_path = "界".repeat(338);
        let encoded = serde_json::to_string(PUNCTUATED)
            .unwrap()
            .replace('/', r"\/");
        for (output, truncated, expected_end, private_fragment) in [
            (
                format!("old output\n{KEY}{progress}"),
                false,
                progress.as_str(),
                "-key",
            ),
            (
                format!("https://user:private-url-secret@host/{url_path}"),
                false,
                url_path.as_str(),
                "cret@",
            ),
            (
                "https://safe.example\nhttps://user:later-url-secret@example.test/path".into(),
                false,
                "https://[REDACTED]@example.test/path",
                "later-url-secret",
            ),
            (
                "fatal: https://user:secret value@example.com/repo.git\n".into(),
                false,
                "https://[REDACTED]@example.com/repo.git",
                "secret",
            ),
            (
                "fatal: https://user:secret\nvalue@example.com/repo.git\n".into(),
                false,
                "https://[REDACTED]@example.com/repo.git",
                "secret",
            ),
            (format!("{progress}waiting!"), false, "waiting!", "�"),
            (
                "waiting\nfetch https://user:p@rtial-url-pass".into(),
                true,
                "waiting",
                "rtial-url-pass",
            ),
            (
                "fetch https://user:p@rtial-url-pass".into(),
                false,
                "https://[REDACTED]",
                "rtial-url-pass",
            ),
            (
                "waiting\nkey=test-provider".into(),
                false,
                "waiting",
                "test-provider",
            ),
            (
                r#"{"error":"HTTP 401\nBearer eyJfixture.jwt"}"#.into(),
                false,
                r#"Bearer [REDACTED]"}"#,
                "eyJfixture",
            ),
            (
                r"Authorization: Basic\tfixture-basic".into(),
                false,
                "Basic [REDACTED]",
                "fixture-basic",
            ),
            (
                r"Authorization: Bearer\teyJfixture.jwt".into(),
                false,
                "Bearer [REDACTED]",
                "eyJfixture",
            ),
            (
                r#"{"error":"HTTP 401\u0009Bearer eyJfixture.jwt"}"#.into(),
                false,
                r#"Bearer [REDACTED]"}"#,
                "eyJfixture",
            ),
            (
                r#"{"error":"auth failed\rsk-live-1234567890abcdef"}"#.into(),
                false,
                r#"[REDACTED]"}"#,
                "1234567890abcdef",
            ),
            (
                r#"{"url":"https:\/\/user:fixture-pass@host\/v1"}"#.into(),
                false,
                r#"https://[REDACTED]@host/v1"}"#,
                "fixture-pass",
            ),
            (
                format!("key={encoded} progress"),
                false,
                r#"key="[REDACTED]" progress"#,
                "fixture\"key",
            ),
            (
                format!("key={PUNCTUATED} progress"),
                false,
                "key=[REDACTED] progress",
                "fixture\"key",
            ),
            (
                "https://api.openai.com\nmodel=gpt\nretrying...\n".into(),
                false,
                "https://api.openai.com model=gpt retrying...",
                "[REDACTED]",
            ),
        ] {
            let tail = timeout_tail(output.as_bytes(), truncated, &[KEY, PUNCTUATED]);
            assert!(tail.len() <= 1024);
            assert!(tail.ends_with(expected_end), "{tail:?}");
            assert!(!tail.contains(private_fragment), "{tail:?}");
        }
    }

    #[test]
    fn timeout_tails_keep_benign_output_and_skip_uncertain_boundaries() {
        let known = ["synthetic-value", "API-fixture-key", "/fixture/path"];
        for line in [
            "waiting for tool results",
            "waiting for API A",
            "waiting at /",
        ] {
            assert_eq!(timeout_tail(line.as_bytes(), false, &known), line);
        }
        for (output, expected) in [
            (b"".as_slice(), ""),
            (b" \t\r\n", ""),
            (b"status \xff\xfe pending\n", "status �� pending"),
            (br"status \u+041", r"status \u+041"),
            (b"waiting\nkey=synthe", "waiting"),
            (
                "status\u{202e}\u{2069}pending\n".as_bytes(),
                "status  pending",
            ),
        ] {
            assert_eq!(timeout_tail(output, false, &known), expected);
        }

        let long_line = "a".repeat(80 * 1024);
        for (output, expected) in [
            (format!("{long_line}\nretrying\n"), "retrying"),
            (
                format!("{long_line} Authorization: Bearer\neyJfixture.jwt\nretrying\n"),
                "[REDACTED] retrying",
            ),
            (
                format!(
                    concat!("-----BE", "GIN PRIVATE KEY-----\n{}\nprivate-fixture\n"),
                    long_line
                ),
                "[REDACTED]",
            ),
            (
                format!(
                    "-----BEGIN PRIVATE KEY-----\n{long_line}\nprivate-fixture\n-----END PRIVATE KEY-----\nretrying\n"
                ),
                "[REDACTED] retrying",
            ),
        ] {
            assert_eq!(timeout_tail(output.as_bytes(), false, &known), expected);
        }
    }

    #[tokio::test]
    async fn review_backend_rejects_stdout_only_above_the_limit() {
        let transcript = TranscriptScope::default();
        let run = |extra: usize| {
            let mut command = Command::new("/usr/bin/head");
            command.args([
                "-c",
                &(MAX_BACKEND_OUTPUT_BYTES + extra).to_string(),
                "/dev/zero",
            ]);
            let descriptor = SessionDescriptor {
                role: SessionRole::Reviewer,
                repo: "acme/test".into(),
                target_id: "output-limit".into(),
                harness: Some(HarnessKind::Claude),
                model: None,
                session_id: format!("output-limit-{extra}"),
                attachable: false,
            };
            let options = IsolatedSubprocessOptions {
                stdin_bytes: None,
                max_stdout_bytes: MAX_BACKEND_OUTPUT_BYTES,
                max_stderr_bytes: MAX_BACKEND_STDERR_BYTES,
                timeout: Duration::from_secs(20),
                cancel_grace: DEFAULT_CANCEL_GRACE,
                drain_policy: OutputDrainPolicy::UntilDeadline,
            };
            capture_review_stdout(
                (&DirectPipeTransport, descriptor),
                command,
                options,
                None,
                (&[], &transcript),
            )
        };
        let (at_limit, over_limit) = tokio::join!(run(0), run(1));
        assert_eq!(at_limit.unwrap().len(), MAX_BACKEND_OUTPUT_BYTES);
        assert!(matches!(
            over_limit,
            Err(BackendError::InvalidOutput { .. })
        ));
    }

    #[tokio::test]
    async fn backend_output_is_transcribed_however_the_process_ends() {
        const KEY: &str = "synthetic-review-credential";
        let exited = |code: i32, stdout: &str, stderr: &str| SubprocessOutcome::Exited {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let clipped = format!("{}\nclipped", "x".repeat(10));
        for (outcome, limit, stdout, stderr, status) in [
            (
                exited(0, &format!("{KEY}\n{{\"a\":1}}"), ""),
                4096,
                vec!["[REDACTED]", "{\"a\":1}"],
                vec![],
                CaptureStatus::Complete,
            ),
            (
                exited(3, "out\n", "failed\n"),
                4096,
                vec!["out"],
                vec!["failed"],
                CaptureStatus::Complete,
            ),
            (
                exited(0, &clipped, "e\n"),
                12,
                vec!["xxxxxxxxxx"],
                vec!["e"],
                CaptureStatus::Partial,
            ),
            (
                SubprocessOutcome::TimedOut {
                    stdout: b"kept\n{\"cut\":1}".to_vec(),
                    stderr: Vec::new(),
                },
                4096,
                vec!["kept"],
                vec![],
                CaptureStatus::Partial,
            ),
            (
                SubprocessOutcome::TimedOut {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                4096,
                vec![],
                vec![],
                CaptureStatus::Unavailable,
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = TranscriptDir::new(temp.path().join("transcripts"));
            let transcript = Transcript::open(&dir, uuid::Uuid::nil(), 1 << 20, || 0);
            let scope = TranscriptScope::new(
                transcript.clone(),
                json!({}),
                Arc::new(SecretScrubber::new([KEY])),
            );
            transcribe(scope, outcome, (limit, limit)).await.unwrap();
            assert_eq!(transcript.close().status, status);
            let path = temp
                .path()
                .join("transcripts")
                .join(format!("{}.jsonl", uuid::Uuid::nil()));
            let stored = fs::read_to_string(path).unwrap();
            let records: Vec<serde_json::Value> = stored
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let texts = |stream: &str| -> Vec<&str> {
                records
                    .iter()
                    .filter(|record| record["stream"] == stream)
                    .map(|record| record["text"].as_str().unwrap())
                    .collect()
            };
            assert_eq!((texts("stdout"), texts("stderr")), (stdout, stderr));
        }
    }
}
