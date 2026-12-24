//! `foreman debug-bundle`: what the daemons recorded about one attempt, issue or pull request, as
//! private local files. The bundle holds free text and is not safe to share unread.

mod files;

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::ops::ControlFlow;

use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::observability::{
    AssessmentDetailParams, AssessmentDetailResult, AssessmentSummary, GenerationSummary,
    LaneDetailParams, LaneDetailResult, ListAssessmentsParams, ListGenerationsParams,
    ListJobsParams, ReviewJobSummary, TranscriptStatus,
};
use foreman_protocol::redact::SecretScrubber;
use foreman_protocol::{ERR_NOT_FOUND, EXIT_FINDINGS, EXIT_OK, RepoSlug};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use self::files::{Bundle, BundleFile, Dir, FileEntry, Layout};
use crate::history::{
    HistoryClient, HistoryError, Listing, MAX_PAGE_ROWS, Row, Service, canonical_id, inert,
    inert_text, parse_record, parse_repo, several_repos, wanted_repo,
};
use crate::logs::{Selector, not_found, notice, open_lane_log, visit_lines};
use crate::new_path::incomplete;
use crate::{DebugBundleArgs, RpcOptions};

pub(crate) const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Smallest limit that always leaves room for a manifest.
pub(crate) const MIN_MAX_BYTES: u64 = 4 * 1024;
/// `foremand`, `reviewerd` and `qad`.
const DAEMONS: usize = 3;
const MANIFEST: &str = "manifest.json";
const SENSITIVITY: &str = "local_founder_only_contains_free_text";

#[derive(Debug, Clone, Serialize)]
struct Warning {
    source: &'static str,
    code: &'static str,
    id: Option<Uuid>,
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Association {
    /// Every record names the one lane attempt.
    Exact,
    /// The records name several lane attempts.
    Ambiguous,
    /// Some records name no attempt, or could not be read.
    Unknown,
}

/// The attempts that the collected records name themselves. Nothing is inferred.
#[derive(Debug, Default)]
struct Attempts {
    named: BTreeSet<Uuid>,
    unnamed: u64,
    unread: bool,
}

impl Attempts {
    fn record(&mut self, ids: [Option<&str>; 2]) {
        let mut ids = ids
            .into_iter()
            .flatten()
            .filter_map(canonical_id)
            .peekable();
        if ids.peek().is_none() {
            self.unnamed += 1;
        }
        self.named.extend(ids);
    }

    fn association(&self) -> Association {
        match self.named.len() {
            0 => Association::Unknown,
            1 if self.unnamed == 0 && !self.unread => Association::Exact,
            1 => Association::Unknown,
            _ => Association::Ambiguous,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Correlation {
    status: Association,
    attempts: Vec<Uuid>,
    /// Review jobs and assessments that name no attempt.
    unlinked_records: u64,
    notes: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
struct Manifest {
    schema_version: u32,
    sensitivity: &'static str,
    selector: String,
    repo: Option<String>,
    correlation: Correlation,
    bytes_written: u64,
    max_bytes: u64,
    truncated: bool,
    files: Vec<FileEntry>,
    omitted_or_truncated_files: Vec<String>,
    warnings: Vec<Warning>,
    /// Entries of the lists above that did not fit.
    manifest_entries_omitted: u64,
}

impl Manifest {
    fn render(&self) -> Result<String, CliError> {
        serde_json::to_string_pretty(self)
            .map(|text| text + "\n")
            .map_err(|error| CliError::runtime(format!("cannot encode the manifest: {error}")))
    }

    /// Drops entries from the longest list until the manifest fits, whatever its total size is.
    fn shrink_to(&mut self, room: u64) -> Result<(), CliError> {
        self.bytes_written = u64::MAX;
        while self.render()?.len() as u64 > room {
            let lengths = [
                self.files.len(),
                self.omitted_or_truncated_files.len(),
                self.warnings.len(),
                self.correlation.attempts.len(),
            ];
            let longest = lengths.into_iter().max().unwrap_or_default();
            if longest == 0 {
                break;
            }
            let kept = longest / 2;
            match lengths.iter().position(|length| *length == longest) {
                Some(0) => self.files.truncate(kept),
                Some(1) => self.omitted_or_truncated_files.truncate(kept),
                Some(2) => self.warnings.truncate(kept),
                _ => self.correlation.attempts.truncate(kept),
            }
            self.manifest_entries_omitted += (longest - kept) as u64;
            self.truncated = true;
        }
        Ok(())
    }
}

/// Why some daemons' records are missing. Each daemon is here at most once.
#[derive(Default)]
struct Failures(Vec<HistoryError>);

impl Failures {
    /// Goes on without the answer, unless it is uncertain who gave it.
    fn tolerate<T>(&mut self, answer: Result<T, HistoryError>) -> Result<Option<T>, HistoryError> {
        match answer {
            Err(error) if !error.is_untrusted() => {
                self.0.push(error);
                Ok(None)
            }
            answer => answer.map(Some),
        }
    }

    fn has(&self, service: Service) -> bool {
        self.0.iter().any(|failure| failure.service() == service)
    }

    /// Opens a listing, unless its daemon failed before.
    fn open<R: Row>(
        &mut self,
        rpc: RpcOptions<'_>,
        filter: &impl Serialize,
    ) -> Result<Option<Listing<R>>, HistoryError> {
        if self.has(R::SERVICE) {
            return Ok(None);
        }
        self.tolerate(Listing::open(rpc, filter))
    }
}

/// The first pages of what the daemons know, read before anything is written.
#[derive(Default)]
struct Found {
    repo: Option<String>,
    /// Attempts that `foremand` knows.
    lanes: Vec<Uuid>,
    /// The selected attempt, if `foremand` does not know it.
    unknown_lane: Option<Uuid>,
    /// Whether [`Self::unknown_lane`] has a local log.
    logged: bool,
    jobs: Option<Listing<ReviewJobSummary>>,
    assessments: Option<Listing<AssessmentSummary>>,
}

impl Found {
    /// The attempts of which there is evidence.
    fn attempts(&self) -> Vec<Uuid> {
        let logged = self.unknown_lane.filter(|_| self.logged);
        self.lanes.iter().copied().chain(logged).collect()
    }
}

pub(crate) fn run_debug_bundle(
    rpc: RpcOptions<'_>,
    args: &DebugBundleArgs,
) -> Result<i32, CliError> {
    let mut failures = Failures::default();
    let Some(mut found) = find(rpc, args, &mut failures)? else {
        return Ok(EXIT_FINDINGS);
    };
    let Failures(failures) = failures;
    let reasons: Vec<_> = failures.iter().map(ToString::to_string).collect();
    let reasons = reasons.join("; ");
    if failures.len() == DAEMONS {
        return Err(CliError::runtime(format!("no daemon answered: {reasons}")));
    }
    let empty = has_none(&mut found.jobs)? && has_none(&mut found.assessments)?;
    if empty && found.attempts().is_empty() {
        if let Some(id) = found.unknown_lane {
            open_lane_log(id)?;
        }
        if failures.is_empty() {
            return not_found("nothing is recorded for this selector");
        }
        return Err(CliError::runtime(format!(
            "nothing was found, but not every daemon answered: {reasons}"
        )));
    }
    let collector = Collector {
        rpc,
        bundle: Bundle::create(&args.out, args.max_bytes)?,
        scrubber: SecretScrubber::new([]),
        warnings: Vec::new(),
        named: Attempts::default(),
        silent: Vec::new(),
    };
    collector.collect(args, found, failures)
}

fn has_none<R: Row>(listing: &mut Option<Listing<R>>) -> Result<bool, CliError> {
    match listing {
        Some(listing) => Ok(listing.peek()?.is_none()),
        None => Ok(true),
    }
}

/// Returns `None`, after it said why, if the attempt belongs to another repository.
fn find(
    rpc: RpcOptions<'_>,
    args: &DebugBundleArgs,
    failures: &mut Failures,
) -> Result<Option<Found>, CliError> {
    let (attempt_id, issue, pr) = match args.selector {
        Selector::Id(id) => (Some(id), None, None),
        Selector::Issue(number) => (None, Some(number), None),
        Selector::Pr(number) => (None, None, Some(number)),
    };
    let limit = Some(MAX_PAGE_ROWS);
    let mut jobs = ListJobsParams {
        attempt_id,
        issue,
        pr,
        limit,
        ..ListJobsParams::default()
    };
    let mut assessments = ListAssessmentsParams {
        attempt_id,
        issue,
        pr,
        limit,
        ..ListAssessmentsParams::default()
    };
    let mut found = Found::default();
    if let Some(id) = attempt_id {
        let wanted = args.repo.as_deref().map(parse_repo).transpose()?;
        let actual = match failures.tolerate(lane_of(rpc, id))?.flatten() {
            Some(lane) => {
                found.lanes.push(id);
                Some(parse_repo(&lane.lane.repo)?)
            }
            None => {
                found.unknown_lane = Some(id);
                match open_lane_log(id) {
                    Ok(Some((log, len))) if len > 0 => {
                        found.logged = true;
                        logged_repo(&log, len)?
                    }
                    _ => None,
                }
            }
        };
        if let (Some(wanted), Some(actual)) = (&wanted, &actual)
            && wanted != actual
        {
            notice(&format!("attempt {id} belongs to {actual}"));
            return Ok(None);
        }
        found.repo = actual.or(wanted);
    } else {
        let mut repos = BTreeSet::new();
        found.repo = wanted_repo(rpc, args.repo.as_deref())?;
        let lanes = ListGenerationsParams {
            repo: found.repo.clone(),
            issue,
            pr,
            limit,
            ..ListGenerationsParams::default()
        };
        let lanes = lanes_of(rpc, &lanes, &mut repos);
        found.lanes = failures.tolerate(lanes)?.unwrap_or_default();
        if found.repo.is_none() {
            let named = visit_repos::<ReviewJobSummary>(rpc, &jobs, &mut repos);
            failures.tolerate(named)?;
            let named = visit_repos::<AssessmentSummary>(rpc, &assessments, &mut repos);
            failures.tolerate(named)?;
            if repos.len() > 1 {
                return Err(several_repos(repos));
            }
            found.repo = repos.pop_first();
        }
        if found.repo.is_none() {
            return Ok(Some(found));
        }
    }
    jobs.repo.clone_from(&found.repo);
    assessments.repo.clone_from(&found.repo);
    found.jobs = failures.open(rpc, &jobs)?;
    found.assessments = failures.open(rpc, &assessments)?;
    Ok(Some(found))
}

/// The repository that the log of an attempt names.
fn logged_repo(log: &File, len: u64) -> Result<Option<String>, CliError> {
    let mut repo = None;
    visit_lines::<CliError>(log, 0, len, |line| {
        let record = parse_record(&String::from_utf8_lossy(line.bytes));
        if record["event"] == "generation_start" {
            repo = record["repo"]
                .as_str()
                .and_then(|repo| parse_repo(repo).ok());
        }
        Ok(match repo {
            Some(_) => ControlFlow::Break(()),
            None => ControlFlow::Continue(()),
        })
    })?;
    Ok(repo)
}

fn lane_of(rpc: RpcOptions<'_>, id: Uuid) -> Result<Option<LaneDetailResult>, HistoryError> {
    let client = HistoryClient::new(rpc, Service::Foremand)?;
    let page = LanePages::new(client, id).next();
    match page {
        Err(error) if error.remote_code() == Some(ERR_NOT_FOUND) => Ok(None),
        page => page,
    }
}

/// Adds the repository of each row to `repos`, also when a later page fails.
fn visit_repos<R: Row>(
    rpc: RpcOptions<'_>,
    filter: &impl Serialize,
    repos: &mut BTreeSet<String>,
) -> Result<(), HistoryError> {
    let mut listing = Listing::<R>::open(rpc, filter)?;
    while let Some(row) = listing.next()? {
        add_repo(&row, repos)?;
    }
    Ok(())
}

fn add_repo<R: Row>(row: &R, repos: &mut BTreeSet<String>) -> Result<(), HistoryError> {
    let repo = RepoSlug::parse(row.repo())
        .map_err(|error| HistoryError::malformed(R::SERVICE, error.to_string()))?;
    repos.insert(repo.canonical_key());
    Ok(())
}

fn lanes_of(
    rpc: RpcOptions<'_>,
    filter: &ListGenerationsParams,
    repos: &mut BTreeSet<String>,
) -> Result<Vec<Uuid>, HistoryError> {
    let mut listing = Listing::<GenerationSummary>::open(rpc, filter)?;
    let mut attempts = Vec::new();
    let mut seen = HashSet::new();
    while let Some(row) = listing.next()? {
        let id = canonical_id(&row.attempt_id).ok_or_else(|| {
            HistoryError::malformed(Service::Foremand, "an attempt ID is not a canonical UUID")
        })?;
        if seen.insert(id) {
            attempts.push(id);
        }
        add_repo(&row, repos)?;
    }
    Ok(attempts)
}

/// Pages of `observability.lane_detail`.
struct LanePages {
    client: HistoryClient,
    params: LaneDetailParams,
    more: bool,
}

impl LanePages {
    fn new(client: HistoryClient, attempt_id: Uuid) -> Self {
        Self {
            client,
            params: LaneDetailParams {
                attempt_id,
                cursor: None,
                max_response_bytes: None,
            },
            more: true,
        }
    }

    fn next(&mut self) -> Result<Option<LaneDetailResult>, HistoryError> {
        if !self.more {
            return Ok(None);
        }
        let page: LaneDetailResult = self
            .client
            .call("observability.lane_detail", &self.params)?;
        self.more = page.next_cursor.is_some();
        if self.more && page.next_cursor == self.params.cursor {
            let message = "a page of lane details does not advance";
            return Err(HistoryError::malformed(Service::Foremand, message));
        }
        self.params.cursor.clone_from(&page.next_cursor);
        Ok(Some(page))
    }
}

struct Collector<'a> {
    rpc: RpcOptions<'a>,
    bundle: Bundle,
    scrubber: SecretScrubber,
    warnings: Vec<Warning>,
    named: Attempts,
    /// Daemons that failed to answer. They are not asked again, because each try can take a whole
    /// timeout.
    silent: Vec<Service>,
}

impl Collector<'_> {
    fn collect(
        mut self,
        args: &DebugBundleArgs,
        found: Found,
        failures: Vec<HistoryError>,
    ) -> Result<i32, CliError> {
        let attempts = found.attempts();
        self.named.unread = !failures.is_empty();
        let foremand_failed = failures
            .iter()
            .any(|failure| failure.service() == Service::Foremand);
        self.named.named.extend(&attempts);
        for failure in failures {
            self.warn_unread(None, failure)?;
        }
        if !foremand_failed {
            self.lane_facts(&found.lanes)?;
        }
        let jobs = found.jobs.map(|listing| self.jobs(listing)).transpose()?;
        let assessments = found
            .assessments
            .map(|listing| self.assessments(listing))
            .transpose()?;
        if let Some((client, ids)) = &assessments {
            for id in ids {
                self.screens(client, *id)?;
            }
        }
        for (dir, listed) in [(Dir::Qa, &assessments), (Dir::Reviews, &jobs)] {
            if let Some((client, ids)) = listed {
                for id in ids {
                    self.transcript(client, dir, *id)?;
                }
            }
        }
        for id in found.lanes.iter().chain(&found.unknown_lane) {
            self.lane_log(*id)?;
        }
        let count = |listed: &Option<(HistoryClient, Vec<Uuid>)>| {
            listed.as_ref().map_or(0, |(_, ids)| ids.len())
        };
        let counts = json!({
            "lanes": attempts.len(),
            "reviews": count(&jobs),
            "assessments": count(&assessments),
        });
        self.finish(args, found.repo, counts)
    }

    /// Scrubs a row again, and makes its texts inert.
    fn scrub(&self, row: &Value) -> String {
        inert(parse_record(&self.scrubber.scrub_line(&row.to_string()))).to_string()
    }

    fn warn(
        &mut self,
        source: &'static str,
        code: &'static str,
        id: Option<Uuid>,
        message: impl Into<String>,
    ) {
        let message = self.scrubber.scrub_line(&message.into());
        self.warnings.push(Warning {
            source,
            code,
            id,
            message: inert_text(&message).into_owned(),
        });
    }

    /// Records what could not be read. Ends the bundle if it is uncertain who answered.
    fn warn_unread(&mut self, id: Option<Uuid>, error: HistoryError) -> Result<(), CliError> {
        if error.is_untrusted() {
            return Err(incomplete(error.into(), self.bundle.path()));
        }
        let code = match error.remote_code() {
            Some(_) => "refused",
            None => "unreadable",
        };
        if error.is_silence() {
            self.silent.push(error.service());
        }
        self.warn(error.service().name(), code, id, error.to_string());
        Ok(())
    }

    /// Leaves the file out, and returns `true`, if the bundle is full or the daemon is silent.
    fn skips(&self, service: Service, file: &mut BundleFile) -> bool {
        let skipped = self.bundle.is_full() || self.silent.contains(&service);
        if skipped {
            file.leave_out();
        }
        skipped
    }

    fn add_row(&mut self, file: &mut BundleFile, row: &impl Serialize) -> Result<bool, CliError> {
        let row = serde_json::to_value(row)
            .map_err(|error| CliError::runtime(format!("cannot encode a record: {error}")))?;
        let row = self.scrub(&row);
        self.bundle.add(file, &row)
    }

    fn lane_facts(&mut self, attempts: &[Uuid]) -> Result<(), CliError> {
        let mut summary = BundleFile::new(Dir::Lane, "summary.json", Layout::Array);
        let mut generations = BundleFile::new(Dir::Lane, "generations.json", Layout::Array);
        let mut seen = HashSet::new();
        for id in attempts {
            if self.silent.contains(&Service::Foremand) {
                break;
            }
            let client = HistoryClient::new(self.rpc, Service::Foremand)?;
            let mut pages = LanePages::new(client, *id);
            let mut first = true;
            loop {
                let page = match pages.next() {
                    Ok(Some(page)) => page,
                    Ok(None) => break,
                    Err(error) => {
                        self.warn_unread(Some(*id), error)?;
                        self.named.unread = true;
                        summary.cut_off();
                        generations.cut_off();
                        break;
                    }
                };
                if std::mem::take(&mut first) {
                    self.add_row(&mut summary, &json!({ "lane": page.lane }))?;
                }
                for row in &page.generations {
                    self.add_row(&mut generations, row)?;
                }
                for finding in &page.findings {
                    if seen.insert(format!("finding {}", finding.id)) {
                        self.add_row(&mut summary, &json!({ "finding": finding }))?;
                    }
                }
                for shown in &page.notices {
                    if seen.insert(format!("notice {}", shown.notice_id)) {
                        self.add_row(&mut summary, &json!({ "notice": shown }))?;
                    }
                }
            }
        }
        self.bundle.finish(summary)?;
        self.bundle.finish(generations)
    }

    /// Writes all rows of a listing, and returns their valid IDs.
    fn listing<R: Row + Serialize>(
        &mut self,
        mut listing: Listing<R>,
        (dir, name): (Dir, &str),
        facts: impl Fn(&R) -> (&str, [Option<&str>; 2]),
    ) -> Result<(HistoryClient, Vec<Uuid>), CliError> {
        let mut file = BundleFile::new(dir, name, Layout::Array);
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let row = match listing.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) => {
                    self.warn_unread(None, error)?;
                    self.named.unread = true;
                    file.cut_off();
                    break;
                }
            };
            let (id, attempts) = facts(&row);
            self.named.record(attempts);
            match canonical_id(id) {
                Some(id) if seen.insert(id) => ids.push(id),
                Some(_) => {}
                None => {
                    let message = "left out the files of a record whose ID is not a canonical UUID";
                    self.warn(R::SERVICE.name(), "invalid_id", None, message);
                }
            }
            if !self.add_row(&mut file, &row)? {
                self.named.unread = true;
                break;
            }
        }
        self.bundle.finish(file)?;
        Ok((listing.client().clone(), ids))
    }

    fn jobs(
        &mut self,
        listing: Listing<ReviewJobSummary>,
    ) -> Result<(HistoryClient, Vec<Uuid>), CliError> {
        self.listing(listing, (Dir::Reviews, "jobs.json"), |job| {
            let attempts = [&job.origin_attempt_id, &job.corr_attempt_id];
            (&job.job_id, attempts.map(Option::as_deref))
        })
    }

    fn assessments(
        &mut self,
        listing: Listing<AssessmentSummary>,
    ) -> Result<(HistoryClient, Vec<Uuid>), CliError> {
        self.listing(listing, (Dir::Qa, "assessments.json"), |found| {
            (
                &found.assessment_id,
                [found.corr_attempt_id.as_deref(), None],
            )
        })
    }

    fn screens(&mut self, client: &HistoryClient, id: Uuid) -> Result<(), CliError> {
        let params = AssessmentDetailParams {
            assessment_id: id.to_string(),
            max_response_bytes: None,
        };
        let mut file = BundleFile::new(Dir::Screens, format!("{id}.json"), Layout::Lines);
        if self.skips(client.service(), &mut file) {
            return self.bundle.finish(file);
        }
        match client.call::<AssessmentDetailResult>("qa.assessment_detail", &params) {
            Ok(detail) => {
                self.add_row(&mut file, &detail)?;
            }
            Err(error) => {
                self.warn_unread(Some(id), error)?;
                file.cut_off();
            }
        }
        self.bundle.finish(file)
    }

    fn transcript(&mut self, client: &HistoryClient, dir: Dir, id: Uuid) -> Result<(), CliError> {
        let mut file = BundleFile::new(dir, format!("{id}.jsonl"), Layout::Lines);
        if self.skips(client.service(), &mut file) {
            return self.bundle.finish(file);
        }
        let read = client.read_transcript::<Stop>(id, None, |_, lines| {
            for line in lines {
                let row = self.scrub(&parse_record(line));
                if !self.bundle.add(&mut file, &row).map_err(Stop::Write)? {
                    return Err(Stop::Full);
                }
            }
            Ok(())
        });
        let source = client.service().name();
        match read {
            Ok(end) => match end.status {
                TranscriptStatus::Ok | TranscriptStatus::Eof => {}
                status => {
                    let message = format!("the transcript is {status}");
                    self.warn(source, status.as_str(), Some(id), message);
                    file.cut_off();
                }
            },
            Err(Stop::Full) => {}
            Err(Stop::Write(error) | Stop::Log(error)) => return Err(error),
            Err(Stop::Read(error)) => {
                self.warn_unread(Some(id), error)?;
                file.cut_off();
            }
        }
        self.bundle.finish(file)
    }

    fn lane_log(&mut self, id: Uuid) -> Result<(), CliError> {
        let mut file = BundleFile::new(Dir::Lane, format!("{id}.jsonl"), Layout::Lines);
        if self.bundle.is_full() {
            file.leave_out();
            return self.bundle.finish(file);
        }
        let mut failure = None;
        match open_lane_log(id) {
            Ok(Some((log, len))) => {
                let read = visit_lines::<Stop>(&log, 0, len, |line| {
                    let row = self.scrub(&parse_record(&String::from_utf8_lossy(line.bytes)));
                    let added = self.bundle.add(&mut file, &row).map_err(Stop::Write)?;
                    Ok(if added {
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break(())
                    })
                });
                match read {
                    Err(Stop::Write(error)) => return Err(error),
                    Err(Stop::Log(error)) => failure = Some(("unreadable", message_of(error))),
                    Ok(_) | Err(Stop::Full | Stop::Read(_)) => {}
                }
            }
            Ok(None) => failure = Some(("missing", "the attempt has no local log".to_owned())),
            Err(error) => failure = Some(("unreadable", message_of(error))),
        }
        if let Some((code, message)) = failure {
            self.warn("lane_log", code, Some(id), message);
            file.cut_off();
        }
        self.bundle.finish(file)
    }

    fn finish(
        self,
        args: &DebugBundleArgs,
        repo: Option<String>,
        mut summary: Value,
    ) -> Result<i32, CliError> {
        let mut manifest = Manifest {
            schema_version: 1,
            sensitivity: SENSITIVITY,
            selector: match args.selector {
                Selector::Id(id) => id.to_string(),
                Selector::Issue(number) => format!("issue:{number}"),
                Selector::Pr(number) => format!("pr:{number}"),
            },
            repo,
            correlation: Correlation {
                status: self.named.association(),
                attempts: self.named.named.iter().copied().collect(),
                unlinked_records: self.named.unnamed,
                notes: notes(args.selector),
            },
            bytes_written: 0,
            max_bytes: args.max_bytes,
            truncated: !self.bundle.incomplete.is_empty(),
            files: self.bundle.files.clone(),
            omitted_or_truncated_files: self.bundle.incomplete.clone(),
            warnings: self.warnings,
            manifest_entries_omitted: 0,
        };
        let warnings = manifest.warnings.clone();
        manifest.shrink_to(self.bundle.manifest_room())?;
        let bytes_written = self.bundle.write_manifest(MANIFEST, |total| {
            Manifest {
                bytes_written: total,
                ..manifest.clone()
            }
            .render()
        })?;
        summary["path"] = json!(args.out);
        summary["files"] = json!(self.bundle.files.len() + 1);
        summary["bytes_written"] = json!(bytes_written);
        summary["max_bytes"] = json!(args.max_bytes);
        summary["truncated"] = json!(manifest.truncated);
        summary["correlation"] = json!(manifest.correlation.status);
        summary["warnings"] = json!(warnings);
        emit_result(self.rpc.json, &summary, || {
            print_summary(args, &summary, &warnings)
        })?;
        Ok(EXIT_OK)
    }
}

/// Why a file gets no more rows.
enum Stop {
    /// The bundle has reached its limit.
    Full,
    Write(CliError),
    Read(HistoryError),
    Log(CliError),
}

impl From<HistoryError> for Stop {
    fn from(error: HistoryError) -> Self {
        Self::Read(error)
    }
}

impl From<CliError> for Stop {
    fn from(error: CliError) -> Self {
        Self::Log(error)
    }
}

fn message_of(error: CliError) -> String {
    match error {
        CliError::Usage(message) | CliError::Runtime { message, .. } => message,
        CliError::BrokenPipe => "broken pipe".to_owned(),
    }
}

fn notes(selector: Selector) -> Vec<&'static str> {
    let scope = match selector {
        Selector::Id(_) => {
            "holds only reviews and assessments that name this attempt; use pr:<N> for all of a pull request"
        }
        Selector::Issue(_) => {
            "holds only reviews and assessments that name this issue; use pr:<N> for all of a pull request"
        }
        Selector::Pr(_) => {
            "holds all reviews and assessments of the pull request, whoever started them"
        }
    };
    vec![
        scope,
        "no assessment here means that none is recorded, not that none was required",
    ]
}

fn print_summary(
    args: &DebugBundleArgs,
    summary: &Value,
    warnings: &[Warning],
) -> Result<(), CliError> {
    let truncated = if summary["truncated"] == true {
        ", truncated"
    } else {
        ""
    };
    write_stdout_line(&format!("bundle {}", args.out.display()))?;
    write_stdout_line(&format!(
        "lanes={} reviews={} assessments={} correlation={}",
        summary["lanes"],
        summary["reviews"],
        summary["assessments"],
        summary["correlation"].as_str().unwrap_or_default()
    ))?;
    write_stdout_line(&format!(
        "{} files, {} of at most {} bytes{truncated}",
        summary["files"], summary["bytes_written"], summary["max_bytes"]
    ))?;
    for warning in warnings {
        let id = warning.id.map(|id| format!(" {id}")).unwrap_or_default();
        write_stdout_line(&format!(
            "warning: {} {}{id}: {}",
            warning.source, warning.code, warning.message
        ))?;
    }
    write_stdout_line(
        "The files hold free text from lanes and models. Read them before you share any.",
    )
}
