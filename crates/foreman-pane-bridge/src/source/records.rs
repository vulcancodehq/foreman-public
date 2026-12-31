//! The JSON that both sources share.

use chrono::DateTime;
use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use foreman_protocol::telemetry::ExportHarness;
use foreman_protocol::{
    DisplayLine, LaneAccount, LaneState, bound_display_lines, format_agent_record,
};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    Gap, GenerationStart, LaneRow, LogEnding, LogLine, LogRecord, LogStream, ReviewState,
    SidecarRow, SidecarSnapshot, SidecarStatus, SidecarTranscript, StatusSnapshot, canonical_id,
    is_repo,
};
use crate::text::{MAX_DISPLAY_BYTES, clean, code, model_id};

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
    skill: Option<Value>,
    route: Option<String>,
    account: Option<LaneAccount>,
    pr_number: Option<u64>,
    exit_cause: Option<String>,
    started_at: Option<Time>,
    ended_at: Option<Time>,
}

fn skill(value: &Value) -> Option<String> {
    let skill = match value.as_str()? {
        blank if blank.trim().is_empty() => return None,
        known @ ("pair:implement" | "pair:design") => known,
        _ => "custom",
    };
    Some(skill.to_owned())
}

/// A harness of a newer daemon is unknown, and does not make its row unreadable.
fn harness(value: &Value) -> Option<ExportHarness> {
    value.as_str()?.parse().ok()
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
        skill: row.skill.as_ref().and_then(skill),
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
    #[serde(flatten)]
    missing: Missing,
    role: Option<Value>,
    harness: Option<Value>,
    model: Option<Value>,
    #[serde(default)]
    display: Vec<DisplayLine>,
}

#[derive(Deserialize)]
struct Missing {
    reason: Option<Value>,
    dropped_bytes: Option<Value>,
    omitted_bytes: Option<Value>,
}

/// The lines of a record with content. Agent output is parsed before it is cut.
fn content(stream: LogStream, text: Option<&str>, display: &[DisplayLine]) -> Option<Vec<LogLine>> {
    let styled = |lines: Vec<DisplayLine>| {
        let lines = lines.into_iter();
        lines
            .map(|line| LogLine::styled(line.kind, line.text))
            .collect()
    };
    if !display.is_empty() {
        return Some(styled(bound_display_lines(display)));
    }
    let text = text?;
    let agent = (stream == LogStream::Stdout).then(|| format_agent_record(text));
    Some(match agent.flatten() {
        Some(lines) => styled(lines),
        None => vec![LogLine::plain(stream, clean(text, MAX_DISPLAY_BYTES))],
    })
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
    let lines = match (
        content(stream, record.text.as_deref(), &record.display),
        &event,
    ) {
        (Some(lines), _) => lines,
        (None, Some(event)) => {
            vec![event_line(
                event,
                record.capture_status.as_deref(),
                &record.missing,
            )]
        }
        (None, None) if record.event.is_none() && position.is_some() => Vec::new(),
        (None, None) => return None,
    };
    let starts = event.as_deref() == Some("generation_start");
    Some(LogRecord {
        position,
        lines,
        ending: match event.as_deref() {
            Some("generation_end" | "capture_interrupted") => Some(LogEnding::Generation),
            Some("cap_reached") => Some(LogEnding::Cap),
            _ => None,
        },
        generation_start: starts.then(|| GenerationStart {
            designer: record.role.is_some_and(|role| role == "designer"),
            harness: record.harness.as_ref().and_then(harness),
            model: record
                .model
                .as_ref()
                .and_then(Value::as_str)
                .and_then(model_id),
        }),
    })
}

fn event_line(event: &str, status: Option<&str>, missing: &Missing) -> LogLine {
    match event {
        "record_suppressed"
        | "record_omitted"
        | "text_withheld"
        | "fragment_discarded"
        | "stream_discontinuity" => {
            let reason = missing.reason.as_ref().and_then(Value::as_str);
            let bytes = missing.dropped_bytes.as_ref();
            let bytes = bytes.or(missing.omitted_bytes.as_ref());
            let bytes = bytes.and_then(Value::as_u64).unwrap_or(0);
            Gap::new(event, reason, bytes).into()
        }
        _ => LogLine::meta(match status.and_then(code) {
            Some(status) => format!("[{event}: {status}]"),
            None => format!("[{event}]"),
        }),
    }
}

pub(super) fn oversized() -> LogRecord {
    LogRecord {
        position: None,
        lines: vec![suppressed()],
        ending: None,
        generation_start: None,
    }
}

fn suppressed() -> LogLine {
    Gap::new("record_suppressed", None, 0).into()
}

/// A review job as `foreman-reviewerd` or `vps-observe` reports it.
#[derive(Deserialize)]
struct ReviewRow {
    job_id: String,
    repo: String,
    pr: u64,
    origin_issue: Option<Value>,
    corr_issue: Option<Value>,
    harness: Option<Value>,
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
        origin_issue: row.origin_issue.as_ref().and_then(Value::as_u64),
        corr_issue: row.corr_issue.as_ref().and_then(Value::as_u64),
        harness: row.harness.as_ref().and_then(harness),
        model: row.model.as_deref().and_then(model_id),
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
    origin_issue: Option<Value>,
    corr_issue: Option<Value>,
    harness: Option<Value>,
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
        origin_issue: row.origin_issue.as_ref().and_then(Value::as_u64),
        corr_issue: row.corr_issue.as_ref().and_then(Value::as_u64),
        harness: row.harness.as_ref().and_then(harness),
        model: row.model.as_deref().and_then(model_id),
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
    #[serde(flatten)]
    missing: Missing,
    #[serde(default)]
    display: Vec<DisplayLine>,
}

/// The lines of one stored record. A malformed one also counts, and shows as suppressed.
pub(super) fn sidecar_lines(record: &[u8]) -> Vec<LogLine> {
    sidecar_record(serde_json::from_slice(record))
}

fn sidecar_record(record: serde_json::Result<SidecarRecord>) -> Vec<LogLine> {
    record.map_or_else(|_| vec![suppressed()], |record| sidecar_display(&record))
}

fn sidecar_display(record: &SidecarRecord) -> Vec<LogLine> {
    let stream = match record.stream.as_str() {
        "stdout" => LogStream::Stdout,
        "stderr" => LogStream::Stderr,
        _ => LogStream::Meta,
    };
    if let Some(lines) = content(stream, record.text.as_deref(), &record.display) {
        return lines;
    }
    if stream == LogStream::Stdout && record.event.is_none() {
        return Vec::new();
    }
    let event = record.event.as_deref().and_then(code);
    vec![event.map_or_else(suppressed, |event| {
        event_line(&event, record.capture_status.as_deref(), &record.missing)
    })]
}

#[derive(Deserialize)]
struct TranscriptAnswer {
    status: TranscriptStatus,
    capture_status: Option<CaptureStatus>,
    records: Vec<Value>,
}

pub(super) fn transcript(answer: &[u8]) -> Option<SidecarTranscript> {
    let answer: TranscriptAnswer = serde_json::from_slice(answer).ok()?;
    let records = answer.records.into_iter().map(serde_json::from_value);
    Some(SidecarTranscript {
        status: answer.status,
        capture_status: answer.capture_status,
        records: records.map(sidecar_record).collect(),
        next_cursor: None,
        full_snapshot: true,
    })
}
