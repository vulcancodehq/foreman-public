use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use foreman_protocol::telemetry::{
    ExportErrorCode, ExportHarness, ExportJobKind, ExportJobState, ExportVerdict,
};
use foreman_protocol::{DisplayLine, OutputStream};
use serde::Serialize;
use serde_json::Value;

use super::foreman::{FOREMAN, SUMMARY_SECS, guest, is_pinned, record_id};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::TargetConfig;
use crate::policy::Transcript;
use crate::request::{RecordId, SidecarKind};
use crate::session::Session;
use crate::text::{Fields, Lines, Scrubber, name, push_record, word};

/// Holds the largest transcript, which has 16 MiB, with the facts that `foreman logs` adds.
const MAX_TRANSCRIPT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Serialize)]
struct Review<'a> {
    job_id: String,
    repo: &'a str,
    pr: u64,
    origin_issue: Option<u64>,
    corr_issue: Option<u64>,
    kind: ExportJobKind,
    round: u64,
    state: ExportJobState,
    verdict: Option<ExportVerdict>,
    harness: Option<ExportHarness>,
    model: Option<String>,
    error_code: Option<ExportErrorCode>,
    capture_status: Option<CaptureStatus>,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

#[derive(Serialize)]
struct Assessment<'a> {
    assessment_id: String,
    repo: &'a str,
    pr: Option<u64>,
    corr_issue: Option<u64>,
    status: AssessmentStatus,
    screens_total: u64,
    screens_passed: u64,
    screens_failed: u64,
    harness: Option<ExportHarness>,
    model: Option<String>,
    error_code: Option<ExportErrorCode>,
    capture_status: Option<CaptureStatus>,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct Summary<'a> {
    repo: &'a str,
    reviews: Vec<Review<'a>>,
    assessments: Vec<Assessment<'a>>,
}

fn review<'a>(repo: &'a str, row: Fields<'_>) -> Option<Review<'a>> {
    Some(Review {
        job_id: record_id(row, "job_id")?,
        repo,
        pr: row.unsigned("pr")?,
        origin_issue: row.unsigned("origin_issue"),
        corr_issue: row.unsigned("corr_issue"),
        kind: row.variant("job_kind")?,
        round: row.unsigned("round")?,
        state: row.variant("state")?,
        verdict: row.variant("verdict"),
        harness: row.variant("harness"),
        model: row.text("model").and_then(name),
        error_code: row.variant("error_code"),
        capture_status: row.variant("capture_status"),
        started_at_ms: row.signed("started_at_ms"),
        ended_at_ms: row.signed("ended_at_ms"),
    })
}

fn assessment<'a>(repo: &'a str, row: Fields<'_>) -> Option<Assessment<'a>> {
    Some(Assessment {
        assessment_id: record_id(row, "assessment_id")?,
        repo,
        pr: row.unsigned("pr"),
        corr_issue: row.unsigned("corr_issue"),
        status: row.variant("status")?,
        screens_total: row.unsigned("screens_total")?,
        screens_passed: row.unsigned("screens_passed")?,
        screens_failed: row.unsigned("screens_failed")?,
        harness: row.variant("harness"),
        model: row.text("model").and_then(name),
        error_code: row.variant("error_code"),
        capture_status: row.variant("capture_status"),
        started_at_ms: row.signed("started_at_ms"),
        ended_at_ms: row.signed("ended_at_ms"),
    })
}

pub(super) fn summary<'a>(
    config: &RuntimeConfig,
    target: &'a TargetConfig,
    session: &mut Session<'_>,
) -> Result<Summary<'a>, ObserveError> {
    let repo = target.repo.as_str();
    let args = ["telemetry", "export", "--repo", repo, "--last", "50"];
    let output = session.collect(guest(config, target, SUMMARY_SECS, FOREMAN, &args)?)?;
    let mut summary = Summary {
        repo,
        reviews: Vec::new(),
        assessments: Vec::new(),
    };
    Lines::default().push(&output, |line| {
        let value: Value = serde_json::from_slice(line).unwrap_or_default();
        let row = Fields(&value);
        if !is_pinned(repo, row.text("repo")) {
            return;
        }
        match row.text("kind") {
            Some("review_job") => summary.reviews.extend(review(repo, row)),
            Some("qa_assessment") => summary.assessments.extend(assessment(repo, row)),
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    display: Vec<DisplayLine>,
}

impl Record {
    /// Stands for a malformed record, so that readers can count on one answer for each.
    fn suppressed() -> Self {
        Self {
            stream: "meta",
            text: None,
            event: Some("record_suppressed".to_owned()),
            display: Vec::new(),
        }
    }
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
        Some(match record.text("stream")? {
            "stdout" => {
                let output = self.stdout.scrub_agent_output(record.text("text")?);
                Record {
                    stream: "stdout",
                    text: output.text,
                    event: output.event,
                    display: output.display,
                }
            }
            "stderr" => {
                let text = self.stderr.scrub_whole(record.text("text")?);
                Record {
                    stream: "stderr",
                    event: text.is_none().then(|| "text_withheld".to_owned()),
                    text,
                    display: Vec::new(),
                }
            }
            "meta" => Record {
                stream: "meta",
                text: None,
                event: Some(record.text("event").and_then(word)?),
                display: Vec::new(),
            },
            _ => return None,
        })
    }
}

/// Sends the whole transcript. The policy counts before the read and during the delivery.
pub(super) fn transcript(
    config: &RuntimeConfig,
    target: &TargetConfig,
    session: &mut Session<'_>,
    kind: SidecarKind,
    id: &RecordId,
) -> Result<(), ObserveError> {
    let grant = Transcript::Sidecar(&target.name, kind);
    if !session.grants(grant) {
        return Err(ObserveError::TranscriptDisabled);
    }
    let service = match kind {
        SidecarKind::Review => "review",
        SidecarKind::Qa => "qa",
    };
    let repo = target.repo.as_str();
    let args = ["logs", service, id.as_str(), "--repo", repo, "--json"];
    let source = guest(config, target, SUMMARY_SECS, FOREMAN, &args)?;
    let (code, output) = session.collect_any(source, MAX_TRANSCRIPT_BYTES)?;
    let answer = match code {
        // `foreman logs` exits with 1 and prints only on stderr if it knows no such ID.
        Some(1) if output.trim_ascii().is_empty() => Answer {
            status: TranscriptStatus::Unavailable,
            capture_status: None,
            records: Vec::new(),
        },
        Some(0 | 1) => project(repo, kind, id, &output).ok_or(ObserveError::SourceInvalid)?,
        _ => return Err(ObserveError::SourceFailed),
    };
    let mut record = Vec::new();
    push_record(&mut record, &answer);
    session.send(&record, Some(grant))
}

fn project(repo: &str, kind: SidecarKind, id: &RecordId, output: &[u8]) -> Option<Answer> {
    let value: Value = serde_json::from_slice(output).ok()?;
    let answer = Fields(&value);
    let (owner, key) = match kind {
        SidecarKind::Review => (answer.object("job"), "job_id"),
        SidecarKind::Qa => (answer.object("assessment"), "assessment_id"),
    };
    let is_wanted = is_pinned(repo, owner.text("repo")) && owner.text(key) == Some(id.as_str());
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
            .map(|record| scrubbers.record(record).unwrap_or_else(Record::suppressed))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const REPO: &str = "acme/observed";

    #[test]
    fn every_stored_record_gives_exactly_one() {
        let id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let text = |text: &str| json!({"stream": "stdout", "text": text});
        let answer = json!({"job": {"job_id": id, "repo": REPO}, "status": "eof", "records": [
            text(r#"{"type":"turn.started"}"#),
            text(r#"{"type":"item.completed","item":{"type":"agent_message","text":"a\nb"}}"#),
            text("plain"),
        ]});
        let id = serde_json::from_value(json!(id)).unwrap();
        let answer = answer.to_string();
        let answer = project(REPO, SidecarKind::Review, &id, answer.as_bytes()).unwrap();
        assert_eq!(
            serde_json::to_value(&answer.records).unwrap(),
            json!([
                {"stream": "stdout", "text": null, "event": null},
                {"stream": "stdout", "text": null, "event": null, "display": [
                    {"kind": "assistant", "text": "a"}, {"kind": "assistant", "text": "b"}]},
                {"stream": "stdout", "text": "plain", "event": null},
            ])
        );
    }
    #[test]
    fn a_malformed_record_keeps_its_place_and_shows_nothing_of_itself() {
        let id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let text = |text: &str| json!({"stream": "stdout", "text": text});
        for malformed in [
            json!({"stream": "meta", "event": "bad event"}),
            json!({"stream": "meta"}),
            json!({"stream": "bad", "text": "bad"}),
            json!({"stream": "stdout", "text": 7, "event": "bad"}),
            json!({"stream": "stderr"}),
            json!({"text": "bad"}),
            json!("bad"),
            json!(null),
        ] {
            let answer = json!({"job": {"job_id": id, "repo": REPO}, "status": "eof",
                "records": [text("a"), malformed, text("b")]});
            let id = serde_json::from_value(json!(id)).unwrap();
            let answer = answer.to_string();
            let answer = project(REPO, SidecarKind::Review, &id, answer.as_bytes()).unwrap();
            assert_eq!(
                serde_json::to_value(&answer.records).unwrap(),
                json!([
                    {"stream": "stdout", "text": "a", "event": null},
                    {"stream": "meta", "text": null, "event": "record_suppressed"},
                    {"stream": "stdout", "text": "b", "event": null},
                ]),
                "{malformed}"
            );
        }
    }
}
