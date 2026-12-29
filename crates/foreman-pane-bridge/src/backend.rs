//! Terminal multiplexers that show panes.

mod hc;
mod herdr;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use foreman_ipc::cmd::run_command_bounded;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use hc::HcBackend;
pub use herdr::HerdrBackend;

use crate::model::{AgentId, AgentRole, AgentView};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Hc,
    Herdr,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hc => "hc",
            Self::Herdr => "herdr",
        }
    }
}

/// Which pane of a multiplexer an agent has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum Target {
    Hc {
        address: String,
    },
    /// The terminal tells whether `herdr` gave the pane identifier to another pane.
    Herdr {
        pane_id: String,
        terminal_id: String,
    },
}

/// What a new pane needs to run its follower.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub id: AgentId,
    pub repo: String,
    pub role: AgentRole,
    pub nonce: String,
    pub slug: String,
    pub socket: PathBuf,
    /// Nonce of the pane that this one takes over from, which has to stay for now.
    pub replaces: Option<String>,
}

/// What became of a pane from an earlier run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The pane is ours and its follower can still connect.
    Running,
    /// The pane ended, or nothing proves that it is still ours.
    Gone,
}

/// What became of a request to open a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Created {
    /// The multiplexer opened a pane.
    Opened(Target),
    /// No parent or explicit space is available yet.
    Deferred,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("cannot run {program}: {source}")]
    Run { program: String, source: io::Error },
    #[error("{program} failed ({code}): {message}")]
    Refused {
        program: String,
        code: String,
        message: String,
    },
    #[error("{program} gave no reason for its failure ({status})")]
    Unexplained { program: String, status: ExitStatus },
    #[error("{0} answered in an unknown form")]
    Invalid(&'static str),
    #[error("the path {0} would need quoting in a shell")]
    UnsafePath(PathBuf),
    #[error("the terminal {0} did not end")]
    StillRunning(String),
}

impl BackendError {
    fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    /// Whether the command could have taken effect. A refusal with a reason had none, unless
    /// the reason is a lost answer.
    pub fn is_ambiguous(&self) -> bool {
        match self {
            Self::Run { source, .. } => !matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ),
            Self::Unexplained { .. } | Self::Invalid(_) => true,
            Self::Refused { code, .. } => code.ends_with("timeout") || code == "invalid_response",
            Self::UnsafePath(_) | Self::StillRunning(_) => false,
        }
    }
}

/// Creates, reports and removes panes. No method touches a pane that it cannot prove to own.
pub trait PaneBackend: Send {
    /// Creates a pane, after removing what an interrupted attempt for the same agent left. The
    /// pane that [`Launch::replaces`] names stays, whatever comes of this.
    fn create(&self, launch: &Launch) -> Result<Created, BackendError>;

    /// Starts the follower, if [`Self::create`] did not.
    fn start(&self, target: &Target, launch: &Launch) -> Result<(), BackendError>;

    fn check(&self, target: &Target, id: &AgentId, nonce: &str) -> Result<Found, BackendError>;

    /// Whether the parent of a pane ended or gave way to a newer coordinator, and
    /// [`Self::create`] would now find a better place. Never true for a parent or place that the
    /// founder chose.
    fn is_misplaced(
        &self,
        _target: &Target,
        _id: &AgentId,
        _nonce: &str,
        _repo: &str,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Reports a state that the follower cannot show itself.
    fn report(
        &self,
        target: &Target,
        view: &AgentView,
        with_metadata: bool,
    ) -> Result<(), BackendError>;

    /// Gives up the reported state of a pane that stays.
    fn release(&self, target: &Target, role: AgentRole) -> Result<(), BackendError>;

    /// Removes the pane. A pane that is gone or not ours counts as removed. A pane of `herdr`
    /// only gives up its reported state here, and goes away when its follower ends.
    fn remove(
        &self,
        target: &Target,
        id: &AgentId,
        nonce: &str,
        role: AgentRole,
    ) -> Result<(), BackendError>;

    /// Removes the panes of this bridge that no agent in `keep` has.
    fn sweep(&self, keep: &[(AgentId, String)]) -> Result<(), BackendError>;
}

/// The command line of the follower.
fn follower(program: &Path, kind: BackendKind, launch: &Launch) -> Vec<String> {
    [
        &program.to_string_lossy(),
        "follower",
        "--backend",
        kind.as_str(),
        "--socket",
        &launch.socket.to_string_lossy(),
        "--id",
        launch.id.as_str(),
        "--nonce",
        &launch.nonce,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Runs a multiplexer command and parses its JSON answer. Both tools print errors as
/// `{"error": {...}}` on stderr.
fn call(program: &Path, args: &[&str]) -> Result<Value, BackendError> {
    let name = program.file_name().unwrap_or(program.as_os_str());
    let name = name.to_string_lossy().into_owned();
    let mut command = Command::new(program);
    command.args(args);
    let output =
        run_command_bounded(&mut command, COMMAND_TIMEOUT, MAX_OUTPUT_BYTES).map_err(|source| {
            BackendError::Run {
                program: name.clone(),
                source,
            }
        })?;
    if output.status.success() {
        return Ok(serde_json::from_slice(&output.stdout).unwrap_or(Value::Null));
    }
    let answers = [&output.stderr, &output.stdout];
    let mut answers = answers
        .into_iter()
        .filter_map(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    let Some(error) = answers.find_map(|answer| answer.get("error").cloned()) else {
        return Err(BackendError::Unexplained {
            program: name,
            status: output.status,
        });
    };
    let field = |key: &str| {
        let text = error.get(key)?.as_str()?;
        Some(crate::text::clean(text, 300))
    };
    Err(BackendError::Refused {
        program: name,
        code: field("kind")
            .or_else(|| field("code"))
            .unwrap_or_else(|| output.status.to_string()),
        message: field("message").unwrap_or_default(),
    })
}

/// Accepts an identifier of a terminal or pane that is safe as one argument.
pub(crate) fn opaque(text: &str) -> Option<String> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b":._-/".contains(&b);
    let valid = !text.is_empty()
        && text.len() <= 128
        && !text.starts_with('-')
        && text.bytes().all(allowed);
    valid.then(|| text.to_owned())
}
