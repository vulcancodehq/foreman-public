//! The JSON that both sources share.

use chrono::DateTime;
use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use foreman_protocol::{LaneAccount, LaneState};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    LaneRow, LogEnding, LogLine, LogRecord, LogStream, ReviewState, SidecarRow, SidecarSnapshot,
    SidecarStatus, SidecarTranscript, StatusSnapshot, canonical_id, is_repo,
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
        attempt: canonical_id(&row.attempt_id)?,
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
        (None, Some(event)) => LogLine::meta(capture_line(event, record.capture_status.as_deref())),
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

fn capture_line(event: &str, status: Option<&str>) -> String {
    match status.and_then(code) {
        Some(status) => format!("[{event}: {status}]"),
        None => format!("[{event}]"),
    }
}

pub(super) fn oversized() -> LogRecord {
    LogRecord {
        position: None,
        line: suppressed(),
        ending: None,
        designer: false,
        model: None,
    }
}

fn suppressed() -> LogLine {
    LogLine::meta("[record_suppressed]")
}

/// A review job as `foreman-reviewerd` or `vps-observe` reports it.
#[derive(Deserialize)]
struct ReviewRow {
    job_id: String,
    repo: String,
    pr: u64,
    kind: String,
    round: u32,
    state: ReviewState,
    current_phase: Option<String>,
    verdict: Option<String>,
    model: Option<String>,
    error_code: Option<String>,
}

pub(super) fn review(value: &Value) -> Option<SidecarRow> {
    let row = ReviewRow::deserialize(value).ok()?;
    let short = |text: Option<String>| text.as_deref().and_then(code);
    is_repo(&row.repo).then_some(())?;
    Some(SidecarRow {
        id: canonical_id(&row.job_id)?,
        repo: row.repo,
        pr: Some(row.pr),
        model: short(row.model),
        error: short(row.error_code),
        status: SidecarStatus::Review {
            is_discussion: row.kind == "discuss",
            round: row.round,
            state: row.state,
            phase: short(row.current_phase),
            verdict: short(row.verdict),
        },
    })
}

/// An assessment as `foreman-qad` or `vps-observe` reports it.
#[derive(Deserialize)]
struct AssessmentRow {
    assessment_id: String,
    repo: String,
    pr: Option<u64>,
    status: AssessmentStatus,
    screens_total: u64,
    screens_passed: u64,
    screens_failed: u64,
    model: Option<String>,
    error_code: Option<String>,
}

pub(super) fn assessment(value: &Value) -> Option<SidecarRow> {
    let row = AssessmentRow::deserialize(value).ok()?;
    is_repo(&row.repo).then_some(())?;
    Some(SidecarRow {
        id: canonical_id(&row.assessment_id)?,
        repo: row.repo,
        pr: row.pr,
        model: row.model.as_deref().and_then(code),
        error: row.error_code.as_deref().and_then(code),
        status: SidecarStatus::Qa {
            status: row.status,
            passed: row.screens_passed,
            failed: row.screens_failed,
            total: row.screens_total,
        },
    })
}

pub(super) fn sidecars(answer: &[u8]) -> Option<SidecarSnapshot> {
    let answer: Value = serde_json::from_slice(answer).ok()?;
    let reviews = answer.get("reviews")?.as_array()?.iter();
    let assessments = answer.get("assessments")?.as_array()?.iter();
    Some(SidecarSnapshot {
        rows: reviews
            .filter_map(review)
            .chain(assessments.filter_map(assessment))
            .collect(),
        failures: Vec::new(),
    })
}

#[derive(Deserialize)]
struct SidecarRecord {
    stream: String,
    text: Option<String>,
    event: Option<String>,
    capture_status: Option<String>,
}

/// Shows every record as one line, so that lines count records.
pub(super) fn sidecar_line(record: &[u8]) -> LogLine {
    serde_json::from_slice(record).map_or_else(|_| suppressed(), |record| sidecar_display(&record))
}

fn sidecar_display(record: &SidecarRecord) -> LogLine {
    let stream = match record.stream.as_str() {
        "stdout" => LogStream::Stdout,
        "stderr" => LogStream::Stderr,
        _ => LogStream::Meta,
    };
    if let Some(text) = &record.text {
        let text = clean(text, MAX_DISPLAY_BYTES);
        return LogLine { stream, text };
    }
    let event = record.event.as_deref().and_then(code);
    event.map_or_else(suppressed, |event| {
        LogLine::meta(capture_line(&event, record.capture_status.as_deref()))
    })
}

#[derive(Deserialize)]
struct TranscriptAnswer {
    status: TranscriptStatus,
    capture_status: Option<CaptureStatus>,
    records: Vec<SidecarRecord>,
}

pub(super) fn transcript(answer: &[u8]) -> Option<SidecarTranscript> {
    let answer: TranscriptAnswer = serde_json::from_slice(answer).ok()?;
    let records = answer.records.iter();
    Some(SidecarTranscript {
        status: answer.status,
        capture_status: answer.capture_status,
        lines: records.map(sidecar_display).collect(),
        next_cursor: None,
        full_snapshot: true,
    })
}
