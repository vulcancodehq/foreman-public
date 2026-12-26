use foreman_protocol::OutputStream;
use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use foreman_protocol::telemetry::{ExportErrorCode, ExportJobKind, ExportJobState, ExportVerdict};
use serde::Serialize;
use serde_json::Value;

use super::foreman::{FOREMAN, REPO, SUMMARY_SECS, guest, is_pinned, record_id};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::policy::{self, Transcript};
use crate::request::{RecordId, SidecarKind};
use crate::session::Session;
use crate::text::{Fields, Lines, Scrubber, name, push_record, word};

/// Holds the largest transcript, which has 16 MiB, with the facts that `foreman logs` adds.
const MAX_TRANSCRIPT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Serialize)]
struct Review {
    job_id: String,
    repo: &'static str,
    pr: u64,
    kind: ExportJobKind,
    round: u64,
    state: ExportJobState,
    verdict: Option<ExportVerdict>,
    model: Option<String>,
    error_code: Option<ExportErrorCode>,
    capture_status: Option<CaptureStatus>,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

#[derive(Serialize)]
struct Assessment {
    assessment_id: String,
    repo: &'static str,
    pr: Option<u64>,
    status: AssessmentStatus,
    screens_total: u64,
    screens_passed: u64,
    screens_failed: u64,
    model: Option<String>,
    error_code: Option<ExportErrorCode>,
    capture_status: Option<CaptureStatus>,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct Summary {
    repo: &'static str,
    reviews: Vec<Review>,
    assessments: Vec<Assessment>,
}

fn review(row: Fields<'_>) -> Option<Review> {
    Some(Review {
        job_id: record_id(row, "job_id")?,
        repo: REPO,
        pr: row.unsigned("pr")?,
        kind: row.variant("job_kind")?,
        round: row.unsigned("round")?,
        state: row.variant("state")?,
        verdict: row.variant("verdict"),
        model: row.text("model").and_then(name),
        error_code: row.variant("error_code"),
        capture_status: row.variant("capture_status"),
        started_at_ms: row.signed("started_at_ms"),
        ended_at_ms: row.signed("ended_at_ms"),
    })
}

fn assessment(row: Fields<'_>) -> Option<Assessment> {
    Some(Assessment {
        assessment_id: record_id(row, "assessment_id")?,
        repo: REPO,
        pr: row.unsigned("pr"),
        status: row.variant("status")?,
        screens_total: row.unsigned("screens_total")?,
        screens_passed: row.unsigned("screens_passed")?,
        screens_failed: row.unsigned("screens_failed")?,
        model: row.text("model").and_then(name),
        error_code: row.variant("error_code"),
        capture_status: row.variant("capture_status"),
        started_at_ms: row.signed("started_at_ms"),
        ended_at_ms: row.signed("ended_at_ms"),
    })
}

pub(super) fn summary(
    config: &RuntimeConfig,
    session: &mut Session<'_>,
) -> Result<Summary, ObserveError> {
    let args = ["telemetry", "export", "--repo", REPO, "--last", "50"];
    let output = session.collect(guest(config, SUMMARY_SECS, FOREMAN, &args)?)?;
    let mut summary = Summary {
        repo: REPO,
        reviews: Vec::new(),
        assessments: Vec::new(),
    };
    Lines::default().push(&output, |line| {
        let value: Value = serde_json::from_slice(line).unwrap_or_default();
        let row = Fields(&value);
        if !is_pinned(row.text("repo")) {
            return;
        }
        match row.text("kind") {
            Some("review_job") => summary.reviews.extend(review(row)),
            Some("qa_assessment") => summary.assessments.extend(assessment(row)),
            _ => {}
        }
    });
    Ok(summary)
}

/// `event` names a metadata record, or tells why text is missing.
#[derive(Serialize)]
struct Record {
    stream: &'static str,
    text: Option<String>,
    event: Option<String>,
}

/// All records that the service stored until now, oldest first.
#[derive(Serialize)]
struct Answer {
    status: TranscriptStatus,
    capture_status: Option<CaptureStatus>,
    records: Vec<Record>,
}

struct Scrubbers {
    stdout: Scrubber,
    stderr: Scrubber,
}

impl Scrubbers {
    fn record(&mut self, record: Fields<'_>) -> Option<Record> {
        let (stream, scrubber) = match record.text("stream")? {
            "stdout" => ("stdout", &mut self.stdout),
            "stderr" => ("stderr", &mut self.stderr),
            "meta" => {
                return Some(Record {
                    stream: "meta",
                    text: None,
                    event: Some(record.text("event").and_then(word)?),
                });
            }
            _ => return None,
        };
        let text = scrubber.scrub_whole(record.text("text")?);
        let event = text.is_none().then(|| "text_withheld".to_owned());
        Some(Record {
            stream,
            text,
            event,
        })
    }
}

/// Sends the whole transcript. The policy counts before the read and during the delivery.
pub(super) fn transcript(
    config: &RuntimeConfig,
    session: &mut Session<'_>,
    kind: SidecarKind,
    id: &RecordId,
) -> Result<(), ObserveError> {
    let grant = Transcript::Sidecar(kind);
    if !policy::grants(config, grant) {
        return Err(ObserveError::TranscriptDisabled);
    }
    let service = match kind {
        SidecarKind::Review => "review",
        SidecarKind::Qa => "qa",
    };
    let args = ["logs", service, id.as_str(), "--repo", REPO, "--json"];
    let source = guest(config, SUMMARY_SECS, FOREMAN, &args)?;
    let (code, output) = session.collect_any(source, MAX_TRANSCRIPT_BYTES)?;
    let answer = match code {
        // `foreman logs` exits with 1 and prints only on stderr if it knows no such ID.
        Some(1) if output.trim_ascii().is_empty() => Answer {
            status: TranscriptStatus::Unavailable,
            capture_status: None,
            records: Vec::new(),
        },
        Some(0 | 1) => project(kind, id, &output).ok_or(ObserveError::SourceInvalid)?,
        _ => return Err(ObserveError::SourceFailed),
    };
    let mut record = Vec::new();
    push_record(&mut record, &answer);
    session.send(&record, Some(grant))
}

fn project(kind: SidecarKind, id: &RecordId, output: &[u8]) -> Option<Answer> {
    let value: Value = serde_json::from_slice(output).ok()?;
    let answer = Fields(&value);
    let (owner, key) = match kind {
        SidecarKind::Review => (answer.object("job"), "job_id"),
        SidecarKind::Qa => (answer.object("assessment"), "assessment_id"),
    };
    let is_wanted = is_pinned(owner.text("repo")) && owner.text(key) == Some(id.as_str());
    is_wanted.then_some(())?;
    let mut scrubbers = Scrubbers {
        stdout: Scrubber::new(OutputStream::Stdout),
        stderr: Scrubber::new(OutputStream::Stderr),
    };
    Some(Answer {
        status: answer.variant("status")?,
        capture_status: answer.variant("capture_status"),
        records: answer
            .array("records")?
            .filter_map(|record| scrubbers.record(record))
            .collect(),
    })
}
