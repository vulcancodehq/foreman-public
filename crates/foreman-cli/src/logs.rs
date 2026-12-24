//! `foreman logs`: scrubbed lane output and daemon logs, read from trusted local files.

mod daemon;
mod files;
mod follow;
mod lane;

use std::io::{self, Write};
use std::str::FromStr;

use foreman_ipc::cli::{CliError, is_broken_pipe};
use foreman_protocol::observability::GenerationRole;
use uuid::Uuid;

pub(crate) use self::daemon::Daemon;
use crate::{LogSource, LogsArgs, RpcOptions};

pub(crate) fn run_logs(rpc: RpcOptions<'_>, args: LogsArgs) -> Result<i32, CliError> {
    match args.source {
        LogSource::Lane(args) => lane::run(rpc, args, None),
        LogSource::Design(args) => lane::run(rpc, args, Some(GenerationRole::Designer)),
        LogSource::Daemon(args) => daemon::run(rpc.json, args),
    }
}

/// Longest tail of lane records, whose offsets are kept in memory.
pub(crate) const MAX_LANE_TAIL: i64 = 100_000;

/// Which lane to show: an attempt, or the newest one for an issue or pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selector {
    Attempt(Uuid),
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
        Uuid::try_parse(raw)
            .ok()
            .filter(|id| id.to_string().eq_ignore_ascii_case(raw))
            .map(Self::Attempt)
            .ok_or_else(|| "expected an attempt UUID, issue:<N> or pr:<N>".to_owned())
    }
}

/// Writes to stdout and ends the command quietly when the reader went away.
struct Output<W: Write>(W);

impl<W: Write> Output<W> {
    fn line(&mut self, line: impl AsRef<[u8]>) -> Result<(), CliError> {
        self.write(line)?;
        self.write(b"\n")
    }

    fn write(&mut self, bytes: impl AsRef<[u8]>) -> Result<(), CliError> {
        self.0.write_all(bytes.as_ref()).map_err(sink_error)
    }

    fn flush(&mut self) -> Result<(), CliError> {
        self.0.flush().map_err(sink_error)
    }
}

fn stdout() -> Output<io::BufWriter<io::StdoutLock<'static>>> {
    Output(io::BufWriter::new(io::stdout().lock()))
}

fn sink_error(error: io::Error) -> CliError {
    if is_broken_pipe(&error) {
        CliError::BrokenPipe
    } else {
        CliError::runtime(format!("cannot write output: {error}"))
    }
}

fn notice(message: &str) {
    let _ = writeln!(io::stderr().lock(), "foreman: {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_unambiguous() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        for (raw, expected) in [
            (id, Some(Selector::Attempt(id.parse().unwrap()))),
            ("issue:42", Some(Selector::Issue(42))),
            ("pr:7", Some(Selector::Pr(7))),
            ("42", None),
            ("issue:0", None),
            ("issue:+4", None),
            ("pr:", None),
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
