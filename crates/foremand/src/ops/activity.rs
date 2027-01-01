use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, NaiveTime};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_protocol::observability::{
    ClosureFollowupSummary, ClosureReviewSummary, RefineAttemptSummary, RefineOutcome,
};
use foreman_protocol::{
    ActivityClosureSummary, ActivityEventSummary, ActivityLaneCounts, ActivityLatency,
    ActivityRefinements, ActivityRepoSummary, ActivityReportParams, ActivityReportResult,
    ActivitySloSummary, AdmissionLogStatus, LaneState,
};
use foreman_store::format_rfc3339_utc;
use foreman_store::sql::{RowExt as _, query_vec};
use serde_json::{Map, Value};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

use super::normalize_repo;

const DEFAULT_ACTIVITY_LIMIT: usize = 200;
const MAX_ACTIVITY_LIMIT: usize = 1000;
const DEFAULT_ACTIVITY_WINDOW_SECS: i64 = 86_400;

fn parse_since_unix(raw: Option<&str>, now_unix: i64) -> ForemandResult<i64> {
    let Some(text) = raw else {
        return Ok(now_unix.saturating_sub(DEFAULT_ACTIVITY_WINDOW_SECS));
    };
    let trimmed = text.trim();
    let bad = || {
        ForemandError::InvalidParams(
            "since must be YYYY-MM-DD or RFC 3339 datetime with timezone".to_owned(),
        )
    };
    let ts = if trimmed.len() == 10 {
        if !is_valid_calendar_date(trimmed) {
            return Err(bad());
        }
        let d = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|_| bad())?;
        d.and_time(NaiveTime::MIN).and_utc().timestamp()
    } else {
        DateTime::parse_from_rfc3339(trimmed)
            .map_err(|_| bad())?
            .timestamp()
    };
    if ts > now_unix {
        return Err(ForemandError::InvalidParams(
            "since timestamp must not be in the future".to_owned(),
        ));
    }
    Ok(ts)
}

fn tally_lane(counts: &mut ActivityLaneCounts, state: LaneState) {
    counts.total += 1;
    match state {
        LaneState::Starting => counts.starting += 1,
        LaneState::Running => counts.running += 1,
        LaneState::ParkedArmed => counts.parked_armed += 1,
        LaneState::Resuming => counts.resuming += 1,
        LaneState::Exited => counts.exited += 1,
        LaneState::Merged => counts.merged += 1,
        LaneState::Retired => counts.retired += 1,
    }
}

fn checked_limit(p: &ActivityReportParams) -> ForemandResult<usize> {
    if p.admission_log
        .as_ref()
        .is_some_and(|log| !log.is_absolute())
    {
        return Err(ForemandError::InvalidParams(
            "admission_log must be an absolute path".to_owned(),
        ));
    }
    match p.limit {
        Some(0) => Err(ForemandError::InvalidParams(
            "limit must be between 1 and 1000".to_owned(),
        )),
        Some(n) => Ok(n.min(MAX_ACTIVITY_LIMIT)),
        None => Ok(DEFAULT_ACTIVITY_LIMIT),
    }
}

pub(super) async fn handle_activity_report(
    core: &DaemonCore,
    p: ActivityReportParams,
) -> ForemandResult<ActivityReportResult> {
    let now_unix = core.clock.now_unix();
    let since_unix = parse_since_unix(p.since.as_deref(), now_unix)?;
    let repo_filter = p
        .repo
        .as_deref()
        .map(|r| Ok::<_, ForemandError>(normalize_repo(r)?.as_str().to_owned()))
        .transpose()?;
    let limit = checked_limit(&p)?;

    let fetch_limit = limit.saturating_add(1);
    let mut lanes = core
        .store
        .list_lanes_since(repo_filter.as_deref(), since_unix, fetch_limit)
        .await?;
    let mut events = core
        .store
        .query_events_since_time(repo_filter.as_deref(), since_unix, fetch_limit)
        .await?;

    let truncated = lanes.len() > limit || events.len() > limit;
    lanes.truncate(limit);
    events.truncate(limit);

    let mut total_lanes = ActivityLaneCounts::default();
    let mut by_repo: BTreeMap<String, ActivityRepoSummary> = BTreeMap::new();

    for lane in &lanes {
        tally_lane(&mut total_lanes, lane.state);
        let entry = by_repo
            .entry(lane.repo.clone())
            .or_insert_with(|| ActivityRepoSummary {
                repo: lane.repo.clone(),
                lanes: ActivityLaneCounts::default(),
                event_count: 0,
                event_types: BTreeMap::new(),
            });
        tally_lane(&mut entry.lanes, lane.state);
    }

    let mut event_rows = Vec::with_capacity(events.len());
    for ev in events {
        let entry = by_repo
            .entry(ev.repo.clone())
            .or_insert_with(|| ActivityRepoSummary {
                repo: ev.repo.clone(),
                lanes: ActivityLaneCounts::default(),
                event_count: 0,
                event_types: BTreeMap::new(),
            });
        entry.event_count += 1;
        *entry.event_types.entry(ev.event_type.clone()).or_insert(0) += 1;
        event_rows.push(ActivityEventSummary {
            seq: ev.seq,
            repo: ev.repo,
            event_type: ev.event_type,
            issue: ev.issue,
            pr: ev.pr,
            created_at: format_rfc3339_utc(ev.created_at),
        });
    }

    let slo = if p.slo {
        let window = (since_unix, now_unix);
        Some(activity_slo(core, repo_filter.as_deref(), window, p.admission_log).await?)
    } else {
        None
    };

    Ok(ActivityReportResult {
        since: format_rfc3339_utc(since_unix),
        until: format_rfc3339_utc(now_unix),
        repo: repo_filter,
        limit,
        truncated,
        total_lanes,
        total_events: event_rows.len(),
        repos: by_repo.into_values().collect(),
        events: event_rows,
        slo,
    })
}

/// Longest time that a record stands for. `events --wait-batch` waits up to 30 minutes.
const MAX_EVIDENCE_SECS: i64 = 31 * 60;

const ADMISSION_TARGET: &str = "foremand::admission";

/// Whether a session could act on its work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Eligible,
    Nothing,
    Paused,
    /// Something is held, and the record does not tell whether that is all there is.
    Unclear,
}

impl Work {
    fn new(has_issues: bool, admits: bool, hold_reason: &str) -> Self {
        match hold_reason {
            "paused" => Self::Paused,
            "no eligible work" | "refinement exhausted" => Self::Nothing,
            _ if !has_issues => Self::Nothing,
            "none" | "awaiting refinement" => Self::Eligible,
            _ if admits => Self::Eligible,
            _ => Self::Unclear,
        }
    }
}

/// One admission record: what a session could launch, and what it was refining, at `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Evidence {
    session: String,
    at: i64,
    work: Work,
    active_lanes: u64,
    /// Issues that the plan admitted, so for which it had a free slot.
    batch: Vec<u64>,
    in_flight: Vec<u64>,
    /// Whether an unreadable record may have replaced this one before the session's next record.
    superseded: bool,
}

impl Evidence {
    fn repo(&self) -> &str {
        self.session.split(' ').next().unwrap_or_default()
    }

    fn parse(fields: &Map<String, Value>) -> Option<Self> {
        let number = |name: &str| match fields.get(name)? {
            Value::String(text) => text.parse().ok(),
            value => value.as_i64(),
        };
        let list = |name: &str| fields.get(name)?.as_str();
        let issues = |name: &str| serde_json::from_str::<Vec<u64>>(list(name)?).ok();
        let session = fields.get("session")?.as_str()?.to_owned();
        let eligible: Vec<Value> = serde_json::from_str(list("eligible_issue_revisions")?).ok()?;
        number("occupied_slots")?;
        let hold_reason = fields.get("hold_reason")?.as_str()?;
        let batch = issues("admitted_batch")?;
        let work = Work::new(!eligible.is_empty(), !batch.is_empty(), hold_reason);
        Some(Self {
            session,
            at: number("observed_unix")?,
            work,
            active_lanes: u64::try_from(number("active_lanes")?).ok()?,
            batch: if work == Work::Paused {
                Vec::new()
            } else {
                batch
            },
            in_flight: issues("in_flight_refinements")?,
            superseded: false,
        })
    }
}

/// Returns the fields of an admission record, or `None` if the line is another one. A damaged text
/// record yields the fields before the damage.
fn admission_fields(line: &str) -> Option<Map<String, Value>> {
    if line.starts_with('{') {
        let Ok(Value::Object(mut record)) = serde_json::from_str(line) else {
            return Some(Map::new());
        };
        if record.get("target")? != ADMISSION_TARGET {
            return None;
        }
        return Some(match record.remove("fields") {
            Some(Value::Object(fields)) => fields,
            _ => Map::new(),
        });
    }
    let plain = without_colour(line);
    let (head, mut rest) = plain.split_once("foremand::admission: ")?;
    if head.contains(['"', '=']) {
        return None;
    }
    let mut fields = Map::new();
    while let Some((name, value)) = rest.split_once('=') {
        let name = name.rsplit(' ').next().unwrap_or_default().to_owned();
        let (value, after) = match value.strip_prefix('"') {
            Some(quoted) => match unquoted(quoted) {
                Some(split) => split,
                None => break,
            },
            None => {
                let (value, after) = value.split_once(' ').unwrap_or((value, ""));
                (value.to_owned(), after)
            }
        };
        fields.insert(name, value.into());
        rest = after;
    }
    Some(fields)
}

fn without_colour(line: &str) -> String {
    let mut parts = line.split("\u{1b}[");
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        plain.push_str(part.split_once('m').map_or("", |(_, text)| text));
    }
    plain
}

/// Splits a quoted value at its closing quote. Other escapes than `\\` and `\"` stay as they are.
fn unquoted(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((at, char)) = chars.next() {
        match char {
            '"' => return Some((value, &text[at + 1..])),
            '\\' => match chars.next()?.1 {
                escaped @ ('"' | '\\') => value.push(escaped),
                other => value.extend(['\\', other]),
            },
            char => value.push(char),
        }
    }
    None
}

fn names_repo(session: &str) -> bool {
    let repo = session.split(' ').next().unwrap_or_default();
    normalize_repo(repo).is_ok()
}

/// Reads the records from `since` on, and counts the unreadable ones.
fn read_evidence(path: &Path, since: i64) -> io::Result<(Vec<Evidence>, u64)> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    parse_evidence(BufReader::new(File::open(path)?), since)
}

fn parse_evidence(mut log: impl io::BufRead, since: i64) -> io::Result<(Vec<Evidence>, u64)> {
    let mut records: Vec<Evidence> = Vec::new();
    let mut latest: HashMap<String, usize> = HashMap::new();
    let mut malformed = 0;
    let mut line = Vec::new();
    while log.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        if text.contains(ADMISSION_TARGET)
            && let Some(fields) = admission_fields(text.trim_end())
        {
            match Evidence::parse(&fields) {
                Some(record) if record.at >= since => {
                    latest.insert(record.session.clone(), records.len());
                    records.push(record);
                }
                Some(_) => {}
                None => {
                    malformed += 1;
                    let session = (fields.get("session").and_then(Value::as_str))
                        .filter(|session| names_repo(session));
                    let ended = match session {
                        Some(session) => Vec::from_iter(latest.remove(session)),
                        None => latest.drain().map(|(_, at)| at).collect(),
                    };
                    for at in ended {
                        records[at].superseded = true;
                    }
                }
            }
        }
        line.clear();
    }
    Ok((records, malformed))
}

/// A process of a lane, from its start until its end if that is known.
#[derive(Debug, Clone, Copy)]
struct LaneRun {
    issue: u64,
    from: i64,
    to: Option<i64>,
}

/// What the store knows about one repository besides the admission records.
#[derive(Debug, Default)]
struct RepoHistory {
    lanes: Vec<LaneRun>,
    became_ready: Vec<i64>,
    /// Issues with the time at which their refinement was applied.
    refined: Vec<(u64, i64)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SloSeconds {
    idle: i64,
    ready_unlaunched: i64,
    eligible: i64,
    unknown: i64,
    barrier: i64,
    barrier_events: u64,
}

/// A record and the time until the session's next one, within which it is valid.
struct Span<'a> {
    evidence: &'a Evidence,
    to: i64,
}

impl Span<'_> {
    /// A session without eligible work does not notice at once that an issue became ready.
    fn eligible_at(&self, at: i64, history: &RepoHistory) -> Option<bool> {
        let from = self.evidence.at;
        let became_ready =
            || (history.became_ready.iter()).any(|ready| *ready > from && *ready <= at);
        match self.evidence.work {
            Work::Eligible => Some(true),
            Work::Paused => Some(false),
            Work::Nothing => (!became_ready()).then_some(false),
            Work::Unclear => None,
        }
    }

    fn lane_active_at(&self, at: i64, history: &RepoHistory) -> bool {
        let from = self.evidence.at;
        let runs = |lane: &LaneRun| lane.from <= at && lane.to.is_some_and(|to| to > at);
        let ended =
            |lane: &&LaneRun| lane.from <= from && lane.to.is_some_and(|to| to > from && to <= at);
        let ended = history.lanes.iter().filter(ended).count() as u64;
        self.evidence.active_lanes > ended || history.lanes.iter().any(runs)
    }

    /// Whether an admitted issue has had no lane since its admission.
    fn unlaunched_at(&self, at: i64, history: &RepoHistory) -> bool {
        let Evidence {
            at: from, batch, ..
        } = self.evidence;
        let launched = |issue: &u64| {
            (history.lanes.iter()).any(|lane| {
                let ran = lane.from >= *from || lane.to.is_some_and(|to| to > *from);
                lane.issue == *issue && lane.from <= at && ran
            })
        };
        batch.iter().any(|issue| !launched(issue))
    }

    /// Whether an admitted issue has no lane yet while the refinement of another one goes on.
    fn barrier_at(&self, at: i64, history: &RepoHistory) -> bool {
        let Evidence {
            at: from,
            batch,
            in_flight,
            ..
        } = self.evidence;
        let refined = |issue: &u64| {
            (history.refined.iter())
                .any(|(number, done)| number == issue && done >= from && *done <= at)
        };
        self.unlaunched_at(at, history)
            && (in_flight.iter()).any(|issue| !batch.contains(issue) && !refined(issue))
    }
}

/// Measures the evidence of one repository, whose sessions may overlap, within the window.
fn measure(
    (since, until): (i64, i64),
    evidence: &[&Evidence],
    history: &RepoHistory,
) -> SloSeconds {
    let mut sessions: BTreeMap<&str, Vec<&Evidence>> = BTreeMap::new();
    for record in evidence {
        sessions.entry(&record.session).or_default().push(record);
    }
    let mut spans = Vec::new();
    for records in sessions.values_mut() {
        records.sort_by_key(|record| record.at);
        spans.extend(records.windows(2).filter_map(|pair| {
            let (evidence, to) = (pair[0], pair[1].at);
            let valid = !evidence.superseded && to - evidence.at <= MAX_EVIDENCE_SECS;
            (valid && to > evidence.at).then_some(Span { evidence, to })
        }));
    }
    spans.sort_by_key(|span| span.evidence.at);

    let cuts: BTreeSet<i64> = (spans.iter().flat_map(|span| [span.evidence.at, span.to]))
        .chain(
            (history.lanes.iter())
                .flat_map(|lane| [Some(lane.from), lane.to])
                .flatten(),
        )
        .chain(history.became_ready.iter().copied())
        .chain(history.refined.iter().map(|(_, at)| *at))
        .filter(|at| (since..until).contains(at))
        .chain([since, until])
        .collect();
    let cuts = Vec::from_iter(cuts);
    let mut upcoming = spans.iter().peekable();
    let mut open: Vec<&Span<'_>> = Vec::new();
    let mut seconds = SloSeconds::default();
    let mut delayed = false;
    for cut in cuts.windows(2) {
        let (at, length) = (cut[0], cut[1] - cut[0]);
        while let Some(span) = upcoming.next_if(|span| span.evidence.at <= at) {
            open.push(span);
        }
        open.retain(|span| span.to > at);
        let eligible = (open.iter())
            .map(|span| span.eligible_at(at, history))
            .reduce(|any, one| match (any, one) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            })
            .flatten();
        let barrier = open.iter().any(|span| span.barrier_at(at, history));
        match (eligible, open.last()) {
            (Some(true), Some(newest)) => {
                seconds.eligible += length;
                if !newest.lane_active_at(at, history) {
                    seconds.idle += length;
                    if open.iter().any(|span| span.unlaunched_at(at, history)) {
                        seconds.ready_unlaunched += length;
                    }
                }
            }
            (Some(false), _) => {}
            _ => seconds.unknown += length,
        }
        if barrier {
            seconds.barrier += length;
            seconds.barrier_events += u64::from(!delayed);
        }
        delayed = barrier;
    }
    seconds
}

fn latency(values: impl Iterator<Item = u64>) -> Option<ActivityLatency> {
    let mut values = Vec::from_iter(values);
    values.sort_unstable();
    let rank = |percent: usize| values.get((values.len() * percent).div_ceil(100).max(1) - 1);
    Some(ActivityLatency {
        median_ms: *rank(50)?,
        p95_ms: *rank(95)?,
    })
}

fn summarize_refinements(attempts: &[RefineAttemptSummary]) -> ActivityRefinements {
    let mut summary = ActivityRefinements {
        attempts: attempts.len() as u64,
        dry_runs: attempts.iter().filter(|row| row.dry_run).count() as u64,
        preview: latency(attempts.iter().map(|row| row.preview_ms)),
        apply: latency(attempts.iter().filter_map(|row| row.apply_ms)),
        total: latency(attempts.iter().map(|row| row.total_ms)),
        ..ActivityRefinements::default()
    };
    for row in attempts {
        let outcome = row.outcome.as_str().to_owned();
        *summary.outcomes.entry(outcome).or_default() += 1;
        if let Some(code) = row.failure_code {
            let code = code.as_str().to_owned();
            *summary.failure_codes.entry(code).or_default() += 1;
        }
    }
    summary
}

fn summarize_closure(
    reviews: &[ClosureReviewSummary],
    followups: &[ClosureFollowupSummary],
) -> ActivityClosureSummary {
    let total = reviews.len() as u64;
    let zero_gap = reviews.iter().filter(|row| row.product_gaps == 0).count() as u64;
    let mut summary = ActivityClosureSummary {
        reviews: total,
        zero_gap_reviews: zero_gap,
        zero_gap_ratio: (total > 0).then(|| zero_gap as f64 / total as f64),
        reviewed_leaves: reviews.iter().map(|row| row.reviewed_leaves).sum(),
        followups: followups.len() as u64,
        ..ActivityClosureSummary::default()
    };
    for row in reviews {
        let split = if row.has_rfc {
            &mut summary.with_rfc
        } else {
            &mut summary.without_rfc
        };
        split.reviews += 1;
        split.reviewed_leaves += row.reviewed_leaves;
        split.product_gaps += row.product_gaps;
    }
    for row in followups {
        let kind = row.gap_kind.as_str().to_owned();
        *summary.followups_by_gap_kind.entry(kind).or_default() += 1;
        let stage = row.leaked_stage.as_str().to_owned();
        *summary.followups_by_leaked_stage.entry(stage).or_default() += 1;
    }
    summary
}

async fn closure_summary(
    core: &DaemonCore,
    repo: Option<&str>,
    (since, until): (i64, i64),
) -> ForemandResult<ActivityClosureSummary> {
    let filter = (repo.map(str::to_ascii_lowercase), Some(since * 1000));
    let (cutoff_ms, all) = (until * 1000 + 999, i64::MAX as usize);
    let store = &core.store;
    let reviews = store.list_closure_reviews(filter.clone(), cutoff_ms, None, all);
    let followups = store.list_closure_followups(filter, cutoff_ms, None, all);
    Ok(summarize_closure(&reviews.await?, &followups.await?))
}

async fn activity_slo(
    core: &DaemonCore,
    repo: Option<&str>,
    (since, until): (i64, i64),
    log: Option<PathBuf>,
) -> ForemandResult<ActivitySloSummary> {
    let (admission_log, (mut evidence, malformed_records)) = match log {
        None => (AdmissionLogStatus::NotGiven, Default::default()),
        Some(path) => {
            let from = since.saturating_sub(MAX_EVIDENCE_SECS);
            let read = tokio::task::spawn_blocking(move || read_evidence(&path, from))
                .await
                .map_err(|error| ForemandError::TaskJoin(error.to_string()))?;
            match read {
                Ok(read) => (AdmissionLogStatus::Read, read),
                Err(error) => {
                    tracing::warn!(%error, "could not read the admission log");
                    (AdmissionLogStatus::Unreadable, Default::default())
                }
            }
        }
    };
    evidence.retain(|record| repo.is_none_or(|repo| record.repo().eq_ignore_ascii_case(repo)));
    let repos: BTreeSet<String> = (evidence.iter().map(|record| record.repo().to_owned()))
        .chain(repo.map(str::to_ascii_lowercase))
        .collect();

    let (mut histories, attempts) = load_histories(core, repo, (since, until)).await?;
    let mut sum = SloSeconds::default();
    for repo in &repos {
        let records: Vec<_> = evidence.iter().filter(|row| row.repo() == repo).collect();
        let history = histories.remove(repo).unwrap_or_default();
        let part = measure((since, until), &records, &history);
        sum.idle += part.idle;
        sum.ready_unlaunched += part.ready_unlaunched;
        sum.eligible += part.eligible;
        sum.unknown += part.unknown;
        sum.barrier += part.barrier;
        sum.barrier_events += part.barrier_events;
    }
    if repos.is_empty() {
        sum.unknown = until - since;
    }
    let minutes = |seconds: i64| seconds as f64 / 60.0;
    let bucket = |seconds| (admission_log == AdmissionLogStatus::Read).then(|| minutes(seconds));
    Ok(ActivitySloSummary {
        admission_log,
        admission_records: evidence.len() as u64,
        malformed_records,
        zero_active_eligible_minutes: minutes(sum.idle),
        ready_unlaunched_minutes: bucket(sum.ready_unlaunched),
        awaiting_refinement_minutes: bucket(sum.idle - sum.ready_unlaunched),
        all_in_session_eligible_minutes: minutes(sum.eligible),
        zero_active_eligible_ratio: (sum.eligible > 0)
            .then(|| sum.idle as f64 / sum.eligible as f64),
        unknown_minutes: minutes(sum.unknown),
        barrier_delay_minutes: minutes(sum.barrier),
        barrier_delay_events: sum.barrier_events,
        refinements: summarize_refinements(&attempts),
        closure: Some(closure_summary(core, repo, (since, until)).await?),
    })
}

/// Reads the history that overlaps the window, by lowercase repository name.
async fn load_histories(
    core: &DaemonCore,
    repo: Option<&str>,
    (since, until): (i64, i64),
) -> ForemandResult<(HashMap<String, RepoHistory>, Vec<RefineAttemptSummary>)> {
    let from = since.saturating_sub(MAX_EVIDENCE_SECS);
    let mut histories: HashMap<String, RepoHistory> = HashMap::new();
    let lanes: Vec<(String, LaneRun)> = core
        .store
        .read(move |conn| {
            query_vec(
                conn,
                "SELECT l.repo, l.issue, g.started_at_ms / 1000,
                        COALESCE(g.ended_at_ms, g.started_at_ms + g.duration_ms) / 1000,
                        g.exit_code IS NULL
                 FROM lane_generations g JOIN lanes l ON l.attempt_id = g.attempt_id
                 WHERE g.started_at_ms <= ?2 * 1000
                   AND (g.exit_code IS NULL
                        OR COALESCE(g.ended_at_ms, g.started_at_ms) >= ?1 * 1000)",
                [from, until],
                |row| {
                    let running = row.get_bool(4, "lane_generations.exit_code")?;
                    let run = LaneRun {
                        issue: row.get_u64(1, "lanes.issue")?,
                        from: row.get(2)?,
                        to: if running { Some(i64::MAX) } else { row.get(3)? },
                    };
                    Ok((row.get::<_, String>(0)?, run))
                },
            )
        })
        .await?;
    for (repo, lane) in lanes {
        let history = histories.entry(repo.to_ascii_lowercase()).or_default();
        history.lanes.push(lane);
    }
    let all = i64::MAX as usize;
    for event in core.store.query_events_since_time(repo, from, all).await? {
        if event.event_type == "became_ready" {
            let history = histories
                .entry(event.repo.to_ascii_lowercase())
                .or_default();
            history.became_ready.push(event.created_at);
        }
    }
    let mut attempts = core
        .store
        .list_refine_attempts(
            (repo.map(str::to_ascii_lowercase), Some(from * 1000)),
            until * 1000 + 999,
            None,
            all,
        )
        .await?;
    for row in &attempts {
        if matches!(row.outcome, RefineOutcome::Applied) {
            let history = histories.entry(row.repo.to_ascii_lowercase()).or_default();
            history.refined.push((row.issue, row.finished_at_ms / 1000));
        }
    }
    attempts.retain(|row| row.started_at_ms >= since * 1000);
    Ok((histories, attempts))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60;

    fn record(session: &str, minute: i64, active_lanes: u64) -> Evidence {
        Evidence {
            session: session.into(),
            at: minute * MINUTE,
            work: Work::Eligible,
            active_lanes,
            batch: Vec::new(),
            in_flight: Vec::new(),
            superseded: false,
        }
    }

    fn admitting(minute: i64, batch: &[u64], in_flight: &[u64]) -> Evidence {
        Evidence {
            batch: batch.to_vec(),
            in_flight: in_flight.to_vec(),
            ..record("a/b", minute, 0)
        }
    }

    fn lane(issue: u64, from: i64, to: Option<i64>) -> LaneRun {
        LaneRun {
            issue,
            from: from * MINUTE,
            to: to.map(|to| to * MINUTE),
        }
    }

    /// Idle, eligible, unknown and barrier minutes, with the number of barrier delays.
    fn minutes(
        window: (i64, i64),
        records: &[Evidence],
        history: &RepoHistory,
    ) -> (i64, i64, i64, i64, u64) {
        let window = (window.0 * MINUTE, window.1 * MINUTE);
        let sum = measure(window, &Vec::from_iter(records), history);
        let [idle, eligible, unknown, barrier] =
            [sum.idle, sum.eligible, sum.unknown, sum.barrier].map(|secs| secs / MINUTE);
        (idle, eligible, unknown, barrier, sum.barrier_events)
    }

    #[test]
    fn idle_time_counts_only_within_valid_evidence_of_eligible_work() {
        let none = RepoHistory::default();
        let idle = |minute| record("a/b", minute, 0);
        let busy = |minute| record("a/b", minute, 1);
        let with = |work, minute| Evidence {
            work,
            ..idle(minute)
        };
        let nothing = |minute| with(Work::Nothing, minute);
        let other = |work, minute| Evidence {
            session: "a/b {}".into(),
            ..with(work, minute)
        };
        let superseded = |minute| Evidence {
            superseded: true,
            ..idle(minute)
        };
        for (name, window, records, expected) in [
            ("no evidence", (0, 60), vec![], (0, 0, 60, 0, 0)),
            ("one record", (0, 60), vec![idle(10)], (0, 0, 60, 0, 0)),
            (
                "idle, then busy",
                (0, 60),
                vec![idle(10), busy(20), busy(40)],
                (10, 30, 30, 0, 0),
            ),
            (
                "nothing eligible",
                (0, 60),
                vec![nothing(0), idle(20), idle(30)],
                (10, 10, 30, 0, 0),
            ),
            (
                "longest valid gap",
                (0, 60),
                vec![idle(0), idle(31)],
                (31, 31, 29, 0, 0),
            ),
            (
                "longer gap",
                (0, 60),
                vec![idle(0), idle(32), idle(40)],
                (8, 8, 52, 0, 0),
            ),
            (
                "out of order",
                (0, 60),
                vec![busy(40), idle(10), busy(20)],
                (10, 30, 30, 0, 0),
            ),
            (
                "after a malformed record",
                (0, 60),
                vec![superseded(0), idle(20), idle(30)],
                (10, 10, 50, 0, 0),
            ),
            (
                "clipped",
                (10, 20),
                vec![idle(0), idle(30)],
                (10, 10, 0, 0, 0),
            ),
            (
                "overlapping sessions count once",
                (0, 60),
                vec![
                    idle(0),
                    idle(20),
                    record("a/b {}", 10, 0),
                    record("a/b {}", 30, 0),
                ],
                (30, 30, 30, 0, 0),
            ),
            (
                "an unclear session next to one without work",
                (0, 30),
                vec![
                    nothing(0),
                    nothing(30),
                    other(Work::Unclear, 10),
                    other(Work::Unclear, 20),
                ],
                (0, 0, 10, 0, 0),
            ),
            (
                "an unclear session next to one with work",
                (0, 30),
                vec![
                    idle(0),
                    idle(30),
                    other(Work::Unclear, 10),
                    other(Work::Unclear, 20),
                ],
                (30, 30, 0, 0, 0),
            ),
            (
                "sessions do not close each other's intervals",
                (0, 60),
                vec![idle(0), record("a/b {}", 10, 0)],
                (0, 0, 60, 0, 0),
            ),
        ] {
            assert_eq!(minutes(window, &records, &none), expected, "{name}");
        }
    }

    #[test]
    fn lane_runs_and_events_refine_the_time_between_two_records() {
        let lanes = |lanes: &[LaneRun]| RepoHistory {
            lanes: lanes.to_vec(),
            ..RepoHistory::default()
        };
        for (name, active, history, idle) in [
            (
                "lane starts",
                0,
                lanes(&[lane(1, 10, Some(i64::MAX / 60))]),
                10,
            ),
            (
                "lane starts and ends",
                0,
                lanes(&[lane(1, 10, Some(20))]),
                20,
            ),
            ("only lane ends", 1, lanes(&[lane(1, -5, Some(10))]), 20),
            (
                "one of two lanes ends",
                2,
                lanes(&[lane(1, -5, Some(10))]),
                0,
            ),
            ("end is unknown", 0, lanes(&[lane(1, 10, None)]), 30),
        ] {
            let records = [record("a/b", 0, active), record("a/b", 30, active)];
            let measured = minutes((0, 30), &records, &history);
            assert_eq!(measured, (idle, 30, 0, 0, 0), "{name}");
        }
        let history = RepoHistory {
            became_ready: vec![10 * MINUTE],
            ..RepoHistory::default()
        };
        for (work, expected) in [
            (Work::Nothing, (0, 0, 20, 0, 0)),
            (Work::Paused, (0, 0, 0, 0, 0)),
            (Work::Unclear, (0, 0, 30, 0, 0)),
            (Work::Eligible, (30, 30, 0, 0, 0)),
        ] {
            let first = Evidence {
                work,
                ..record("a/b", 0, 0)
            };
            let measured = minutes((0, 30), &[first, record("a/b", 30, 0)], &history);
            assert_eq!(measured, expected, "{work:?}, then an issue became ready");
        }
    }

    #[test]
    fn only_another_refinement_delays_an_admitted_launch() {
        let launch = |minute| RepoHistory {
            lanes: vec![lane(5, minute, Some(1_000))],
            ..RepoHistory::default()
        };
        let refined = RepoHistory {
            refined: vec![(4, 12 * MINUTE)],
            ..RepoHistory::default()
        };
        let ran = |from, to| RepoHistory {
            lanes: vec![lane(5, from, Some(to))],
            ..RepoHistory::default()
        };
        let old = RepoHistory {
            lanes: vec![lane(5, -60, None)],
            ..RepoHistory::default()
        };
        let none = RepoHistory::default;
        for (name, batch, in_flight, history, barrier, events) in [
            ("held up", &[5][..], &[4][..], none(), 20, 1),
            ("until its launch", &[5], &[4], launch(8), 8, 1),
            ("until the refinement ends", &[5], &[4], refined, 12, 1),
            ("one of two launched", &[5, 6], &[4], launch(8), 20, 1),
            (
                "nothing admitted, so no free slot or work",
                &[],
                &[4],
                none(),
                0,
                0,
            ),
            (
                "after an old run without a known end",
                &[5],
                &[4],
                old,
                20,
                1,
            ),
            (
                "previous run ends with the admission",
                &[5],
                &[4],
                ran(-10, 0),
                20,
                1,
            ),
            ("run starts with the admission", &[5], &[4], ran(0, 0), 0, 0),
            ("previous run goes on", &[5], &[4], ran(-10, 5), 0, 0),
            ("no refinement", &[5], &[], none(), 0, 0),
            ("only its own refinement", &[5], &[5], none(), 0, 0),
        ] {
            let records = [admitting(0, batch, in_flight), admitting(20, &[], &[])];
            let (.., measured, count) = minutes((0, 20), &records, &history);
            assert_eq!((measured, count), (barrier, events), "{name}");
        }
        let apart = [
            admitting(0, &[5], &[4]),
            admitting(5, &[5], &[4]),
            admitting(10, &[], &[]),
            admitting(15, &[6], &[4]),
            admitting(20, &[], &[]),
        ];
        let (.., measured, count) = minutes((0, 20), &apart, &none());
        assert_eq!((measured, count), (15, 2));
    }

    #[test]
    fn idle_time_is_ready_while_any_session_has_an_unlaunched_admission() {
        let ran = |from, to| RepoHistory {
            lanes: vec![lane(5, from, Some(to))],
            ..RepoHistory::default()
        };
        let none = RepoHistory::default;
        let other = |minute, batch: &[u64]| Evidence {
            session: "a/b {}".into(),
            ..admitting(minute, batch, &[])
        };
        let superseded = Evidence {
            superseded: true,
            ..admitting(0, &[5], &[])
        };
        let admitted = |to| vec![admitting(0, &[5], &[]), admitting(to, &[], &[])];
        for (name, window, records, history, idle, ready) in [
            ("never launched", (0, 20), admitted(20), none(), 20, 20),
            (
                "nothing admitted",
                (0, 20),
                vec![admitting(0, &[], &[4]), admitting(20, &[], &[])],
                none(),
                20,
                0,
            ),
            (
                "launched and finished",
                (0, 20),
                admitted(20),
                ran(5, 12),
                13,
                5,
            ),
            (
                "one of two launched and finished",
                (0, 20),
                vec![admitting(0, &[5, 6], &[]), admitting(20, &[], &[])],
                ran(5, 12),
                13,
                13,
            ),
            ("longest valid gap", (0, 60), admitted(31), none(), 31, 31),
            ("longer gap", (0, 60), admitted(32), none(), 0, 0),
            ("clipped", (10, 15), admitted(20), ran(12, 13), 4, 2),
            (
                "after a malformed record",
                (0, 30),
                vec![superseded, admitting(10, &[], &[]), admitting(30, &[], &[])],
                none(),
                20,
                0,
            ),
            (
                "overlapping sessions disagree",
                (0, 30),
                vec![
                    admitting(0, &[], &[]),
                    admitting(30, &[], &[]),
                    other(10, &[5]),
                    other(20, &[]),
                ],
                none(),
                30,
                10,
            ),
            (
                "the newest session admits nothing",
                (0, 30),
                vec![
                    admitting(0, &[5], &[]),
                    admitting(20, &[], &[]),
                    other(10, &[]),
                    other(30, &[]),
                ],
                none(),
                30,
                20,
            ),
        ] {
            let window = (window.0 * MINUTE, window.1 * MINUTE);
            let sum = measure(window, &Vec::from_iter(&records), &history);
            let measured = (sum.idle / MINUTE, sum.ready_unlaunched / MINUTE);
            assert_eq!(measured, (idle, ready), "{name}");
        }
    }

    fn text_line(at: i64, session: &str, hold: &str) -> String {
        format!(
            "\u{1b}[2m2026-12-29T00:00:00Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \u{1b}[2mforemand::admission\u{1b}[0m\u{1b}[2m:\u{1b}[0m admission evidence \u{1b}[3mtrigger\u{1b}[0m\u{1b}[2m=\u{1b}[0m\"plan\" session={session:?} observed_unix={at} eligible_issue_revisions=\"[{{\\\"issue\\\":5,\\\"revision\\\":\\\"ab\\\"}}]\" occupied_slots=1 active_lanes=2 admitted_batch=\"[5]\" in_flight_refinements=\"[4]\" hold_reason={hold:?} recommended_wait_secs=30\n"
        )
    }

    #[test]
    fn a_hold_reason_decides_whether_issues_count_as_eligible_work() {
        for (hold, issues, admits, expected) in [
            ("none", true, true, Work::Eligible),
            ("awaiting refinement", true, false, Work::Eligible),
            ("no free slot", true, true, Work::Eligible),
            ("no free slot", true, false, Work::Unclear),
            ("no free slot", false, false, Work::Nothing),
            ("no eligible work", false, false, Work::Nothing),
            ("refinement exhausted", true, false, Work::Nothing),
            ("paused", true, false, Work::Paused),
            ("paused", true, true, Work::Paused),
        ] {
            assert_eq!(Work::new(issues, admits, hold), expected, "{hold}");
        }
    }

    #[test]
    fn a_malformed_record_ends_only_the_intervals_it_can_concern() {
        let line = |at, session| text_line(at, session, "none");
        let broken = line(300, "c/d").replace("observed_unix=300", "observed_unix=soon");
        let truncated = broken.split(" occupied_slots").next().unwrap();
        let garbled = broken.replace("\"c/d\"", "\"?\"");
        let nameless = broken.replace("session=\"c/d\"", "");
        for (name, malformed, kept) in [
            ("bad number", broken.trim_end(), true),
            ("truncated after its session", truncated, true),
            ("no session", &nameless, false),
            ("no repository", &garbled, false),
            (
                "truncated before its session",
                broken.split(" session").next().unwrap(),
                false,
            ),
        ] {
            let before = [line(0, "a/b"), line(0, "c/d")].concat();
            let after = [line(600, "a/b"), line(600, "c/d")].concat();
            let log = format!("{before}{}\n{after}", malformed.trim_end());
            let (records, count) = parse_evidence(log.as_bytes(), 0).unwrap();
            assert_eq!((records.len(), count), (4, 1), "{name}");
            for (repo, eligible) in [("a/b", if kept { 600 } else { 0 }), ("c/d", 0)] {
                let own: Vec<_> = records.iter().filter(|row| row.repo() == repo).collect();
                let measured = measure((0, 600), &own, &RepoHistory::default());
                let expected = (eligible, 600 - eligible);
                assert_eq!(
                    (measured.eligible, measured.unknown),
                    expected,
                    "{name}: {repo}"
                );
            }
        }
    }

    #[test]
    fn both_log_formats_are_read_and_malformed_records_end_an_interval() {
        let session = r#"a/b {"select":{"issue":5}}"#;
        let expected = |at| Evidence {
            active_lanes: 2,
            batch: vec![5],
            in_flight: vec![4],
            session: session.into(),
            at,
            ..record("", 0, 0)
        };
        let json = serde_json::json!({
            "target": ADMISSION_TARGET,
            "fields": {
                "session": session, "observed_unix": 200, "hold_reason": "none",
                "eligible_issue_revisions": "[{\"issue\":5}]", "occupied_slots": 1,
                "active_lanes": 2, "admitted_batch": "[5]", "in_flight_refinements": "[4]",
            },
        });
        let mut missing = json.clone();
        missing["fields"]
            .as_object_mut()
            .unwrap()
            .remove("active_lanes");
        let mut quoting = json.clone();
        quoting["target"] = "other".into();
        let valid = [text_line(100, session, "none"), format!("{json}\n")].concat();
        let read = |log: &str| parse_evidence(log.as_bytes(), 100).unwrap();
        let old = text_line(99, session, "none");
        let other = "INFO other: msg=\"foremand::admission: x\"\n";
        let log = format!("{old}{other}{quoting}\n{valid}");
        assert_eq!(read(&log), (vec![expected(100), expected(200)], 0));
        let paused = read(&text_line(100, session, "paused")).0;
        assert_eq!(paused[0].batch, [0; 0]);

        let first = text_line(100, session, "none");
        for broken in [
            first[..first.len() - 60].to_owned(),
            missing.to_string(),
            json.to_string()[..90].to_owned() + ADMISSION_TARGET,
            first.replace("observed_unix=100", "observed_unix=soon"),
        ] {
            let (records, malformed) = read(&format!("{first}{}\n{json}\n", broken.trim_end()));
            assert_eq!((records.len(), malformed), (2, 1), "{broken}");
            assert!(records[0].superseded && !records[1].superseded, "{broken}");
        }
    }

    #[test]
    fn latencies_are_nearest_ranks() {
        let of = |values: &[u64]| latency(values.iter().copied());
        let pair = |median_ms, p95_ms| Some(ActivityLatency { median_ms, p95_ms });
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[7]), pair(7, 7));
        assert_eq!(of(&[4, 1, 3, 2]), pair(2, 4));
    }
}
