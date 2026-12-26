//! Read-only access to Foreman, on this machine or through `vps-observe`.

mod local;
mod records;
mod sidecar;
mod vps;

use std::io;
use std::time::Duration;

use uuid::Uuid;

pub use local::LocalForemanSource;
pub use sidecar::{SidecarEndpoint, SidecarSockets};
pub use vps::{VPS_REPO, VpsObserveSource};

use crate::model::{
    CoordinatorHealth, LaneRow, LogRecord, SequencedEvent, SidecarKind, SidecarSnapshot,
    SidecarTranscript, StatusSnapshot,
};
use crate::process::{Ended, Invocation, Line, Stream, collect, stream};

const QUERY_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;
/// Holds the whole transcript that `vps-observe` returns, which reads at most 20 MiB.
const MAX_TRANSCRIPT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("cannot run the source: {0}")]
    Io(#[from] io::Error),
    #[error("the source ended with {code:?}: {stderr}")]
    Failed { code: Option<i32>, stderr: String },
    #[error("the source answered in an unknown form")]
    Invalid,
    #[error("the policy of the host does not grant this transcript")]
    Refused,
    /// The sidecar is not installed or does not run.
    #[error("the sidecar is not there")]
    Absent,
    #[error("the sidecar did not answer: {0}")]
    Sidecar(String),
}

/// How a log stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogEnd {
    Ended,
    /// The policy of the host does not grant this transcript.
    Refused,
}

/// What a source can be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    Status,
    Lanes(String),
    Events {
        since: i64,
    },
    Log {
        repo: String,
        attempt: Uuid,
    },
    Health,
    Sidecars {
        repo: Option<String>,
    },
    Transcript {
        kind: SidecarKind,
        id: Uuid,
        cursor: Option<String>,
    },
}

type Sink<T> = Box<dyn FnMut(T) -> io::Result<()> + Send>;
type EndSink<T> = Box<dyn FnOnce(T) + Send>;

/// A reader of one Foreman daemon. Implementations differ in how they ask and in the events.
pub trait ForemanSource: Send + Sync {
    /// The command for `query`, or `None` if this source has no answer.
    fn invocation(&self, query: &Query) -> Option<Invocation>;

    /// Parses one line of the event stream.
    fn event_parser(&self) -> fn(&[u8]) -> Option<SequencedEvent>;

    fn status(&self) -> Result<StatusSnapshot, SourceError> {
        records::status(&self.ask(&Query::Status)?).ok_or(SourceError::Invalid)
    }

    fn lanes(&self, repo: &str) -> Result<Vec<LaneRow>, SourceError> {
        let answer = self.ask(&Query::Lanes(repo.to_owned()))?;
        records::lanes(&answer, repo).ok_or(SourceError::Invalid)
    }

    fn coordinator_health(&self) -> Result<CoordinatorHealth, SourceError> {
        serde_json::from_slice(&self.ask(&Query::Health)?).map_err(|_| SourceError::Invalid)
    }

    /// Reads the newest review jobs and Visual QA assessments.
    fn sidecars(&self, repo: Option<&str>) -> Result<SidecarSnapshot, SourceError>;

    /// Reads the stored output of finished model calls, after `cursor` if the source has cursors.
    fn sidecar_transcript(
        &self,
        kind: SidecarKind,
        id: Uuid,
        cursor: Option<&str>,
    ) -> Result<SidecarTranscript, SourceError>;

    /// Streams the events after `since`. `on_end` also runs after a clean end.
    fn subscribe_events(
        &self,
        since: i64,
        mut on_event: Sink<SequencedEvent>,
        on_end: EndSink<Ended>,
    ) -> Result<Stream, SourceError> {
        let parse = self.event_parser();
        let invocation = self
            .invocation(&Query::Events { since })
            .ok_or(SourceError::Invalid)?;
        let on_line = move |line| match line {
            Line::Text(line) => parse(&line).map_or(Ok(()), &mut on_event),
            Line::Oversized => Ok(()),
        };
        Ok(stream(&invocation, on_line, on_end)?)
    }

    /// Streams the newest generation of a lane's log.
    fn follow_lane(
        &self,
        repo: &str,
        attempt: Uuid,
        mut on_record: Sink<LogRecord>,
        on_end: EndSink<LogEnd>,
    ) -> Result<Stream, SourceError> {
        let query = Query::Log {
            repo: repo.to_owned(),
            attempt,
        };
        let invocation = self.invocation(&query).ok_or(SourceError::Invalid)?;
        let on_line = move |line| match line {
            Line::Text(line) => records::log(&line).map_or(Ok(()), &mut on_record),
            Line::Oversized => on_record(records::oversized()),
        };
        let on_end = |ended| on_end(vps::log_end(&ended));
        Ok(stream(&invocation, on_line, on_end)?)
    }

    fn ask(&self, query: &Query) -> Result<Vec<u8>, SourceError> {
        let invocation = self.invocation(query).ok_or(SourceError::Invalid)?;
        let max_bytes = match query {
            Query::Transcript { .. } => MAX_TRANSCRIPT_BYTES,
            _ => MAX_ANSWER_BYTES,
        };
        let (ended, output) = collect(&invocation, QUERY_TIMEOUT, max_bytes)?;
        if vps::log_end(&ended) == LogEnd::Refused {
            return Err(SourceError::Refused);
        }
        if !ended.success() {
            return Err(SourceError::Failed {
                code: ended.code,
                stderr: crate::text::clean(ended.stderr.trim(), 300),
            });
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests;
