mod land_ops;
mod local;
mod push;
mod qa_local;
mod qa_ops;
mod reviewer_ops;
mod rpc_client;

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, Subcommand};
pub(crate) use foreman_ipc::cli::{CliError, JsonView, emit_json_or};
use foreman_ipc::cli::{emit_cli_error, resolve_timeout_ms, validate_socket_override};
use foreman_ipc::{TrustedFileError, read_regular_file_bounded_nofollow};
use secrecy::SecretString;
use serde_json::{Map, Value};

use crate::land_ops::{LandArgs, WaitChecksArgs};
use crate::local::{
    AttributionArgs, CommentCheckArgs, PairConfigArgs, run_attribution, run_comment_check,
    run_pair_config,
};
use crate::push::PushArgs;
use crate::qa_local::{QaMockupArgs, QaScenarioArgs, run_qa_mockup, run_qa_scenario};
use crate::qa_ops::{QaAssessArgs, QaPayloadArgs, QaPingArgs, StatusQaArgs};
use crate::reviewer_ops::{
    CancelArgs, DiscussArgs, JobArgs, MergePlanArgs, RespondArgs, ReviewArgs,
};
use crate::rpc_client::{
    DEFAULT_RPC_TIMEOUT, RpcClient, SocketKind, attach_capability, connect_daemon, map_rpc_error,
};

#[derive(Debug, Parser)]
#[command(
    name = "pair",
    version,
    about = "Synchronous Pair review, landing, push, and QA daemon RPC CLI"
)]
struct Cli {
    /// Emit structured JSON output on stdout.
    #[arg(long, global = true)]
    json: bool,

    /// RPC timeout in milliseconds (default: 30000; also sets wait timeout on review/wait/discuss).
    #[arg(long, global = true, value_name = "MS")]
    timeout_ms: Option<u64>,

    /// Override `foreman-reviewerd` Unix socket path (or set PAIR_REVIEWER_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    reviewer_socket: Option<PathBuf>,

    /// Override `foreman-qad` Unix socket path (or set PAIR_QA_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    qa_socket: Option<PathBuf>,

    /// Override `foremand` Unix socket path (or set FOREMAN_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    foremand_socket: Option<PathBuf>,

    /// Override `foreman-relayd` Unix socket path (or set FOREMAN_RELAY_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    relay_socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check liveness and metadata of `foreman-reviewerd` (`reviewer.ping`).
    Ping,
    /// Queue a PR review job on `foreman-reviewerd` (`reviewer.review`, optional `--wait`).
    Review(ReviewArgs),
    /// Wait for a reviewer job to reach a terminal state (`reviewer.wait`).
    Wait(JobArgs),
    /// Fetch status metadata for a reviewer job (`reviewer.status`).
    Status(JobArgs),
    /// Fetch findings and verdict for a reviewer job (`reviewer.result`).
    Result(JobArgs),
    /// Record an implementer response to a review finding (`reviewer.respond`).
    Respond(RespondArgs),
    /// Start a reviewer discussion turn on a finding (`reviewer.discuss`, optional `--wait`).
    Discuss(DiscussArgs),
    /// Cancel an active reviewer job (`reviewer.cancel`).
    Cancel(CancelArgs),
    /// Evaluate merge readiness and performance gates (`reviewer.merge_plan`).
    MergePlan(MergePlanArgs),
    /// Event-driven PR landing watch or decoupled `--park-armed` lane exit via `foremand`.
    Land(LandArgs),
    /// Event-driven check waiter via `foremand` (`events.subscribe`).
    WaitChecks(WaitChecksArgs),
    /// Push a single verified commit via `relay.sock` GraphQL `createCommitOnBranch`.
    ///
    /// GitHub creates a new server-side commit whose returned `oid` differs from local `git HEAD`,
    /// which is left unchanged. For the pushed commit, use the returned `oid`, not local
    /// `git rev-parse HEAD`, for `--head` (`pair review`, `pair merge-plan`), `Evidence result:` and
    /// `Evidence covers:`.
    Push(PushArgs),
    /// Query QA gate status via `qa-lane.sock` or `qa-founder.sock` (`qa.status`).
    StatusQa(StatusQaArgs),
    /// Ping the QA daemon (`qa.ping`).
    QaPing(QaPingArgs),
    /// Publish QA evidence via the QA daemon (`qa.publish`).
    QaPublish(QaPayloadArgs),
    /// Evaluate a QA gate payload via the QA daemon (`qa.gate`).
    QaGate(QaPayloadArgs),
    /// Run a founder-only QA assessment strictly on `qa-founder.sock` (`qa.assess`).
    QaAssess(QaAssessArgs),
    /// Validate a version 1 visual QA scenario declaration locally.
    QaScenario(QaScenarioArgs),
    /// Render a self-contained HTML mockup under a pinned recipe profile via Playwright.
    QaMockup(QaMockupArgs),
    /// Scan diffs or local files for reviewer-attribution or numbered-finding code comments.
    CommentCheck(CommentCheckArgs),
    /// Inspect effective implementer/reviewer attribution lines from local Pair config layers.
    Attribution(AttributionArgs),
    /// Inspect or atomically update local Pair user configuration (`show | get | set | unset`).
    Config(PairConfigArgs),
}

#[derive(Clone, Copy)]
pub(crate) struct GlobalRpcConfig<'a> {
    pub(crate) json: bool,
    pub(crate) timeout: Option<Duration>,
    pub(crate) reviewer_socket: Option<&'a Path>,
    pub(crate) qa_socket: Option<&'a Path>,
    pub(crate) foremand_socket: Option<&'a Path>,
    pub(crate) relay_socket: Option<&'a Path>,
}

impl GlobalRpcConfig<'_> {
    pub(crate) fn unary_timeout(&self) -> Duration {
        self.timeout.unwrap_or(DEFAULT_RPC_TIMEOUT)
    }

    pub(crate) fn socket_for(&self, kind: SocketKind) -> Option<&Path> {
        match kind {
            SocketKind::Reviewer => self.reviewer_socket,
            SocketKind::QaLane | SocketKind::QaFounder => self.qa_socket,
            SocketKind::Foremand => self.foremand_socket,
            SocketKind::Relay => self.relay_socket,
        }
    }

    pub(crate) fn connect(
        &self,
        kind: SocketKind,
        read_timeout: Option<Duration>,
        secret: Option<&SecretString>,
    ) -> Result<RpcClient, CliError> {
        connect_daemon(
            kind,
            self.socket_for(kind),
            read_timeout,
            self.unary_timeout(),
            secret.is_some(),
        )
        .map_err(|e| map_rpc_error(kind, e, secret))
    }

    pub(crate) fn call(
        &self,
        kind: SocketKind,
        op: &str,
        params: Value,
    ) -> Result<Value, CliError> {
        self.call_secret(kind, op, params, None)
    }

    pub(crate) fn call_with_capability(
        &self,
        kind: SocketKind,
        op: &str,
        params: Map<String, Value>,
        capability: Option<SecretString>,
    ) -> Result<Value, CliError> {
        let (params, sent) = attach_capability(params, capability);
        self.call_secret(kind, op, params, sent.as_ref())
    }

    pub(crate) fn call_secret(
        &self,
        kind: SocketKind,
        op: &str,
        params: Value,
        secret: Option<&SecretString>,
    ) -> Result<Value, CliError> {
        self.connect(kind, Some(self.unary_timeout()), secret)?
            .call(op, params)
            .map_err(|e| map_rpc_error(kind, e, secret))
    }
}

pub(crate) fn validate_repo_pr(repo: &str, pr: u64) -> Result<(), CliError> {
    validate_repo_slug(repo)?;
    if pr == 0 {
        return Err(CliError::usage("--pr must be a positive integer"));
    }
    Ok(())
}

pub(crate) fn validate_repo_slug(repo: &str) -> Result<foreman_protocol::RepoSlug, CliError> {
    foreman_protocol::RepoSlug::parse(repo).map_err(|e| CliError::usage(format!("--repo {e}")))
}

pub(crate) fn validate_sha40(flag: &str, sha: &str) -> Result<String, CliError> {
    foreman_protocol::validate_commit_sha(sha).ok_or_else(|| {
        CliError::usage(format!(
            "{flag} must be a valid 40-char hex SHA, got {sha:?}"
        ))
    })
}

pub(crate) fn validate_sha256_hex(flag: &str, hex: &str) -> Result<(), CliError> {
    foreman_protocol::is_sha256_hex(hex)
        .then_some(())
        .ok_or_else(|| CliError::usage(format!("{flag} must be 64-char lowercase hex SHA-256")))
}

pub(crate) fn validate_git_ref(flag: &str, v: &str) -> Result<(), CliError> {
    foreman_protocol::is_safe_git_ref(v)
        .then_some(())
        .ok_or_else(|| CliError::usage(format!("invalid git ref in {flag}: {v:?}")))
}

pub(crate) fn validate_id(flag: &str, v: &str) -> Result<(), CliError> {
    foreman_protocol::validate_id(v)
        .then_some(())
        .ok_or_else(|| CliError::usage(format!("invalid identifier in {flag}: {v:?}")))
}

pub(crate) fn validate_inline_text(flag: &str, v: &str, max: usize) -> Result<(), CliError> {
    if v.len() > max || v.contains('\0') {
        return Err(CliError::usage(format!(
            "{flag} exceeds {max} bytes or contains NUL"
        )));
    }
    Ok(())
}

/// Reads bounded UTF-8 text from a local file or `-` (stdin); never forwards paths over RPC.
pub(crate) fn read_bounded_utf8(
    path: &Path,
    max_bytes: usize,
    flag: &str,
) -> Result<String, CliError> {
    let buf = if path == Path::new("-") {
        let limit = (max_bytes as u64).saturating_add(1);
        let mut buf = Vec::new();
        io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| CliError::runtime(format!("failed to read {flag} from stdin: {e}")))?;
        if buf.len() > max_bytes {
            return Err(CliError::usage(format!(
                "{flag} input exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf
    } else {
        read_regular_file_bounded_nofollow(path, max_bytes).map_err(|err| match err {
            TrustedFileError::InvalidSize { .. } => CliError::usage(format!(
                "{flag} input exceeds maximum allowed size of {max_bytes} bytes"
            )),
            TrustedFileError::NotRegularFile { .. } => {
                CliError::usage(format!("{flag} {} must be a regular file", path.display()))
            }
            TrustedFileError::UnsafePath { reason, .. } => {
                CliError::usage(format!("{flag} {}: {reason}", path.display()))
            }
            error if error.is_symlink_loop() => {
                CliError::usage(format!("{flag} {} must not be a symlink", path.display()))
            }
            other => {
                CliError::runtime(format!("failed to read {flag} {}: {other}", path.display()))
            }
        })?
    };
    let text = String::from_utf8(buf)
        .map_err(|_| CliError::usage(format!("{flag} input must be valid UTF-8")))?;
    if text.contains('\0') {
        return Err(CliError::usage(format!(
            "{flag} input must not contain NUL bytes"
        )));
    }
    Ok(text)
}

fn dispatch(cli: &Cli) -> Result<i32, CliError> {
    let timeout = resolve_timeout_ms(cli.timeout_ms)?;
    for (flag, val) in [
        ("--reviewer-socket", cli.reviewer_socket.as_deref()),
        ("--qa-socket", cli.qa_socket.as_deref()),
        ("--foremand-socket", cli.foremand_socket.as_deref()),
        ("--relay-socket", cli.relay_socket.as_deref()),
    ] {
        validate_socket_override(flag, val)?;
    }

    let cfg = GlobalRpcConfig {
        json: cli.json,
        timeout,
        reviewer_socket: cli.reviewer_socket.as_deref(),
        qa_socket: cli.qa_socket.as_deref(),
        foremand_socket: cli.foremand_socket.as_deref(),
        relay_socket: cli.relay_socket.as_deref(),
    };

    match &cli.command {
        Command::Ping => reviewer_ops::run_ping(&cfg),
        Command::Review(args) => reviewer_ops::run_review(&cfg, args),
        Command::Wait(args) => reviewer_ops::run_wait(&cfg, args),
        Command::Status(args) => reviewer_ops::run_status(&cfg, args),
        Command::Result(args) => reviewer_ops::run_result(&cfg, args),
        Command::Respond(args) => reviewer_ops::run_respond(&cfg, args),
        Command::Discuss(args) => reviewer_ops::run_discuss(&cfg, args),
        Command::Cancel(args) => reviewer_ops::run_cancel(&cfg, args),
        Command::MergePlan(args) => reviewer_ops::run_merge_plan(&cfg, args),
        Command::Land(args) => land_ops::run_land(&cfg, args),
        Command::WaitChecks(args) => land_ops::run_wait_checks(&cfg, args),
        Command::Push(args) => push::run_push(&cfg, args),
        Command::StatusQa(args) => qa_ops::run_status_qa(&cfg, args),
        Command::QaPing(args) => qa_ops::run_qa_ping(&cfg, args),
        Command::QaPublish(args) => qa_ops::run_qa_publish(&cfg, args),
        Command::QaGate(args) => qa_ops::run_qa_gate(&cfg, args),
        Command::QaAssess(args) => qa_ops::run_qa_assess(&cfg, args),
        Command::QaScenario(args) => run_qa_scenario(cli.json, args),
        Command::QaMockup(args) => run_qa_mockup(cli.json, args),
        Command::CommentCheck(args) => run_comment_check(cli.json, args),
        Command::Attribution(args) => run_attribution(cli.json, args),
        Command::Config(args) => run_pair_config(cli.json, args),
    }
}

/// Parses arguments from `std::env::args_os()` and executes the `pair` CLI, returning its exit code.
pub fn run() -> i32 {
    run_from(std::env::args_os())
}

/// Parses arguments from `args` (including `argv[0]`) and executes the `pair` CLI, returning its exit code.
pub fn run_from<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return err.exit_code();
        }
    };
    match dispatch(&cli) {
        Ok(code) => code,
        Err(err) => emit_cli_error("pair", &err, cli.json),
    }
}
