//! `foreman telemetry export`: metadata-only records of the daemons' work as JSONL.

use std::cmp::Reverse;
use std::io::{BufWriter, Write};

use chrono::{DateTime, NaiveDate, NaiveTime};
use foreman_host_config::models::{ALL_EFFORTS, find_model};
use foreman_host_config::providers::is_valid_provider_id;
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::observability::{
    AssessmentSummary, ClosureFollowupSummary, ClosureReviewSummary, GenerationSummary,
    ListAssessmentsParams, ListGenerationsParams, ListJobsParams, ListRefineAttemptsParams,
    RefineAttemptSummary, ReviewJobSummary,
};
use foreman_protocol::telemetry::{ExportCatalogue, TelemetryExportRecord, TelemetryExporter};
use foreman_protocol::{ERR_UNKNOWN_OP, EXIT_OK};
use serde_json::json;

use crate::history::{HistoryError, Listing, MAX_PAGE_ROWS, Row, Service, parse_repo};
use crate::logs::{Output, notice, stdout};
use crate::new_path::{create_file, incomplete};
use crate::{ExportArgs, RpcOptions, TelemetryAction};

pub(crate) fn parse_since(raw: &str) -> Result<i64, String> {
    if let Ok(date) = raw.parse::<NaiveDate>() {
        return Ok(date.and_time(NaiveTime::MIN).and_utc().timestamp_millis());
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|time| time.timestamp_millis())
        .map_err(|error| format!("expected 2026-01-31 or 2026-01-31T12:00:00Z: {error}"))
}

const CATALOGUE: ExportCatalogue = ExportCatalogue {
    model: |id| find_model(id).map(|model| model.id),
    effort: |effort| ALL_EFFORTS.iter().copied().find(|known| *known == effort),
    provider: is_valid_provider_id,
};

pub(crate) fn run_telemetry(
    rpc: RpcOptions<'_>,
    action: &TelemetryAction,
) -> Result<i32, CliError> {
    let TelemetryAction::Export(args) = action;
    let repo = args.repo.as_deref().map(parse_repo).transpose()?;
    let mut feeds = Feeds::open(rpc, args, repo)?;
    let exporter = TelemetryExporter::new(CATALOGUE, args.scrub_repo_names);
    let last = args.last.unwrap_or(u64::MAX);
    let Some(path) = &args.out else {
        let mut out = stdout();
        let written = write_records(&mut feeds, &exporter, last, &mut out);
        out.flush()?;
        return written.map(|_| EXIT_OK);
    };
    let file = create_file(path)
        .map_err(|error| CliError::runtime(format!("cannot create {}: {error}", path.display())))?;
    let mut out = Output(BufWriter::new(file));
    let written = write_records(&mut feeds, &exporter, last, &mut out)
        .and_then(|written| out.flush().map(|()| written))
        .map_err(|error| incomplete(error, path))?;
    let summary = json!({
        "path": path,
        "records": written,
        "unavailable": feeds.unavailable.iter().map(|service| service.name()).collect::<Vec<_>>(),
    });
    emit_result(rpc.json, &summary, || {
        write_stdout_line(&format!("wrote {written} records to {}", path.display()))
    })?;
    Ok(EXIT_OK)
}

fn write_records(
    feeds: &mut Feeds,
    exporter: &TelemetryExporter,
    last: u64,
    out: &mut Output<impl Write>,
) -> Result<u64, CliError> {
    let mut written = 0;
    while written < last {
        let Some((service, record)) = feeds.next(exporter)? else {
            break;
        };
        let Some(record) = record else {
            notice(&format!(
                "left out a record of {} without a valid repository or ID",
                service.name()
            ));
            continue;
        };
        let line = serde_json::to_string(&record)
            .map_err(|error| CliError::runtime(format!("cannot encode a record: {error}")))?;
        out.line(line)?;
        written += 1;
    }
    Ok(written)
}

/// The listings, of which each holds one page.
struct Feeds {
    lanes: Option<Listing<GenerationSummary>>,
    assessments: Option<Listing<AssessmentSummary>>,
    reviews: Option<Listing<ReviewJobSummary>>,
    refinements: Option<Listing<RefineAttemptSummary>>,
    closure_reviews: Option<Listing<ClosureReviewSummary>>,
    closure_followups: Option<Listing<ClosureFollowupSummary>>,
    since_ms: Option<i64>,
    unavailable: Vec<Service>,
}

impl Feeds {
    /// Reads the first page of each listing. Goes on only without a daemon that is not there.
    fn open(
        rpc: RpcOptions<'_>,
        args: &ExportArgs,
        repo: Option<String>,
    ) -> Result<Self, CliError> {
        let limit = args.last.and_then(|last| u32::try_from(last).ok());
        let limit = Some(limit.map_or(MAX_PAGE_ROWS, |last| last.min(MAX_PAGE_ROWS)));
        let since_ms = args.since;
        let mut failures = Vec::new();
        let lanes = ListGenerationsParams {
            repo: repo.clone(),
            since_ms,
            limit,
            ..ListGenerationsParams::default()
        };
        let lanes = available(Listing::open(rpc, &lanes), &mut failures)?;
        let assessments = ListAssessmentsParams {
            repo: repo.clone(),
            since_ms,
            limit,
            ..ListAssessmentsParams::default()
        };
        let assessments = available(Listing::open(rpc, &assessments), &mut failures)?;
        let reviews = ListJobsParams {
            repo: repo.clone(),
            since_ms,
            limit,
            ..ListJobsParams::default()
        };
        let reviews = available(Listing::open(rpc, &reviews), &mut failures)?;
        if lanes.is_none() && assessments.is_none() && reviews.is_none() {
            let reasons: Vec<_> = failures.iter().map(ToString::to_string).collect();
            return Err(CliError::runtime(format!(
                "no daemon answered: {}",
                reasons.join("; ")
            )));
        }
        let filter = ListRefineAttemptsParams {
            repo,
            since_ms,
            limit,
            ..ListRefineAttemptsParams::default()
        };
        let running = lanes.is_some();
        let refinements = known(running, "refinement attempts", || {
            Listing::open(rpc, &filter)
        })?;
        let closure_reviews = known(running, "closure reviews", || Listing::open(rpc, &filter))?;
        let closure_followups = known(running, "closure follow-ups", || {
            Listing::open(rpc, &filter)
        })?;
        for failure in &failures {
            notice(&format!("exporting without {failure}"));
        }
        Ok(Self {
            lanes,
            assessments,
            reviews,
            refinements,
            closure_reviews,
            closure_followups,
            since_ms,
            unavailable: failures.iter().map(HistoryError::service).collect(),
        })
    }

    /// Takes the newest row of all listings. Rows of the same time are ordered by kind, and rows of
    /// the same kind as their daemon listed them. The record is `None` if the row is not valid.
    fn next(
        &mut self,
        exporter: &TelemetryExporter,
    ) -> Result<Option<(Service, Option<TelemetryExportRecord>)>, HistoryError> {
        let newest = [
            head(&mut self.lanes, self.since_ms)?.map(|at| (at, Reverse(0))),
            head(&mut self.assessments, self.since_ms)?.map(|at| (at, Reverse(1))),
            head(&mut self.reviews, self.since_ms)?.map(|at| (at, Reverse(2))),
            head(&mut self.refinements, self.since_ms)?.map(|at| (at, Reverse(3))),
            head(&mut self.closure_reviews, self.since_ms)?.map(|at| (at, Reverse(4))),
            head(&mut self.closure_followups, self.since_ms)?.map(|at| (at, Reverse(5))),
        ]
        .into_iter()
        .flatten()
        .max();
        Ok(match newest {
            None => None,
            Some((_, Reverse(0))) => take(&mut self.lanes)?
                .map(|row| (Service::Foremand, exporter.lane_generation(&row))),
            Some((_, Reverse(1))) => {
                take(&mut self.assessments)?.map(|row| (Service::Qad, exporter.qa_assessment(&row)))
            }
            Some((_, Reverse(2))) => {
                take(&mut self.reviews)?.map(|row| (Service::Reviewerd, exporter.review_job(&row)))
            }
            Some((_, Reverse(3))) => take(&mut self.refinements)?
                .map(|row| (Service::Foremand, exporter.refine_attempt(&row))),
            Some((_, Reverse(4))) => take(&mut self.closure_reviews)?
                .map(|row| (Service::Foremand, exporter.closure_review(&row))),
            Some(_) => take(&mut self.closure_followups)?
                .map(|row| (Service::Foremand, exporter.closure_followup(&row))),
        })
    }
}

fn available<R>(
    listing: Result<Listing<R>, HistoryError>,
    failures: &mut Vec<HistoryError>,
) -> Result<Option<Listing<R>>, HistoryError> {
    match listing {
        Err(error) if error.is_unavailable() => {
            failures.push(error);
            Ok(None)
        }
        listing => listing.map(Some),
    }
}

/// Opens a listing of a running `foremand`, or goes on without one that it is too old to know.
fn known<R>(
    running: bool,
    rows: &str,
    open: impl FnOnce() -> Result<Listing<R>, HistoryError>,
) -> Result<Option<Listing<R>>, HistoryError> {
    if !running {
        return Ok(None);
    }
    match open() {
        Err(error) if error.remote_code() == Some(ERR_UNKNOWN_OP) => {
            notice(&format!(
                "exporting without {rows}: foremand is too old to list them"
            ));
            Ok(None)
        }
        listing => listing.map(Some),
    }
}

fn head<R: Row>(
    feed: &mut Option<Listing<R>>,
    since_ms: Option<i64>,
) -> Result<Option<i64>, HistoryError> {
    let Some(listing) = feed else {
        return Ok(None);
    };
    let at = listing.peek()?.map(|row| row.key().0);
    Ok(at.filter(|at| since_ms.is_none_or(|since| *at >= since)))
}

fn take<R: Row>(feed: &mut Option<Listing<R>>) -> Result<Option<R>, HistoryError> {
    feed.as_mut().map_or(Ok(None), Listing::next)
}
