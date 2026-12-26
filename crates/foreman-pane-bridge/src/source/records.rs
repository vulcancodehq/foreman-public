//! The JSON that both sources share.

use chrono::DateTime;
use foreman_protocol::{LaneAccount, LaneState};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    LaneRow, LogEnding, LogLine, LogRecord, LogStream, StatusSnapshot, attempt_id, is_repo,
};
use crate::text::{MAX_DISPLAY_BYTES, clean, code};

/// `foreman status` prints Unix seconds, and `foreman lanes` prints RFC 3339.
#[derive(Deserialize)]
#[serde(untagged)]
enum Time {
    Unix(i64),
    Printed(String),
}

impl Time {
    fn unix(self) -> Option<i64> {
        match self {
            Self::Unix(at) => Some(at),
            Self::Printed(at) => DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|at| at.timestamp()),
        }
    }
}

#[derive(Deserialize)]
struct Row {
    attempt_id: String,
    repo: String,
    issue: u64,
    attempt_num: u32,
    state: LaneState,
    route: Option<String>,
    account: Option<LaneAccount>,
    pr_number: Option<u64>,
    exit_cause: Option<String>,
    started_at: Option<Time>,
    ended_at: Option<Time>,
}

fn lane(value: &Value) -> Option<LaneRow> {
    let row = Row::deserialize(value).ok()?;
    is_repo(&row.repo).then_some(())?;
    Some(LaneRow {
        attempt: attempt_id(&row.attempt_id)?,
        repo: row.repo,
        issue: row.issue,
        attempt_num: row.attempt_num,
        state: row.state,
        route: row.route.as_deref().and_then(code),
        account: row.account,
        pr: row.pr_number,
        exit_cause: row.exit_cause,
        started_at: row.started_at.and_then(Time::unix),
        ended_at: row.ended_at.and_then(Time::unix),
    })
}

pub(super) fn status(answer: &[u8]) -> Option<StatusSnapshot> {
    let answer: Value = serde_json::from_slice(answer).ok()?;
    let rows = answer.get("lanes")?.as_array()?;
    let lanes: Vec<_> = rows.iter().filter_map(lane).collect();
    let repos = answer.get("repos").and_then(Value::as_array);
    let notices = answer.get("open_notices");
    Some(StatusSnapshot {
        event_cursor: answer.get("event_cursor")?.as_i64()?,
        repos: repos
            .into_iter()
            .flatten()
            .filter_map(|row| row.get("repo")?.as_str().map(str::to_owned))
            .collect(),
        complete: lanes.len() == rows.len(),
        lanes,
        open_notices: match notices {
            Some(Value::Array(rows)) => rows.len(),
            Some(count) => count.as_u64().and_then(|n| n.try_into().ok()).unwrap_or(0),
            None => 0,
        },
    })
}

pub(super) fn lanes(answer: &[u8], repo: &str) -> Option<Vec<LaneRow>> {
    let answer: Value = serde_json::from_slice(answer).ok()?;
    let answered = answer.get("repo")?.as_str()?;
    answered.eq_ignore_ascii_case(repo).then_some(())?;
    let rows = answer.get("lanes")?.as_array()?;
    Some(rows.iter().filter_map(lane).collect())
}

#[derive(Deserialize)]
struct Record {
    r#gen: Option<u32>,
    seq: Option<u64>,
    stream: String,
    text: Option<String>,
    event: Option<String>,
    capture_status: Option<String>,
    role: Option<String>,
    model: Option<String>,
}

/// Parses the whole record first, so that a cut never falls inside its JSON.
pub(super) fn log(line: &[u8]) -> Option<LogRecord> {
    let record: Record = serde_json::from_slice(line).ok()?;
    let stream = match record.stream.as_str() {
        "stdout" => LogStream::Stdout,
        "stderr" => LogStream::Stderr,
        "meta" | "command" => LogStream::Meta,
        _ => return None,
    };
    let position = record.r#gen.zip(record.seq);
    if position.is_none() && record.stream != "command" {
        return None;
    }
    let event = record.event.as_deref().and_then(code);
    let line = match (&record.text, &event) {
        (Some(text), _) => LogLine {
            stream,
            text: clean(text, MAX_DISPLAY_BYTES),
        },
        (None, Some(event)) => LogLine::meta(capture_line(event, &record)),
        (None, None) => return None,
    };
    let starts = event.as_deref() == Some("generation_start");
    Some(LogRecord {
        position,
        line,
        ending: match event.as_deref() {
            Some("generation_end" | "capture_interrupted") => Some(LogEnding::Generation),
            Some("cap_reached") => Some(LogEnding::Cap),
            _ => None,
        },
        designer: starts && record.role.as_deref() == Some("designer"),
        model: record.model.as_deref().filter(|_| starts).and_then(code),
    })
}

fn capture_line(event: &str, record: &Record) -> String {
    match record.capture_status.as_deref().and_then(code) {
        Some(status) => format!("[{event}: {status}]"),
        None => format!("[{event}]"),
    }
}

pub(super) fn oversized() -> LogRecord {
    LogRecord {
        position: None,
        line: LogLine::meta("[record_suppressed]"),
        ending: None,
        designer: false,
        model: None,
    }
}
