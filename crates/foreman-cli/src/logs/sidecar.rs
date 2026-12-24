//! `foreman logs review` and `foreman logs qa`: transcripts that the sidecars keep and serve.

use std::collections::VecDeque;
use std::fmt::Display;
use std::io::Write;

use foreman_ipc::cli::CliError;
use foreman_protocol::observability::{
    AssessmentDetailParams, AssessmentDetailResult, AssessmentScreen, AssessmentSummary,
    CaptureStatus, ListAssessmentsParams, ListJobsParams, ReviewJobSummary, TranscriptStatus,
};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Output, Selector, event_text, not_found, notice, stdout, timestamp};
use crate::history::{
    HistoryClient, HistoryError, MAX_PAGE_LINES, Service, TranscriptEnd, canonical_id, inert,
    inert_row, inert_text, newest, parse_record, parse_repo, wanted_repo,
};
use crate::{QaLogArgs, ReviewLogArgs, RpcOptions};

pub(super) fn run_review(rpc: RpcOptions<'_>, args: &ReviewLogArgs) -> Result<i32, CliError> {
    let (id, issue, pr) = parts(args.selector);
    let filter = ListJobsParams {
        job_id: id.map(|id| id.to_string()),
        pr,
        issue,
        round: args.round,
        reviewer_id: args.reviewer.clone(),
        ..ListJobsParams::default()
    };
    let repo = selected_repo(rpc, args.selector, args.repo.as_deref())?;
    let Some(job) = newest::<ReviewJobSummary>(rpc, &filter, repo, id.is_some())? else {
        return not_found("no review job matches");
    };
    let view = TranscriptView {
        client: HistoryClient::new(rpc, Service::Reviewerd)?,
        id: known_id(Service::Reviewerd, &job.job_id)?,
        tail: args.tail,
        scenario: None,
        json: rpc.json,
    };
    let head = json!({ "job": inert_row(&job)? });
    view.show(&mut stdout(), &head, &[describe_job(&job)])
}

pub(super) fn run_qa(rpc: RpcOptions<'_>, args: &QaLogArgs) -> Result<i32, CliError> {
    let (id, issue, pr) = parts(args.selector);
    let filter = ListAssessmentsParams {
        assessment_id: id.map(|id| id.to_string()),
        pr,
        issue,
        scenario_id: args.scenario.clone(),
        ..ListAssessmentsParams::default()
    };
    let repo = selected_repo(rpc, args.selector, args.repo.as_deref())?;
    let Some(found) = newest::<AssessmentSummary>(rpc, &filter, repo, id.is_some())? else {
        return not_found("no assessment matches");
    };
    let view = TranscriptView {
        client: HistoryClient::new(rpc, Service::Qad)?,
        id: known_id(Service::Qad, &found.assessment_id)?,
        tail: args.tail,
        scenario: args.scenario.as_deref(),
        json: rpc.json,
    };
    let params = AssessmentDetailParams {
        assessment_id: view.id.to_string(),
        max_response_bytes: None,
    };
    let mut detail: AssessmentDetailResult = view.client.call("qa.assessment_detail", &params)?;
    if let Some(scenario) = view.scenario {
        detail
            .screens
            .retain(|screen| screen.scenario_id == scenario);
    }
    let mut lines = vec![describe_assessment(&detail.assessment)];
    lines.extend(detail.screens.iter().map(describe_screen));
    view.show(&mut stdout(), &inert_row(&detail)?, &lines)
}

fn parts(selector: Selector) -> (Option<Uuid>, Option<u64>, Option<u64>) {
    match selector {
        Selector::Id(id) => (Some(id), None, None),
        Selector::Issue(number) => (None, Some(number), None),
        Selector::Pr(number) => (None, None, Some(number)),
    }
}

/// An ID needs no repository, so the checkout's does not restrict it.
fn selected_repo(
    rpc: RpcOptions<'_>,
    selector: Selector,
    explicit: Option<&str>,
) -> Result<Option<String>, CliError> {
    match selector {
        Selector::Id(_) => explicit.map(parse_repo).transpose(),
        Selector::Issue(_) | Selector::Pr(_) => wanted_repo(rpc, explicit),
    }
}

fn known_id(service: Service, id: &str) -> Result<Uuid, CliError> {
    canonical_id(id).ok_or_else(|| {
        let name = service.name();
        CliError::runtime(format!(
            "{name} returned an ID that is not a canonical UUID"
        ))
    })
}

/// Joins the known facts of a record into one inert line.
struct Facts(String);

impl Facts {
    fn new(title: impl Display) -> Self {
        Self(title.to_string())
    }

    fn with(mut self, name: &str, value: Option<impl Display>) -> Self {
        if let Some(value) = value {
            self.0.push_str(&format!(" {name}={value}"));
        }
        self
    }

    fn line(self) -> String {
        inert_text(&self.0).into_owned()
    }
}

fn describe_job(job: &ReviewJobSummary) -> String {
    Facts::new(format!("review job {} {}#{}", job.job_id, job.repo, job.pr))
        .with("kind", Some(&job.kind))
        .with("round", Some(job.round))
        .with("reviewer", Some(&job.reviewer_id))
        .with("state", Some(&job.state))
        .with("verdict", job.verdict.as_ref())
        .with("model", job.model.as_ref())
        .with("effort", job.effort.as_ref())
        .with("duration_ms", job.duration_ms)
        .with("error_code", job.error_code.as_ref())
        .with("capture_status", Some(job.capture_status))
        .line()
}

fn describe_assessment(found: &AssessmentSummary) -> String {
    let pr = found.pr.map(|pr| format!("#{pr}")).unwrap_or_default();
    Facts::new(format!(
        "assessment {} {}{pr}",
        found.assessment_id, found.repo
    ))
    .with("target", Some(found.target_kind))
    .with("status", Some(found.status))
    .with("screens", Some(found.screens_total))
    .with("passed", Some(found.screens_passed))
    .with("failed", Some(found.screens_failed))
    .with("model", found.model.as_ref())
    .with("effort", found.effort.as_ref())
    .with("duration_ms", found.duration_ms)
    .with("error_code", found.error_code.as_ref())
    .with("capture_status", Some(found.capture_status))
    .line()
}

fn describe_screen(screen: &AssessmentScreen) -> String {
    Facts::new(format!(
        "screen {} {}",
        screen.screen_index, screen.scenario_id
    ))
    .with("viewport", screen.viewport_key.as_ref())
    .with("status", Some(screen.status))
    .with("verdict", screen.verdict.as_ref())
    .with("failing_phase", screen.failing_phase)
    .with("error_code", screen.error_code.as_ref())
    .line()
}

/// Why no more records are shown.
enum Stop {
    Read(HistoryError),
    Output(CliError),
}

impl From<HistoryError> for Stop {
    fn from(error: HistoryError) -> Self {
        Self::Read(error)
    }
}

/// Where the last records of a transcript are.
enum Tail {
    /// All of them fit one page.
    Page(Vec<Value>, TranscriptEnd),
    /// They start at a cursor, after some records that are not wanted.
    From { cursor: Option<String>, skip: usize },
}

struct TranscriptView<'a> {
    client: HistoryClient,
    id: Uuid,
    tail: Option<u32>,
    scenario: Option<&'a str>,
    json: bool,
}

impl TranscriptView<'_> {
    fn wanted(&self, lines: &[String]) -> impl DoubleEndedIterator<Item = Value> {
        let scenario = self.scenario;
        lines
            .iter()
            .map(|line| parse_record(line))
            .filter(move |record| scenario.is_none_or(|id| record["scenario_id"] == id))
    }

    /// Finds the last `count` records. A page can hold fewer because they are large or belong to
    /// another scenario. They are then counted from the start while only page cursors are kept.
    fn find_tail(&self, count: usize) -> Result<Tail, HistoryError> {
        let lines = u32::try_from(count).map_or(MAX_PAGE_LINES, |count| count.min(MAX_PAGE_LINES));
        let page = self.client.transcript_tail(self.id, lines)?;
        let mut last: Vec<_> = self.wanted(&page.lines).collect();
        let readable = matches!(page.status, TranscriptStatus::Ok | TranscriptStatus::Eof);
        if !readable || last.len() >= count {
            let end = TranscriptEnd {
                status: page.status,
                capture_status: page.capture_status,
            };
            return Ok(Tail::Page(
                last.split_off(last.len().saturating_sub(count)),
                end,
            ));
        }
        let mut scan = self.scan_tail(count)?;
        if scan.1 == TranscriptStatus::StaleCursor {
            scan = self.scan_tail(count)?;
        }
        Ok(scan.0)
    }

    fn scan_tail(&self, count: usize) -> Result<(Tail, TranscriptStatus), HistoryError> {
        let mut pages = VecDeque::new();
        let mut held = 0;
        let end = self
            .client
            .read_transcript::<HistoryError>(self.id, None, |cursor, lines| {
                let found = self.wanted(lines).count();
                pages.push_back((cursor.map(str::to_owned), found));
                held += found;
                while let Some((_, first)) = pages.front()
                    && held - first >= count
                {
                    held -= first;
                    pages.pop_front();
                }
                Ok(())
            })?;
        let tail = Tail::From {
            cursor: pages.pop_front().and_then(|(cursor, _)| cursor),
            skip: held.saturating_sub(count),
        };
        Ok((tail, end.status))
    }

    fn each_record(
        &self,
        mut show: impl FnMut(Value) -> Result<(), CliError>,
    ) -> Result<TranscriptEnd, Stop> {
        let (cursor, mut skip, mut left) = match self.tail.map(|count| count as usize) {
            None => (None, 0, usize::MAX),
            Some(count) => match self.find_tail(count)? {
                Tail::Page(records, end) => {
                    records
                        .into_iter()
                        .try_for_each(show)
                        .map_err(Stop::Output)?;
                    return Ok(end);
                }
                Tail::From { cursor, skip } => (cursor, skip, count),
            },
        };
        self.client.read_transcript(self.id, cursor, |_, lines| {
            for record in self.wanted(lines) {
                if skip > 0 {
                    skip -= 1;
                } else if left > 0 {
                    left -= 1;
                    show(record).map_err(Stop::Output)?;
                }
            }
            Ok(())
        })
    }

    /// Prints the facts in `head` or `lines`, the records, and how the transcript ended.
    fn show(
        &self,
        out: &mut Output<impl Write>,
        head: &Value,
        lines: &[String],
    ) -> Result<i32, CliError> {
        if self.json {
            let head = head.to_string();
            out.write(head.strip_suffix('}').unwrap_or(&head))?;
            out.write(",\"records\":[")?;
        } else {
            for line in lines {
                out.line(line)?;
            }
        }
        let mut shown = 0_u64;
        let end = self.each_record(|record| {
            if self.json {
                out.write(if shown > 0 { "," } else { "" })?;
                out.write(inert(record).to_string())?;
            } else {
                out.line(describe_record(record))?;
            }
            shown += 1;
            Ok(())
        });
        let end = match end {
            Ok(end) => Ok(end),
            Err(Stop::Read(error)) => Err(error),
            Err(Stop::Output(error)) => return Err(error),
        };
        if self.json {
            let (status, capture_status, error) = match &end {
                Ok(end) => (end.status.as_str(), Some(end.capture_status), None),
                Err(error) => ("failed", None, Some(error.to_string())),
            };
            out.line(format!(
                "],\"status\":{},\"capture_status\":{},\"error\":{}}}",
                json!(status),
                json!(capture_status),
                json!(error)
            ))?;
        }
        out.flush()?;
        conclude(end, shown)
    }
}

/// Reports what is missing. A traversal that ended early is a failure, even after some records.
fn conclude(end: Result<TranscriptEnd, HistoryError>, shown: u64) -> Result<i32, CliError> {
    let end = match end {
        Ok(end) => end,
        Err(error) => {
            notice(&error.to_string());
            return Ok(EXIT_USAGE_OR_ERROR);
        }
    };
    match end.status {
        TranscriptStatus::Ok | TranscriptStatus::Eof if shown > 0 => Ok(EXIT_OK),
        TranscriptStatus::Ok | TranscriptStatus::Eof => not_found(&no_records(end.capture_status)),
        TranscriptStatus::Pruned | TranscriptStatus::Unavailable if shown == 0 => {
            not_found(&format!("the transcript is {}", end.status))
        }
        status => {
            notice(&format!(
                "the transcript changed while it was read ({status}); run the command again"
            ));
            Ok(EXIT_USAGE_OR_ERROR)
        }
    }
}

fn no_records(status: CaptureStatus) -> String {
    format!("the transcript has no matching records; it is {status}")
}

/// Renders a record as its time, stream, producer and text.
fn describe_record(record: Value) -> String {
    let time = timestamp(record["ts_ms"].as_i64().unwrap_or_default());
    let stream = record["stream"].as_str().unwrap_or("unknown").to_owned();
    let text = match (record["text"].as_str(), &record) {
        (Some(text), _) => {
            let tags = ["subtask", "scenario_id", "phase"];
            let producer: Vec<_> = tags
                .iter()
                .filter_map(|tag| record[*tag].as_str())
                .collect();
            format!("[{}] {text}", producer.join("/"))
        }
        (None, Value::Object(fields)) => event_text(fields.clone()),
        (None, _) => String::new(),
    };
    inert_text(&format!("{time} {stream} {text}")).into_owned()
}
