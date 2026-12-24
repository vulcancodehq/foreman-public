//! `foreman logs`: scrubbed lane output and daemon logs from trusted local files, and the scrubbed
//! transcripts that the sidecars serve.

mod daemon;
mod files;
mod follow;
mod lane;
mod sidecar;

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use foreman_ipc::cli::{CliError, is_broken_pipe};
use foreman_protocol::EXIT_FINDINGS;
use foreman_protocol::observability::GenerationRole;
use serde_json::{Map, Value};
use uuid::Uuid;

pub(crate) use self::daemon::Daemon;
pub(crate) use self::files::visit_lines;
use crate::history::canonical_id;
use crate::{LogSource, LogsArgs, RpcOptions};

pub(crate) fn run_logs(rpc: RpcOptions<'_>, args: LogsArgs) -> Result<i32, CliError> {
    match args.source {
        LogSource::Lane(args) => lane::run(rpc, args, None),
        LogSource::Design(args) => lane::run(rpc, args, Some(GenerationRole::Designer)),
        LogSource::Review(args) => sidecar::run_review(rpc, &args),
        LogSource::Qa(args) => sidecar::run_qa(rpc, &args),
        LogSource::Daemon(args) => daemon::run(rpc.json, args),
    }
}

/// Longest tail of lane records, whose offsets are kept in memory.
pub(crate) const MAX_LANE_TAIL: i64 = 100_000;

/// What to show: the record with an ID, or the newest one of an issue or pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selector {
    Id(Uuid),
    Issue(u64),
    Pr(u64),
}

impl FromStr for Selector {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        let number = |digits: &str| {
            digits
                .parse()
                .ok()
                .filter(|&number: &u64| number > 0 && digits.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| format!("{raw:?} needs a positive number"))
        };
        if let Some(digits) = raw.strip_prefix("issue:") {
            return number(digits).map(Self::Issue);
        }
        if let Some(digits) = raw.strip_prefix("pr:") {
            return number(digits).map(Self::Pr);
        }
        if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{raw} is ambiguous; use issue:{raw} or pr:{raw}"));
        }
        canonical_id(raw)
            .map(Self::Id)
            .ok_or_else(|| "expected a lowercase UUID, issue:<N> or pr:<N>".to_owned())
    }
}

/// Writes to stdout and ends the command quietly when the reader went away.
pub(crate) struct Output<W: Write>(pub(crate) W);

impl<W: Write> Output<W> {
    pub(crate) fn line(&mut self, line: impl AsRef<[u8]>) -> Result<(), CliError> {
        self.write(line)?;
        self.write(b"\n")
    }

    pub(crate) fn write(&mut self, bytes: impl AsRef<[u8]>) -> Result<(), CliError> {
        self.0.write_all(bytes.as_ref()).map_err(sink_error)
    }

    pub(crate) fn flush(&mut self) -> Result<(), CliError> {
        self.0.flush().map_err(sink_error)
    }
}

pub(crate) fn stdout() -> Output<io::BufWriter<io::StdoutLock<'static>>> {
    Output(io::BufWriter::new(io::stdout().lock()))
}

fn sink_error(error: io::Error) -> CliError {
    if is_broken_pipe(&error) {
        CliError::BrokenPipe
    } else {
        CliError::runtime(format!("cannot write output: {error}"))
    }
}

pub(crate) fn notice(message: &str) {
    let _ = writeln!(io::stderr().lock(), "foreman: {message}");
}

pub(crate) fn not_found(message: &str) -> Result<i32, CliError> {
    notice(message);
    Ok(EXIT_FINDINGS)
}

fn timestamp(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Renders the fields of a metadata record as its event name and what is behind the envelope.
fn event_text(mut fields: Map<String, Value>) -> String {
    let event = fields.remove("event");
    let mut text = event
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    for (key, value) in fields {
        if !matches!(key.as_str(), "v" | "ts_ms" | "gen" | "seq" | "stream") && !value.is_null() {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            text.push_str(&format!(" {key}={value}"));
        }
    }
    text
}

/// Opens the stored log of an attempt, or returns `None` if there is none.
pub(crate) fn open_lane_log(attempt_id: Uuid) -> Result<Option<(File, u64)>, CliError> {
    let home = home_dir()?;
    let log = lane::lane_log_path(&home, attempt_id).open()?;
    Ok(log.map(|log| (log.file, log.len)))
}

fn home_dir() -> Result<PathBuf, CliError> {
    std::env::home_dir()
        .ok_or_else(|| CliError::runtime("cannot find the home directory; set HOME"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_unambiguous() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        for (raw, expected) in [
            (id, Some(Selector::Id(id.parse().unwrap()))),
            ("issue:42", Some(Selector::Issue(42))),
            ("pr:7", Some(Selector::Pr(7))),
            ("42", None),
            ("issue:0", None),
            ("issue:+4", None),
            ("pr:", None),
            ("550E8400-E29B-41D4-A716-446655440000", None),
            ("550e8400e29b41d4a716446655440000", None),
            ("{550e8400-e29b-41d4-a716-446655440000}", None),
            ("../../etc/passwd", None),
            ("", None),
        ] {
            assert_eq!(raw.parse::<Selector>().ok(), expected, "{raw}");
        }
        let hint = "42".parse::<Selector>().unwrap_err();
        assert!(hint.contains("issue:42") && hint.contains("pr:42"));
    }
}
